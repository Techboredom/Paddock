# Paddock — detailed implementation plans

These plans turn the design notes in `docs/` into actionable, phase-by-phase
implementation guides. Read the **design notes** for context; read these
plans for what to actually do.

| Plan | Covers | Source design notes |
| --- | --- | --- |
| [per-user-tracking-plan.md](per-user-tracking-plan.md) | Per-user attribution on the inference path + per-user dashboard usage | `docs/per-user-tracking-plan.md` |
| [api-keys-plan.md](api-keys-plan.md) | Per-user API keys (mint/validate/revoke, encrypted at rest) | `docs/api-keys-plan.md` |
| [async-jobs-plan.md](async-jobs-plan.md) | Async inference jobs (submit/disconnect/retrieve by token) | `docs/async-jobs-plan.md` |
| [user-model-plan.md](user-model-plan.md) | Per-route RBAC, users API, audit logging | `docs/user-model-plan.md` |
| [persistent-async-jobs-plan.md](persistent-async-jobs-plan.md) | **Design pass (2026-12-04)** — persistence for async jobs: resolved jobs only, per-job files, opt-in | `docs/plans/phase-3-plan.md` §3.4 |
| [async-streaming-plan.md](async-streaming-plan.md) | **Design pass (2026-12-04)** — streaming retrieval: opt-in at submit, body spools to disk, replay semantics | `docs/plans/phase-3-plan.md` §3.6 |

## Recommended order

1. **Per-user tracking** first — it establishes `CallerIdentity`, the
   resolution point in `queued_inference`, and the per-user metrics store.
   Everything downstream (api-keys, async jobs) threads the same identity.
2. **API keys** second — extends the same resolution point with bearer
   tokens; inherits the per-user attribution from step 1.
3. **Async jobs** third — independent feature; it reuses the same job/queue
   machinery and is unblocked once per-user tracking exists (optional but
   cleaner with it).
4. **User model / RBAC** ongoing — orthogonal; can start in parallel with
   step 1 (both touch `src/auth.rs` and the dashboard router — coordinate
   on `src/lib.rs` route registration and `src/auth.rs`).

## Decisions locked in (2026-11-29)

1. **Per-user tracking / session cookie**: the OIDC session cookie is
   extended to `Path=/` so dashboard users are attributed on the inference
   path.
2. **User model / auth paths**: both auth paths are kept. OIDC (when
   configured) is the primary identity source and the local password file is
   disabled (loudly) in that mode. The local argon2 password file is the
   fallback for deployments without an OIDC provider — **opt-in**: it is
   active only when `PADDOCK_USERS_FILE` is set (unset = local mode
   disabled, no silent default). Both paths work for the dashboard **and**
   the inference path. User management happens **in the app only**
   (admin-only `/dashboard/api/users*` routes + UI) — no CLI. Local mode
   includes a one-time setup page (first admin), full in-app user
   management (create/change-role/delete, admin-only), and file
   persistence. OIDC mode is read-only in the app (active sessions); real
   user management happens in the provider.

## Conventions for all plans

- Plans are grounded in the code as of 2026-11-29; verify line numbers and
  signatures before editing — do not trust them blindly.
- Each plan lists: current state (verified), resolved decisions, an
  implementation section with concrete signatures/fields, the exact files to
  touch, an acceptance-test matrix, and definition-of-done.
- Nothing in these plans ships without its tests green and no regressions
  to the existing suites (`tests/dashboard.rs`, `tests/proxy.rs`,
  `tests/queueing.rs`, `tests/oidc.rs`, `tests/dashboard_auth.rs`,
  `tests/backends.rs`).
