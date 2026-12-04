# Per-user tracking — detailed implementation plan

Status: **implemented (2026-11-29)**. Companion design notes:
`docs/per-user-tracking-plan.md`. Line numbers referenced against `src/` are
indicative as of 2026-11-29; verify before editing.

**Route adjustment:** the plan originally specified `GET /dashboard/api/users`
for per-user usage. That endpoint is now owned by local-mode user
management (`GET /dashboard/api/users`, admin-only). Per-user usage lives at
**`GET /dashboard/api/usage/users`** (admin-only) instead — route naming
stays coherent with the `/dashboard/api/usage` family.

## 1. Goal

Attribute every queued inference request to a caller identity, and expose
per-user usage on the dashboard (admin-only). Anonymous callers are recorded
in a visibly-labelled bucket, never merged into a real user.

Scope A (identity plumbing + dashboard) is this plan. Option B (per-user API
keys for unauthenticated clients) is deliberately **out of scope** here — see
`docs/plans/api-keys-plan.md`. This plan ships a deployable, tested Scope A.

## 2. Non-goals

- Per-user API keys / `Authorization: Bearer` attribution (api-keys plan).
- Per-user rate limiting, quotas, billing.
- Persistence of per-user stats (keep in-memory lifetime, documented).
- Changes to `/v1/*` routing or auth behavior beyond attribution.

## 3. Current state (verified against the tree)

- `src/proxy.rs::queued_inference` (line ~142): parses `model`, selects
  backend, builds `Job` (from `src/queue.rs`), registers a `PendingJob`
  (`src/state.rs`), pushes onto the queue, then `respond.wait().await`.
  No identity is resolved anywhere on the `/v1/*` path.
- `src/state.rs::Metrics` (line ~36): aggregate counters +
  `per_model_tokens: Mutex<HashMap<(String, String), TokenTotals>>`.
  `record_tokens` (line ~60) and `token_snapshot` (line ~85).
- `src/state.rs::PendingJob` (line ~18): `{backend, model, enqueued_at,
  deadline, respond, queue}` — no caller.
- `src/queue.rs::Job` (line ~150): `{id, method, path, model, backend,
  headers, body, deadline, enqueued_at, respond}` — no caller.
- `src/queue.rs::StreamingBody` (line ~577): owns permits and calls
  `record_tokens(&queue.backend, &queue.name, prompt, completion)` in
  `Drop` (line ~631).
- `src/oidc.rs::session_for_request` (line ~510): resolves a valid session
  from `Paddock-Session` style cookie (check the exact cookie name; it is
  module-private in `oidc.rs`) → `Option<(String, Session)>` where
  `Session { subject, email, name, role, expires_at }`.
- `src/oidc.rs::SessionStore`: in-memory, bounded to `MAX_SESSIONS`.
- `src/dashboard.rs`: `usage` handler (line ~370) builds the global usage
  JSON; `jobs` handler (line ~330) lists waiting jobs; `cancel_job`
  (line ~349) mutates. These are the integration points.
- `src/auth.rs::Role`: `Viewer | Operator | Admin`; `can_mutate()` is
  operator+. `authenticated_role` returns `Admin` for the break-glass token
  and for unauthenticated deployments.

## 4. Design decisions (resolved)

| Question | Decision |
| --- | --- |
| Admin vs operator visibility for per-user stats | **Admin+ only** (sensitive: reveals which users hit which models). |
| Break-glass attribution | Dedicated bucket label `"break-glass"`, never merged into `anonymous` or a real user. |
| Anonymous bucket naming | `"anonymous"`, rendered first with a visible marker. |
| Identity struct | `CallerIdentity { subject: String, email: Option<String> }` with the constant anonymous subject `"anonymous"`. |
| Per-user stats persistence | **In-memory only** (same lifetime as sessions); documented. |

## 5. Implementation

### 5.1 `CallerIdentity` (new, in `src/state.rs`)

```rust
/// How the proxy attributed an inference request to a caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerIdentity {
    /// Stable subject: OIDC subject, or the sentinel "anonymous" / "break-glass".
    pub subject: String,
    /// Email for admin-visible display; None for anonymous/unattributed.
    pub email: Option<String>,
}

pub const ANONYMOUS_SUBJECT: &str = "anonymous";
pub const BREAK_GLASS_SUBJECT: &str = "break-glass";

impl CallerIdentity {
    pub fn anonymous() -> Self { Self { subject: ANONYMOUS_SUBJECT.into(), email: None } }
    pub fn break_glass() -> Self { Self { subject: BREAK_GLASS_SUBJECT.into(), email: None } }
    pub fn from_session(s: &Session) -> Self {
        Self { subject: s.subject.clone(), email: s.email.clone() }
    }
    pub fn is_anonymous(&self) -> bool {
        self.subject == ANONYMOUS_SUBJECT || self.subject == BREAK_GLASS_SUBJECT
    }
}
```

Exact `Session` import path is `crate::oidc::Session`; make the field access
work with the `#[allow(dead_code)]` annotations (or remove them if we now
use subject/email).

### 5.2 Identity resolution (new helper in `src/proxy.rs`)

```rust
pub(crate) fn resolve_caller(state: &AppState, headers: &HeaderMap) -> CallerIdentity
```

Order, in `queued_inference`, immediately after backend selection and before
`requests_total` is incremented:

1. If `session_for_request(state, headers)` returns `Some((_, session))` →
   `CallerIdentity::from_session(&session)`. Both auth paths resolve here
   (OIDC sessions and local-password sessions — the session carries `via`
   for audit/logging only); subject = OIDC subject or local username.
2. Else if a valid shared break-glass token is presented (cookie or bearer,
   same check as `authenticated_role`) → `CallerIdentity::break_glass()`.
3. Else → `CallerIdentity::anonymous()`.

Note: do NOT grant identity from `PADDOCK_DASHBOARD_TOKEN` even when the
dashboard token is used; a shared credential is not an identity.
Confirmed (2026-11-29): the OIDC session cookie is path-scoped to
`/dashboard` (src/oidc.rs line ~522), so `/v1/*` requests would not carry
it and browser callers would always be attributed `anonymous`.
**Decision (2026-11-29): extend the session cookie to `Path=/`** in
`session_cookie` (and the matching clear-cookie line) so dashboard users
are attributed on the inference path. The cookie is already `HttpOnly` +
`SameSite=Lax`; the widened scope is the same trust model as before, and
the token never widens to a bearer credential on any non-dashboard path.
Cookie-loss after a restart remains the honest anonymous answer either way.

### 5.3 Threading through the job (`src/queue.rs`)

- `Job` gains `pub user: CallerIdentity` (derive/clone through).
- `streaming_body::new` gains `user: CallerIdentity` (or reuse `queue`'s
  metadata); `StreamingBody::drop` calls
  `self.metrics.record_tokens(&queue.backend, &queue.name, prompt, completion, self.user.subject.as_str())`.
- Update the `test_job()` helper in `src/queue.rs` tests to construct the
  field.

### 5.4 PendingJob (`src/state.rs`)

- `PendingJob` gains `pub user: CallerIdentity`.
- `register_pending` / `PendingJob` construction site in `proxy.rs` carries
  the identity.
- `pending_jobs()` already clones; no signature change beyond the field.

### 5.5 Per-user metrics store (`src/state.rs::Metrics`)

```rust
/// Per-user token/request totals, bounded like per_model_tokens.
per_user_tokens: Mutex<HashMap<String, UserTotals>>,

#[derive(Debug, Clone, Default)]
pub struct UserTotals {
    pub email: Option<String>,
    pub requests: u64,
    pub queued: u64,
    pub rejected: u64,
    pub timeouts: u64,
    pub upstream_errors: u64,
    pub prompt: u64,
    pub completion: u64,
}
```

- `record_tokens` gains the fifth argument `user: &str` (subject). Increment
  both the existing global atomics and the per-user bucket. Eviction: if the
  map is full, evict the bucket with the lowest `requests` (same strategy as
  `per_model_tokens`).
- New `record_event(&mut per-user bucket, Event::{Requested, Queued, Rejected, Timeout, UpstreamError}, subject, email)` helper — do not duplicate increment logic across the call sites.
- `token_snapshot` stays unchanged (global). Add `users_snapshot()`:
  returns `Vec<(String, UserTotals)>` sorted by `requests` desc, with
  `anonymous`/`break-glass` pinned to the top (visible label).
- `record_tokens` call site in `StreamingBody::drop` is already centralized;
  `queued_inference` increments `requests`/`queued`/`rejected` inline at
  the three rejection points — replace those with the helper.

### 5.6 Dashboard — `/dashboard/api/usage/users` (`src/dashboard.rs`)

New route (registered in `src/lib.rs` in the dashboard router, **not** the
base router):

```rust
// src/lib.rs (dashboard router, inside require_dashboard_auth):
.route("/dashboard/api/usage/users", get(dashboard::users_usage))
```

- Handler: admin-only check — `state.authenticated_role(headers)` must be
  `Admin`; otherwise `403` JSON. (Reuse the existing `authenticated_role`
  + middleware pattern; do not add a new middleware.)
- Response:

```json
{
  "users": [
    { "subject": "anonymous", "email": null, "kind": "anonymous",
      "requests": 12, "queued": 11, "rejected": 1, "timeouts": 0,
      "upstream_errors": 0, "prompt": 3400, "completion": 1200,
      "waiting_jobs": 2, "cancellations": 0 }
  ]
}
```

- `waiting_jobs` per user: computed live from `state.pending_jobs()`.
- `cancellations`: per-user cancellation count — see 5.7.
- ~~idle/last_seen hints~~ ✅ shipped 2026-12-04 — `last_active_at` per row
  + dashboard `last seen` pill (no eviction; decay remains an explicit product
  decision).

### 5.7 Cancellation audit tagging

`cancel_job` (`src/dashboard.rs`): after a successful cancellation, log
`who cancelled what`:

```rust
let who = state.authenticated_role(headers) ... // subject if OIDC session
tracing::info!(subject = %who_subject, job_id = id, "job cancelled");
```

- For OIDC sessions: `session.subject`. For break-glass: `"break-glass"`.
- Add a per-user `cancellations` counter in the per-user store — increment
  on successful cancel with the cancelling admin's subject (break-glass →
  `break-glass` bucket).
- Also record the cancelled job's *owner* user? The dashboard cancellation is
  an operator action; per-user tracking wants "cancellations attributed to
  that user" — the spec says "cancellations attributed". Implement as
  attributing the cancellation to the **operator** who cancelled (audit
  trail), and optionally also attribute the cancelled job to its owner in a
  separate `cancelled_jobs_by_user` counter. Keep scope tight: operator
  attribution only; owner-side counters deferred.

### 5.8 HTML/JS section

- `src/dashboard.rs` (HTML template) + inline JS: a "Per-user usage" table
  mirroring the existing usage table (requests, tokens, waiting), rendered
  from `/dashboard/api/users`. Only fetched/rendered for admins (the
  middleware already gates the API; the page should hide the section when
  the response is 403).

### 5.9 PendingJob count on the dashboard

`/dashboard/api/jobs` stays unchanged; only `/dashboard/api/users` adds the
per-user `waiting_jobs` column.

## 6. Files to touch (summary)

| File | Change |
| --- | --- |
| `src/state.rs` | `CallerIdentity`, `UserTotals`, per-user store, `record_event`, `users_snapshot`, `Metrics::record_tokens` signature |
| `src/queue.rs` | `Job.user`, `StreamingBody::new/drop` identity threading, `test_job` fix |
| `src/proxy.rs` | `resolve_caller`, call site in `queued_inference`, `PendingJob` construction carries identity, `record_event` at 3 rejection points |
| `src/oidc.rs` | session cookie extended to `Path=/` (decided); `subject`/`email` currently `dead_code` |
| `src/dashboard.rs` | `/dashboard/api/users` handler + table, cancellation audit log line, `users` page section |
| `src/lib.rs` | Route registration for `/dashboard/api/users` |
| `src/auth.rs` | (none expected) |
| `tests/*` | New `tests/per_user_tracking.rs` |

## 7. Tests (acceptance)

Unit (`src/state.rs`, `src/queue.rs`):

- `record_tokens` with two different callers accumulates two buckets;
  eviction at the cap evicts the stalest bucket (oldest `last_active_at`).
- `CallerIdentity::is_anonymous` true for `anonymous` and `break-glass`.
- `users_snapshot` sorts by requests desc with anonymous pinned top.

Integration (`tests/per_user_tracking.rs`):

- Valid OIDC session cookie on `POST /v1/chat/completions` → per-user bucket
  created for the session's subject; global snapshot unchanged.
- No cookie → `anonymous` bucket; break-glass token → `break-glass` bucket.
- Requests with a bogus/expired session cookie → `anonymous` (never
  crash).
- `GET /dashboard/api/usage/users` returns 403 for viewer (and 401 for
  unauthenticated when OIDC is enabled), 200 for admin, with `anonymous`
  row labelled.
- Cancel flow: operator cancels a waiting job → audit log line + per-user
  `cancellations` incremented under the operator's subject.
- No regressions: existing `tests/dashboard.rs`, `tests/proxy.rs`,
  `tests/queueing.rs`, `tests/oidc.rs` pass unchanged.

## 8. Definition of done

- All acceptance tests green; `cargo test` passes.
- `/dashboard/api/users` documented in README (admin-only, in-memory
  lifetime, anonymous label).
- Design notes updated to reflect what shipped.

## 9. Risks / open questions

- **Cookie path scope** (see 5.2): decide before the dashboard work; it
  changes where dashboard sessions resolve.
- **In-memory lifetime**: per-user buckets accumulate after logout; label
  the table "as of latest activity" in the UI; defer decay.
- ~~**Eviction order**~~ ✅ shipped 2026-12-04 — per-user eviction now drops
  the stalest bucket (oldest `last_active_at`); a busy user no longer evicts
  just for being chatty. A monotonic `evicted_buckets` counter is exposed in
  `GET /dashboard/api/usage/users` and the dashboard per-user section shows a
  hint when evictions have happened. Per-model eviction is unchanged
  (`lowest requests`).
