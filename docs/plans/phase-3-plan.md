# Phase 3 — deferred items (consolidated)

Status: **3.1, 3.5, 3.7, 3.8 shipped (2026-12-04)** — admin global view + admin revoke; cheap polling; file key rotation; owner-side counters + last-activity labeling. Companion design notes and the four
phase-1/2 plans (`per-user-tracking-plan`, `api-keys-plan`, `async-jobs-plan`,
`user-model-plan`).

This document exists so that deferred items are **tracked somewhere with a
stable home** instead of disappearing into a handful of footnotes across the
plans. Each item here is self-contained: what it is, why it was deferred,
what phase 3 would do, and its rough size. Nothing here is committed work —
items are listed in the suggested order, but each can be pulled or skipped
independently.

## Items

### 3.1 API keys — admin global view + admin revoke — **shipped (2026-12-04)**

**Why deferred:** the phase-2 owner-only scope was kept tight on purpose
(`docs/plans/api-keys-plan.md` §5.6, §9).
**What shipped:**

- `GET /dashboard/api/admin/keys` (admin-only; middleware gate + in-handler
  `require_admin`): `{"keys": [{id, subject, email, role, created_at,
  created_by, last_used_at}], "in_memory": bool}` — never secrets.
- `DELETE /dashboard/api/admin/keys/{kid}` (admin-only): revokes any key;
  `200` with `{"deleted": true, "id": kid}`, `404` for unknown ids; audit
  log `key_revoked` with the admin actor and the target subject.
- Dashboard: "Admin — all API keys" section (hidden for non-admins) listing
  every key with revoke buttons, mirroring the own-keys card.
- The RBAC table gates `/dashboard/api/admin/*` as Admin (explicit rule
  alongside the default-deny fallback).

**Size:** small (routes + one dashboard section + tests). **Risk:** low —
the admin gate pattern is proven by the users/usage routes; the key store
already exposes `admin_all()`.

### 3.2 Rate limiting / lockout (login + async endpoints) — **shipped (2026-12-04)**

**Why deferred:** user-model plan §6.6 defers login rate limiting (per-IP
backoff after failures on the OIDC login endpoint); async-jobs plan §9
documents that the async endpoints have no rate limit (retry storms).
**What shipped:**

- In-process per-client-IP limiter (`src/ratelimit.rs`), keyed by connection
  address (`ConnectInfo` — injected by main.rs, `"unknown"` in tests).
- Failure lockout on `/dashboard/login` + `/dashboard/setup`: 5 failures in
  60s → locked for 60s (429 + `Retry-After`; HTML page carries the message).
  Success resets the counter. Per-IP; a locked bucket never affects other IPs.
- Request cap on `POST /v1/jobs` and `/dashboard/auth/login`: 30 requests per
  60s per IP → 429 + `Retry-After` (JSON body for jobs; plain text for OIDC).
- Documented trust boundary: this is a speed bump, not a WAF — it slows brute
  force and retry storms; it does not replace provider-side limits or network
  controls. In-process and best-effort (bounded map, fail-open when flooded).
- Deliberately NOT limited: the break-glass token path (shared credential
  admin escape hatch — per-IP throttling on it is an availability DoS, not a
  security win).
**Size:** medium. **Risk:** low-medium — verified per-IP isolation, reset
semantics, and lockout transitions in `tests/ratelimit.rs`.

### 3.3 Audit log file destination — **shipped (2026-12-04)**

**Why deferred:** user-model plan §6.4 ships structured stdout logs only
(`tracing`); a dedicated file is explicitly deferred.
**What shipped:**

- Opt-in file sink: `PADDOCK_AUDIT_FILE` (unset → stdout only). JSON lines,
  one event per line: `{"ts", "kind", "fields": {k, v}}`.
- Bounded/rotated: `PADDOCK_AUDIT_MAX_BYTES` (default 5 MiB); at the cap the
  file rotates to `<file>.1` (one backup) and starts fresh. Mode 0600.
- Events: setup/first admin, local login success/failure, break-glass token
  failure, OIDC callback success, user created / role updated / deleted,
  API key minted / revoked (owner + admin), keys-file rotation, job cancelled.
- Audit writes never panic; failures fall back to a stdout warning.
**Size:** medium. **Risk:** low — bounded, opt-in, and unprivileged.

### 3.4 Persistent async job storage — **design pass done (2026-12-04)**

**Why deferred:** async-jobs plan §9 — restart → 404 is the documented
contract (consistent with sessions and metrics).
**What it would do:**

- Persist the registry (and its TTL/cap eviction semantics) across restarts
  — e.g. an append-only file or the users/keys persistence pattern.
- Define the crash/restart contract explicitly (retrieval after a crash,
  TTL semantics across restart, max-body-bytes interplay).
**Size:** large (architectural). **Risk:** medium-high — changes the
"crash-losing by design" contract; needs a dedicated design pass, not an
item to squeeze in.
**Design pass:** `docs/plans/persistent-async-jobs-plan.md` (2026-12-04).
Key decisions: resolved jobs only; per-job files in a directory (not a single
JSON file); TTL from created_at_iso across restart; corrupt files skipped (not
failed-fast); opt-in via `PADDOCK_ASYNC_JOBS_STORAGE`. Not implemented —
pending approval.

### 3.5 Async job cheap polling — **shipped (2026-12-04)**

**Why deferred:** async-jobs plan §2/§9 (open question).
**What shipped:** `GET /v1/jobs/{token}?status=min` returns `200` with just
`{"job_id", "status"}` (no timestamps, no buffered body). Any other
explicit `status` value → `400`. The owner-binding rule applies unchanged
(owner mismatch or anonymous caller on an owner-bound job → 404).
**Size:** small. **Risk:** low.

### 3.6 Async streaming — **design pass done (2026-12-04)**

**Why deferred:** async-jobs plan §2 non-goals and §4 (buffered full body
by design); open question on stored-SSE replay.
**What it would do:** store the response as an SSE-style stream and replay
it on retrieval instead of a single buffered body, so very large/long
responses don't exhaust memory or the 16 MiB cap.
**Size:** large (contract change: retrieval response shape, TTL bounds,
cap semantics). **Risk:** medium — changes the client contract; keep the
buffered path as the default and make streaming opt-in.
**Design pass:** `docs/plans/async-streaming-plan.md` (2026-12-04). Key
decisions: opt-in at submit via `POST /v1/jobs?stream=1`; requires the 3.4
persistence store (`PADDOCK_ASYNC_JOBS_STORAGE`) — body spools to disk;
client retrieval replays the body verbatim (`text/event-stream` passthrough,
no SSE re-wrapping); headers `X-Paddock-Upstream-Status` /
`X-Paddock-Job-Id`; new knob `PADDOCK_ASYNC_JOBS_STREAM_MAX_BODY_BYTES`
(default 128 MiB); buffered path unchanged. Not implemented — pending
approval.

### 3.7 Per-user tracking: owner-side counters + decay — **shipped (2026-12-04)**

**Why deferred:** per-user-tracking plan §9 — attribution is shipped;
owner-side counters are deferred; decay of stale buckets is deferred
(the table is labeled "as of latest activity" meanwhile).
**What shipped:**

- `UserTotals` gained `owner_cancellations: u64` and `last_active_at: Option<String>`
  (ISO-8601, touched on every recorded event for the user).
- Both cancel paths now record an owner-side cancellation
  (`record_owner_cancellation`): the admin dashboard cancel attributes
  `cancellations` (operator-side) to the acting admin and `owner_cancellations`
  to the job owner; the caller-side async cancel attributes both to the owner.
- `GET /dashboard/api/usage/users` carries `owner_cancellations` and
  `last_active_at` per row.
- Dashboard per-user table: `last seen HH:MM` pill per row (full ISO in the
  tooltip); the owner-side counter is API-visible (not re-rendered — it would
  widen an already dense table).
- **Decay choice:** no bucket eviction — last-activity is exposed and labelled
  instead; a decay/drop policy remains an explicit product decision and is
  deliberately not built.
**Size:** small. **Risk:** low (observability; spend paths unchanged).

### 3.8 Master key rotation automation — **shipped (2026-12-04)**

**Why deferred:** api-keys plan §9 — rotation was a manual re-encrypt pass.
**What shipped:**

- Separated the AES file-encryption key from the HMAC token verifier:
  `PADDOCK_KEYS_FILE_KEY` (optional; default is `PADDOCK_KEYS_MASTER_KEY`).
- `POST /dashboard/api/admin/keys/rotate` (admin-only) — re-encrypts the
  file atomically (0600) under a new AES key; the HMAC verifier key is
  unchanged, so existing keys keep verifying. On persist failure the in-memory
  key is left unchanged.
- Errors: `400` for invalid keys, same-key (no-op), and in-memory mode;
  `500` otherwise; `401` unauthenticated; `403` non-admin.
- The new key is never logged or returned; the operator sets
  `PADDOCK_KEYS_FILE_KEY` and restarts to make it durable.
- Runbook documented in README.
**Size:** small-medium. **Risk:** medium — the one irreversible data path;
kept operator-driven (route + audit log) and loud.

### 3.9 Per-user eviction policy — **shipped (2026-12-04)**

**Why deferred:** per-user-tracking plan §9 — the `lowest requests` eviction
heuristic was acceptable for phase 1 but was a heuristic.
**What shipped:**

- Per-user eviction now drops the **stalest** bucket (oldest
  `last_active_at`, never-seen counts as stalest) instead of the
  lowest-`requests` bucket — a busy user is no longer evictable just for being
  chatty. Per-model eviction is intentionally unchanged.
- A monotonic `evicted_buckets` counter is exposed at the top level of
  `GET /dashboard/api/usage/users` (alongside `users`).
- The dashboard per-user section shows a hint pill when evictions have
  happened ("N stale bucket(s) evicted at the cap — latest activity is still
  shown, older buckets are gone").
**Size:** small. **Risk:** low — observability-only change.

## Suggested order

1. ~~3.1 API keys — admin global view + admin revoke~~ ✅ shipped 2026-12-04
2. ~~3.5 Async jobs cheap polling~~ ✅ shipped 2026-12-04
3. ~~3.8 Master key rotation automation/runbook~~ ✅ shipped 2026-12-04
4. ~~3.7 Per-user counters + decay~~ ✅ shipped 2026-12-04
5. ~~3.9 Per-user eviction policy~~ ✅ shipped 2026-12-04
6. ~~3.3 Audit log file destination~~ ✅ shipped 2026-12-04
7. ~~3.2 Rate limiting / lockout~~ ✅ shipped 2026-12-04
8. **3.4 Persistent async job storage** — design pass done (2026-12-04):
   `docs/plans/persistent-async-jobs-plan.md`; pending approval.
9. **3.6 Async streaming** — design pass done (2026-12-04):
   `docs/plans/async-streaming-plan.md`; pending approval.

Both are gated on their design passes, now written. Nothing ships until the
design is approved; implementation starts only after explicit approval.
Everything else is small to medium.

## Conventions for phase 3

- Same discipline as phases 1/2: grounded in current code, concrete
  signatures, acceptance tests, definition of done, no regressions to the
  existing suites.
- Keep the phase-1/2 plans as the source of truth for shipped behavior;
  this plan tracks only what is *not* shipped.
- When an item is done, mark it here **and** in its source plan (see the
  pointers below).
