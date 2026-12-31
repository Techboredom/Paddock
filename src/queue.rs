use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Instant;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use futures_core::stream::Stream;
use tokio::sync::{Notify, OwnedSemaphorePermit};

use crate::config::Backend;
use crate::state::{CallerEvent, CallerIdentity, AppState, Metrics};

/// How many recent wait times are kept per queue for dashboard stats.
const MAX_RECENT_WAITS: usize = 100;

/// Shared completion slot for a job's response.
///
/// Whoever resolves the job — the dispatcher (forwarded), the wait-timeout
/// rejection, the upstream error path, or an administrator cancelling the job
/// — completes the slot. The request handler awaits it. The first completion
/// wins; later attempts are ignored. `Clone` so the job (in the queue) and the
/// waiting-job registry (in `AppState`) can share the same slot.
#[derive(Clone)]
pub(crate) struct SharedResponse {
    inner: Arc<SharedResponseInner>,
}

struct SharedResponseInner {
    state: Mutex<SharedState>,
    notify: Notify,
}

impl std::fmt::Debug for SharedResponseInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedResponseInner")
            .field("state", &"<pending>")
            .finish()
    }
}

enum SharedState {
    Pending,
    Completed(Response),
    Taken,
    Aborted,
}

impl std::fmt::Debug for SharedState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SharedState::Pending => f.write_str("Pending"),
            SharedState::Completed(_) => f.write_str("Completed"),
            SharedState::Taken => f.write_str("Taken"),
            SharedState::Aborted => f.write_str("Aborted"),
        }
    }
}

impl std::fmt::Debug for SharedResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedResponse").finish()
    }
}

impl SharedResponse {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(SharedResponseInner {
                state: Mutex::new(SharedState::Pending),
                notify: Notify::new(),
            }),
        }
    }

    /// Completes the slot with a response. No-op if the slot is already
    /// completed or aborted (the first resolution wins).
    pub(crate) fn complete(&self, response: Response) {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*guard, SharedState::Pending) {
            *guard = SharedState::Completed(response);
            self.inner.notify.notify_waiters();
        }
    }

    /// Marks the slot as aborted (e.g. client disconnected while waiting).
    pub(crate) fn abort(&self) {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*guard, SharedState::Pending) {
            *guard = SharedState::Aborted;
            self.inner.notify.notify_waiters();
        }
    }

    /// Resolves as soon as the slot leaves the `Pending` state (either
    /// completed by an admin cancellation or aborted by a client disconnect).
    pub(crate) async fn closed(&self) {
        loop {
            let notified = self.inner.notify.notified();
            {
                let guard = self
                    .inner
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !matches!(*guard, SharedState::Pending) {
                    return;
                }
            }
            notified.await;
        }
    }

    /// Awaits the response, taking it. Returns `None` if the slot was aborted
    /// or already taken.
    pub(crate) async fn wait(self) -> Option<Response> {
        loop {
            let notified = self.inner.notify.notified();
            {
                let mut guard = self
                    .inner
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match &*guard {
                    SharedState::Completed(_) => {
                        if let SharedState::Completed(response) =
                            std::mem::replace(&mut *guard, SharedState::Taken)
                        {
                            return Some(response);
                        }
                    }
                    SharedState::Aborted | SharedState::Taken => return None,
                    SharedState::Pending => {}
                }
            }
            notified.await;
        }
    }
}

/// A single inference request waiting (or about to be forwarded) for a slot.
#[derive(Debug)]
pub struct Job {
    /// Unique job id (stable for the life of the process).
    pub id: u64,
    pub method: Method,
    /// Request path including any query string, e.g. `/api/chat`.
    pub path: String,
    /// Model the request targets (from the JSON body); used as the queue key.
    pub model: String,
    /// Backend the request is routed to.
    pub backend: Arc<Backend>,
    pub headers: HeaderMap,
    pub body: Bytes,
    /// Absolute deadline after which the request must be rejected instead of served.
    pub deadline: Instant,
    /// When the request was accepted into the queue.
    pub enqueued_at: Instant,
    pub(crate) respond: SharedResponse,
    /// Caller identity carried end-to-end (attribution).
    pub user: CallerIdentity,
}

/// Snapshot of a queue's stats: live counters plus recent wait-time
/// statistics over the last `MAX_RECENT_WAITS` dispatches.
#[derive(Debug, Clone)]
pub struct QueueStats {
    pub backend: String,
    pub model: String,
    /// Effective per-model concurrency limit for this queue.
    pub concurrency: usize,
    pub waiting: usize,
    pub active: usize,
    pub enqueued: u64,
    pub served: u64,
    pub cancelled: u64,
    /// Average wait in milliseconds across the recent wait-time buffer.
    pub avg_wait_ms: f64,
    pub max_wait_ms: u128,
    pub waits: usize,
    pub total_wait_ms: u128,
}

#[derive(Debug)]
struct SlotState {
    limit: usize,
    in_use: usize,
}

/// RAII concurrency slot held while a request is in flight for a model queue.
/// Dropping it releases the slot and wakes the queue's dispatcher.
#[derive(Debug)]
pub(crate) struct ModelSlotPermit {
    queue: Arc<ModelQueue>,
}

impl Drop for ModelSlotPermit {
    fn drop(&mut self) {
        let mut slots = self
            .queue
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slots.in_use = slots.in_use.saturating_sub(1);
        drop(slots);
        self.queue.slot_freed.notify_one();
    }
}

/// FIFO queue for a single (backend, model) pair with a bounded in-flight count.
#[derive(Debug)]
pub struct ModelQueue {
    pub name: String,
    /// Backend this queue belongs to (e.g. "ollama", "vllm", "llama.cpp").
    pub backend: String,
    queue: Mutex<VecDeque<Job>>,
    notified: Notify,
    slots: Mutex<SlotState>,
    slot_freed: Notify,
    /// Jobs currently waiting in the queue.
    depth: AtomicUsize,
    /// Jobs popped by the dispatcher that are currently waiting for semaphore slots.
    dispatching: AtomicUsize,
    /// Jobs currently being served upstream (response stream not yet complete).
    active: AtomicUsize,
    /// True once this queue has been evicted while idle; its dispatcher task
    /// exits on the next wakeup.
    closed: AtomicBool,
    /// Jobs accepted into the queue since startup.
    enqueued: AtomicU64,
    /// Jobs forwarded to a backend since startup.
    served: AtomicU64,
    /// Jobs removed from the queue by an administrator since startup.
    cancelled: AtomicU64,
    /// Ring buffer of recent wait times (milliseconds), bounded.
    waits: Mutex<VecDeque<u128>>,
}

impl ModelQueue {
    pub fn new(name: String, backend: String, concurrency: usize) -> Self {
        Self {
            name,
            backend,
            queue: Mutex::new(VecDeque::new()),
            notified: Notify::new(),
            slots: Mutex::new(SlotState {
                limit: concurrency.max(1),
                in_use: 0,
            }),
            slot_freed: Notify::new(),
            depth: AtomicUsize::new(0),
            dispatching: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            enqueued: AtomicU64::new(0),
            served: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
            waits: Mutex::new(VecDeque::new()),
        }
    }

    /// Pushes a job unless the queue is closed or already holds `max_depth`
    /// waiting requests.
    pub fn try_push(&self, job: Job, max_depth: usize) -> bool {
        {
            let mut queue = self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.closed.load(Ordering::SeqCst) || queue.len() >= max_depth {
                return false;
            }
            queue.push_back(job);
            self.enqueued.fetch_add(1, Ordering::SeqCst);
            self.depth.fetch_add(1, Ordering::SeqCst);
        }
        self.notified.notify_one();
        true
    }

    /// Atomically marks the queue closed and signals its dispatcher to exit if
    /// and only if no jobs are waiting, dispatching, or actively streaming.
    pub(crate) fn try_close_if_idle(&self) -> bool {
        let queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !queue.is_empty()
            || self.depth.load(Ordering::SeqCst) != 0
            || self.dispatching.load(Ordering::SeqCst) != 0
            || self.active.load(Ordering::SeqCst) != 0
        {
            return false;
        }
        self.closed.store(true, Ordering::SeqCst);
        drop(queue);
        self.notified.notify_one();
        true
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub(crate) fn served_count(&self) -> u64 {
        self.served.load(Ordering::SeqCst)
    }

    pub fn depth(&self) -> usize {
        self.depth.load(Ordering::SeqCst)
    }

    pub fn active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// Returns this queue's current concurrency limit (always ≥ 1).
    pub fn concurrency(&self) -> usize {
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .limit
    }

    /// Updates this queue's concurrency limit at runtime (clamped to ≥ 1).
    /// Raising the limit wakes the dispatcher immediately; lowering it lets
    /// in-flight requests finish naturally before admitting new work.
    pub fn set_concurrency(&self, limit: usize) {
        let limit = limit.max(1);
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let increased = limit > slots.limit;
        slots.limit = limit;
        drop(slots);
        if increased {
            self.slot_freed.notify_one();
        }
    }

    /// Acquires one concurrency slot from this queue, waiting until
    /// `in_use < limit`. Cancellation-safe: dropping the future before it
    /// resolves never leaks a slot.
    pub(crate) async fn acquire_slot(self: &Arc<Self>) -> ModelSlotPermit {
        loop {
            let notified = self.slot_freed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut slots = self
                    .slots
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if slots.in_use < slots.limit {
                    slots.in_use += 1;
                    return ModelSlotPermit {
                        queue: Arc::clone(self),
                    };
                }
            }
            notified.await;
        }
    }

    /// Records a successfully dispatched job's wait time.
    pub fn record_wait_and_served(&self, wait_ms: u128) {
        self.served.fetch_add(1, Ordering::SeqCst);
        let mut waits = self
            .waits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        waits.push_back(wait_ms);
        if waits.len() > MAX_RECENT_WAITS {
            waits.pop_front();
        }
    }

    /// Removes a waiting job by id from the FIFO, returning it.
    /// Returns `None` if the job is not waiting in the FIFO. The caller is
    /// responsible for reconciling the stats (depth, cancelled).
    pub fn remove_waiting_job(&self, id: u64) -> Option<Job> {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let position = queue.iter().position(|job| job.id == id)?;
        let job = queue.remove(position)?;
        self.depth.fetch_sub(1, Ordering::SeqCst);
        Some(job)
    }

    /// Records one administrator cancellation in the queue's counters.
    pub fn record_cancelled(&self) {
        self.cancelled.fetch_add(1, Ordering::SeqCst);
    }

    /// Aggregates the live counters and recent wait-time statistics.
    pub fn stats(&self) -> QueueStats {
        let waits = self
            .waits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let waits_count = waits.len();
        let total_wait_ms: u128 = waits.iter().sum();
        let max_wait_ms = waits.iter().cloned().max().unwrap_or(0);
        QueueStats {
            backend: self.backend.clone(),
            model: self.name.clone(),
            concurrency: self.concurrency(),
            waiting: self.depth(),
            active: self.active(),
            enqueued: self.enqueued.load(Ordering::SeqCst),
            served: self.served.load(Ordering::SeqCst),
            cancelled: self.cancelled.load(Ordering::SeqCst),
            avg_wait_ms: if waits_count == 0 {
                0.0
            } else {
                total_wait_ms as f64 / waits_count as f64
            },
            max_wait_ms,
            waits: waits_count,
            total_wait_ms,
        }
    }
}

/// Starts the per-model dispatcher task.
///
/// `AppState::queue_for` calls this exactly once per model. The dispatcher
/// owns the forwarding loop for that model: it pops jobs in FIFO order, waits
/// for a global *and* a per-model concurrency slot (bounded by the job's
/// deadline), and forwards the request to the upstream.
pub fn spawn_dispatcher(state: Arc<AppState>, queue: Arc<ModelQueue>) {
    tokio::spawn(async move {
        tracing::debug!(model = %queue.name, "queue dispatcher started");
        loop {
            // Create the `Notified` future *before* checking the queue so that
            // a `notify_one()` arriving between the check and the wait cannot
            // be missed.
            let notified = queue.notified.notified();
            // The guard's scope ends at the block boundary, so it is never
            // held across an `await` (the future must stay `Send`).
            let maybe_job = {
                let mut q = queue
                    .queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match q.pop_front() {
                    Some(job) => {
                        queue.dispatching.fetch_add(1, Ordering::SeqCst);
                        queue.depth.fetch_sub(1, Ordering::SeqCst);
                        Some(job)
                    }
                    None => None,
                }
            };
            let job = match maybe_job {
                Some(job) => job,
                None => {
                    if queue.is_closed() {
                        tracing::debug!(model = %queue.name, "idle queue evicted; dispatcher stopping");
                        break;
                    }
                    notified.await;
                    continue;
                }
            };

            // Jobs sit in the FIFO queue while the admin can cancel them (or
            // the client can disconnect); if the entry is already gone, drop
            // it immediately.
            if !state.has_pending(job.id) {
                queue.dispatching.fetch_sub(1, Ordering::SeqCst);
                tracing::debug!(id = job.id, "job was cancelled while waiting in queue");
                continue;
            }

            let remaining = job.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                queue.dispatching.fetch_sub(1, Ordering::SeqCst);
                reject_wait_timeout(&state, job);
                continue;
            }

            // Per-model cap first, then the global cap: acquiring the local
            // per-model permit first ensures a busy model never hoards a
            // global slot while blocked on its own concurrency cap, and the
            // strict per-model → global ordering is deadlock-free.
            let model = tokio::select! {
                res = tokio::time::timeout(remaining, queue.acquire_slot()) => {
                    match res {
                        Ok(permit) => permit,
                        Err(_) => {
                            queue.dispatching.fetch_sub(1, Ordering::SeqCst);
                            reject_wait_timeout(&state, job);
                            continue;
                        }
                    }
                }
                _ = job.respond.closed() => {
                    queue.dispatching.fetch_sub(1, Ordering::SeqCst);
                    state.take_pending(job.id);
                    tracing::debug!(id = job.id, "job cancelled or client disconnected while waiting for model slot");
                    continue;
                }
            };

            let remaining_global = job.deadline.saturating_duration_since(Instant::now());
            let global = tokio::select! {
                res = tokio::time::timeout(remaining_global, state.global_sem.clone().acquire_owned()) => {
                    match res {
                        Ok(Ok(permit)) => permit,
                        _ => {
                            drop(model);
                            queue.dispatching.fetch_sub(1, Ordering::SeqCst);
                            reject_wait_timeout(&state, job);
                            continue;
                        }
                    }
                }
                _ = job.respond.closed() => {
                    drop(model);
                    queue.dispatching.fetch_sub(1, Ordering::SeqCst);
                    state.take_pending(job.id);
                    tracing::debug!(id = job.id, "job cancelled or client disconnected while waiting for global slot");
                    continue;
                }
            };

            // If the job was cancelled while we were waiting for slots,
            // discard it (the permits drop, releasing the slots). The admin
            // already completed the response via the registry.
            let Some(_committed) = state.take_pending(job.id) else {
                queue.dispatching.fetch_sub(1, Ordering::SeqCst);
                tracing::debug!(id = job.id, "job cancelled while waiting for slots");
                continue;
            };
            // Commit point: the job is now in flight — mark the async
            // registry (no-op for sync jobs).
            state.async_jobs.mark_running_by_internal_id(job.id);

            queue.active.fetch_add(1, Ordering::SeqCst);
            queue.dispatching.fetch_sub(1, Ordering::SeqCst);
            state.metrics.active.fetch_add(1, Ordering::SeqCst);
            let wait_ms = (Instant::now() - job.enqueued_at).as_millis();
            queue.record_wait_and_served(wait_ms);
            tracing::debug!(
                model = %job.model,
                waiting = queue.depth(),
                "forwarding request to upstream"
            );
            tokio::spawn(forward(
                Arc::clone(&state),
                Arc::clone(&queue),
                job,
                global,
                model,
            ));
        }
    });
}

/// Responds to a queued job that exceeded its wait deadline, without
/// touching the upstream.
fn reject_wait_timeout(state: &AppState, job: Job) {
    state.take_pending(job.id);
    state
        .metrics
        .queue_timeouts_total
        .fetch_add(1, Ordering::Relaxed);
    state.metrics.attribute(&job.user, CallerEvent::TimedOut);
    tracing::warn!(
        model = %job.model,
        waited_ms = (Instant::now() - job.enqueued_at).as_millis(),
        "queue wait timeout; rejecting request"
    );
    job.respond
        .complete(crate::proxy::queue_wait_timeout_response());
}

/// Forwards one job to the upstream and streams the response back to the
/// client.
///
/// The concurrency permits are stored in the response stream
/// (`StreamingBody`), so the slots stay occupied until the client has
/// actually received the whole response (or disconnected).
async fn forward(
    state: Arc<AppState>,
    queue: Arc<ModelQueue>,
    job: Job,
    global: OwnedSemaphorePermit,
    model: ModelSlotPermit,
) {
    let url = format!("{}{}", job.backend.base_url, job.path);
    let mut request = state.upstream.request(job.method, &url);
    if let Some(max_duration) = state.upstream_max_duration {
        request = request.timeout(max_duration);
    }
    for (key, value) in &job.headers {
        request = request.header(key, value);
    }
    if !job.body.is_empty() {
        request = request.body(job.body);
    }

    match request.send().await {
        Ok(upstream) => {
            let wait_ms = (Instant::now() - job.enqueued_at).as_millis();
            let response = crate::proxy::upstream_response(
                Arc::clone(&state.metrics),
                Some(queue),
                upstream,
                vec![
                    ("x-paddock-queue-wait-ms".to_string(), wait_ms.to_string()),
                    ("x-paddock-model".to_string(), job.model.clone()),
                ],
                (Some(global), Some(model)),
                &job.user,
            );
            job.respond.complete(response);
        }
        Err(err) => {
            // No stream is created, so undo the accounting done by the
            // dispatcher (the stream's `Drop` will not run).
            state
                .metrics
                .upstream_errors_total
                .fetch_add(1, Ordering::Relaxed);
            state.metrics.attribute(&job.user, CallerEvent::UpstreamError);
            state.metrics.active.fetch_sub(1, Ordering::SeqCst);
            queue.active.fetch_sub(1, Ordering::SeqCst);
            tracing::warn!(
                model = %job.model,
                path = %job.path,
                error = %err,
                "upstream request failed"
            );
            job.respond
                .complete(crate::proxy::upstream_error_response(&err));
        }
    }
}

/// Wraps the upstream response stream and owns the concurrency permits.
///
/// Dropping this value (client finished, or disconnected) releases the
/// global and per-model slots and updates the active counters. The tail of
/// the stream is also kept (bounded) so the response's token usage can be
/// counted after the stream ends.
pub(crate) struct StreamingBody<S> {
    inner: Option<S>,
    metrics: Arc<Metrics>,
    queue: Option<Arc<ModelQueue>>,
    /// Caller identity for per-user token attribution.
    user: CallerIdentity,
    /// Bounded tail of the stream, used to recover token usage at the end.
    tail: Vec<u8>,
    /// The permits are held for the full lifetime of the stream.
    _permits: (Option<OwnedSemaphorePermit>, Option<ModelSlotPermit>),
}

/// How much of the stream's tail to keep for token-usage parsing.
const MAX_TAIL_BYTES: usize = 256 * 1024;

impl<S> StreamingBody<S> {
    pub(crate) fn new(
        inner: S,
        metrics: Arc<Metrics>,
        queue: Option<Arc<ModelQueue>>,
        permits: (Option<OwnedSemaphorePermit>, Option<ModelSlotPermit>),
        user: CallerIdentity,
    ) -> Self {
        Self {
            inner: Some(inner),
            metrics,
            queue,
            user,
            tail: Vec::new(),
            _permits: permits,
        }
    }
}

impl<S> Stream for StreamingBody<S>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Unpin,
{
    type Item = Result<Bytes, reqwest::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let Some(inner) = this.inner.as_mut() else {
            return Poll::Ready(None);
        };
        match Stream::poll_next(Pin::new(inner), cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                this.tail.extend_from_slice(&bytes);
                // Compact amortized O(1): only shift when the buffer exceeds 2×
                // the retained window instead of shifting on every chunk.
                if this.tail.len() > 2 * MAX_TAIL_BYTES {
                    let drop_len = this.tail.len() - MAX_TAIL_BYTES;
                    this.tail.drain(..drop_len);
                }
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(item)) => Poll::Ready(Some(item)),
            Poll::Ready(None) => {
                this.inner.take();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S> Drop for StreamingBody<S> {
    fn drop(&mut self) {
        // Count token usage for queued (inference) responses; passthrough
        // responses have no queue and no usage.
        if let Some(queue) = self.queue.as_ref() {
            if let Some((prompt, completion)) = parse_token_usage(&self.tail) {
                self.metrics.record_tokens(
                    &queue.backend,
                    &queue.name,
                    prompt,
                    completion,
                    &self.user,
                );
            }
        }
        if let Some(queue) = self.queue.take() {
            queue.active.fetch_sub(1, Ordering::SeqCst);
        }
        if self._permits.0.is_some() {
            self.metrics.active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Extracts `(prompt_tokens, completion_tokens)` from the tail of a response
/// stream. Understands Ollama's native shape (`prompt_eval_count` /
/// `eval_count`, possibly as a stream of NDJSON chunks) and the OpenAI shape
/// (`usage.prompt_tokens` / `usage.completion_tokens`, possibly as `data:`
/// stream chunks). Best-effort: returns `None` when nothing matches, and the
/// caller treats that as "no counts".
pub(crate) fn parse_token_usage(tail: &[u8]) -> Option<(u64, u64)> {
    if tail.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(tail);

    // Single JSON object (non-streaming responses).
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text.trim()) {
        if let Some(counts) = extract_usage_from_value(&value) {
            return Some(counts);
        }
    }

    // Stream of single-line JSON objects (NDJSON / SSE-style `data:` lines).
    // Scan from the end: usage usually arrives in the final chunk.
    for line in text.lines().rev().map(str::trim).filter(|l| !l.is_empty()) {
        let line = line.strip_prefix("data:").map(str::trim).unwrap_or(line);
        if line == "[DONE]" || !line.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(counts) = extract_usage_from_value(&value) {
            return Some(counts);
        }
    }

    // Fallback for large (> MAX_TAIL_BYTES) non-streaming JSON responses whose
    // leading bytes were truncated out of the tail buffer: look for the final
    // `"usage": { ... }` object near the end of the payload.
    if let Some(counts) = extract_truncated_usage_block(&text) {
        return Some(counts);
    }
    None
}

fn extract_usage_from_value(value: &serde_json::Value) -> Option<(u64, u64)> {
    ollama_counts(value)
        .or_else(|| openai_counts(value))
        .or_else(|| openai_responses_counts(value))
}

/// Ollama native shape: `prompt_eval_count` + `eval_count`.
fn ollama_counts(value: &serde_json::Value) -> Option<(u64, u64)> {
    let completion = value.get("eval_count")?.as_u64()?;
    let prompt = value.get("prompt_eval_count")?.as_u64()?;
    Some((prompt, completion))
}

/// OpenAI Chat Completions shape: `usage.prompt_tokens` + `usage.completion_tokens`.
fn openai_counts(value: &serde_json::Value) -> Option<(u64, u64)> {
    let usage = value.get("usage")?;
    let prompt = usage.get("prompt_tokens")?.as_u64()?;
    let completion = usage.get("completion_tokens")?.as_u64()?;
    Some((prompt, completion))
}

/// OpenAI Responses API shape: `usage.input_tokens` + `usage.output_tokens`,
/// either top-level (non-streaming) or nested under `response.usage` (SSE
/// `response.completed` event).
fn openai_responses_counts(value: &serde_json::Value) -> Option<(u64, u64)> {
    let usage = value
        .get("usage")
        .or_else(|| value.get("response").and_then(|r| r.get("usage")))?;
    let input = usage.get("input_tokens")?.as_u64()?;
    let output = usage.get("output_tokens")?.as_u64()?;
    Some((input, output))
}

/// Best-effort extraction of `"usage": { ... }` from a truncated JSON tail.
fn extract_truncated_usage_block(text: &str) -> Option<(u64, u64)> {
    let pos = text.rfind("\"usage\"")?;
    let rest = &text[pos + "\"usage\"".len()..];
    let brace_start = rest.find('{')?;
    let obj_slice = &rest[brace_start..];
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in obj_slice.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let candidate = &obj_slice[..=idx];
                    if let Ok(usage) = serde_json::from_str::<serde_json::Value>(candidate) {
                        if let (Some(p), Some(c)) = (
                            usage.get("prompt_tokens").and_then(|v| v.as_u64()),
                            usage.get("completion_tokens").and_then(|v| v.as_u64()),
                        ) {
                            return Some((p, c));
                        }
                        if let (Some(i), Some(o)) = (
                            usage.get("input_tokens").and_then(|v| v.as_u64()),
                            usage.get("output_tokens").and_then(|v| v.as_u64()),
                        ) {
                            return Some((i, o));
                        }
                    }
                    break;
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn test_backend() -> Arc<Backend> {
        Arc::new(Backend {
            name: "ollama".into(),
            base_url: "http://127.0.0.1:11434".into(),
            models: Vec::new(),
            catch_all: true,
            native_paths: true,
            probe_path: "/api/version",
            model_concurrency: 1,
        })
    }

    fn test_job() -> Job {
        Job {
            id: 1,
            method: Method::POST,
            path: "/api/chat".into(),
            model: "test".into(),
            backend: test_backend(),
            headers: HeaderMap::new(),
            body: Bytes::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            enqueued_at: Instant::now(),
            respond: SharedResponse::new(),
            user: CallerIdentity::anonymous(),
        }
    }

    #[test]
    fn try_push_respects_max_depth() {
        let queue = ModelQueue::new("test".into(), "ollama".into(), 1);
        assert!(queue.try_push(test_job(), 2));
        assert!(queue.try_push(test_job(), 2));
        assert!(!queue.try_push(test_job(), 2));
        assert_eq!(queue.depth(), 2);
    }

    #[test]
    fn try_close_if_idle_closes_only_empty_queue() {
        let queue = ModelQueue::new("test".into(), "ollama".into(), 1);
        assert!(queue.try_push(test_job(), 2));
        assert!(!queue.try_close_if_idle());
        assert!(queue.remove_waiting_job(1).is_some());
        assert!(queue.try_close_if_idle());
        assert!(!queue.try_push(test_job(), 2));
    }

    #[tokio::test]
    async fn set_concurrency_dynamically_raises_and_lowers_slots() {
        let queue = Arc::new(ModelQueue::new("test".into(), "ollama".into(), 1));
        let p1 = queue.acquire_slot().await;

        // With limit 1, a second acquire waits until limit is raised.
        let q_clone = Arc::clone(&queue);
        let waiter = tokio::spawn(async move { q_clone.acquire_slot().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "second acquire should block at limit 1");

        queue.set_concurrency(2);
        let p2 = tokio::time::timeout(Duration::from_millis(200), waiter)
            .await
            .expect("raising limit unblocks waiter")
            .unwrap();

        // Lowering limit to 1 while 2 permits are held blocks new acquires until both drop.
        queue.set_concurrency(1);
        let q_clone = Arc::clone(&queue);
        let waiter2 = tokio::spawn(async move { q_clone.acquire_slot().await });
        drop(p1);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !waiter2.is_finished(),
            "dropping 1 of 2 permits still leaves 1 in use at limit 1"
        );
        drop(p2);
        let _p3 = tokio::time::timeout(Duration::from_millis(200), waiter2)
            .await
            .expect("dropping remaining permit unblocks waiter2")
            .unwrap();
    }
}
