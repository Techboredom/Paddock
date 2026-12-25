# Async streaming — detailed design pass

Status: **design pass (2026-12-04) — not implemented**. Phase-3 item 3.6.
This document is the gate the phase-3 plan requires before 3.6 can be built;
nothing here is shipped. Built on the 3.4 persistence store
(`docs/plans/persistent-async-jobs-plan.md`) — 3.6 does not exist without it.

Source design notes: `docs/async-jobs-plan.md` §2 ("Streaming … stored
response is a complete buffered body") and §4 open question ("True streaming
would need a slightly different contract (e.g. stored SSE replay); defer it.");
`docs/plans/phase-3-plan.md` item 3.6.
Companion code: `src/async_jobs.rs`, `src/queue.rs`, `src/proxy.rs`.

## 1. Why this was deferred

The async path deliberately stores a **complete buffered body** (16 MiB cap)
so retrieval is simple and deterministic. True streaming would replay chunks
as they arrive — very large or long responses would not exhaust memory or
the cap — but it changes the retrieval contract, and it interacts with the
storage question (systemic disk usage). It was deferred as a contract change.

## 2. Current state (verified)

- `POST /v1/jobs` (`submit_job`, `src/async_jobs.rs` ~line 275): forwards the
  body to `/v1/chat/completions` unchanged; spawns the collector; returns
  `202` with `{job_id, status: "queued", poll_url, expires_in_secs}`.
- The collector (`collect_job`, ~lines 408–501): awaits the completion slot,
  buffers the body in memory with a hard cap
  (`PADDOCK_ASYNC_JOBS_MAX_BODY_BYTES`, default 16 MiB); on over-cap,
  stream error, or upstream failure it stores a 502-style JSON envelope
  (`mark_failed`) — in-memory. On success it stores `StoredResponse
  {status_code, content_type, body}`.
- `GET /v1/jobs/{token}` (`get_job`, ~lines 512–577): `200` JSON envelope
  `{job_id, status, created_at, updated_at, failure_reason?, response: {status_code, content_type, body_encoding: "utf8"|"base64", body}}`.
  Even for failures, `200` with the envelope; `?status=min` → `200` with just
  `{job_id, status}`; `?status=<other>` → `400`.
- `DELETE` (`delete_job`, ~lines 579–633): waiting → cancel via the existing
  pending mechanism (record stays); running/resolved → remove the record only.
- Retrieval identity binding is by capability token + optional `owner_subject`
  resolved via `resolve_caller` — no change needed.
- The response shape today is a JSON envelope, **not** a stream; the client
  always sees a bounded blob. Memory is bounded by the 16 MiB cap.

## 3. Decision principles (locked)

| Question | Decision |
| --- | --- |
| What does streaming mean? | Retrieve an async job as a **replayed chunked body** instead of a buffered JSON envelope. The client consumes the body progressively (as it does on the sync path) instead of waiting for a 16 MiB blob. |
| Opt-in | **At submit**: `POST /v1/jobs?stream=1`. Default (no flag) is today's buffered path — fully unchanged. Never implicit. |
| Required infrastructure | Streaming **requires the 3.4 persistence store** (`PADDOCK_ASYNC_JOBS_STORAGE`). The buffered cap is the point of streaming, so the body must live on disk, not in memory. `stream=1` without storage → `400`. |
| Body storage | Streamed chunk-by-chunk from the upstream into a per-job spool file (`<dir>/<token>.bin`), written incrementally (~64 KiB writes). Memory per job = one open file + one read buffer, never the whole body. |
| Retrieval shape | Completed streaming job → `200`, chunked body replayed from the spool, `Content-Type` = upstream content type (usually `text/event-stream`), `X-Paddock-Upstream-Status: <upstream status>`, `X-Paddock-Job-Id: <token>`. Queued/running → `200` JSON envelope with timestamps (unchanged shape). Failed → `200` JSON envelope, unchanged from the buffered path. `?status=min` → unchanged. `?status=<other>` → `400`. |
| Replay mechanism | The upstream's own body is replayed **verbatim** — no SSE re-wrapping. For chat completions the upstream body is already SSE; wrapping it would produce invalid SSE and a second parsing layer. The client contract for a streaming retrieval is "the same as the sync path, just delayed". |
| Failed streaming jobs | Unchanged from buffered: `mark_failed` stores a small in-memory JSON error envelope; retrieval returns `200` + the envelope (never an SSE body). An upstream body that errored mid-stream does not produce a partial spool — the spool is written only to a temp file and moved into place on completion, so a failed spool never exists. |
| Size cap | A new knob `PADDOCK_ASYNC_JOBS_STREAM_MAX_BODY_BYTES` (default **128 MiB**). Over → job fails with a 502 envelope (same shape as buffered). The default 16 MiB stays on the buffered path. |
| Job cap | Unchanged (`PADDOCK_ASYNC_JOBS_MAX`, 512). Worst-case disk = cap × stream cap = 512 × 128 MiB = 64 GiB at the defaults — document; operators bound with the knobs. (A total-disk cap + LRU eviction is out of scope; see §7.) |
| TTL | Unchanged semantics (creation_at-based). Spool file and record are removed together (delete/evict/TTL-sweep). |
| DELETE | Unchanged. For a streaming job, delete removes both the record and the spool file. |
| Concurrency | Unchanged — a streaming job is an ordinary queued job + spool; it occupies a global slot and a model slot exactly like a buffered job. Token accounting unchanged (StreamingBody `Drop` still fires when the body stream ends). |
| Identity binding | Unchanged — capability token + `owner_subject` at retrieval, resolved at query time. `X-Paddock-Job-Id` is informational only, never an auth factor. |
| Owner-side job tracking | Unchanged — `owner_cancellations` and the dashboard waiting-jobs badge work exactly as today. |

## 4. Lifecycle

```
POST /v1/jobs?stream=1
   │
   ├─ validation: + two new 400 cases (bad ?stream value; stream=1 with no storage)
   ├─ job queued (dashboard-visible, unchanged)
   ├─ dispatcher commits → mark_running() (unchanged)
   ├─ collector: stream chunks → tmp spool file; fsync on completion; rename into place
   │     over-cap / upstream error → spool discarded; mark_failed(502 envelope)
   │     success → store record (status/meta only); spool stays on disk
   │
   ▼
GET /v1/jobs/{token}
   ├─ queued/running → 200 JSON envelope (timestamps, unchanged shape)
   ├─ completed → 200 chunked body, replayed from the spool; headers:
   │              content-type (upstream), x-paddock-upstream-status, x-paddock-job-id
   ├─ failed → 200 JSON envelope (unchanged)
   └─ ?status=min → {job_id, status}; ?status=<other> → 400
```

## 5. Implementation sketch

### 5.1 `AsyncJob` gains a mode

```rust
pub enum JobMode { Buffered, Streaming }   // persisted in the record

// AsyncJob gains: mode, and (streaming only) spool_file / spool_bytes.
// Buffered jobs keep the in-memory StoredResponse exactly as today.
```

### 5.2 Spool (`src/async_store.rs`)

- `Spool::open_for_job(token, dir)` → writes to `<dir>/.<token>.bin.tmp`
  incrementally; `Spool::finalize(final_path)` → fsync + rename + chmod 0600.
- Replay: `Spool::reader(path)` → `AsyncRead` over the file; the HTTP layer
  streams it with `Body::from_stream`. Never loads the whole body in memory.

### 5.3 Submit (`submit_job`)

- Parse `?stream=1` from the query string (`stream=1` only; anything else →
  `400`, like `?status=<other>`).
- `stream=1` without store configured → `400` with `{"error":"streaming requires storage"}`.
- `stream=1` → build the job as `JobMode::Streaming` (queued, still buffered
  in memory while waiting — no spool write until forwarded).
- Response shape (`202`) is unchanged; it gains `"stream": true`.

### 5.4 Collector

- Buffered path: byte-for-byte unchanged.
- Streaming path: `stream.next()` → `spool.write(chunk)` (64 KiB write
  buffering); on size over `STREAM_MAX` → discard spool, `mark_failed(502
  envelope)`; on upstream stream error → discard spool, `mark_failed(502
  envelope)`; on completion → finalize spool into place, `store_response`
  (record only: token, status=completed, content_type, status_code,
  spool size — no body in the record).
- `StreamingBody` accounting still fires via the same `Drop` semantics as
  today (the collector consumes the stream; the drop runs when the last
  chunk is read).

### 5.5 Retrieval (`get_job`)

- Completed streaming job → 200, `Content-Type` = upstream content type,
  `Transfer-Encoding: chunked` (axum default), headers
  `X-Paddock-Upstream-Status: <status>`, `X-Paddock-Job-Id: <token>`; body
  streamed from the spool file.
- Any other status → unchanged.

### 5.6 Delete / eviction / TTL-sweep

Unchanged; removal of a streaming record also removes the spool file
(`Spool::remove(path)`).

### 5.7 Tests (to be written before implementation)

- `?stream=1` without storage → 400.
- Streaming mode over a small spool (e.g. 8 MiB test body) → 200, body
  byte-identical to buffered; content-type preserved; upstream status
  header present; spool file exists on disk.
- Streaming job over `STREAM_MAX` → 502 envelope (JSON), identical
  shape to buffered over-cap.
- Replay after restart (with storage): 3.4 contract — retrievable; same
  bytes.
- `?status=min` unchanged on streaming jobs.
- DELETE removes record + spool file.
- Owner binding on replayed retrieval: mismatch → 404.
- `?stream=2` (unknown mode) → 400.
- `?stream=1` on a job that failed before the spool existed → envelope.

## 6. Restart contract addition

| Before | After |
| --- | --- |
| — | Completed streaming jobs survive a restart (via 3.4): the spool file and the record persist; retrieval replays from disk. |

## 7. Risks and open questions

- **Open question 1 — total disk.** Worst case = cap × stream cap (64 GiB
  at defaults). Consider adding a `PADDOCK_ASYNC_JOBS_STREAM_MAX_TOTAL_BYTES`
  ceiling (mirroring the in-memory `PADDOCK_ASYNC_JOBS_MAX_TOTAL_BYTES` cap)
  before enabling on bounded container PVCs.
- **Review note — endpoint coverage.** `POST /v1/jobs` currently forwards only
  to `/v1/chat/completions`. When implementing 3.6, consider an optional target
  endpoint selector (e.g. `/v1/responses`, `/v1/completions`) so long reasoning
  runs using the Responses API can opt into async streaming too.
- **Open question 2 — resumable chunks (`Range` / `?offset=`)** — out of
  scope; document as a later item.
- **Open question 3 — submit-time `stream` in the request body** — rejected:
  the body is forwarded verbatim to upstreams and cannot carry a flag without
  a body rewrite. Query param is the honest mechanism.
- **Risk — replay perf under load.** A replay reads a file per job; that is
  fine at single-digit-jobs-per-second scale. Measure before claiming.
- **Risk — client confusion between buffered (default) and streaming.** The
  202 response gains `"stream": true` so clients can learn which shape the
  job will return. Document the mapping loudly.

## 8. Implementation notes (post-approval)

- `src/async_store.rs`: spool write/finalize/remove + replay reader
  (used by both retrieval and shutdown).
- `src/async_jobs.rs`: `JobMode` on `AsyncJob` + submit-time query parsing
  + collector streaming path.
- `src/config.rs`: `async_jobs_stream_max_body_bytes` (default 128 MiB)
  from `PADDOCK_ASYNC_JOBS_STREAM_MAX_BODY_BYTES`.
- README: streaming section (opt-in, retrieval shape, `stream` flag) + new
  env var; 3.4 persistence doc updates.
- Tests as in §5.7.

## 9. Definition of done

- [ ] Spool machinery + collector streaming path + retrieval replay.
- [ ] `?stream=1` parsing and 400/400-error cases.
- [ ] Config: `PADDOCK_ASYNC_JOBS_STREAM_MAX_BODY_BYTES`.
- [ ] README + 3.4 doc updated; phase-3 plan updated.
- [ ] Acceptance matrix green; existing suites unchanged.
- [ ] `cargo clippy --all-targets` clean; `cargo test` green.
