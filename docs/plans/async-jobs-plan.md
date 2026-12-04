# Async jobs — detailed implementation plan

Status: **implemented (2026-12-04; phase 2 complete — `running` status, caller-side cancel, identity binding)**. Companion design notes:
`docs/async-jobs-plan.md`.

**Phase-1 constraint:** async jobs forward to the OpenAI-compatible
`/v1/chat/completions` endpoint. Native Ollama paths are not supported on
the async path (client contract doesn't specify a path, so a single fixed
backend-compatible target was chosen). All other plan choices remain in
force.

**Phase-2 items done (2026-12-04):** `running` status transition
(`queued` → `running` at the dispatcher commit point → `completed`/`failed`),
caller-side `DELETE /v1/jobs/{token}` (cancels waiting jobs; record-delete
for running/resolved ones), dashboard async marker, identity binding of
retrieval tokens (jobs submitted with an authenticated credential — session
or API key — are readable/deletable only by the owning caller; anonymous and
break-glass submissions remain capability-token-only), and cheap polling via
`GET /v1/jobs/{token}?status=min`.

## 1. Goal

A client submits an inference request, disconnects while the job is still
queued or in flight, and later retrieves the completed response by an
unguessable retrieval token — without losing the request. The sync path is
**unchanged** and remains the default.

## 2. Non-goals

Persistent job storage across restarts, async streaming, per-user quotas,
caller-side job deletion, a public `GET /v1/jobs` listing.

## 3. Current state (verified)

- `src/proxy.rs::queued_inference` waits via `QueuedJobGuard` + `respond.wait().await`; the guard's `Drop` calls `respond.abort()` and `abort_waiting_job()` — client disconnect **cancels the job**.
- `src/proxy.rs::QueuedJobGuard` (lines ~20–44): owns `state`, `job_id`, `respond`, `disarmed`.
- `src/queue.rs::SharedResponse` (lines ~33–139): single-waiter slot. `wait(self)` consumes; `closed(&self)` is the cancellation signal; `complete`/`abort` resolve it.
- `src/state.rs::AppState::pending` — the dashboard-visible waiting-job registry; `PendingJob` (lines ~18–27).
- Dispatcher (`spawn_dispatcher`, lines ~356–480): pops job → waits for global slot → waits for model slot → `state.take_pending(job.id)` (commits) → `tokio::spawn(forward(...))`.
- `forward` (lines ~487–560): builds the upstream request; on success calls `crate::proxy::upstream_response(...)` with permits → `job.respond.complete(response)`; on error, completes with `upstream_error_response`.
- `StreamingBody` (lines ~577–650): owns permits + token accounting; `Drop` calls `metrics.record_tokens`.
- `src/lib.rs`: route registration — inference endpoints use `queued_inference`.

## 4. Design decisions (resolved)

| Question | Decision |
| --- | --- |
| New endpoints vs. opt-in flag | **Dedicated `/v1/jobs` endpoints** (no conditional response shape on sync endpoints). |
| Retrieval binding | **Capability token only** in phase 1; documented as trusted-network-only. Identity binding is phase 2 (needs api-keys plan). |
| Stored response re-read | Re-readable within TTL (simpler client logic). |
| Streaming | **Buffered full body** in phase 1. |
| TTL / cap / size cap | **10 min TTL**, **512 entries**, **16 MiB** body cap (recommendations; revisit with usage). |
| Admin vs. caller cancel | Phase 1 **admin-only** via the existing dashboard route; caller cancel deferred. |
| Error response | Keep the exact upstream body/status (never invent a new shape). |

## 5. Implementation

### 5.1 `src/async_jobs.rs` (new module)

```rust
/// 128-bit random retrieval token, URL-safe base64url (no padding).
pub struct JobToken(String);

impl JobToken {
    pub fn generate() -> Self;          // 16 random bytes -> base64url
    pub fn as_str(&self) -> &str;
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub enum AsyncJobStatus { Queued, Running, Completed, Cancelled, Failed }

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct StoredResponse {
    pub status_code: u16,
    pub content_type: String,           // e.g. "application/json"
    pub body: Vec<u8>,                  // full buffered body (capped)
}

#[derive(Debug, Clone)]
pub struct AsyncJob {
    pub token: JobToken,
    pub internal_id: u64,               // Job.id — dashboard cancellation link
    pub status: AsyncJobStatus,
    pub created_at: Instant,
    pub started_at: Option<Instant>,
    pub completed_at: Option<Instant>,
    pub response: Option<StoredResponse>,
    pub failure_reason: Option<String>,
}

pub struct CompletedJobs {
    map: Mutex<HashMap<JobToken, AsyncJob>>,
    cap: usize,        // 512
    ttl: Duration,     // 10 min
}

impl CompletedJobs {
    pub fn new(cap: usize, ttl: Duration) -> Self;
    /// Insert, evicting oldest-completed when full.
    pub fn insert(&self, job: AsyncJob);
    /// Lookup; returns None if unknown or expired (TTL).
    pub fn get(&self, token: &str) -> Option<AsyncJob>;
    pub fn update_status(&self, token: &str, status: AsyncJobStatus, completed_at: Option<Instant>);
    pub fn store_response(&self, token: &str, response: StoredResponse);
    pub fn mark_failed(&self, token: &str, reason: String);
    pub fn size(&self) -> usize;
}
```

Eviction on insert: if `map.len() >= cap`, remove the entry with the oldest
`created_at`. TTL: `get` returns `None` when `created_at.elapsed() > ttl`
(or when the job is `Completed/Failed/Cancelled` and stale — treat any
expiry as 404; simplest and documented).

### 5.2 Route registration (`src/lib.rs`)

Add to the **base** router (not the dashboard router), alongside the
`/v1/*` routes:

```rust
.route("/v1/jobs", post(async_jobs::submit_job))
.route("/v1/jobs/{token}", get(async_jobs::get_job))
```

Phase 1 polish + phase 2 (2026-12-04): `DELETE /v1/jobs/{token}` is
implemented — waiting jobs are cancelled (same mechanism as the admin
cancel; the record stays so the caller can poll and observe the 410 envelope),
running/resolved jobs have the record removed. Waiting jobs submitted via the
async path are marked `async` in the dashboard's waiting-jobs table. The
`running` status transition is live: `queued` → `running` at the dispatcher
commit point → `completed`/`failed`. Identity binding is live: jobs submitted
with an authenticated credential are bound to the owner subject; retrieval
and cancellation resolve the caller and require the same subject, else 404
(never distinguishes). Anonymous/break-glass submissions stay capability-only.

### 5.3 `submit_job` handler (`src/async_jobs.rs`)

```rust
pub async fn submit_job(State(state): State<Arc<AppState>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response
```

Flow:

1. Validate model exactly like `queued_inference` (parse, non-empty, len cap,
   backend routing, native-path check). No identity resolution beyond the
   existing per-user-tracking path — an async job is an ordinary queued job
   with a `CallerIdentity`, so it inherits the same attribution.
2. Generate `JobToken::generate()`.
3. Build the `Job` (same as sync) with `user: CallerIdentity`.
4. Register the pending job (same `register_pending` call as sync).
5. Push onto the model queue (same `try_push` call, same max depth).
   - If full → `503` (same error envelope as sync) — no async entry created.
6. Insert an `AsyncJob` (`status: Queued`) into `state.async_jobs`.
7. Return **immediately**:
   - `202 Accepted` with envelope:

   ```json
   { "job_id": "<token>", "status": "queued",
     "poll_url": "/v1/jobs/<token>", "expires_in_secs": 600 }
   ```

   - **Do NOT** await anything, and do **not** arm the `QueuedJobGuard`
     (this is what makes the job survive a disconnect).
8. Spawn the background collector:

   ```rust
   tokio::spawn(collect_job(state.clone(), token.clone(), respond.clone(), job_id, backend.clone(), model.clone()));
   ```

The collector is the only place that awaits the `respond` slot; it is the
single wakeup (the sync path is untouched and keeps its own waiter).

### 5.4 Background collector

```rust
async fn collect_job(state: Arc<AppState>, token: JobToken, respond: SharedResponse, job_id: u64, backend: String, model: String)
```

Steps:

1. `let response = respond.wait().await;` — the slot resolves exactly once.
2. `Running` transition (phase 2, **implemented 2026-12-04**): the
   dispatcher's commit point (`state.take_pending(job.id)` succeeds,
   forwarding is about to spawn) calls
   `state.async_jobs.mark_running_by_internal_id(job.id)`, which flips the
   registry record to `running`. The collector is unchanged — it observes
   the resolved slot and stores the response. The synchronous path never
   reaches this hook (its jobs have no registry record), so it is a no-op.
3. From the resolved `Response`:
   - Read the status code (`response.status()`), content-type, and buffer
     the body **with the size cap** (16 MiB). If the body exceeds the cap,
     store an error envelope instead (see 5.6) and mark `failed` with
     `"response too large to store"`.
   - For the upstream-error path (`forward` completes with
     `upstream_error_response` — a `502`-style envelope): store that
     envelope as `completed` with the upstream status/body (it is exactly
     what the sync path would return).
   - Store the response and set `status = Completed`, `completed_at = now`.
   - On timeout/cancellation, the slot resolves with `queue_wait_timeout_response()`
     or a cancelled response — the collector stores it the same way. Dashboard
     cancellation by an admin completes the slot; the collector sees the
     resolved response and stores it.

**Subtlety — stream body buffering**: `response` is an `axum::Response`
wrapping a `StreamingBody`. To buffer it, the collector must consume the
body stream: `let bytes = response.into_body().collect().await?.to_bytes()`
(`http_body_util::BodyExt`). The token accounting happens in `StreamingBody::drop`,
which runs when the body is dropped — **so the buffering task must consume
the full stream and then drop the body** before storing. This is the
single required glue between the async path and the sync machinery.

**Wait-timeout path**: `reject_wait_timeout` completes the slot with a
`504` response — no stream is involved, just buffer it (it is a small
JSON envelope). Same flow.

**Cancellation path**: `remove_waiting_job` (dashboard) completes the slot
with a `cancelled` response — also just buffer it.

**Upstream-error path**: `forward`'s error branch completes the slot with
`upstream_error_response(&err)` — a small JSON envelope. Buffer it.

### 5.5 `get_job` handler

```rust
pub async fn get_job(State(state): State<Arc<AppState>>, Path(token): Path<String>) -> Response
```

- Lookup in `state.async_jobs.get(&token)` → `None` → `404 {"error":"unknown job"}`.
- Present → `200` JSON:

```json
{ "job_id": "<token>", "status": "queued" | "completed" | "cancelled" | "failed",
  "created_at": "...", "updated_at": "...",
  "response": { "status_code": 200, "content_type": "application/json", "body": "<base64 or utf8>" } }
```

- `response` only present when `status == completed` and a body was
  stored. `body` is emitted as a base64 string when not valid UTF-8, else
  raw string (clients are JSON consumers; ASCII-safe).
- No token presence of internal u64 — internal id is never exposed.

### 5.6 Oversized response handling

Cap body buffering at 16 MiB. Over cap:

- Store a `StoredResponse { status_code: 502, content_type: "application/json", body: <error envelope> }`
  with the queue/permit accounting unaffected (buffering is outside the
  semaphore path).
- Set `status = Failed`, `failure_reason = "response too large to store"`.
- **Do not** fail the upstream request — the sync path never does this
  either; the permit release still happens via the body `Drop`.

### 5.7 `AsyncJob` status transitions in the registry

- `insert` (submit): `Queued`.
- `store_response`: `Completed` + `completed_at` + `response`.
- `mark_failed`: `Failed` + `failure_reason` (also stores the small error
  envelope as `response` when present).
- `cancelled` (dashboard cancel): the collector's `respond.wait()` resolves
  with the cancelled response → stored as `completed` with the original
  status code. To distinguish, inspect the status code at resolution:
  - `503`/`504`/`502` with the known sync error envelopes → map to
    `failed`/`cancelled`/etc. — this is fragile; better:
  - **Simpler + honest**: keep the registry status as `completed` and store
    whatever resolved. The retrieval endpoint returns the exact stored
    response; status is informational. Dashboard cancellation still works
    unchanged (the caller sees `completed` + the stored cancelled response).
  - Decision: **single `completed`/`failed` pair**; no separate
    `cancelled` state in phase 1 (documented in the response as
    "completed"). The design notes mention a `cancelled` state — keep it as
    a phase-2 polish item; phase 1 shipped progress beats completeness here.

### 5.8 Dashboard coherence

- Async jobs appear in the dashboard's waiting-jobs list automatically
  (they are in `pending`).
- Admin cancel via `DELETE /dashboard/api/jobs/{id}` is unchanged; the
  collector stores the cancelled response; a later fetch returns it.
- Optional (phase 2): "async" column marker in the waiting-jobs table.

## 6. Files to touch (summary)

| File | Change |
| --- | --- |
| `src/async_jobs.rs` | new module: `JobToken`, `CompletedJobs`, `submit_job`, `get_job`, `collect_job`, `StoredResponse` |
| `src/state.rs` | `AppState.async_jobs: Arc<CompletedJobs>`; init from config |
| `src/config.rs` | `PADDOCK_ASYNC_JOBS_TTL_SECS` (default 600), `PADDOCK_ASYNC_JOBS_MAX` (512), `PADDOCK_ASYNC_JOBS_MAX_BODY_BYTES` (16 MiB) |
| `src/lib.rs` | 2 new routes on the base router |
| `src/proxy.rs` | no changes (guard path untouched; async uses its own flow) |
| `tests/async_jobs.rs` | new test file |
| `README.md` | document the endpoints + trust model |

## 7. Tests (acceptance)

Integration (`tests/async_jobs.rs`):

- Happy path: `POST /v1/jobs` → `202` + envelope; job completes; `GET /v1/jobs/{token}` → `200`, body matches the sync response, internal id never exposed.
- Disconnect-while-queued: submit, drop the HTTP response body client-side (or just close the connection), wait for upstream completion, poll → completed body present. (Phase 1 in tests: just don't await — the collector does the work.)
- Disconnect-while-forwarding: response stream buffered; permits still release (dashboard waiting-jobs count returns to 0).
- Dashboard cancel: admin cancels waiting async job → `GET` returns the cancelled response stored.
- Wait-timeout: submit with a short wait timeout → `GET` returns the 504-equivalent response.
- Unknown token → 404; expired token (TTL) → 404.
- Oversized response: store buffered-error envelope; body not stored.
- Retention: count cap eviction drops the oldest; TTL expiry → 404.
- No regressions: existing queueing/proxy/dashboard/oidc tests pass unchanged.

Unit (`src/async_jobs.rs`):

- `JobToken::generate` — 128-bit entropy, unique, base64url format.
- `CompletedJobs::get` — TTL expiry → None; count cap → oldest evicted.

## 8. Definition of done

- All acceptance tests green; `cargo test` passes.
- README documents the endpoint contract and the capability-token trust model.
- Design notes updated to reflect what shipped (status `implemented`).

## 9. Risks / open questions

- **Lifecycle under restart**: in-memory only; retrieval returns 404 after a
  restart — documented (consistent with sessions).
- **Streaming buffering with permits held**: the collector consumes the
  stream and drops the body, releasing the permits — verify in tests that
  `metrics.active` returns to baseline.
- **Client retry storms**: no rate limit on the async endpoints in phase 1;
  documented (trusted-network deployment).
- **Phase 2 (done, 2026-12-04)**: `running` status transition, identity
  binding, caller cancel via DELETE, dashboard async marker, TTL/cap
  configurability.
