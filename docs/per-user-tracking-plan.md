# Per-user tracking — design notes

Status: **implemented (2026-11-29)**. **Decision (2026-11-29):** the OIDC session cookie is extended to `Path=/`
so dashboard users are attributed on the inference path; both auth paths
(OIDC and local password) resolve for attribution — subject = OIDC subject
or local username. See `docs/plans/per-user-tracking-plan.md`. This plan covers **Scope B** from the 2026-11-29
scoping conversation: per-user inference/usage attribution on the proxy path,
surfaced in the dashboard. Scope A (who is signed in; who cancelled what) is a
cheap subset that rides on the same identity plumbing.

It builds on, but does not replace, the user-model plan
(`docs/user-model-plan.md`). The OIDC auth backend (`src/oidc.rs`) is already
implemented and mints in-memory sessions carrying
`{subject, email, name, role, expires_at}`.

## Baseline (today)

- `Metrics` (`src/state.rs`) is aggregate-only: `requests_total`, `queued_total`,
  `rejected_total`, `queue_timeouts_total`, `upstream_errors_total`, `active`,
  global `prompt/completion_tokens_total`, and per-`(backend, model)` token
  buckets (`per_model_tokens`, bounded to `MAX_MODEL_QUEUES` with oldest-first
  eviction).
- `PendingJob` (`src/state.rs`) is what the dashboard lists/cancels:
  `{backend, model, enqueued_at, deadline, respond, queue}` — no caller.
- `Job` (`src/queue.rs`) is the dispatcher's work item:
  `{id, method, path, model, backend, headers, body, deadline, enqueued_at, respond}` —
  no caller either.
- `StreamingBody` (`src/queue.rs`) owns the concurrency permits and the
  token-usage accounting (`Drop` → `record_tokens(backend, model, prompt, completion)`).
- The `/v1/*` inference path (`src/proxy.rs::queued_inference`) is
  unauthenticated: no session, no bearer, nothing. The `session_for_request`
  helper (`src/oidc.rs`) exists and is used only by `/dashboard/*` middleware.
- Dashboard API (`src/dashboard.rs`) exposes global totals, per-queue stats,
  waiting jobs, and per-(backend, model) token usage. Dashboard is
  viewer/operator/admin gated; the mutating route (`DELETE /dashboard/api/jobs/{id}`)
  also requires `operator+`.

## Goals

1. Every inference request is attributed to a caller identity, so the dashboard
   can report per-user **usage** (requests, tokens, queue waits, cancellations
   attributed to that user).
2. The attribution must be honest about what is *not* identifiable —
   anonymous/API-key-less callers must not be silently merged into a real
   user's bucket.
3. Per-user data is admin-only on the dashboard (viewer role must not see
   other users' usage).

Non-goals (out of scope): per-user rate-limiting, per-user quotas, billing,
persistent storage of per-user stats (sessions already die on restart),
per-user dashboard login (already exists via OIDC).

## Caller identity (the hard part)

The inference path has no authenticated caller today. Options, in increasing weight:

### Option A — session-cookie attribution (proposed for phase 1)

In `queued_inference`, if the request carries a valid OIDC session cookie,
resolve it with `session_for_request` and record the caller's `subject` (and
`email` for admin-visible display). If no valid session: the caller is
**anonymous** — record under a dedicated, visibly-marked bucket (e.g.
`"anonymous"`, never merged into a real user's bucket).

- Pros: reuses existing code; no new config surface; browser callers
  (the common case for the dashboard and dashboard-driven tools) are tracked.
- Cons: API/agent clients using the proxy without a cookie get `"anonymous"` —
  exactly today's behaviour for them, but now *visible* instead of silent.
- The break-glass shared token (`PADDOCK_DASHBOARD_TOKEN`) carries no identity:
  treat requests bearing it as anonymous (or as `"break-glass"` — see Open
  questions), never as a named user.

### Option B — per-user API keys (phase 2, recommended)

New config surface `PADDOCK_API_KEYS` (or a new `users.json` user store from
`docs/user-model-plan.md`, phase 3+): each API key maps to an identity
`{subject, email}`. `Authorization: Bearer <key>` on `/v1/*` resolves the
caller. Keys are shown once at creation, argon2/HMAC-hashed at rest,
revocable.

- Pros: real attribution for API/agent callers (the actual use case for the
  proxy); pairs with the user-model plan's per-user API tokens.
- Cons: big scope — new file/config schema, hashing, revocation, bootstrap
  flow, docs, tests.

**Recommendation:** phase 1 = Option A only. Phase 2 = Option B behind the
user-model plan. Do NOT try to do both in one phase.

## Identity flow

```
POST /v1/chat/completions
   │
   ▼
queued_inference()
   │  resolve caller:
   │    1. valid OIDC session cookie → (subject, email)   [Option A]
   │    2. Authorization: Bearer <api-key> → identity     [Option B, phase 2]
   │    3. otherwise → ("anonymous", None)
   ▼
Job { user: CallerIdentity }   ← carried end-to-end
   │
   ▼
dispatcher ──▶ forward() ──▶ StreamingBody::new(..., user)
   │                                │
   │                                ▼ (Drop)
   │                       metrics.record_tokens(backend, model, prompt, completion, user)
   ▼
PendingJob { user: CallerIdentity }  ← registered alongside the job
```

`CallerIdentity { subject: String, email: Option<String> }` (a tiny struct).
Anonymous callers use `subject == "anonymous"` and `email == None`.

One wrinkle: OIDC sessions are **in-memory** and die on restart, so a browser
compact cookie sent to the proxy can stop resolving after a restart. That is
correct (the cookie is a dashboard session), and is why anonymous attribution
must exist and be visibly marked — it is the honest answer for cookie-loss
and for API clients alike.

## Tracked metrics per user

Mirror the existing `TokenTotals` pattern (`src/state.rs`) with one store
keyed by `(user_subject)`, bounded to the same `MAX_MODEL_QUEUES` cap with
oldest-first eviction:

| Metric | Source |
| --- | --- |
| requests | `requests_total` — incremented in `queued_inference` (already exists) |
| queued | `queued_total` — exists |
| rejected | `rejected_total` — exists |
| queue-timeouts | `queue_timeouts_total` — exists |
| upstream-errors | `upstream_errors_total` — exists |
| prompt/completion tokens | `record_tokens` (now per-user) — exists |
| waiting jobs (live) | dashboard-visible `PendingJob` count, tagged with the user |
| cancellations attributed | `DELETE /dashboard/api/jobs/{id}` — tag with the admin's subject |

Also record `waiting` live count per user (jobs in queue attributed to that
caller) — it's the most useful operational signal, and it already has a
per-model owner (`PendingJob`); it just needs the user tag.

## API surface growth

- `GET /dashboard/api/users` (admin+) → `{ users: [ {subject, email, role,
  requests, prompt, completion, total, waiting_jobs, cancellations} ] }`
  — never exposes hashes or sessions; sorted by requests desc, capped at
  the same `MAX_MODEL_QUEUES` bucket cap, with an `"anonymous"` row clearly
  labelled.
- `GET /dashboard/api/usage` — **unchanged** (kept as global totals). A new
  section on the dashboard shows per-user table under it.
- No route changes to `/v1/*` (out of scope for attribution); the proxy path
  stays unauthenticated in this phase.

Role enforcement: per-user stats are **admin+ only** (viewer must not see
other users' usage). The middleware gets a new `admin_only` check for this
route — extend the existing `Role` enum check, not a new middleware.

## Files to touch (approx.)

- `src/state.rs` — `CallerIdentity` struct; `PerUserMetrics` store inside
  `Metrics`; `record_tokens` signature gains `identity: &CallerIdentity`;
  `token_snapshot` gains a per-user variant; `PendingJob` gains `user:
  CallerIdentity`; `pending_jobs`/`has_pending` carry it.
- `src/queue.rs` — `Job` gains `user: CallerIdentity`; `StreamingBody::new`
  gains the identity; `Drop` passes it to `record_tokens`.
- `src/proxy.rs` — `queued_inference` resolves the caller (session cookie;
  `Authorization: Bearer <shared-token>` → `anonymous` label, never a real
  user); `register_pending`/`PendingJob` construction carries it.
- `src/dashboard.rs` — `/dashboard/api/users` handler; HTML/JSC section
  (per-user table mirroring the existing usage table); cancellation audit log
  entry tagged with the admin's subject.
- `src/auth.rs` — add an `admin_only` route check (or reuse `can_mutate`
  semantics for read-only GET; decide admin+ vs operator+ and document).
- `src/oidc.rs` — **no changes expected**; session resolution is reused as-is.
- Tests — see Testing notes below.

## Phases

1. **Identity plumbing + global-only tracking** — resolve caller in
   `queued_inference`; thread it through `Job`, `PendingJob`,
   `StreamingBody`, `record_tokens`, `TokenTotals`; unit tests for
   identity resolution and the per-user store. No dashboard changes yet.
2. **Dashboard** — `/dashboard/api/users` (admin-only) + table + cards;
   cancellation audit tagged with the cancelling admin; tests.
3. **(Optional, later) Option B** — per-user API keys for unauthenticated
   clients; documented as the long-term answer.

## Testing notes

- Identity resolution: valid cookie → `{subject, email}`; invalid/expired
  cookie → `anonymous`; no cookie → `anonymous`; shared-token path →
  `anonymous` (never a named user).
- Per-user store: bucket creation, eviction when full, eviction of the
  least-recently-used/idle bucket, thread-safety (parallel `record_tokens`
  with different users).
- Attribution end-to-end: a queued request in the test harness recorded under
  the resolved user; global `token_snapshot` unchanged; `/dashboard/api/users`
  shape, admin-only 403/401, `anonymous` row visible.
- Cancellation audit: cancelling a waiting job logs/attributes the admin's
  subject; unattributable cancels (break-glass) logged as `anonymous`.
- No regressions: existing tests (`tests/dashboard.rs`, `tests/queueing.rs`,
  `tests/proxy.rs`) still pass unchanged.

## Open questions (decisions to make in implementation)

- **Admin vs operator visibility**: admin+ only, or operator+? Recommend
  **admin+** — per-user usage is sensitive (it reveals which users hit which
  models); operators see global usage, admins see the breakdown.
- **Break-glass attribution**: keep anonymous, or label it
  `"break-glass"` distinctly? Recommend a distinct label — it's a different
  identity (shared credential, no real person) and should not hide in
  `anonymous`.
- **Email exposure**: admin-only by default; viewer role never sees emails
  or per-user data. Confirm.
- **Anonymous bucket naming**: `"anonymous"` vs `"unattributed"`. Pick one,
  keep it out of the "named user" sort range, render it first with a marker.
- **Retention**: sessions are in-memory and die on restart; per-user stats
  should follow the same lifetime (no persistence). State this in the docs.
- **Option B trigger**: when per-user API keys should replace the anonymous
  bucket as the default for API clients — this plan does not decide; it only
  documents the path.

## Threat model / notes

- Per-user data reveals which user used which model at what times — treat it
  as a privileged view, not as a public metric. Keep it out of the public
  `/metrics` endpoint (which already exposes only aggregate counters).
- Sessions are in-memory and short-lived (TTL from OIDC config), so per-user
  buckets can accumulate stale usage after a user logs out. That is expected
  and should be labelled ("as of N minutes ago"), not silently kept.
- Anonymous attribution must never be merged with a real user: a shared token
  or cookie-loss must produce its own visible bucket.
