# Async jobs — clients can disconnect and come back later — design notes

Status: **implemented (2026-12-03)**. This plan covers a new client-facing
capability: a caller submits an inference request, disconnects while the job
ais still in the queue or in flight, and later retrieves the completed
response.

It is deliberately additive: the existing synchronous behavior (client waits
and receives the response on the same connection) is unchanged and remains
the default. Async is opt-in.

## Baseline (today)

- `POST /v1/chat/completions` and siblings go through
  `src/proxy.rs::queued_inference`:
  1. The request is parsed for `model` and routed to the queue (per
     backend+model).
  2. A `Job` is built (`src/queue.rs`), registered in `AppState::pending`
     (the dashboard-visible waiting-job registry), then pushed onto the queue.
  3. The handler awaits `respond.wait()` — the same slot that the dispatcher
     completes when the upstream response is ready.
- **Client disconnect is destructive**: the handler's `QueuedJobGuard` drops
  on disconnect → `respond.abort()` + `abort_waiting_job()`. If the job was
  still waiting in the deque, the dispatcher observes the slot closed and
  drops the job (never forwards upstream). If it was mid-stream, the response
  stream is simply dropped (and the `StreamingBody` `Drop` runs, releasing
  permits and accounting). Today a disconnect means: the request is cancelled.
- `SharedResponse` is deliberately single-waiter: `wait()` takes the response
  by value. There is no storage of the completed response anywhere.
- In-memory state everywhere: sessions die on restart, `Metrics` is
  in-process, no jobs are persisted between requests.

## Goals

1. A client can submit an inference request (queued), disconnect (HTTP
   client goes away mid-queue, mid-stream, or before completion), and later
   retrieve the stored response by a retrieval token — without losing the
   request or being able to block on the connection.
2. The async path reuses the same queue, concurrency limits, deadlines,
   cancellation and token accounting — it is a retrieval contract, not a
   second queue.
3. Retrieval is unguessable and does not leak other clients' responses.
4. The existing sync behavior and every existing test remain green.

Non-goals (out of scope): persistent job storage across restarts, async
streaming (the stored response is a complete buffered body — see the open
questions), per-user quotas, client-side job deletion, a public
`GET /v1/jobs` listing.

## Request/response contract

Client-facing shape (the exact spellings are a phase-1 decision):

- `POST /v1/jobs` (new) — submits an inference request. Body: the same JSON
  body a sync request accepts (`model` + messages).
  - `201/202 Accepted` with an envelope, e.g.:
    ```json
    { "job_id": "ot9b…128-bit-random…", "status": "queued",
      "poll_url": "/v1/jobs/ot9b…",
      "expires_in_secs": 600 }
    ```
  - The handler returns **immediately** after the job is queued (it does
    **not** await the response).
- `GET /v1/jobs/{job_id}` (new) — retrieves the job.
  - `{ "job_id": "…", "status": "queued" | "running" | "completed" |
                    "cancelled" | "failed",
    "created_at": …, "updated_at": …,
    "response": { "status_code": 200, "content_type": "application/json",
                  "body": "…" } }` — `response` only present when completed.
  - `404` for unknown/expired/foreign-token jobs.
  - `410`/`422` semantics would mirror the sync path (see Open questions).
- `DELETE /v1/jobs/{token}` (implemented; polled 2026-12-04) — the capability-holding caller cancels a waiting job (`200` + `{"cancelled": true}`; the record stays so the caller can poll the 410 outcome) or removes the record for running/resolved jobs (`200` + `{"deleted": true}`), else `404`.
  of a waiting job. Admin cancellation via the dashboard stays unchanged.

Keeping the sync endpoints unchanged: `POST /v1/chat/completions`,
`/v1/completions`, `/v1/embeddings` and `/api/*` keep their exact current
behavior. Async is a new endpoint, not a flag on the sync one.

## Storage

In-memory, bounded, TTL'd — consistent with the rest of the service:

- A `CompletedJobs` registry in `AppState`:
  `Mutex<HashMap<JobToken, CompletedJob>>`.
- Bounded to e.g. **512 stored jobs** (same order of magnitude as
  `MAX_MODEL_QUEUES`); when full, evict the oldest completed entry.
- **Retention**: entries expire after a TTL (recommended **10 minutes**, or
  the remaining job deadline — see Open questions). A response older than
  the TTL is treated as unknown → `404`.
- Contents of `CompletedJob` (all in-memory):
  status (`queued` → `running` → `completed`/`cancelled`/`failed`),
  `created_at`/`started_at`/`completed_at` (timestamps), the buffered final
  response (status code, content type, body bytes) for completed jobs,
  and cancellation/failure metadata for the non-completed statuses.

**Buffering**: unlike the sync path, where the response is streamed straight
to the client, the async path must *buffer* the response. Implementation:
the dispatcher (or a background task awaiting the completion slot) collects
the full body into memory and stores it — never re-streams to a dead
connection. The response uses the same `upstream_response`/`StreamingBody`
machinery, but the `Drop` on `StreamingBody` is where the token accounting
happens, so the buffering task must consume the stream and let the `Drop`
run before storing.

**Response size cap**: LLM responses can be large. Cap buffering at e.g.
**16 MiB**; over-cap responses are stored as a 413/502-style error envelope
("response too large to store") with the metadata intact. The queue and
concurrency accounting are unaffected — only the stored body is dropped.

## Lifecycle of an async job

```
POST /v1/jobs ──handler──▶ parse model/route ──▶ register PendingJob ──▶ push queue
     │                                                                   │
     │ (202 immediately — no await)                                      ▼
     │                                                     dispatcher: pop, acquire global+model
     │                                                           slot, forward to upstream
     │                                                                   │ (stream completes)
     │                                                                   ▼
     │                                              response slot resolved (or timeout/abort)
     │                                                                   │
     │                                                                   ▼
     └──────────── GET /v1/jobs/{token} ──▶ registry lookup:
                                              queued/running/completed/cancelled/failed
                                              + stored body if completed
```

- Queue entry and dashboard visibility are **unchanged**: an async job is a
  job like any other — it appears in the dashboard's waiting-jobs list, is
  counted in queue stats, and is cancellable via the dashboard.
- Client disconnect mid-queue or mid-stream is a **no-op** in async mode:
  the guard-disarm path (`QueuedJobGuard`) is skipped so the job is NOT
  aborted; the response is stored in the registry by the background collector.
- Cancellation by an admin (`DELETE /dashboard/api/jobs/{id}`): the existing
  path completes the slot with the cancelled-response; the registry entry
  transitions to `cancelled`; a later fetch returns 410-like metadata.
- Wait-timeout: the dispatcher's existing path completes the slot with a 504
  response; the registry stores that; a later fetch returns it (not a silent
  failure).
- Client disconnect *during the response streaming*: the stream is being
  buffered by the collector task, not by the handler, so there is no client
  to disconnect. The client simply retrieves later.

## Job id / token (critical)

Sequential `u64` job ids are not adequate for an async retrieval API: a
later client would be able to guess another job's id and fetch its response
(including prompt/output contents). So the async retrieval token must be
**unguessable** and **distinct from the internal id**:

- New `JobToken` type: 128-bit random (e.g. 16 bytes, URL-safe base64url),
  generated per async job. Stored in the registry keyed by token.
- The token returned by `POST /v1/jobs` is the sole capability for retrieval;
  there is no "list" endpoint and no id guessing.
- The internal `Job.id` (u64) is unchanged and remains what the dashboard
  uses to cancel/list (`DELETE /dashboard/api/jobs/{id}`). The async
  registry record links back to the internal id, so the dashboard view and
  async view stay coherent.
- Optional (phase 2, see Open questions): bind retrieval to the same identity
  that created the job (cookie/session, or per-user API key from
  `docs/per-user-tracking-plan.md`). With only the capability token, anyone
  holding it can retrieve the response — acceptable for a trusted-network
  deployment and must be documented as such.

## Interaction with the dashboard

- Async jobs appear in the dashboard's waiting-jobs table like any other
  waiting job (they are in the same `pending` registry). A new column/icon
  could mark them "async" — nice-to-have, not required for the feature.
- Admin cancellation is unchanged and works: `DELETE /dashboard/api/jobs/{id}`
  removes the job from the queue/registry and completes the slot; the
  background collector stores the cancelled response; the caller retrieves
  it later.
- `GET /dashboard/api/jobs` (waiting jobs) is unchanged — it reports the
  pending registry already. No per-token listing is added.

## Components to add

- `CompletedJobs` (in `src/state.rs` or a new `src/async_jobs.rs`):
  bounded map (count cap + TTL + oldest-first eviction), thread-safe;
  records `{token, internal_id, status, created_at, started_at, completed_at,
  response: Option<StoredResponse>, failure_reason: Option<String>}`.
- A `JobToken` newtype: random generation, display, parse, equality.
- An async-aware registration path in the handler (skip the
  disconnect-guard, spawn the background collector).
- The background collector: awaits the `respond` slot exactly once (the
  slot stays single-waiter), buffers the body with the size cap, stores the
  result. On completion, the slot is consumed — the sync path is untouched.
- Retrieval routes + handlers + response building (status, body, content
  type, error envelope).
- Shutdown/restart behavior is unchanged: everything is in memory; a restart
  drops pending and stored jobs — retrieval returns 404.

## Phases

1. **MVP (this plan's scope)**: async endpoint + retrieval endpoint +
   random token + background collector + bounded registry + size cap;
   sync path unchanged; dashboard unchanged except that async jobs show up
   as waiting jobs.
2. **Polish** (done, 2026-12-04): dashboard "async" marker, caller-only
   retrieval (identity binding), retention/TTL configurability — and
   `DELETE /v1/jobs/{token}` caller-side cancel. `GET /v1/jobs/{token}?status=min`
   for cheap polling remains open.

## Testing notes

- Sync path fully unchanged: existing tests in `tests/queueing.rs`,
  `tests/dashboard.rs`, `tests/proxy.rs` must pass untouched.
- Async happy path: submit → 202 → job completes → poll → completed body
  present; internal `job.id` unchanged; headers/body match the sync
  response.
- Disconnect-while-queued: async job still completes upstream (client never
  re-attaches), result stored, retrieval succeeds.
- Disconnect-while-forwarding: the response stream is buffered and stored;
  permits still release (no leaked semaphore slot).
- Cancel-from-dashboard: waiting async job cancelled by admin → retrieval
  shows `cancelled` + reason; queue `cancelled` counter incremented (unchanged).
- Wait-timeout: retrieval shows the 504-equivalent response stored.
- Unknown/expired/foreign token → 404 (no leakage of another job).
- Token randomness: tokens are 128-bit random, never the internal u64.
- Oversized response: store 413-style envelope; body not stored; queue/
  permits still release.
- Retention: TTL expiry → 404; count eviction → oldest dropped.
- Dashboard: async jobs appear in the waiting-jobs list.

## Open questions (decide in implementation)

- **Async via new endpoints vs. a flag on the sync endpoints.** Recommend
  dedicated `/v1/jobs` endpoints: clean contract, no conditional response
  shapes on the sync endpoints. A header-based opt-in (e.g. `X-Async: true`)
  is a possible lightweight alternative; it is rejected because it changes
  the sync endpoints' response shape (202 + envelope instead of the body).
- **Retrieval identity binding.** Capability token only vs. same-identity
  retrieval. **Decided 2026-12-04 (phase 2):** jobs submitted with an
  authenticated credential are owner-bound — the creator's session or API-key
  subject must match at read/delete time (mismatch → 404, never distinguish
  existence). Anonymous/break-glass submissions stay capability-only (the
  caller has no identity to bind).
- **Stored response re-read semantics.** Re-servable? (yes, TTL-bounded) vs.
  single-shot. Recommend re-readable within TTL (simpler client logic).
- **Streaming in async mode.** Buffered full body (recommended for phase 1)
  vs. stored SSE chunks. Buffered is simpler, deterministic, and matches
  "later" retrieval. True streaming async would need a slightly different
  contract (e.g. stored SSE replay); defer it.
- **TTL / cap values.** 10 min TTL, 512 entries, 16 MiB body cap — all
  recommendations; revisit with real usage.
- **Admin vs caller cancel.** Admin-only cancel (phase 1). **Decided
  2026-12-04 (phase 2):** `DELETE /v1/jobs/{token}` cancels a waiting job
  through the same mechanism as the admin path (record stays; the caller
  polls the 410 envelope). Running/resolved jobs cannot be cancelled — the
  record is removed.
- **Response on error: keep the upstream's error body or normalize it.**
  Recommend keeping the exact upstream body/status (it is already what the
  sync path returns) — do not invent a new shape.

## Threat model / notes

- The response body may contain private data (prompts, generated text).
  The token returned by the submit call is a capability; anyone holding it
  can retrieve the response, which is the same trust model as
  `GET /dashboard/api/usage` on the dashboard (trusted network). Do not
  expose the async endpoints on an untrusted network without an auth
  wrapper.
- Literal guarantee: async jobs never weaken the existing sync contract —
  an async job is created only through the new endpoint.
