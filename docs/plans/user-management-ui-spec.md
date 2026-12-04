# In-app user management — detailed spec

Status: **implemented** (phases 1–2 complete; the setup page, users API,
and Users section are live and tested — see `tests/local_users.rs`; the
remaining RBAC/audit polish is tracked in `docs/plans/user-model-plan.md`). This is the detailed spec for
the "user management in app only" piece of the user-model plan
(`docs/plans/user-model-plan.md`, section 6.3a). It covers the local-mode
users file and its admin UI; the OIDC mode (read-only sessions view) stays
as documented in the user-model plan.

## 1. Position

Local mode (no OIDC configured): the dashboard is the only user-management
surface. There is **no admin CLI** and no other management path — every
create/change/delete is an app route + UI. Users are real users: they work
for both surfaces (dashboard and inference path).

OIDC mode: the app shows a read-only list of active sessions; the file is
disabled (loudly) if set. Out of scope here.

## 2. File & schema

`PADDOCK_USERS_FILE` (**opt-in**: unset means local mode is disabled —
there is no silent default; recommended production path is
`/var/lib/paddock/users.json`):

```json
{
  "version": 1,
  "users": [
    {
      "id": "alice",
      "role": "admin",
      "password_hash": "$argon2id$v=19$m=65536,t=3,p=4$<salt>$<hash>",
      "created_at": "2026-11-29T12:00:00Z",
      "created_by": "alice"
    }
  ]
}
```

- Mode `0600`, owned by the service user; never served, never logged.
- Atomic writes: write to `*.tmp` in the same directory, fsync, rename.
- `version: 1`; unknown versions → fail fast at startup.
  - File missing or empty → treated as empty store (bootstrap state: the
    setup page may run).
  - File unparseable/corrupt → **fail fast at startup** with a clear error
    (never silently drop users).
- `password_hash` is argon2id with a per-user salt. Plaintext passwords are
  never stored, logged, or returned by any endpoint (the create response
  never echoes one back either).

## 3. Hashing

- `argon2` crate, `Argon2::default()` parameters (m=19456, t=2, p=1 is the
  crate default — use defaults; document the actual parameters in the file's
  hash string, which the crate already does).
- Per-user salt from `OsRng`.
- Verify via `PasswordVerifier::verify_password` — constant-time.
- Reject weak passwords at the API boundary (min 12 chars, no
  complexity-required-beyond-length; document the choice).

## 4. Invariants

- **Last admin** cannot be deleted or demoted out of admin (400).
- The setup page (bootstrap) is public and only available when the file is
  empty — it creates the first admin. After the first user exists the page
  404s. This is the only bootstrap; there is no other way to create the
  first user.
- Users created from the UI are audited: `tracing::info!(subject = <admin>, action = "user_created", ...)`.

## 5. API routes (all admin+, local mode only)

Registered on the dashboard router after `require_dashboard_auth`. All
require role `admin` (default-deny: any non-matching route gets Admin).

| Route | Handler | Behavior |
| --- | --- | --- |
| `GET /dashboard/api/users` | `users::list` | `{ "users": [ {id, role, created_at, created_by, active_sessions} ] }`. Never hashes. OIDC mode → 409-style JSON error (unsupported mode). |
| `POST /dashboard/api/users` | `users::create` | Body `{id, role, password}`. Validate id (`[a-z0-9._-]{1,64}`), role (`viewer`/`operator`/`admin`), password ≥ 12 chars. 409 on id conflict. 201 with the record (no hash). Audit log. |
| `PATCH /dashboard/api/users/{id}` | `users::update` | Body `{role}`. Reject last-admin demotion with 400. 200 with updated record. Audit log. |
| `DELETE /dashboard/api/users/{id}` | `users::remove` | 204. Reject last-admin deletion with 400. Sessions for the removed user are invalidated. Audit log. |

Errors are JSON `{"error": "..."}` with appropriate 4xx codes.

All mutations are logged (`tracing::info`) with the acting admin's subject
(OIDC subject or local username) and the target user's id.

## 6. UI (dashboard, admin-only)

New "Users" section in `DASHBOARD_HTML`, rendered only when the caller is an
admin (the JS fetches `/dashboard/api/users` and, on 403, shows nothing
rather than an error).

- **Table** of users: `id`, `role` (with a `<select>` for staged changes),
  `created_at`, `active_sessions`, and a **Delete** button per row.
  Inline role-change + delete with `confirm()` before the destructive one.
- **Create form**: id + role + password (with a min-length note),
  `POST /dashboard/api/users`. Any error surfaces inline.
- **Empty state**: "No users yet" when the file is empty.
- Refreshing the dashboard re-renders the section; no optimistic mutation —
  the UI re-fetches after every mutation.

Behavioral requirements:

- The section is hidden for non-admins (viewer/operator) — the API stays
  authoritative; the UI is a convenience, not a security boundary.
- The section is hidden in OIDC mode (shows a one-line note that user
  management happens in the provider).

## 7. Sessions

Local sessions mint with `via = LocalPassword` (same `SessionStore` as
OIDC, `subject = username`, `email = None`). Removing a local user deletes
their sessions immediately (iteration over `SessionStore` — add a
`SessionStore::delete_by_subject` helper).

## 8. Security

- Same-origin dashboard only (no CORS on dashboard routes — already true).
- Management routes are admin-only, enforced by the middleware, not the UI.
- CSRF: `SameSite=Lax` cookies + `DELETE/PATCH/POST` on the dashboard (already
  the pattern). No cross-origin mutation.
- Never log the password or the argon2 hash.
- The file contains only hashes (and public metadata) — mode 0600.
- Setup page is the only unauthenticated management surface; it creates one
  user, then is disabled.

## 9. Files touched

| File | Change |
| --- | --- |
| `src/users.rs` | **new** — schema, `UsersFile` store (load/save, atomic, 0600), argon2id hash/verify, validation, all CRUD ops |
| `src/config.rs` | `PADDOCK_USERS_FILE` (default `/var/lib/paddock/users.json`); validation + OIDC-mode conflict warning |
| `src/state.rs` | `AppState.users: Option<UsersFile>`; init from config |
| `src/oidc.rs` | `SessionStore::delete_by_subject`; session `via` field (LocalPassword variant) |
| `src/auth.rs` | local login flow (password form → session), session `via`, admin-route role check wiring |
| `src/dashboard.rs` | Users section HTML + JS; handlers delegating to the JSON API |
| `src/lib.rs` | route registrations |
| `Cargo.toml` | `argon2` dependency |
| `tests/` | `tests/users_file.rs` (unit-ish integration) + dashboard/users tests |

## 9a. Implementation notes (2026-11-29)

- Cookie: sessions use the shared `paddock_oidc_session` cookie, `Path=/`
  (decision 1), `HttpOnly; SameSite=Lax`. The token cookie remains
  `Path=/dashboard` (break-glass surface stays narrow).
- Local login goes through the same `/dashboard/login` route (form carries
  `username`/`password` or `token` — mode decides); sessions mint through
  `SessionStore::mint` with `via = LocalPassword`.
- Logout deletes the session for local users as well (shared route).
- Removing a user invalidates their sessions immediately
  (`delete_by_subject`).
- The Users section of the dashboard: hidden for non-admins and in OIDC
  mode (API stays authoritative); re-fetches itself; last-admin
  protections are enforced server-side (400).

## 10. Test matrix (acceptance)

Unit (`src/users.rs`):
- File missing → empty store; valid file → records; corrupt file → error.
- `create` → record persisted; duplicate id → 409-equivalent error out.
- `update` role; last-admin demotion/deletion refused.
- Password hashing round-trip (verify), weak password rejected.
- Atomic save: file mode 0600, no `*.tmp` left; torn write → error, not silent.

Integration (`tests/`):
- Dashboard: viewer gets 403 on all `/dashboard/api/users*`; admin gets 200.
- Create → visible in list; role change → list reflects; delete → sessions
  invalidated (dashboard unauthenticated after delete).
- Last admin cannot be deleted or demoted.
- OIDC mode: file ignored (startup warning) + routes return 409 JSON.
- Setup page: creates first admin; disabled afterwards (404).

## 11. Phases

1. ✅ `users.rs` core + config + state wiring + unit tests.
2. ✅ API routes + middleware + integration tests (`tests/local_users.rs`).
3. ✅ UI (Users section) + dashboard smoke test.
4. ✅ Local login flow + session `via` + delete-by-subject wiring +
   setup page bootstrap.

Remaining follow-ups (tracked in the user-model plan): per-route RBAC
middleware, full audit log, session TTL configurability.
