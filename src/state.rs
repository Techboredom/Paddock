use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::Client;
use tokio::sync::Semaphore;

use crate::config::{Backend, Config};
use crate::queue::{spawn_dispatcher, ModelQueue, SharedResponse};

/// Maximum number of distinct `(backend, model)` queues and token-usage
/// buckets tracked concurrently in memory. When full, idle queues are evicted
/// and their background dispatchers shut down before allocating a new queue.
pub const MAX_MODEL_QUEUES: usize = 256;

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
}

impl Metrics {
    /// Records the token usage of one queued response.
    pub fn record_tokens(&self, backend: &str, model: &str, prompt: u64, completion: u64) {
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
        }
    }
}

/// Shared application state: backends, concurrency limits, per-(backend,
/// model) queues, and metrics.
pub struct AppState {
    pub upstream: Client,
    /// The default (Ollama) backend, acting as a catch-all for models not
    /// explicitly listed for a named backend. `None` when `OLLAMA_URL` is
    /// unset — Ollama is optional.
    pub default_backend: Option<Arc<Backend>>,
    named_backends: Vec<Arc<Backend>>,
    pub global_sem: Arc<Semaphore>,
    pub model_concurrency: usize,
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
}

impl AppState {
    pub fn new(cfg: Config) -> Self {
        let upstream = Client::builder()
            .timeout(cfg.upstream_timeout)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("http client builds with valid config");

        let default_backend = cfg.upstream_url.as_ref().map(|url| {
            Arc::new(Backend {
                name: "ollama".to_string(),
                base_url: url.clone(),
                models: Vec::new(),
                catch_all: true,
                native_paths: true,
                probe_path: "/api/version",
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
            }));
        }

        Self {
            upstream,
            default_backend,
            named_backends,
            global_sem: Arc::new(Semaphore::new(cfg.global_concurrency.max(1))),
            model_concurrency: cfg.model_concurrency.max(1),
            max_queue_per_model: cfg.max_queue_per_model.max(1),
            wait_timeout: cfg.wait_timeout,
            metrics: Arc::new(Metrics::default()),
            dashboard_token: cfg.dashboard_token.clone(),
            next_job_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            models: Mutex::new(HashMap::new()),
            oidc_runtime: cfg.oidc.clone().map(crate::oidc::OidcRuntime::new),
            sessions: crate::oidc::SessionStore::default(),
        }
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
            self.model_concurrency,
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
            self.model_concurrency,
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
