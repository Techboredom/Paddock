use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use anyhow::{bail, Context, Result};

use crate::api_keys::{KeyMode, KeyStore};
use crate::async_jobs::CompletedJobs;
use crate::config::{Backend, Config};
use crate::queue::{spawn_dispatcher, ModelQueue, SharedResponse};
use crate::users::UsersFile;

/// Maximum number of distinct `(backend, model)` queues and token-usage
/// buckets tracked concurrently in memory. When full, idle queues are evicted
/// and their background dispatchers shut down before allocating a new queue.
pub const MAX_MODEL_QUEUES: usize = 256;

/// Subject used for requests with no identifiable caller (no session cookie).
pub const ANONYMOUS_SUBJECT: &str = "anonymous";
/// Subject used for requests bearing the shared break-glass token. A shared
/// credential is not an identity, so it gets its own visible bucket.
pub const BREAK_GLASS_SUBJECT: &str = "break-glass";

/// Caller identity carried end-to-end by a queued job: attribution for the
/// per-user usage buckets (see the per-user tracking plan).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerIdentity {
    /// Stable subject: OIDC subject, local username, or the sentinel above.
    pub subject: String,
    /// Email for admin-visible display; `None` for anonymous/unattributed.
    pub email: Option<String>,
}

impl CallerIdentity {
    pub fn anonymous() -> Self {
        Self { subject: ANONYMOUS_SUBJECT.to_string(), email: None }
    }

    pub fn break_glass() -> Self {
        Self { subject: BREAK_GLASS_SUBJECT.to_string(), email: None }
    }

    pub fn named(subject: &str, email: Option<&str>) -> Self {
        Self { subject: subject.to_string(), email: email.map(|e| e.to_string()) }
    }

    /// True when the caller has no identifiable identity (either sentinel).
    pub fn is_anonymous(&self) -> bool {
        self.subject == ANONYMOUS_SUBJECT || self.subject == BREAK_GLASS_SUBJECT
    }
}

/// Specials are always sorted ahead of named users in per-user snapshots.
pub fn is_special_subject(subject: &str) -> bool {
    subject == ANONYMOUS_SUBJECT || subject == BREAK_GLASS_SUBJECT
}

/// Event kinds recorded into per-user buckets, alongside the global counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallerEvent {
    Requested,
    Queued,
    Rejected,
    TimedOut,
    UpstreamError,
    Cancelled,
}

/// Per-user token/request totals (bounded like the per-model buckets).
#[derive(Debug, Clone, Default)]
pub struct UserTotals {
    pub email: Option<String>,
    pub requests: u64,
    pub queued: u64,
    pub rejected: u64,
    pub timeouts: u64,
    pub upstream_errors: u64,
    pub cancellations: u64,
    /// Number of jobs owned by this user that were cancelled (by an admin or
    /// by the owner via the async delete path). Operator-side attribution
    /// lives in `cancellations`; this is the owner view.
    pub owner_cancellations: u64,
    pub prompt: u64,
    pub completion: u64,
    /// ISO-8601 time of the last recorded event for this user.
    pub last_active_at: Option<String>,
}

impl UserTotals {
    /// `requests` doubles as the sort key; tokens for the dashboard.
    pub fn tokens(&self) -> u64 {
        self.prompt + self.completion
    }
}

/// A job that has been accepted into the queue but has not yet been
/// forwarded to a backend. Tracked in the `AppState::pending` registry so the
/// dashboard can list and cancel such jobs.
#[derive(Debug, Clone)]
pub(crate) struct PendingJob {
    pub backend: String,
    pub model: String,
    pub enqueued_at: Instant,
    pub deadline: Instant,
    pub respond: SharedResponse,
    pub(crate) queue: Arc<ModelQueue>,
    /// Caller identity carried by this job (see `CallerIdentity`).
    pub user: CallerIdentity,
    /// True when this job was submitted via `POST /v1/jobs` (async).
    pub is_async: bool,
}

/// Token usage totals for one (backend, model) pair.
#[derive(Debug, Clone, Default)]
pub struct TokenTotals {
    /// Prompt tokens (input).
    pub prompt: u64,
    /// Completion tokens (output).
    pub completion: u64,
    /// Responses counted.
    pub requests: u64,
}

/// Process-wide counters powering the `/metrics` endpoint and the dashboard.
#[derive(Debug)]
pub struct Metrics {
    pub requests_total: AtomicU64,
    pub queued_total: AtomicU64,
    pub rejected_total: AtomicU64,
    pub queue_timeouts_total: AtomicU64,
    pub upstream_errors_total: AtomicU64,
    pub active: AtomicUsize,
    /// Prompt tokens observed in queued (inference) responses.
    pub prompt_tokens_total: AtomicU64,
    /// Completion tokens observed in queued (inference) responses.
    pub completion_tokens_total: AtomicU64,
    /// Per-(backend, model) token totals, used by the dashboard.
    per_model_tokens: Mutex<HashMap<(String, String), TokenTotals>>,
    /// Per-user totals, bounded to MAX_MODEL_QUEUES (oldest-last-activity eviction).
    per_user_tokens: Mutex<HashMap<String, UserTotals>>,
    /// Number of per-user buckets evicted at the cap (stalest-first).
    evicted_buckets: AtomicU64,
}

/// Evicts the stalest per-user bucket (oldest `last_active_at`, never-seen
/// buckets count as stalest). Called when a new subject is about to create a
/// bucket at the cap, and only ever removes buckets older than the new entry.
/// Returns the evicted subject, if any.
fn evict_stalest_bucket(per: &mut HashMap<String, UserTotals>) -> Option<String> {
    if per.len() < MAX_MODEL_QUEUES {
        return None;
    }
    // Strict ordering: None (never seen) counts as epoch 0.
    let stalest = per
        .iter()
        .min_by(|(_, a), (_, b)| {
            a.last_active_at.as_deref().unwrap_or("").cmp(b.last_active_at.as_deref().unwrap_or(""))
        })
        .map(|(k, _)| k.clone());
    let key = stalest?;
    per.remove(&key);
    Some(key)
}

/// Stamps the last-activity timestamp of a user bucket.
fn touch_last_active(entry: &mut UserTotals) {
    entry.last_active_at = Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
}

impl Metrics {
    /// Records the token usage of one queued response.
    pub fn record_tokens(
        &self,
        backend: &str,
        model: &str,
        prompt: u64,
        completion: u64,
        user: &CallerIdentity,
    ) {
        self.prompt_tokens_total.fetch_add(prompt, Ordering::SeqCst);
        self.completion_tokens_total
            .fetch_add(completion, Ordering::SeqCst);
        let mut per = self
            .per_model_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (backend.to_string(), model.to_string());
        if !per.contains_key(&key) && per.len() >= MAX_MODEL_QUEUES {
            if let Some(evict_key) = per
                .iter()
                .min_by_key(|(_, totals)| totals.requests)
                .map(|(k, _)| k.clone())
            {
                per.remove(&evict_key);
            }
        }
        let entry = per.entry(key).or_default();
        entry.prompt += prompt;
        entry.completion += completion;
        entry.requests += 1;

        let mut per_user = self
            .per_user_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !per_user.contains_key(&user.subject)
            && evict_stalest_bucket(&mut per_user).is_some()
        {
            self.evicted_buckets.fetch_add(1, Ordering::SeqCst);
        }
        let user_entry = per_user.entry(user.subject.clone()).or_default();
        if user_entry.email.is_none() {
            user_entry.email = user.email.clone();
        }
        user_entry.prompt += prompt;
        user_entry.completion += completion;
        touch_last_active(user_entry);
    }

    /// `(prompt_total, completion_total, per-(backend, model) totals)`.
    pub fn token_snapshot(&self) -> (u64, u64, Vec<(String, String, TokenTotals)>) {
        let prompt = self.prompt_tokens_total.load(Ordering::SeqCst);
        let completion = self.completion_tokens_total.load(Ordering::SeqCst);
        let per = self
            .per_model_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|((backend, model), totals)| (backend.clone(), model.clone(), totals.clone()))
            .collect();
        (prompt, completion, per)
    }
}

impl Metrics {
    /// Records one event for the caller. `Requested` mirrors the global
    /// `requests_total` increment; `Queued` the global `queued_total`;
    /// `Rejected` the two `rejected_total` points; `TimedOut` mirrors
    /// `queue_timeouts_total`; `UpstreamError` mirrors `upstream_errors_total`;
    /// `Cancelled` counts operator cancellations attributed to the acting admin.
    pub fn attribute(&self, caller: &CallerIdentity, event: CallerEvent) {
        let mut per = self
            .per_user_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !per.contains_key(&caller.subject)
            && evict_stalest_bucket(&mut per).is_some()
        {
            self.evicted_buckets.fetch_add(1, Ordering::SeqCst);
        }
        let entry = per.entry(caller.subject.clone()).or_default();
        if entry.email.is_none() {
            entry.email = caller.email.clone();
        }
        touch_last_active(entry);
        match event {
            CallerEvent::Requested => entry.requests += 1,
            CallerEvent::Queued => entry.queued += 1,
            CallerEvent::Rejected => entry.rejected += 1,
            CallerEvent::TimedOut => entry.timeouts += 1,
            CallerEvent::UpstreamError => entry.upstream_errors += 1,
            CallerEvent::Cancelled => entry.cancellations += 1,
        }
    }

    /// Increments the owner-side cancellation counter for the job owner.
    /// Called from both cancel paths (admin dashboard cancel and caller-side
    /// async cancel); the operator side of the cancellation is tracked
    /// separately via `attribute(.., Cancelled)`.
    pub fn record_owner_cancellation(&self, owner: &CallerIdentity) {
        let mut per = self
            .per_user_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !per.contains_key(&owner.subject)
            && evict_stalest_bucket(&mut per).is_some()
        {
            self.evicted_buckets.fetch_add(1, Ordering::SeqCst);
        }
        let entry = per.entry(owner.subject.clone()).or_default();
        if entry.email.is_none() {
            entry.email = owner.email.clone();
        }
        entry.owner_cancellations += 1;
        touch_last_active(entry);
    }

    /// Number of per-user buckets evicted at the cap (stalest-first).
    pub fn evicted_buckets(&self) -> u64 {
        self.evicted_buckets.load(Ordering::SeqCst)
    }

    /// Snapshot of per-user totals: specials (anonymous/break-glass) first,
    /// then named users by requests desc.
    pub fn per_user_snapshot(&self) -> Vec<(String, UserTotals)> {
        let per = self
            .per_user_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut out: Vec<(String, UserTotals)> = per.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        out.sort_by(|(a_subject, a), (b_subject, b)| {
            let a_special = is_special_subject(a_subject) as u8;
            let b_special = is_special_subject(b_subject) as u8;
            b_special
                .cmp(&a_special)
                .then(b.requests.cmp(&a.requests))
                .then_with(|| cmp_ignore_ascii_case(a_subject, b_subject))
        });
        out
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            requests_total: AtomicU64::new(0),
            queued_total: AtomicU64::new(0),
            rejected_total: AtomicU64::new(0),
            queue_timeouts_total: AtomicU64::new(0),
            upstream_errors_total: AtomicU64::new(0),
            active: AtomicUsize::new(0),
            prompt_tokens_total: AtomicU64::new(0),
            completion_tokens_total: AtomicU64::new(0),
            per_model_tokens: Mutex::new(HashMap::new()),
            per_user_tokens: Mutex::new(HashMap::new()),
            evicted_buckets: AtomicU64::new(0),
        }
    }
}

fn cmp_ignore_ascii_case(a: &str, b: &str) -> std::cmp::Ordering {
    for (ab, bb) in a.bytes().zip(b.bytes()) {
        let ord = ab.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

/// Shared application state: backends, concurrency limits, per-(backend,
/// model) queues, and metrics.
pub struct AppState {
    pub upstream: Client,
    /// Optional hard total duration ceiling per upstream request.
    pub upstream_max_duration: Option<Duration>,
    /// Allow unauthenticated mutating Ollama management passthrough endpoints.
    pub allow_admin_passthrough: bool,
    /// Require authentication (API key, session, or break-glass) on inference endpoints.
    pub require_inference_auth: bool,
    /// The default (Ollama) backend, acting as a catch-all for models not
    /// explicitly listed for a named backend. `None` when `OLLAMA_URL` is
    /// unset — Ollama is optional.
    pub default_backend: Option<Arc<Backend>>,
    named_backends: Vec<Arc<Backend>>,
    pub global_sem: Arc<Semaphore>,
    pub global_concurrency: usize,
    pub model_concurrency: usize,
    /// Optional file path (`PADDOCK_CONCURRENCY_FILE`) for persisting runtime
    /// per-model concurrency overrides across restarts.
    concurrency_file: Option<PathBuf>,
    /// Serializes disk writes for `concurrency_file` without blocking readers
    /// or inference queue lookups. Lock ordering:
    /// `concurrency_persist_lock` → `models` → `model_concurrency_overrides`.
    concurrency_persist_lock: Mutex<()>,
    /// Per-model concurrency overrides keyed by exact model name (values ≥ 1).
    model_concurrency_overrides: Mutex<HashMap<String, usize>>,
    pub max_queue_per_model: usize,
    pub wait_timeout: Duration,
    pub metrics: Arc<Metrics>,
    /// Token required to reach the dashboard and its API. `None` means the
    /// dashboard is unauthenticated (the default).
    pub dashboard_token: Option<String>,
    /// Monotonic id source for jobs (unique for the life of the process).
    pub next_job_id: AtomicU64,
    /// Accepted jobs that are not yet forwarded (waiting in a queue or in a
    /// dispatcher). Backs the dashboard's job listing and cancellation.
    pending: Mutex<HashMap<u64, PendingJob>>,
    models: Mutex<HashMap<String, Arc<ModelQueue>>>,
    /// OIDC runtime (Keycloak) for the dashboard. `None` when OIDC is disabled.
    pub(crate) oidc_runtime: Option<crate::oidc::OidcRuntime>,
    /// In-memory sessions issued by the OIDC flow.
    pub(crate) sessions: crate::oidc::SessionStore,
    /// Local users file store (local mode only). `None` in OIDC mode.
    pub users: Option<Arc<UsersFile>>,
    /// API key store. Always present: encrypted mode when the master key is
    /// configured, in-memory dev mode otherwise (loudly).
    pub api_keys: Arc<KeyStore>,
    /// Async job registry (`/v1/jobs`). Bounded and TTL'd (in-memory only).
    pub(crate) async_jobs: Arc<CompletedJobs>,
    /// Maximum buffered body size per async job.
    pub(crate) async_max_body_bytes: usize,
    /// Local-mode session lifetime in seconds.
    pub local_session_ttl_secs: u64,
    /// In-process rate limiter (login/setup failure lockout + async-job request cap).
    pub ratelimit: Arc<crate::ratelimit::RateLimiter>,
    /// Opt-in audit log sink (append-only JSON lines, rotated at the cap).
    /// `None` when `PADDOCK_AUDIT_FILE` is unset — stdout only.
    pub audit: Option<Arc<crate::audit::Audit>>,
}

impl AppState {
    pub fn new(cfg: Config) -> Result<Self> {
        let upstream = Client::builder()
            .read_timeout(cfg.upstream_timeout)
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client builds with valid config");

        let default_concurrency = cfg.model_concurrency.max(1);
        let default_backend = cfg.upstream_url.as_ref().map(|url| {
            Arc::new(Backend {
                name: "ollama".to_string(),
                base_url: url.clone(),
                models: Vec::new(),
                catch_all: true,
                native_paths: true,
                probe_path: "/api/version",
                model_concurrency: cfg.ollama_concurrency.unwrap_or(default_concurrency).max(1),
            })
        });
        let mut named_backends = Vec::new();
        if let Some(url) = &cfg.vllm_url {
            named_backends.push(Arc::new(Backend {
                name: "vllm".to_string(),
                base_url: url.clone(),
                models: cfg.vllm_models.clone(),
                catch_all: false,
                native_paths: false,
                probe_path: "/v1/models",
                model_concurrency: cfg.vllm_concurrency.unwrap_or(default_concurrency).max(1),
            }));
        }
        if let Some(url) = &cfg.cpp_url {
            named_backends.push(Arc::new(Backend {
                name: "llama.cpp".to_string(),
                base_url: url.clone(),
                models: cfg.cpp_models.clone(),
                catch_all: false,
                native_paths: false,
                probe_path: "/v1/models",
                model_concurrency: cfg.cpp_concurrency.unwrap_or(default_concurrency).max(1),
            }));
        }

        let users = load_users_store(&cfg)?;
        let api_keys = load_api_keys_store(&cfg)?;
        let model_concurrency_overrides = load_concurrency_overrides(&cfg)?;
        let concurrency_file = cfg.concurrency_file.clone();

        let global_concurrency = cfg.global_concurrency.max(1);
        let global_sem = Arc::new(Semaphore::new(global_concurrency));
        Ok(Self {
            upstream,
            upstream_max_duration: cfg.upstream_max_duration,
            allow_admin_passthrough: cfg.allow_admin_passthrough,
            require_inference_auth: cfg.require_inference_auth,
            default_backend,
            named_backends,
            global_sem,
            global_concurrency,
            model_concurrency: default_concurrency,
            concurrency_file,
            concurrency_persist_lock: Mutex::new(()),
            model_concurrency_overrides: Mutex::new(model_concurrency_overrides),
            max_queue_per_model: cfg.max_queue_per_model.max(1),
            wait_timeout: cfg.wait_timeout,
            metrics: Arc::new(Metrics::default()),
            dashboard_token: cfg.dashboard_token,
            next_job_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            models: Mutex::new(HashMap::new()),
            oidc_runtime: cfg.oidc.map(crate::oidc::OidcRuntime::new),
            sessions: crate::oidc::SessionStore::default(),
            users,
            api_keys,
            async_jobs: Arc::new(CompletedJobs::new(
                cfg.async_jobs_max,
                cfg.async_jobs_ttl,
                cfg.async_jobs_max_total_bytes,
            )),
            async_max_body_bytes: cfg.async_jobs_max_body_bytes,
            local_session_ttl_secs: cfg.local_session_ttl_secs,
            ratelimit: Arc::new(crate::ratelimit::RateLimiter::new()),
            audit: cfg.audit_file.as_ref().map(|path| {
                Arc::new(crate::audit::Audit::new(path.clone(), cfg.audit_file_max_bytes))
            }),
        })
    }

    /// Records one structured audit event synchronously (no-op when unset).
    pub fn audit(&self, kind: &str, fields: &[(&str, &str)]) {
        if let Some(audit) = &self.audit {
            audit.log(kind, fields);
        }
    }

    /// Records one structured audit event off the Tokio async worker pool
    /// (`spawn_blocking`), awaiting completion so durability is guaranteed
    /// before the HTTP response is sent.
    pub async fn audit_async(&self, kind: &str, fields: &[(&str, &str)]) {
        let Some(audit) = self.audit.as_ref().map(Arc::clone) else {
            return;
        };
        let kind = kind.to_string();
        let owned_fields: Vec<(String, String)> = fields
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        let _ = tokio::task::spawn_blocking(move || {
            let borrowed: Vec<(&str, &str)> = owned_fields
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            audit.log(&kind, &borrowed);
        })
        .await;
    }

    /// Resolves the backend that should serve `model`.
    ///
    /// Named backends are tried in configuration order first; models not
    /// listed for any named backend fall back to the default (Ollama)
    /// backend. Returns `None` when nothing serves the model (e.g. Ollama is
    /// not configured and the model is unlisted).
    pub fn select_backend(&self, model: &str) -> Option<Arc<Backend>> {
        for backend in &self.named_backends {
            if backend.models.iter().any(|listed| listed == model) {
                return Some(Arc::clone(backend));
            }
        }
        self.default_backend.as_ref().map(Arc::clone)
    }

    /// Every configured backend, default (Ollama) first.
    pub fn all_backends(&self) -> Vec<Arc<Backend>> {
        let mut backends = Vec::new();
        if let Some(default) = &self.default_backend {
            backends.push(Arc::clone(default));
        }
        backends.extend(self.named_backends.iter().cloned());
        backends
    }

    /// Default concurrency limit for `model` when no per-model override is set:
    /// the resolved backend's `model_concurrency`, or `self.model_concurrency` if
    /// no backend currently claims the model.
    pub fn default_concurrency_for(&self, model: &str) -> usize {
        self.select_backend(model)
            .map(|b| b.model_concurrency)
            .unwrap_or(self.model_concurrency)
            .max(1)
    }

    fn backend_default_concurrency(&self, backend_name: &str) -> usize {
        if let Some(default) = &self.default_backend {
            if default.name == backend_name {
                return default.model_concurrency.max(1);
            }
        }
        for backend in &self.named_backends {
            if backend.name == backend_name {
                return backend.model_concurrency.max(1);
            }
        }
        self.model_concurrency.max(1)
    }

    /// Effective concurrency limit for `(backend, model)`: per-model override
    /// if configured, otherwise the backend's `model_concurrency`, clamped to ≥ 1.
    pub fn concurrency_for(&self, backend: &Backend, model: &str) -> usize {
        self.model_concurrency_overrides
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(model)
            .copied()
            .unwrap_or(backend.model_concurrency)
            .max(1)
    }

    /// Whether runtime per-model concurrency overrides are persisted to disk.
    pub fn concurrency_persisted(&self) -> bool {
        self.concurrency_file.is_some()
    }

    /// Snapshot of all active per-model concurrency overrides.
    pub fn model_concurrency_overrides(&self) -> HashMap<String, usize> {
        self.model_concurrency_overrides
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Sets or updates a per-model concurrency override at runtime (clamped to ≥ 1)
    /// and immediately applies it to any live queue for `model`.
    ///
    /// When `PADDOCK_CONCURRENCY_FILE` is configured, the updated override map is
    /// atomically written to disk before committing in memory; an I/O failure leaves
    /// in-memory state and live queues unchanged.
    pub fn set_model_concurrency_override(&self, model: &str, concurrency: usize) -> Result<usize> {
        let limit = concurrency.max(1);
        let _persist_guard = self
            .concurrency_persist_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut candidate = self
            .model_concurrency_overrides
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        candidate.insert(model.to_string(), limit);
        if let Some(path) = &self.concurrency_file {
            save_concurrency_overrides(path, &candidate)?;
        }
        let models = self
            .models
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut overrides = self
            .model_concurrency_overrides
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *overrides = candidate;
        for queue in models.values() {
            if queue.name == model {
                queue.set_concurrency(limit);
            }
        }
        Ok(limit)
    }

    /// Removes a per-model concurrency override at runtime and reverts any live
    /// queue for `model` back to its backend default. Returns `Ok(Some(new_default))`
    /// if an override existed, `Ok(None)` if `model` had no override, or `Err` if
    /// persistence failed (leaving state unchanged).
    pub fn remove_model_concurrency_override(&self, model: &str) -> Result<Option<usize>> {
        let _persist_guard = self
            .concurrency_persist_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut candidate = self
            .model_concurrency_overrides
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if candidate.remove(model).is_none() {
            return Ok(None);
        }
        if let Some(path) = &self.concurrency_file {
            save_concurrency_overrides(path, &candidate)?;
        }
        let models = self
            .models
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut overrides = self
            .model_concurrency_overrides
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *overrides = candidate;
        for queue in models.values() {
            if queue.name == model {
                let fallback = self.backend_default_concurrency(&queue.backend);
                queue.set_concurrency(fallback);
            }
        }
        drop(overrides);
        drop(models);
        Ok(Some(self.default_concurrency_for(model)))
    }

    /// Returns the FIFO queue for `(backend, model)`, creating it (and its
    /// dispatcher task) on first use.
    ///
    /// When [`MAX_MODEL_QUEUES`] distinct queues are already tracked, an idle
    /// queue is evicted (and its dispatcher task terminated) to make room.
    /// Returns `None` only when all [`MAX_MODEL_QUEUES`] queues are currently
    /// busy with waiting or active requests.
    pub fn try_queue_for(
        self: &Arc<Self>,
        backend: &Backend,
        model: &str,
    ) -> Option<Arc<ModelQueue>> {
        let key = format!("{}:{}", backend.name, model);
        let mut models = self
            .models
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(queue) = models.get(&key) {
            if !queue.is_closed() {
                return Some(Arc::clone(queue));
            }
            models.remove(&key);
        }
        if models.len() >= MAX_MODEL_QUEUES {
            // Find an idle candidate (preferring least-served queues) and
            // atomically close it before removing it from the map.
            let mut candidates: Vec<(String, u64)> = models
                .iter()
                .map(|(k, q)| (k.clone(), q.served_count()))
                .collect();
            candidates.sort_by_key(|(_, served)| *served);
            let mut evicted = false;
            for (candidate_key, _) in candidates {
                if let Some(q) = models.get(&candidate_key) {
                    if q.try_close_if_idle() {
                        models.remove(&candidate_key);
                        evicted = true;
                        break;
                    }
                }
            }
            if !evicted {
                return None;
            }
        }
        let queue = Arc::new(ModelQueue::new(
            model.to_string(),
            backend.name.clone(),
            self.concurrency_for(backend, model),
        ));
        spawn_dispatcher(Arc::clone(self), Arc::clone(&queue));
        models.insert(key, Arc::clone(&queue));
        Some(queue)
    }

    /// Returns the FIFO queue for `(backend, model)`, creating it on first use.
    pub fn queue_for(self: &Arc<Self>, backend: &Backend, model: &str) -> Arc<ModelQueue> {
        if let Some(queue) = self.try_queue_for(backend, model) {
            return queue;
        }
        let queue = Arc::new(ModelQueue::new(
            model.to_string(),
            backend.name.clone(),
            self.concurrency_for(backend, model),
        ));
        spawn_dispatcher(Arc::clone(self), Arc::clone(&queue));
        queue
    }

    /// Removes a waiting job by id (administrator cancellation): the job
    /// leaves the FIFO queue if it is queued, leaves the pending registry,
    /// and increments the queue's `cancelled` counter.
    pub(crate) fn remove_waiting_job(&self, id: u64) -> Option<PendingJob> {
        let pending = self.abort_waiting_job(id)?;
        pending.queue.record_cancelled();
        Some(pending)
    }

    /// Removes a waiting job by id without incrementing the administrator
    /// cancellation counter (used when a client disconnects while queued).
    pub(crate) fn abort_waiting_job(&self, id: u64) -> Option<PendingJob> {
        for queue in self.all_queues() {
            if queue.remove_waiting_job(id).is_some() {
                break;
            }
        }
        self.take_pending(id)
    }

    /// Registers a job as still waiting (deque or dispatcher). Call before
    /// the job is visible to the dispatcher.
    pub(crate) fn register_pending(&self, id: u64, job: PendingJob) {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, job);
    }

    /// Removes and returns a pending entry, or `None` when the job is no
    /// longer listed as waiting.
    pub(crate) fn take_pending(&self, id: u64) -> Option<PendingJob> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id)
    }

    /// Non-destructive check used by the dispatcher to detect cancellations
    /// that happened while the job sat in the deque.
    pub(crate) fn has_pending(&self, id: u64) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&id)
    }

    /// Snapshot of every waiting job (deque + dispatcher), oldest first.
    pub(crate) fn pending_jobs(&self) -> Vec<(u64, PendingJob)> {
        let mut jobs: Vec<(u64, PendingJob)> = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|(id, job)| (*id, job.clone()))
            .collect();
        jobs.sort_by_key(|(a_id, _)| *a_id);
        jobs
    }

    /// Every queue currently tracked, default (Ollama) models first.
    pub fn all_queues(&self) -> Vec<Arc<ModelQueue>> {
        self.models
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Snapshot of `(backend, model, waiting, active)` for every queue seen
    /// so far.
    pub fn model_stats(&self) -> Vec<(String, String, usize, usize)> {
        let models = self
            .models
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        models
            .values()
            .map(|queue| {
                (
                    queue.backend.clone(),
                    queue.name.clone(),
                    queue.depth(),
                    queue.active(),
                )
            })
            .collect()
    }
}

/// Builds the users store from config. Local mode is opt-in: a store exists
/// only when `PADDOCK_USERS_FILE` is set.
///
/// - OIDC mode (`cfg.oidc` set): the local file is disabled loudly — any
///   configured path is ignored with a warning; the store is `None`.
/// - Not configured: `None` (legacy shared-token or unauthenticated mode).
/// - Configured: the file is loaded; a corrupt file fails startup (never a
///   silent drop).
fn load_api_keys_store(cfg: &Config) -> Result<Arc<KeyStore>> {
    let encrypted = cfg.api_keys.master_key.is_some() && !cfg.api_keys.dev_mode;
    let mode = if encrypted { KeyMode::Encrypted } else { KeyMode::InMemory };
    if encrypted {
        let master = cfg.api_keys.master_key.unwrap();
        let store = KeyStore::load(
            cfg.api_keys.file.clone(),
            mode,
            Some(&master),
            cfg.api_keys.file_key.as_ref().map(|k| k as &[u8; 32]),
        )
        .with_context(|| format!("failed to load API keys file {}", cfg.api_keys.file.display()))?;
        tracing::info!(path = %cfg.api_keys.file.display(), mode = "encrypted", keys = store.len(), "API keys store loaded");
        Ok(Arc::new(store))
    } else {
        // Explicit dev mode (PADDOCK_KEYS_DEV_MODE=1) or absent master key:
        // in-memory fallback. Keys are issued and held in memory only; a
        // restart loses every key. Loud on startup, and the dashboard shows
        // the same banner.
        tracing::warn!(
            "PADDOCK_KEYS_MASTER_KEY is unset (or PADDOCK_KEYS_DEV_MODE=1); API keys are in-memory only, nothing is persisted and every restart invalidates all keys"
        );
        let store = KeyStore::load(cfg.api_keys.file.clone(), KeyMode::InMemory, None, None)
            .context("failed to initialize in-memory API keys store")?;
        Ok(Arc::new(store))
    }
}

fn load_users_store(cfg: &Config) -> Result<Option<Arc<UsersFile>>> {
    if cfg.oidc.is_some() {
        if let Some(path) = &cfg.users_file {
            tracing::warn!(
                path = %path.display(),
                "PADDOCK_USERS_FILE is set but OIDC is enabled; the local users file is disabled (ignored). Manage users in the OIDC provider."
            );
        }
        return Ok(None);
    }
    let Some(path) = cfg.users_file.as_ref() else {
        return Ok(None);
    };
    let store = UsersFile::load(path.clone())
        .with_context(|| format!("failed to load local users file {}", path.display()))?;
    tracing::info!(path = %path.display(), users = store.len(), "local users store loaded");
    Ok(Some(Arc::new(store)))
}

#[derive(Debug, Serialize, Deserialize)]
struct ConcurrencyFileDisk {
    version: u32,
    overrides: BTreeMap<String, usize>,
}

/// Loads initial per-model concurrency overrides.
///
/// - When `PADDOCK_CONCURRENCY_FILE` is unset: uses `cfg.model_concurrency_overrides`.
/// - When set and the file does not exist (or is empty): seeds from
///   `cfg.model_concurrency_overrides` (file is created on the first runtime mutation).
/// - When set and the file exists with data: the file is the source of truth
///   (so overrides edited or deleted via the UI stay persisted across restarts).
///   Corrupt or unsupported-version files fail fast at startup.
fn load_concurrency_overrides(cfg: &Config) -> Result<HashMap<String, usize>> {
    let env_overrides: HashMap<String, usize> = cfg
        .model_concurrency_overrides
        .iter()
        .map(|(model, &limit)| (model.clone(), limit.max(1)))
        .collect();
    let Some(path) = cfg.concurrency_file.as_ref() else {
        return Ok(env_overrides);
    };
    if !path.exists() {
        tracing::info!(
            path = %path.display(),
            seeded = env_overrides.len(),
            "concurrency overrides file not found yet; using startup env overrides until first save"
        );
        return Ok(env_overrides);
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read concurrency file {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(env_overrides);
    }
    let disk: ConcurrencyFileDisk = serde_json::from_str(&raw)
        .with_context(|| format!("concurrency file {} is corrupt", path.display()))?;
    if disk.version != 1 {
        bail!(
            "concurrency file version {} is unsupported (expected 1)",
            disk.version
        );
    }
    let mut loaded = HashMap::with_capacity(disk.overrides.len());
    for (model, limit) in disk.overrides {
        let trimmed = model.trim();
        if trimmed.is_empty()
            || trimmed != model
            || model.len() > crate::proxy::MAX_MODEL_NAME_LEN
            || model.chars().any(|c| c.is_control())
        {
            bail!(
                "invalid model name {model:?} in concurrency file {}",
                path.display()
            );
        }
        if limit == 0 {
            bail!(
                "invalid concurrency 0 for model {model:?} in concurrency file {}",
                path.display()
            );
        }
        loaded.insert(model, limit);
    }
    if !env_overrides.is_empty() {
        tracing::info!(
            path = %path.display(),
            overrides = loaded.len(),
            "concurrency overrides loaded from persisted file (superseding PADDOCK_MODEL_CONCURRENCY_OVERRIDES)"
        );
    } else {
        tracing::info!(
            path = %path.display(),
            overrides = loaded.len(),
            "concurrency overrides file loaded"
        );
    }
    Ok(loaded)
}

/// Persists per-model concurrency overrides atomically (`*.tmp` → fsync → rename, mode `0600`).
fn save_concurrency_overrides(path: &Path, overrides: &HashMap<String, usize>) -> Result<()> {
    let sorted: BTreeMap<String, usize> = overrides
        .iter()
        .map(|(k, &v)| (k.clone(), v.max(1)))
        .collect();
    let raw = serde_json::to_string_pretty(&ConcurrencyFileDisk {
        version: 1,
        overrides: sorted,
    })?;
    let mut suffix_bytes = [0u8; 4];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut suffix_bytes);
    let suffix = hex::encode(suffix_bytes);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("concurrency.json");
    let tmp = path.with_file_name(format!(".{file_name}.{suffix}.tmp"));
    let write_res = (|| -> Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp)
            .with_context(|| format!("failed to open {}", tmp.display()))?;
        use std::io::Write;
        file.write_all(raw.as_bytes())
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to fsync {}", tmp.display()))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("failed to rename {} into place", tmp.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)?;
        if meta.permissions().mode() & 0o777 != 0o600 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eviction_at_cap_evicts_the_stalest_bucket_and_counts_it() {
        let metrics = Metrics::default();
        // Fill the cap with distinct subjects, stamped at staggered times.
        for i in 0..MAX_MODEL_QUEUES {
            let subject = format!("user-{i:04}");
            let user = CallerIdentity::named(&subject, None);
            metrics.record_tokens("ollama", "test", 1, 1, &user);
            // Stagger staleness: newer users are more recent.
            let mut per = metrics.per_user_tokens.lock().unwrap();
            if let Some(entry) = per.get_mut(&subject) {
                entry.last_active_at = Some(format!("2026-12-04T00:{i:02}:00Z"));
            }
        }
        assert_eq!(metrics.evicted_buckets(), 0);

        // A new subject arrives — the stalest bucket (user-0000) evicts.
        let new_user = CallerIdentity::named("brand-new", None);
        metrics.record_tokens("ollama", "test", 1, 1, &new_user);

        let per = metrics.per_user_tokens.lock().unwrap();
        assert_eq!(metrics.evicted_buckets(), 1);
        assert!(!per.contains_key("user-0000"), "oldest bucket evicted; buckets={:?}", per.keys().collect::<Vec<_>>());
        assert!(per.contains_key("brand-new"), "new bucket present");
        assert_eq!(per.len(), MAX_MODEL_QUEUES, "cap respected");
    }

    #[test]
    fn eviction_leaves_buckets_alone_when_same_subject_repeats() {
        let metrics = Metrics::default();
        let subject = "steady-user".to_string();
        let user = CallerIdentity::named(&subject, None);
        for _ in 0..MAX_MODEL_QUEUES + 10 {
            metrics.record_tokens("ollama", "test", 1, 1, &user);
        }
        let per = metrics.per_user_tokens.lock().unwrap();
        assert_eq!(per.len(), 1, "single bucket retained");
        assert_eq!(metrics.evicted_buckets(), 0, "no eviction for same-subject repeat");
    }

    fn test_state_config(concurrency_file: Option<PathBuf>) -> Config {
        Config {
            listen: "127.0.0.1:0".into(),
            upstream_url: Some("http://127.0.0.1:11434".into()),
            vllm_url: None,
            vllm_models: Vec::new(),
            cpp_url: None,
            cpp_models: Vec::new(),
            global_concurrency: 4,
            model_concurrency: 1,
            ollama_concurrency: None,
            vllm_concurrency: None,
            cpp_concurrency: None,
            model_concurrency_overrides: HashMap::new(),
            concurrency_file,
            max_queue_per_model: 16,
            wait_timeout: Duration::from_secs(30),
            upstream_timeout: Duration::from_secs(30),
            upstream_max_duration: None,
            allow_admin_passthrough: false,
            require_inference_auth: false,
            dashboard_token: None,
            oidc: None,
            users_file: None,
            api_keys: crate::config::ApiKeysConfig {
                file: PathBuf::from("/tmp/paddock-state-test-keys.json"),
                master_key: None,
                file_key: None,
                dev_mode: true,
            },
            async_jobs_ttl: Duration::from_secs(600),
            async_jobs_max: 512,
            async_jobs_max_body_bytes: 16 * 1024 * 1024,
            async_jobs_max_total_bytes: 128 * 1024 * 1024,
            local_session_ttl_secs: 8 * 60 * 60,
            audit_file: None,
            audit_file_max_bytes: 5 * 1024 * 1024,
        }
    }

    #[test]
    fn concurrency_file_persists_overrides_and_removals_across_restarts() {
        let dir = std::env::temp_dir().join(format!(
            "paddock-concurrency-persist-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("concurrency.json");

        // Boot 1: file missing → seeded from env overrides.
        let mut cfg = test_state_config(Some(file.clone()));
        cfg.model_concurrency_overrides.insert("seed:8b".into(), 2);
        cfg.model_concurrency_overrides.insert("drop:70b".into(), 1);
        let state1 = AppState::new(cfg.clone()).unwrap();
        assert!(state1.concurrency_persisted());
        assert_eq!(state1.model_concurrency_overrides().get("seed:8b"), Some(&2));
        assert_eq!(state1.model_concurrency_overrides().get("drop:70b"), Some(&1));

        // Mutate at runtime: update seed:8b, add runtime:14b, remove drop:70b.
        assert_eq!(state1.set_model_concurrency_override("seed:8b", 4).unwrap(), 4);
        assert_eq!(state1.set_model_concurrency_override("runtime:14b", 3).unwrap(), 3);
        assert_eq!(state1.remove_model_concurrency_override("drop:70b").unwrap(), Some(1));
        assert!(file.exists(), "file created on first mutation");

        // Boot 2 with the same startup env: persisted file supersedes env (no zombie drop:70b).
        let state2 = AppState::new(cfg).unwrap();
        let loaded = state2.model_concurrency_overrides();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get("seed:8b"), Some(&4));
        assert_eq!(loaded.get("runtime:14b"), Some(&3));
        assert!(!loaded.contains_key("drop:70b"), "removed override must not reappear");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrency_file_rejects_corrupt_or_invalid_files_on_startup() {
        let dir = std::env::temp_dir().join(format!(
            "paddock-concurrency-corrupt-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("concurrency.json");

        std::fs::write(&file, "{not json").unwrap();
        assert!(AppState::new(test_state_config(Some(file.clone()))).is_err());

        std::fs::write(&file, r#"{"version": 2, "overrides": {}}"#).unwrap();
        assert!(AppState::new(test_state_config(Some(file.clone()))).is_err());

        std::fs::write(&file, r#"{"version": 1, "overrides": {"llama3:8b": 0}}"#).unwrap();
        assert!(AppState::new(test_state_config(Some(file.clone()))).is_err());

        std::fs::write(&file, r#"{"version": 1, "overrides": {"": 2}}"#).unwrap();
        assert!(AppState::new(test_state_config(Some(file.clone()))).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrency_file_write_failure_leaves_memory_unchanged() {
        let missing_dir = std::env::temp_dir().join(format!(
            "paddock-concurrency-missing-parent-{}/nested/concurrency.json",
            std::process::id()
        ));
        let mut cfg = test_state_config(Some(missing_dir));
        cfg.model_concurrency_overrides.insert("seed:8b".into(), 2);
        let state = AppState::new(cfg).unwrap();

        assert!(state.set_model_concurrency_override("seed:8b", 5).is_err());
        assert_eq!(state.model_concurrency_overrides().get("seed:8b"), Some(&2));
        assert!(state.remove_model_concurrency_override("seed:8b").is_err());
        assert_eq!(state.model_concurrency_overrides().get("seed:8b"), Some(&2));
    }
}
