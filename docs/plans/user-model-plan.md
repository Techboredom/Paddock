# User model with multiple roles — detailed implementation plan

Status: **implementation-ready plan** (RBAC table [§5] and OIDC sessions view [§6.3] **implemented (2026-12-04)**). Companion design notes:
`docs/user-model-plan.md`. OIDC is already implemented — this plan covers
what is left. Per-user API tokens for the inference path are covered in
`docs/plans/api-keys-plan.md` and are **not** re-planned here; cross-reference
only.

## 1. Goal

Named, individually-authenticated users with multiple roles enforced
per-route (default-deny), plus auditability. Two identity paths coexist
(OIDC when configured; a local argon2 password file when it is not), and
**both paths work for both surfaces**: the dashboard/app and the inference
path. User management happens **in the app only** (dashboard routes + UI) —
there is no CLI.

## 2. Non-goals

Multi-node HA, per-model permissions, MFA, persistent multi-node sync of
the user store. Per-user API tokens on the inference path (api-keys plan).

## 3. Current state (verified)

- `src/oidc.rs`: full OIDC authorization-code + PKCE flow; in-memory
  `SessionStore` (`MAX_SESSIONS` bounded); role mapping from userinfo
  groups: `paddock-admin` → `admin`, `paddock-operator` → `operator`, else
  `viewer` (check `role_for_groups`). Sessions: `{subject, email, name, role, expires_at}`.
- `src/auth.rs`: `Role {Viewer, Operator, Admin}`; `can_mutate()` =
  operator+; `authenticated_role` (shared-token → Admin; OIDC session →
  mapped role; unauthenticated deployments → Admin); `require_dashboard_auth`
  middleware; login/logout/login-form flow.
- `src/lib.rs`: dashboard router guarded by `require_dashboard_auth`;
  routes: `/dashboard`, `/dashboard/api/queues`, `/dashboard/api/jobs`,
  `/dashboard/api/jobs/{id}` (DELETE), `/dashboard/api/usage`.
- The middleware enforces authentication, but **route-level RBAC is not
  enforced granularly** — `DELETE /dashboard/api/jobs/{id}` requires
  operator+ (`can_mutate`), but the other routes (`/dashboard`, queues, jobs,
  usage) are viewer+ in practice and there is no per-route role check.
- `src/auth.rs` also handles the legacy shared token as a break-glass
  Admin path.
- No user file, no user-management UI, no audit log, no in-DB roles.

## 4. Scope decision (explicit)

Two layers of users coexist:

1. **Identity** — what OIDC already does: named users, roles from groups,
   in-memory sessions. ✅ mostly done.
2. **RBAC + administration** — what's missing: per-route role enforcement,
   user listing/management routes, audit logging, and the RBAC table.

Both auth paths are kept, decided explicitly:

- **OIDC (when `PADDOCK_OIDC_*` is configured)** is the identity source of
  truth: named users, roles from groups, in-memory sessions, and the real
  user management (create/disable/role changes happen in the provider).
  The app surfaces active sessions (admin-only, read-only). The local
  password file is **disabled** in this mode, loudly: if
  `PADDOCK_USERS_FILE` is set alongside OIDC, startup logs a warning, the
  file is never loaded or served, and the dashboard shows an
  "OIDC-only" indicator. This is the normal/production mode.
- **Local password file (when OIDC is NOT configured)** is the fallback
  identity path for deployments without an OIDC provider: argon2id-hashed
  users in a JSON file, plus a one-time setup page that creates the first
  admin. Local users are real users — they work for both surfaces:
  the dashboard (browser) **and** the inference path (attribution and API
  keys behave identically to OIDC sessions, with subject = username).
  User management for local mode is done in the app, via the
  admin-only `/dashboard/api/users*` routes and their UI — there is no
  CLI. Local mode is never silently active — every login, every user
  write, and every startup in this mode is logged.
- **OIDC mode**: OIDC is the source of truth for who exists. The app shows
  active sessions (admin-only, read-only); real user management (create,
  disable, role change) happens in the provider. There is no app-mediated
  user-management of OIDC users.

The shared `PADDOCK_DASHBOARD_TOKEN` remains a documented break-glass escape
hatch (Admin role), independent of either path.

## 5. The RBAC table (resolved)

| Route | Methods | Role |
| --- | --- | --- |
| `/dashboard/login` | GET/POST | public (password login in local mode; OIDC redirect in OIDC mode) |
| `/dashboard/setup` | GET/POST | public, **local mode only**, and only while the users file is empty/missing |
| `/dashboard`, `/dashboard/logout` | GET/POST | any authenticated user |
| `/dashboard/api/queues` | GET | viewer+ |
| `/dashboard/api/jobs` | GET | viewer+ |
| `/dashboard/api/usage` | GET | viewer+ |
| `/dashboard/api/users` | GET (local mode: all; OIDC mode: active sessions, read-only) | **admin+** |
| `/dashboard/api/users` | POST (create) | **admin+**, local mode only |
| `/dashboard/api/users/{id}` | PATCH (change role) | **admin+**, local mode only |
| `/dashboard/api/users/{id}` | DELETE (remove) | **admin+**, local mode only |
| `/dashboard/api/jobs/{id}` | DELETE | operator+ (already enforced) |

Default response for a missing capability: `403 Forbidden` JSON (not 401 —
action denied ≠ unauthenticated).

## 6. Implementation

### 6.1 Per-route role enforcement

In `src/auth.rs`, extend the middleware. Middleware receives the request,
identifies the route (path + method), and resolves the required role:

```rust
fn required_role(path: &str, method: &Method) -> Role  // table above, default = Admin
```

- Default when no route matches: `Admin` (default-deny).
- For `/dashboard/api/users`: `Admin`.
- The middleware compares the resolved role to the required role; on
  insufficient capability → `403 {"error":"insufficient role"}`.
- The existing `require_dashboard_auth` already resolves `authenticated_role`;
  extend it rather than adding a new middleware. Keep it in `src/auth.rs`.
- `/dashboard/api/users` itself: use `admin` enforcement only (viewer must
  never see a list of users or other users' data).

### 6.2 Identity source for audit

`authenticated_role` returns `Role` today. Extend with an `AuthContext`:

```rust
pub(crate) struct AuthContext {
    pub role: Role,
    pub subject: Option<String>,   // OIDC subject, None for shared-token/unauthenticated
    pub email: Option<String>,
    pub via: AuthVia,              // Oidc / LocalPassword / BreakGlassToken / Unauthenticated
}

pub(crate) enum AuthVia { Oidc, LocalPassword, BreakGlassToken, Unauthenticated }

// Sessions carry their `via` (Oidc | LocalPassword). Both resolve on
// the inference path — the `via` only matters for audit logging and for
// distinguishing management surfaces; attribution treats both equally.
```

- `require_dashboard_auth` uses it to gate routes.
- Dashboard handlers that mutate (cancel, etc.) receive it via the
  middleware's request extension or via a new parameter — decide:
  prefer `AuthenticatedRequest` extension pattern in axum (`Request` →
  middleware sets `Extensions` with `AuthContext`; handlers extract it).
- Audit log entries: `tracing::info!(subject=..., role=..., path=..., method=..., outcome=...)`.

### 6.3 Users API (admin+) — **implemented (2026-12-04)**

`GET /dashboard/api/users` (implemented): local mode returns `{"users": [...], "mode": "local"}` with `{id, role, created_at, active_sessions}`; OIDC mode returns `{"users": [...], "mode": "oidc"}` with the read-only active-session view `{id: subject, email, name, role, expires_in_secs, via: "oidc"}`. Neither mode exposes hashes or tokens. Sorted by role rank (admin first).

The detailed sketch below is the original design:

`GET /dashboard/api/users`:

```json
{
  "users": [
    { "subject": "alice", "email": "alice@example.com", "role": "admin",
      "auth_via": "oidc", "active_sessions": 1 }
  ]
}
```

- **OIDC mode**: active OIDC sessions (in-memory `SessionStore` snapshot),
  read-only. Real management lives in the provider.
- **Local mode**: active sessions plus the file's known users (with roles);
  also the admin management surface — see 6.3a.
- `active_sessions` is the live count of that user's sessions.
- Sorted by role (admin first) then email. Never exposes hashes.
- The viewer-visible dashboard page hides this section unless admin.

### 6.3a User management (local mode, admin+)

`POST /dashboard/api/users` — create user `{id, role, password}`:
- Validates the id (non-empty, ≤ 64 chars, `[a-z0-9._-]`), role, and
  password (min 12 chars); rejects existing ids with 409.
- Hashes with argon2id (per-user salt), writes the file (atomic, 0600).
- Logs the action with the admin's subject. Returns the record (never the
  hash/password).

`PATCH /dashboard/api/users/{id}` — change role:
- `{role}`. Admin cannot demote themselves in the last-admin case (400).
- Atomic rewrite; audit log entry.

`DELETE /dashboard/api/users/{id}` — remove user:
- Deletes the user, invalidates their sessions, audit log entry.
- The last admin cannot be deleted (400).

**All endpoints are browser-facing**: same-origin dashboard, admin-only,
no CLI. The dashboard's user-management UI (per-user card + admin table
with create/edit/delete) drives these routes; there is no admin CLI.

### 6.4 Audit log — **shipped 2026-12-04** (file sink)

- Structured logs (`tracing`) on every mutating dashboard action:
  cancel (existing handler), user create/role/delete, key mint/revoke,
  setup, login success/failure.
- Dedicated file sink, opt-in: `PADDOCK_AUDIT_FILE` (JSON lines, mode 0600,
  rotated to `<file>.1` at `PADDOCK_AUDIT_MAX_BYTES`, default 5 MiB).
  Stdout stays the default; the file is an additional opt-in, not a
  replacement. See `docs/plans/phase-3-plan.md` §3.3.
- Mutations in this plan: `DELETE /dashboard/api/jobs/{id}` — actor/via/
  target included in both stdout and the audit file.

### 6.5 Setup page / bootstrap

- **Local mode only**: `/dashboard/setup` serves a one-time page that
  creates the first admin user (argon2id hashed) when the users file is
  missing/empty. After the first user is created, the page is disabled
  (returns 404) and the setup state is persisted in the file itself
  (`version: 1` with a non-empty user list).
- **OIDC mode**: the setup page is never served; bootstrap is the provider's
  `paddock-admin` group assignment. If `PADDOCK_USERS_FILE` is set in this
  mode, startup logs a warning, the file is never read, and the page is
  never served.
- Shared `PADDOCK_DASHBOARD_TOKEN` remains a break-glass escape hatch
  (unchanged, documented, Admin role), independent of either path.
- Bootstrap is the setup page; all subsequent user management happens in
  the app (6.3a). There is no CLI.

### 6.5a Local-mode spec (fallback path)

- **File**: `PADDOCK_USERS_FILE` (opt-in — unset means local mode is
  disabled, never a silent default; recommended production path
  `/var/lib/paddock/users.json`), mode `0600`, written only by the setup
  page and the admin routes. Schema:

  ```json
  { "version": 1, "users": [ { "id": "alice", "role": "admin",
    "password_hash": "argon2id$v=19$m=65536,t=3,p=4$...",
    "created_at": "...", "created_by": "alice" } ] }
  ```

- **Hashing**: argon2id (`argon2` crate), per-user salt, never stored or
  logged in plaintext. Over-long/weak passwords rejected (min 12 chars).
- **Login**: `POST /dashboard/login` (existing flow) verifies the password
  against the file, mints an in-memory **browser-only** session (same
  `SessionStore` as OIDC, with `subject = username`, `email = None`,
  `role` from the file, `via = LocalPassword`), sets the `HttpOnly;
  SameSite=Lax` cookie (Path=/). Logout deletes the session. Idle expiry
  from a configurable TTL (default 8h, mirrors OIDC). Local login is
  restricted to the dashboard path — serving it anywhere else is a bug.
- **Atomic writes**: write `*.tmp`, fsync, rename; mode `0600`.
- **Conflict behavior (OIDC enabled)**: `PADDOCK_USERS_FILE` set → loud
  startup warning, file never read or served; `/dashboard/setup` never
  served; local login form never served. The file is preserved on disk
  untouched (no users deleted, nothing rewritten).
- **Corrupt file** (in local mode): fail fast at startup with a clear
  error — never silently drop users.

### 6.6 Login rate limiting / lockout — **shipped 2026-12-04**

- In-process per-client-IP limiter: 5 failed logins in 60s → 60s lockout on
  `/dashboard/login` and `/dashboard/setup` (429 + Retry-After; HTML message
  in the page); 30 requests/min cap on `POST /v1/jobs` and
  `/dashboard/auth/login`. Success resets the failure counter.
  See `docs/plans/phase-3-plan.md` §3.2.

## 7. Files to touch (summary)

| File | Change |
| --- | --- |
| `src/auth.rs` | `AuthContext` + `AuthVia`; `required_role` table; middleware extension; audit log on mutations |
| `src/lib.rs` | Route registration for `/dashboard/api/users` |
| `src/dashboard.rs` | `/dashboard/api/users` handler; cancellation audit log line; users section (admin-only) in page |
| `src/oidc.rs` | (maybe) session snapshot accessor for `/dashboard/api/users` |
| `src/state.rs` | (maybe) expose session snapshot helper |
| `src/users.rs` | **new** (local mode only): file schema, argon2id hashing, load/save, atomic writes, mode 0600 |
| `src/dashboard.rs` | user-management UI (admin card + create/edit/delete forms) driving 6.3a routes |
| `config.rs` | `PADDOCK_USERS_FILE` (optional, local mode) + OIDC-mode conflict warning |
| `tests/rbac.rs` | new test file covering the role table |
| `README.md` | RBAC table + audit note |

## 8. Tests (acceptance)

- Role enforcement: viewer blocked from `/dashboard/api/users` (403); admin allowed. viewer allowed on queues/jobs/usage.
- `DELETE /dashboard/api/jobs/{id}`: viewer → 403; operator → allowed.
- Audit log: cancel by an OIDC admin logs `subject=<subject> role=admin via=oidc`; cancel by a local-password admin logs `via=local-password`; cancel by break-glass token logs `via=break-glass`.
- Local mode: password login round-trip (correct → session, wrong → 401, file mode 0600); setup page creates first admin, then is disabled; user management round-trip (create → visible, role change → effective, delete → sessions invalidated; last admin cannot be deleted); OIDC-enabled-with-users-file → startup warning + file ignored.
- No regressions: `tests/dashboard_auth.rs`, `tests/oidc.rs`, `tests/dashboard.rs` pass unchanged.
- `/dashboard/api/users` returns the current session list, never hashes/tokens.

## 9. Definition of done

- All acceptance tests green; `cargo test` passes.
- README documents the RBAC table, the two-auth-path decision (OIDC
  primary; local password file as fallback, disabled-with-warning when
  OIDC is enabled), the in-app-only management rule (no CLI), and both
  surfaces supporting both auth paths.
- Design notes updated: the password file / setup page are scoped to local
  mode with the conflict behavior documented (loud warning, file ignored).

## 10. Risks / open questions

- **Default-deny on unmatched routes**: verify no dashboard route is
  accidentally exposed at `Admin` (i.e. break the existing middleware).
- **Sessions die on restart**: `/dashboard/api/users` is a liveness view,
  not a user registry — documented as such.
- **Audit log destination**: stdout is fine for a single-node deployment;
  a dedicated file is a phase-2 follow-up if log aggregation is needed.
- **oidc subject exposure**: `/dashboard/api/users` is admin-only; emails
  visible to admins only. Confirm in the UI that viewer sees an opaque
  "restricted" section, not the table.
