//! Async inference jobs: submit, collect, retrieve.
//!
//! A client submits an inference request to `POST /v1/jobs`, disconnects
//! while the job is still queued or in flight, and later reads the buffered
//! response from `GET /v1/jobs/{token}` — without losing the request. The
//! sync path (`POST /api/chat`, `/v1/chat/completions`, …) is unchanged and
//! remains the default; async is opt-in.
//!
//! Lifecycle: the submit handler validates and queues the job exactly like
//! the sync path, returns `202` immediately (the handler does not arm the
//! disconnect guard, so the job survives the client leaving), and a
//! background collector awaits the completion slot exactly once, buffers the
//! body (bounded), and stores it in an in-memory, TTL'd, size-bounded
//! registry. Retrieval by unguessable token — the internal u64 job id is
//! never exposed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, Method, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use futures_util::StreamExt;

use crate::proxy::{
    error_json, extract_model, filter_headers, queue_full_response, resolve_caller,
    strip_authorization, too_many_model_queues_response, unroutable_model_response,
    MAX_MODEL_NAME_LEN,
};
use crate::queue::{Job, SharedResponse};
use crate::state::{CallerEvent, AppState, PendingJob};

/// 128-bit random retrieval token, URL-safe base64url (no padding) — 22 chars.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JobToken(String);

impl std::borrow::Borrow<str> for JobToken {
    fn borrow(&self) -> &str { &self.0 }
}

impl JobToken {
    /// Generates a fresh token with 128 bits of entropy.
    pub fn generate() -> Self {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
        use base64::Engine;
        use rand::RngCore;
        let mut bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut bytes);
        Self(B64.encode(bytes))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncJobStatus {
    Queued,
    Running,
    Completed,
    Failed,
}

impl AsyncJobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            AsyncJobStatus::Queued => "queued",
            AsyncJobStatus::Running => "running",
            AsyncJobStatus::Completed => "completed",
            AsyncJobStatus::Failed => "failed",
        }
    }
}

/// A buffered final response, stored in the registry for retrieval.
/// Never includes the caller's headers — only the HTTP status, content type,
/// and body (capped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredResponse {
    pub status_code: u16,
    pub content_type: String,
    /// Buffered body (never stored when `status_code` is a too-large envelope).
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct AsyncJob {
    pub token: JobToken,
    /// Internal Job id — never exposed to clients (capability-token retrieval).
    pub internal_id: u64,
    /// Owner subject at submit time. `None` for anonymous/break-glass jobs —
    /// those stay capability-token-only (the caller has no identity to bind).
    pub owner_subject: Option<String>,
    pub status: AsyncJobStatus,
    /// Instant recorded at insert/update time (drives the TTL check).
    pub created_at: Instant,
    pub created_at_iso: String,
    pub updated_at: Instant,
    pub updated_at_iso: String,
    pub completed_at: Option<Instant>,
    pub response: Option<StoredResponse>,
    pub failure_reason: Option<String>,
}

impl AsyncJob {
    /// Builds a fresh job in `Queued` state.
    pub fn new(token: JobToken, internal_id: u64, owner_subject: Option<String>) -> Self {
        let now = Instant::now();
        let iso = iso_now();
        Self {
            token,
            internal_id,
            owner_subject,
            status: AsyncJobStatus::Queued,
            created_at: now,
            created_at_iso: iso.clone(),
            updated_at: now,
            updated_at_iso: iso,
            completed_at: None,
            response: None,
            failure_reason: None,
        }
    }

    /// Marks the job running — the dispatcher committed the job and is
    /// forwarding the request to the upstream.
    fn mark_running(&mut self) {
        if self.status != AsyncJobStatus::Queued {
            return;
        }
        self.status = AsyncJobStatus::Running;
        let now = Instant::now();
        self.updated_at = now;
        self.updated_at_iso = iso_now();
    }

    /// Marks the job completed with the stored response.
    fn mark_completed(&mut self, response: StoredResponse) {
        self.status = AsyncJobStatus::Completed;
        self.response = Some(response);
        let now = Instant::now();
        self.completed_at = Some(now);
        self.updated_at = now;
        self.updated_at_iso = iso_now();
    }

    /// Marks the job failed with a reason (and an optional stored envelope).
    fn mark_failed(&mut self, reason: String, response: Option<StoredResponse>) {
        self.status = AsyncJobStatus::Failed;
        self.failure_reason = Some(reason);
        if let Some(response) = response {
            self.response = Some(response);
        }
        let now = Instant::now();
        self.completed_at = Some(now);
        self.updated_at = now;
        self.updated_at_iso = iso_now();
    }
}

fn iso_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[derive(Debug, Default)]
struct JobsInner {
    map: HashMap<JobToken, AsyncJob>,
    total_bytes: usize,
}

#[derive(Debug)]
pub struct CompletedJobs {
    inner: Mutex<JobsInner>,
    cap: usize,
    ttl: Duration,
    max_total_bytes: usize,
    evicted_total: AtomicU64,
}

fn job_body_bytes(job: &AsyncJob) -> usize {
    job.response.as_ref().map(|r| r.body.len()).unwrap_or(0)
}

fn is_terminal(status: AsyncJobStatus) -> bool {
    matches!(status, AsyncJobStatus::Completed | AsyncJobStatus::Failed)
}

/// Expiry check:
/// - `Running`: never expired while actively streaming from upstream; TTL
///   begins once the job completes or fails (`completed_at`).
/// - `Completed` / `Failed`: TTL measured from `completed_at` so long runs
///   still give clients the full TTL after completion to retrieve results.
/// - `Queued`: expires if still untouched after `ttl` (prevents orphaned rows).
fn is_expired(job: &AsyncJob, ttl: Duration) -> bool {
    match job.status {
        AsyncJobStatus::Running => false,
        AsyncJobStatus::Completed | AsyncJobStatus::Failed => {
            job.completed_at.unwrap_or(job.updated_at).elapsed() > ttl
        }
        AsyncJobStatus::Queued => job.updated_at.elapsed() > ttl,
    }
}

impl CompletedJobs {
    pub fn new(cap: usize, ttl: Duration, max_total_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(JobsInner::default()),
            cap: cap.max(1),
            ttl,
            max_total_bytes: max_total_bytes.max(1),
            evicted_total: AtomicU64::new(0),
        }
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn max_total_bytes(&self) -> usize {
        self.max_total_bytes
    }

    pub fn total_bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .total_bytes
    }

    pub fn evicted_total(&self) -> u64 {
        self.evicted_total.load(Ordering::Relaxed)
    }

    fn prune_expired_locked(&self, inner: &mut JobsInner) {
        let expired: Vec<JobToken> = inner
            .map
            .iter()
            .filter(|(_, job)| is_expired(job, self.ttl))
            .map(|(t, _)| t.clone())
            .collect();
        for token in expired {
            if let Some(removed) = inner.map.remove(&token) {
                inner.total_bytes = inner.total_bytes.saturating_sub(job_body_bytes(&removed));
            }
        }
    }

    /// Evicts one entry, preferring oldest terminal (`Completed`/`Failed`)
    /// jobs over live (`Queued`/`Running`) jobs. When `only_with_body` is true,
    /// only entries holding buffered response bytes are considered.
    fn evict_one_locked(
        &self,
        inner: &mut JobsInner,
        exclude: Option<&str>,
        only_with_body: bool,
    ) -> bool {
        let pick_terminal = inner
            .map
            .iter()
            .filter(|(t, job)| {
                exclude.map(|e| t.as_str() != e).unwrap_or(true)
                    && is_terminal(job.status)
                    && (!only_with_body || job_body_bytes(job) > 0)
            })
            .min_by_key(|(_, job)| job.completed_at.unwrap_or(job.updated_at))
            .map(|(t, _)| t.clone());

        let victim = pick_terminal.or_else(|| {
            if only_with_body {
                return None;
            }
            inner
                .map
                .iter()
                .filter(|(t, _)| exclude.map(|e| t.as_str() != e).unwrap_or(true))
                .min_by_key(|(_, job)| job.created_at)
                .map(|(t, _)| t.clone())
        });

        let Some(token) = victim else {
            return false;
        };
        if let Some(removed) = inner.map.remove(&token) {
            inner.total_bytes = inner.total_bytes.saturating_sub(job_body_bytes(&removed));
            self.evicted_total.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Inserts a new job. Prunes expired entries first; if still at capacity,
    /// evicts the oldest terminal entry (falling back to oldest created).
    pub fn insert(&self, job: AsyncJob) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.prune_expired_locked(&mut inner);
        while inner.map.len() >= self.cap {
            if !self.evict_one_locked(&mut inner, None, false) {
                break;
            }
        }
        let body_len = job_body_bytes(&job);
        if let Some(prev) = inner.map.insert(job.token.clone(), job) {
            inner.total_bytes = inner.total_bytes.saturating_sub(job_body_bytes(&prev));
        }
        inner.total_bytes = inner.total_bytes.saturating_add(body_len);
    }

    /// Looks up a job by token. Expired (TTL elapsed) entries are evicted and
    /// treated as unknown — same contract as a foreign token.
    pub fn get(&self, token: &str) -> Option<AsyncJob> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let expired = inner.map.get(token).map(|j| is_expired(j, self.ttl))?;
        if expired {
            if let Some(removed) = inner.map.remove(token) {
                inner.total_bytes = inner.total_bytes.saturating_sub(job_body_bytes(&removed));
            }
            return None;
        }
        inner.map.get(token).cloned()
    }

    /// Stores the buffered response and moves the job to `completed`.
    /// Enforces the aggregate `max_total_bytes` cap by evicting oldest
    /// completed/failed responses first.
    pub fn store_response(&self, token: &str, response: StoredResponse) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.prune_expired_locked(&mut inner);
        if !inner.map.contains_key(token) {
            return;
        }
        let new_bytes = response.body.len();
        let old_bytes = inner.map.get(token).map(job_body_bytes).unwrap_or(0);
        inner.total_bytes = inner.total_bytes.saturating_sub(old_bytes);
        while inner.total_bytes.saturating_add(new_bytes) > self.max_total_bytes {
            if !self.evict_one_locked(&mut inner, Some(token), true) {
                break;
            }
        }
        if let Some(job) = inner.map.get_mut(token) {
            job.mark_completed(response);
            inner.total_bytes = inner.total_bytes.saturating_add(new_bytes);
        }
    }

    /// Marks the job failed, storing a small error envelope as the response
    /// when one is present.
    pub fn mark_failed(&self, token: &str, reason: String, response: Option<StoredResponse>) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.prune_expired_locked(&mut inner);
        if !inner.map.contains_key(token) {
            return;
        }
        let new_bytes = response.as_ref().map(|r| r.body.len()).unwrap_or(0);
        let old_bytes = inner.map.get(token).map(job_body_bytes).unwrap_or(0);
        inner.total_bytes = inner.total_bytes.saturating_sub(old_bytes);
        while inner.total_bytes.saturating_add(new_bytes) > self.max_total_bytes {
            if !self.evict_one_locked(&mut inner, Some(token), true) {
                break;
            }
        }
        if let Some(job) = inner.map.get_mut(token) {
            job.mark_failed(reason, response);
            inner.total_bytes = inner.total_bytes.saturating_add(new_bytes);
        }
    }

    /// Removes and returns a job by token, or `None` for unknown/expired.
    pub fn delete(&self, token: &str) -> Option<AsyncJob> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let expired = inner.map.get(token).map(|j| is_expired(j, self.ttl))?;
        let removed = inner.map.remove(token)?;
        inner.total_bytes = inner.total_bytes.saturating_sub(job_body_bytes(&removed));
        if expired {
            return None;
        }
        Some(removed)
    }

    /// Transitions a job to `running` by its internal job id (the
    /// dispatcher's commit point). Returns true when such a job exists.
    pub fn mark_running_by_internal_id(&self, internal_id: u64) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let token = inner
            .map
            .iter()
            .find(|(_, job)| job.internal_id == internal_id)
            .map(|(t, _)| t.clone());
        match token {
            Some(token) => {
                if let Some(job) = inner.map.get_mut(&token) {
                    job.mark_running();
                    return true;
                }
                false
            }
            None => false,
        }
    }

    pub fn size(&self) -> usize {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).map.len()
    }
}

/// The inference endpoint the async path forwards to: the OpenAI-compatible
/// chat completions shape, which every backend in this codebase speaks.
/// Native Ollama paths are not supported on the async path (phase 1).
const UPSTREAM_PATH: &str = "/v1/chat/completions";

/// POST /v1/jobs — validates the request exactly like the sync path, queues
/// it, returns 202 immediately (no guard armed), and spawns the collector.
pub async fn submit_job(
    State(state): State<Arc<AppState>>,
    method: Method,
    _uri: Uri,
    headers: HeaderMap,
    client: crate::ratelimit::ClientAddr,
    body: Bytes,
) -> Response {
    // Request cap per IP (retry-storm protection).
    let key = crate::ratelimit::jobs_key(client.0);
    if let Some(retry_after) = state.ratelimit.acquire_request(&key, std::time::Instant::now()) {
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            [
                (axum::http::header::RETRY_AFTER, retry_after.to_string()),
            ],
            axum::Json(serde_json::json!({ "error": "rate limited; retry later" })),
        )
            .into_response();
    }
    let path = UPSTREAM_PATH.to_string();
    let model = extract_model(&body);
    if model.trim().is_empty() || model.len() > MAX_MODEL_NAME_LEN {
        tracing::warn!(
            len = model.len(),
            "rejecting invalid or overly long model name"
        );
        return error_json(
            axum::http::StatusCode::BAD_REQUEST,
            format!("invalid model name: must be non-empty and at most {MAX_MODEL_NAME_LEN} bytes"),
        );
    }

    let Some(backend) = state.select_backend(&model) else {
        tracing::warn!(model = %model, "no backend serves this model");
        return unroutable_model_response(&model, &state);
    };

    let caller_resolution = match resolve_caller(&state, &headers) {
        Ok(resolution) => resolution,
        Err(response) => return response,
    };
    let caller = caller_resolution.identity.clone();
    let forwarded_headers = if caller_resolution.strip_auth {
        strip_authorization(&headers)
    } else {
        headers.clone()
    };
    state.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
    state.metrics.attribute(&caller, CallerEvent::Requested);

    let Some(queue) = state.try_queue_for(&backend, &model) else {
        state.metrics.rejected_total.fetch_add(1, Ordering::Relaxed);
        state.metrics.attribute(&caller, CallerEvent::Rejected);
        tracing::warn!(
            model = %model,
            backend = %backend.name,
            "maximum number of active model queues reached; rejecting request"
        );
        return too_many_model_queues_response();
    };

    let respond = SharedResponse::new();
    let job = Job {
        id: state.next_job_id.fetch_add(1, Ordering::SeqCst),
        method,
        path,
        model: model.clone(),
        backend: Arc::clone(&backend),
        headers: filter_headers(&forwarded_headers),
        body,
        deadline: Instant::now() + state.wait_timeout,
        enqueued_at: Instant::now(),
        respond: respond.clone(),
        user: caller.clone(),
    };

    let job_id = job.id;
    let token = JobToken::generate();
    let owner_subject = if caller.is_anonymous() {
        None
    } else {
        Some(caller.subject.clone())
    };
    // Insert into the async registry and pending table BEFORE pushing to the
    // queue so the dispatcher's `mark_running_by_internal_id` can never race
    // ahead of registration on an uncongested queue.
    state.async_jobs.insert(AsyncJob::new(token.clone(), job_id, owner_subject));
    state.register_pending(
        job.id,
        PendingJob {
            backend: backend.name.clone(),
            model: model.clone(),
            enqueued_at: job.enqueued_at,
            deadline: job.deadline,
            respond: respond.clone(),
            queue: Arc::clone(&queue),
            user: caller.clone(),
            is_async: true,
        },
    );

    if !queue.try_push(job, state.max_queue_per_model) {
        state.take_pending(job_id);
        state.async_jobs.delete(token.as_str());
        state.metrics.rejected_total.fetch_add(1, Ordering::Relaxed);
        state.metrics.attribute(&caller, CallerEvent::Rejected);
        let depth = queue.depth();
        tracing::warn!(
            model = %model,
            backend = %backend.name,
            depth,
            "queue full; rejecting request"
        );
        return queue_full_response(&model, depth);
    }
    state.metrics.queued_total.fetch_add(1, Ordering::Relaxed);
    state.metrics.attribute(&caller, CallerEvent::Queued);

    let max_bytes = state.async_max_body_bytes;
    tokio::spawn(collect_job(
        Arc::clone(&state),
        token.clone(),
        respond.clone(),
        max_bytes,
    ));

    (
        axum::http::StatusCode::ACCEPTED,
        Json(json!({
            "job_id": token.as_str(),
            "status": "queued",
            "poll_url": format!("/v1/jobs/{}", token.as_str()),
            "expires_in_secs": state.async_jobs.ttl().as_secs(),
        })),
    )
        .into_response()
}

/// Background collector: the single waiter of the completion slot. Awaits
/// the slot exactly once, buffers the body (capped), and stores the result.
async fn collect_job(
    state: Arc<AppState>,
    token: JobToken,
    respond: SharedResponse,
    max_bytes: usize,
) {
    // Resolves exactly once — whoever completes the job (dispatcher forward,
    // wait-timeout, admin cancellation).
    let Some(response) = respond.wait().await else {
        return;
    };
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "application/octet-stream".to_string());

    // Buffer the body with a hard cap. Dropping the stream at the cap
    // releases the permits (StreamingBody::drop) without reading more.
    let mut body_stream = response.into_body().into_data_stream();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match body_stream.next().await {
            Some(Ok(chunk)) => {
                if buf.len() + chunk.len() > max_bytes {
                    tracing::warn!(token = %token.as_str(), cap = max_bytes, "response over cap; discarding stream");
                    // Dropping `body_stream` here releases the permits and
                    // accounting via StreamingBody::drop.
                    let _ = body_stream;
                    let envelope = StoredResponse {
                        status_code: 502,
                        content_type: "application/json".to_string(),
                        body: br#"{"error":"response too large to store"}"#.to_vec(),
                    };
                    state.async_jobs.mark_failed(
                        token.as_str(),
                        "response too large to store".to_string(),
                        Some(envelope),
                    );
                    return;
                }
                buf.extend_from_slice(&chunk);
            }
            Some(Err(err)) => {
                tracing::warn!(token = %token.as_str(), error = %err, "async job upstream stream failed");
                let envelope = StoredResponse {
                    status_code: 502,
                    content_type: "application/json".to_string(),
                    body: br#"{"error":"failed to buffer upstream response"}"#.to_vec(),
                };
                state.async_jobs.mark_failed(
                    token.as_str(),
                    "failed to buffer upstream response".to_string(),
                    Some(envelope),
                );
                drop(body_stream);
                return;
            }
            None => break,
        }
    }

    let body_len = buf.len();
    state.async_jobs.store_response(
        token.as_str(),
        StoredResponse {
            status_code: status,
            content_type,
            body: buf,
        },
    );
    tracing::debug!(token = %token.as_str(), status, body_len, "async job completed");
}

/// GET /v1/jobs/{token} — retrieves a stored job. Unknown/expired/foreign
/// tokens all return 404.
/// Resolves the caller and verifies it owns the job (or the job is
/// anonymous/capability-only). Never distinguishes ownership from absence —
/// a mismatch returns 404 just like an unknown token.
#[allow(clippy::result_large_err)]
fn authorize_retrieval(
    state: &AppState,
    job: &AsyncJob,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let Some(owner) = job.owner_subject.as_deref() else {
        return Ok(());
    };
    let resolution = resolve_caller(state, headers)?;
    if resolution.identity.subject == owner {
        Ok(())
    } else {
        Err(error_json(axum::http::StatusCode::NOT_FOUND, "unknown job"))
    }
}

#[derive(Deserialize)]
pub struct StatusQuery {
    status: Option<String>,
}

pub async fn get_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(token): Path<String>,
    Query(params): Query<StatusQuery>,
) -> Response {
    let Some(job) = state.async_jobs.get(&token) else {
        return error_json(axum::http::StatusCode::NOT_FOUND, "unknown job");
    };
    if let Err(res) = authorize_retrieval(&state, &job, &headers) {
        return res;
    }

    // Cheap polling: `?status=min` returns just the status — no timestamps,
    // no buffered body. Any other explicit value is rejected loudly.
    match params.status.as_deref() {
        None => {}
        Some("min") => {
            return Json(json!({
                "job_id": job.token.as_str(),
                "status": job.status.as_str(),
            }))
            .into_response()
        }
        Some(_) => {
            return error_json(
                axum::http::StatusCode::BAD_REQUEST,
                "unsupported status mode; expected status=min or none",
            )
        }
    }

    let mut body = json!({
        "job_id": job.token.as_str(),
        "status": job.status.as_str(),
        "created_at": job.created_at_iso,
        "updated_at": job.updated_at_iso,
    });
    if let Some(reason) = &job.failure_reason {
        body["failure_reason"] = json!(reason);
    }
    if let Some(response) = &job.response {
        let body_payload = if let Ok(text) = std::str::from_utf8(&response.body) {
            ("utf8", text.to_string())
        } else {
            let encoded = {
                use base64::engine::general_purpose::STANDARD as B64;
                use base64::Engine;
                B64.encode(&response.body)
            };
            ("base64", encoded)
        };
        body["response"] = json!({
            "status_code": response.status_code,
            "content_type": response.content_type,
            "body_encoding": body_payload.0,
            "body": body_payload.1,
        });
    }
    Json(body).into_response()
}

/// DELETE /v1/jobs/{token} — the caller (holding the capability token) either
/// cancels the job or removes the stored envelope.
///
/// - Unknown/expired token → 404.
/// - Still waiting (in the pending registry) → cancel through the same path as
///   the admin dashboard cancel; the stored record stays so the caller can poll
///   and observe the 410 envelope the collector stores.
/// - Already running / completed / failed → remove the record (the underlying
///   work is not interrupted).
pub async fn delete_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Response {
    let Some(job) = state.async_jobs.get(&token) else {
        return error_json(axum::http::StatusCode::NOT_FOUND, "unknown job");
    };
    if let Err(res) = authorize_retrieval(&state, &job, &headers) {
        return res;
    }

    if matches!(job.status, AsyncJobStatus::Queued | AsyncJobStatus::Running) {
        if let Some(pending) = state.remove_waiting_job(job.internal_id) {
            tracing::info!(
                token = %job.token.as_str(),
                internal_id = job.internal_id,
                status = job.status.as_str(),
                "async job cancelled by caller"
            );
            // Attribute the cancellation to the job owner.
            state.metrics.attribute(&pending.user, CallerEvent::Cancelled);
            state.metrics.record_owner_cancellation(&pending.user);
            // Complete the response slot the collector waits on, with the same
            // 410 envelope the admin cancellation path produces.
            pending.respond.complete(error_json(
                axum::http::StatusCode::GONE,
                "request cancelled by caller",
            ));
            return Json(json!({
                "cancelled": true,
                "job_id": job.token.as_str(),
            }))
            .into_response();
        }
    }

    // Job already resolved (or is in flight) — remove the record only.
    state.async_jobs.delete(&token);
    Json(json!({
        "deleted": true,
        "job_id": job.token.as_str(),
    }))
    .into_response()
}

// ────────────────────────────────────────────────────────────────────────────
// Tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_has_128_bit_entropy_and_format() {
        let token = JobToken::generate();
        assert_eq!(token.as_str().len(), 22, "16 bytes → 22 base64url chars");
        assert!(token.as_str().chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        // Unique across generations.
        let other = JobToken::generate();
        assert_ne!(token, other);
    }

    #[test]
    fn get_returns_none_for_unknown_token() {
        let registry = CompletedJobs::new(4, Duration::from_secs(60), 1024 * 1024);
        assert!(registry.get("nope").is_none());
    }

    #[test]
    fn ttl_expiry_returns_none_and_evicts() {
        let registry = CompletedJobs::new(4, Duration::from_millis(1), 1024 * 1024);
        let job = test_job("aaa");
        registry.insert(job.clone());
        assert!(registry.get("aaa").is_some());
        std::thread::sleep(Duration::from_millis(3));
        assert!(registry.get("aaa").is_none());
        assert_eq!(registry.size(), 0, "expired entry evicted");
    }

    #[test]
    fn count_cap_evicts_oldest() {
        let registry = CompletedJobs::new(2, Duration::from_secs(60), 1024 * 1024);
        let mut older = test_job("older");
        older.created_at = Instant::now() - Duration::from_secs(5);
        let newer = test_job("newer");
        registry.insert(newer.clone());
        registry.insert(older.clone());
        // At cap now (2). Next insert evicts the oldest ("older").
        let newest = test_job("newest");
        registry.insert(newest.clone());
        assert!(registry.get("newest").is_some());
        assert!(registry.get("newer").is_some());
        assert!(registry.get("older").is_none());
        assert_eq!(registry.size(), 2);
    }

    fn test_job(token: &str) -> AsyncJob {
        AsyncJob::new(JobToken(token.to_string()), 1, None)
    }
}
