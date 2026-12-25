# Persistent async job storage — detailed design pass

Status: **design pass (2026-12-04) — not implemented**. Phase-3 item 3.4.
This document is the gate the phase-3 plan requires before 3.4 can be built;
nothing here is shipped.

Source design notes: `docs/async-jobs-plan.md` (§9, "Persistent async job
storage" is explicitly non-goal); `docs/plans/phase-3-plan.md` item 3.4.
Companion code: `src/async_jobs.rs`, `src/state.rs`, `src/config.rs`.

## 1. Why this was deferred

- The async path is deliberately crash-losing: a restart throws away the
  queue, the in-flight jobs, and the completed-job registry. That is
  consistent with the rest of the service (sessions, metrics, pending-jobs
  registry are all in-memory) and avoids the disk-write complexity of the
  hot path.
- The deferred contract is documented: "restart → 404".

## 2. Current state (verified)

- `CompletedJobs` (`src/async_jobs.rs`, ~lines 164–256):
  `Mutex<HashMap<JobToken, AsyncJob>>`, bounded (`cap`, default 512 via
  `PADDOCK_ASYNC_JOBS_MAX`) and TTL'd (`ttl`, default 600s via
  `PADDOCK_ASYNC_JOBS_TTL_SECS`).
- `insert()` (line ~178): inserts at submit time; evicts the oldest entry by
  `created_at` when the map is full. **No disk involvement.**
- `get()` (line ~190): evicts entries whose `created_at.elapsed() > ttl` and
  treats them as unknown. The TTL is measured from `Instant::now()`.
- `AsyncJob` (line ~86): `token: JobToken`, `internal_id: u64`,
  `owner_subject: Option<String>`, `status: AsyncJobStatus`
  (`Queued`/`Running`/`Completed`/`Failed`), `created_at: Instant`,
  `created_at_iso: String` (ISO-8601, second granularity), `updated_at:
  Instant`, `updated_at_iso: String`, `completed_at: Option<Instant>`,
  `response: Option<StoredResponse>`, `failure_reason: Option<String>`.
- `StoredResponse`: `{ status_code: u16, content_type: String, body: Vec<u8> }`.
- The collector (`collect_job`, lines ~408–501): single background task per
  job; awaits `respond.wait()` exactly once; buffers the body (cap
  `PADDOCK_ASYNC_JOBS_MAX_BODY_BYTES`, default 16 MiB); then either
  `store_response()` (success) or `mark_failed()` (over-cap / stream error /
  upstream failure). `mark_running()` happens at the dispatcher commit point
  (`state.async_jobs.mark_running_by_internal_id(job.id)`).
- `get_job` (lines ~512–577): retrieval — `404` for unknown/expired/foreign
  tokens; `200` with `{"job_id", "status", "created_at", "updated_at",
  "failure_reason"?, "response"?}`; `?status=min` → `200` with just
  `{"job_id", "status"}`; `?status=<other>` → `400`.
- `delete_job` (lines ~579–633): waiting → cancel via the existing pending
  mechanism (record stays; caller polls the 410 envelope); running/resolved →
  remove the record only. `404` for unknown/expired/foreign tokens.
- Retrieval identity binding: `authorize_retrieval()` resolves the caller at
  query time via `resolve_caller` (session or API key), never at retrieval
  time by stored role — no changes needed to survive restart.
- Persistence patterns in this codebase (to mirror):
  - `src/api_keys.rs` `KeyStore`: versioned JSON envelope + AES-256-GCM,
    atomic `tmp` → `fsync` → `rename`, mode `0600` on the file,
    idempotent `load()` with loud failure on a corrupt file, and
    `rotate_file_key()` (re-encrypt + swap in-memory after write).
  - `src/users.rs` `UsersFile`: plain JSON, `save_locked()` with the same
    `tmp → fsync → rename` discipline, `0600`, and `load()` that returns an
    error on a corrupt file.

## 3. Decisions (locked)

| Question | Decision |
| --- | --- |
| What is persisted? | **Resolved jobs only** (`Completed` / `Failed`). Queued/running jobs cannot be resurrected (no queue persistence, no client connection) and are simply lost at restart — the documented restart contract. |
| Storage shape | **Per-job files in a directory** (`<dir>/<token>.json`), mirroring the `KeyStore`/`UsersFile` atomic-write discipline. NOT a single JSON file (would rewrite up to 512 × 16 MiB bodies on every write) and not an append-only log (more machinery, no benefit for a ≤512-entry registry). |
| Serializer | A versioned `PersistedJob` envelope (`version: 1`): `{version, token, internal_id (reference only), owner_subject, status, created_at_iso, updated_at_iso, completed_at_iso?, response?: {status_code, content_type, body_encoding: "base64", body}, failure_reason?}`. `Instant` fields are rehydrated at restore time (wall-clock from the parsed ISO timestamps — see §7); ISO strings are the durable timestamps. Body is **always base64** (bodies may be binary; no utf8 bookkeeping). |
| TTL semantics | **From `created_at_iso`** — a job created 9 min before a restart stays retrievable for the remaining ~1 min after restart. Expired entries are deleted at startup and at insert (lazy sweep), never kept forever. |
| Cap | The existing `PADDOCK_ASYNC_JOBS_MAX` (512) and `PADDOCK_ASYNC_JOBS_MAX_BODY_BYTES` (16 MiB) bounds are unchanged — persistence does not widen them. Worst-case disk = `cap × body cap` (default 512 × 16 MiB = 8 GiB, at the defaults; operators bound it with the knobs). |
| When is a file written? | On `store_response()` / `mark_failed()` (completion time). Never on insert (no body yet) or on `mark_running`. Deletion and eviction remove the file. One atomic write per completed job — bounded, rare. |
| Crash consistency | `tmp` → `fsync` → `rename` (same as `api_keys.rs`). A crash mid-write leaves the old file (or nothing); never a half-written job. A completion that crashes before the write loses the job (404) — same as today. |
| Startup restore | Scan the directory; for each `*.json`: parse, `version == 1`, status is `Completed` or `Failed` (else delete), TTL not expired (else delete). Restore into the in-memory map. **Orphans** (`*.bin` with no matching `*.json` — a crash between spool finalize and record write) are deleted. Log a summary line (`restored N jobs (K expired/pruned, J skipped as corrupt, M orphans)`). A missing directory is created on first write. |
| Corrupt file at startup | **Skip it + warn** (not fail startup) — an ephemeral job registry must not block the service; a corrupt keys file fails loudly because a corrupt keys file lies about credentials. |
| Writing at completion | Inside the existing `CompletedJobs` mutex (same discipline as `persist_locked`). On write failure: log a warning, keep the job in-memory (retrieval works; persistence silently degrades). Never panic the request path. |
| Restart contract (changed, documented) | Today: restart → all jobs 404. After this: **completed/failed jobs survive a restart; still retrievable by token within TTL**; queued/running jobs die at restart (404 — unchanged). Restart with persistence disabled = unchanged behavior. |
| Opt-in | `PADDOCK_ASYNC_JOBS_STORAGE` (directory path). Unset → in-memory only (current behavior, default). Same opt-in discipline as the users/keys files. |
| `DELETE` / eviction | Remove the file synchronously, same as today. Waiting-job cancellation (record stays) works unchanged across restart (the record stays in memory; the file is only written at completion). |

## 4. Implementation sketch

### 4.1 New module: `src/async_store.rs`

```rust
pub struct AsyncStore {
    dir: PathBuf,
    // (for the unit test + startup log)
}

impl AsyncStore {
    pub fn open(dir: PathBuf) -> Result<Self>;
    pub fn load_all(&self) -> Vec<PersistedJob>;   // parse + validate + TTL-prune
    pub fn write(&self, job: &AsyncJob) -> Result<()>;   // atomic single-file write
    pub fn remove(&self, token: &str) -> Result<()>;     // delete file (ignore ENOENT)
}

pub struct PersistedJob { /* serde fields, see §3 Serializer */ }
```

- File name: `<token>.json` (the token is a URL-safe base64url string, 22 chars — safe as a file name).
- `write`: serialize `PersistedJob` → tmp file in the same directory → `fsync` → `rename` → `chmod 0600`.
- `remove`: unlink, ignore not-found.
- `load_all`: read dir, filter `*.json`, parse, validate, prune expired (delete), return the rest.

### 4.2 `CompletedJobs` gains an optional store

```rust
pub struct CompletedJobs {
    map: Mutex<HashMap<JobToken, AsyncJob>>,
    cap: usize,
    ttl: Duration,
    store: Option<Arc<AsyncStore>>,           // None = in-memory only (current default)
}

impl CompletedJobs {
    pub fn new(cap: usize, ttl: Duration, store: Option<Arc<AsyncStore>>) -> Self;
    // restore_at_startup(): loads store -> restores map (see §3 Startup)
    // insert(): unchanged (no disk write)
    // get(): unchanged (TTL from created_at_iso-backed Instant::now)
    // store_response()/mark_failed(): write job file, then mark completed
    // delete()/evict(): remove job file
}
```

`AsyncJob` gains no new serde-visible fields; the transient `Instant`s are
rehydrated at restore time. The TTL check and cap eviction switch from
`Instant::elapsed()` to wall-clock comparison against the parsed
`created_at_iso` (see §7 TTL anchor, locked).

### 4.3 `AppState` wiring

- `state.rs`: `cfg.async_jobs_storage.as_ref().map(AsyncStore::open)` —
  `None` → in-memory (today). The store is opened at startup; `load_all()`
  restores into the registry before the router serves (in `AppState::new`,
  mirroring `load_users_store`).
- `AsyncJob::from_persisted(p)` — rehydrates `Instant`s from the ISO
  timestamps.
- `config.rs`: `async_jobs_storage: Option<PathBuf>` from
  `PADDOCK_ASYNC_JOBS_STORAGE` (unset → `None`). No new defaults beyond the
  existing `MAX` / `TTL` / `MAX_BODY_BYTES` knobs. Document the env var in
  the README config table.

### 4.4 `get_job` / `delete_job` / collector

Unchanged (the registry owns the disk details). The collector's
`mark_failed`/`store_response` calls gain the store write inside the
`CompletedJobs` methods (or in the collector) — **decided: inside**, so no
call site can forget.

### 4.5 What does NOT change

- Submit/retrieval/delete contracts, `?status=min`, owner binding, dashboard
  rendering, rate limits, metrics.
- The buffered-path response shape and the 16 MiB cap.
- Job count cap, TTL window, retention bounds.
- The sync path entirely.

## 5. Restart contract (the one behavior change)

| Before | After (opt-in via `PADDOCK_ASYNC_JOBS_STORAGE`) |
| --- | --- |
| Restart → every job 404s | Restart → resolved jobs retrievable by token within TTL; queued/running jobs still 404. |
| — | Disk-backed store is inspectable (`ls <dir>`) with one file per job. |


## 6. Acceptance tests (to be written before implementation)

Unit (`src/async_store.rs`):
- `write()` then `load_all()` round-trips a completed job (status, owner,
  timestamps, body survive; body is binary-safe via base64).
- `write()` then `remove()` leaves no file (`load_all()` empty).
- `load_all()` skips a corrupt file (bad JSON / wrong version / queued-status)
  and does not fail.
- Entries past TTL are deleted at load (file removed).
- Files are created `0600`.

Integration (`tests/async_persistence.rs` or extension of `tests/async_jobs.rs`):
- Completed job survives restart: create → complete → build a new AppState
  over the same storage dir → `GET /v1/jobs/{token}` returns 200 with the
  same body and status.
- Failed job (over-cap) survives restart with its envelope.
- Queued/running job at restart → 404 (unchanged).
- Expired job (TTL elapsed before restart) → not restored; file removed.
- Delete removes the file: `DELETE /v1/jobs/{token}` → file gone.
- Cap eviction removes files: fill to cap → new job evicts oldest → its
  file is gone.
- Anonymous jobs persist (capability token retrieval, unchanged).
- Owner binding applies after restart: owner (same identity source) reads it;
  other identities → 404.
- Restart with storage unset → in-memory only, all jobs from before the
  restart are 404 (unchanged).
- Torn write: corrupt the file, restart → job skipped, service starts.

## 7. Risks and open questions

- **TTL anchor on restore (locked).** Anchor on the parsed
  `created_at_iso`: at restore time, parse with
  `chrono::DateTime::parse_from_rfc3339` and store the `DateTime<Utc>` for
  duration math; the TTL check and cap eviction compare wall-clock
  timestamps, never `Instant`. Confirmed rejected: re-anchoring on process
  start (would give a job up to one extra TTL after a restart). The ISO
  strings remain the durable timestamps in the record. Update the acceptance
  matrix to assert a job created 9 min before a restart is still retrievable
  for the remaining ~1 min (not 10).
- **Open question 2 — max total disk.** Currently bounded by
  `cap × body cap` (default 8 GiB worst case) with no hard disk ceiling.
  Acceptable to ship (operator-controlled knobs); if 3.4 is ever scoped to
  large deployments, add a total-disk cap + LRU eviction. Not in scope here.
- **Risk — write latency on completion.** Offload `AsyncStore::write` to
  `tokio::task::spawn_blocking` rather than calling `fsync` synchronously
  inside `CompletedJobs`'s mutex on a Tokio worker thread (a 16 MiB base64 JSON
  write + `fsync` under the mutex would stall concurrent job polls/submits).
- **Review note — TTL anchor vs long runs.** In-memory `CompletedJobs` now
  measures terminal TTL from `completed_at` (so long reasoning runs still grant
  the full TTL after completion) and enforces `PADDOCK_ASYNC_JOBS_MAX_TOTAL_BYTES`.
  When implementing 3.4, prefer `completed_at_iso` for terminal TTL anchor and
  carry the aggregate byte cap over to disk storage.
- **Risk — restore on the request path.** Restore happens in `AppState::new`
  (before serving) — one pass over at most 512 files, bounded. Fine.

## 8. Definition of done

- [ ] `src/async_store.rs` + `CompletedJobs` store wiring + `AppState`/`config.rs`.
- [ ] README: new env var + restart-contract update.
- [ ] Phase-3 plan + `docs/plans/README.md` index updated.
- [ ] All acceptance tests green; no regressions in existing suites.
- [ ] `cargo clippy --all-targets` clean; `cargo test` green.
