# User model with multiple roles — design notes

Status: **notes / proposal; OIDC (Keycloak) is now implemented** (2026-11-29).
**Decision (2026-11-29):** both auth paths are kept — OIDC (when configured)
is the primary identity source; the local argon2 password file is the
fallback for deployments without an OIDC provider, and is disabled
(loudly) when OIDC is enabled. **Both paths work for both surfaces** (the
dashboard/app and the inference path). User management happens **in the
app only** — admin-only `/dashboard/api/users*` routes and UI, no CLI.
See `docs/plans/user-model-plan.md`.
This plan covers the remaining RBAC/user-model work; the OIDC auth backend —
which this plan once listed as out-of-scope — now exists behind the same
middleware (`src/oidc.rs`).

## Baseline (today)

- One shared credential: `PADDOCK_DASHBOARD_TOKEN`, set or unset.
- `auth.rs` guards `/dashboard/*` (except `/dashboard/login`) with one check:
  `Authorization: Bearer <token>` or an `HttpOnly` cookie holding the same
  token. Browsers log in via `/dashboard/login` and get the cookie set.
- No persistence of any kind (no users, no sessions, no audit trail).
- Roles: none. Whoever holds the token is the operator; there is no notion of
  "read-only viewer" vs. "can cancel jobs" vs. "can manage users".
- Routes today: `GET /dashboard`, `GET /dashboard/api/queues`,
  `GET /dashboard/api/jobs`, `DELETE /dashboard/api/jobs/{id}` (the only
  mutation), `GET /dashboard/api/usage`.

The shared token is fine for a single operator, but it doesn't answer: who
cancelled a job, can a read-only viewer watch the dashboard, how do we
exclude it from the rest of the network, and how do we rotate credentials
without downtime.

## Goals

1. Named, individually-authenticated users on the dashboard.
2. Multiple roles, enforced per-route (not per-page), default-deny.
3. Persistent credentials (a users file), password hashing, credential
   rotation, and a bootstrap path.
4. Same-origin cookies for browsers; bearer tokens for API clients.
5. Auditability: who did what, when (at minimum in the logs).

Non-goals (out of scope): multi-node HA, per-model permissions, MFA.
(OIDC/SSO itself is now in scope — see Open questions.)

## Roles (proposal)

| Role | Queues/jobs/usage read | Cancel jobs | Manage users | Notes |
| --- | --- | --- | --- | --- |
| `viewer` | ✅ | ❌ | ❌ | Read-only; safe for dashboards watched by a team. |
| `operator` | ✅ | ✅ | ❌ | Can run the dashboard and cancel waiting jobs. No user management. |
| `admin` | ✅ | ✅ | ✅ | Can also manage users (add/remove/change role/reset password). |

RBAC table (route + method → required role) — enforced inside the
middleware, default-deny:

| Route | Methods | Role |
| --- | --- | --- |
| `/dashboard/login`, `/dashboard/setup` | GET/POST | public (the token check happens on submit) |
| `/dashboard`, `/dashboard/logout` | GET/POST | any authenticated user |
| `/dashboard/api/queues` | GET | viewer+ |
| `/dashboard/api/jobs` | GET | viewer+ |
| `/dashboard/api/usage` | GET | viewer+ |
| `/dashboard/api/jobs/{id}` | DELETE | operator+ |
| `/dashboard/api/users*` | GET/POST/DELETE | admin+ |

The default response for a missing capability is `403 Forbidden` with a
JSON error, not `401` (action denied ≠ unauthenticated).

## Credential storage

A JSON file on disk (path from `PADDOCK_USERS_FILE`, default
`/var/lib/paddock/users.json`), written only by the admin (via a CLI), loaded
at startup and after a successful admin change. No database — fits the
single-node deployment and keeps the artifact small.

```json
{
  "version": 1,
  "users": [
    {
      "id": "alice",
      "role": "admin",
      "password_hash": "argon2id$v=19$m=65536,t=3,p=4$...",
      "api_token_hash": null,
      "created_at": "2026-11-29T12:00:00Z",
      "created_by": "alice"
    }
  ]
}
```

- Passwords hashed with **argon2id** (`argon2` crate), per-user salt. Never
  stored or logged in plaintext.
- The file is mode `0600`, owned by the service user; it is never served.
- **First run / bootstrap**: if the file is missing or empty, the dashboard
  serves a one-time setup page (`/dashboard/setup`) that creates the first
  admin user. After first setup, the page is disabled. This replaces the
  `PADDOCK_DASHBOARD_TOKEN` bootstrap and keeps the token as a migration
  escape hatch.
- Rotation: users set their own passwords (via the admin CLI or a self-serve
  endpoint); admins can force-reset anyone.

## Sessions and credentials

- **Browsers**: opaque session tokens. `POST /dashboard/login` (existing
  flow) verifies the password, mints a random 128-bit session id, stores it
  server-side (in-memory, single node), and sets an
  `HttpOnly; SameSite=Lax` cookie. Logout deletes the session. Idle expiry
  and absolute expiry (e.g. 12h / 7d) enforced in the check.
- **API clients**: per-user long-lived bearer token
  (`Authorization: Bearer <token>`), also argon2-hashed in the file,
  revocable at any time, shown once at creation. This is the replacement for
  today's shared `PADDOCK_DASHBOARD_TOKEN` for scripts/agents — and lets an
  operator be removed without breaking read-only viewers.
- CSRF: `SameSite=Lax` cookies, plus the existing `POST /dashboard/login`
  form. The mutation route is POST-only (already `DELETE`); keep it
  `DELETE` and require a credentialed session — no cross-origin POST.
- Brute force: rate-limit login attempts (e.g. per-IP and per-username), and
  a short lockout/backoff after repeated failures. (Mentioned as a hardening
  step; exact limits are a decision.)

## API surface growth

- `GET  /dashboard/api/users` (admin) — list users (id, role, created_at —
  **never** hashes or tokens).
- `POST /dashboard/api/users` (admin) — create user `{id, role, password}`.
- `DELETE /dashboard/api/users/{id}` (admin) — remove user.
- `PATCH /dashboard/api/users/{id}` (admin) — change role.
- `POST /dashboard/api/users/{id}/reset-password` (admin) — set a new password.
- `POST /dashboard/api/users/{id}/api-token` (admin) — mint/rotate API token.
- Login, logout, and the setup page already exist/exist in spirit.

## Files to touch (approx.)

- `config.rs` — new `PADDOCK_USERS_FILE`, and the token env var becomes a
  legacy bootstrap path (kept for one release).
- `auth.rs` — login/logout flow, sessions, per-user bearer, role-based guard
  middleware.
- `dashboard.rs` — admin routes + RBAC on existing handlers.
- New `src/users.rs` — file schema, argon2 hashing, load/save, CLI.
- `main.rs` — load users at startup; wire `paddock admin user ...` subcommand.
- `tests/` — auth flow, RBAC denial/allow, bootstrap first-run, rotation.
- README/Dockerfile — new env var, setup flow, threat model.

## Phases

1. **Foundation** — user file + argon2 + login per user + sessions; RBAC as
   viewer-only (the existing dashboard); keep `PADDOCK_DASHBOARD_TOKEN` as
   a migration escape hatch. No user-management UI yet.
2. **Roles** — viewer/operator/admin; RBAC on the routes; admin routes for
   user management; same-origin auth wired into the page.
3. **API tokens** — per-user bearer tokens, shown once at creation,
   revocable; API page documenting them.
4. **Hardening** — login rate limiting, audit log (who cancelled what),
   bootstrap page disabled after setup, docs/threat model pass.

Each phase ships behind the existing build. Phase 1 is the risky one (it
replaces the shared token); keep the token path working until Phase 2 ships.

## Testing notes

- Auth flow: login, wrong password, lockout/backoff, logout, cookie expiry,
  bearer_token acceptance/revocation, setup page disabled after first user.
- RBAC: allow/deny per route+method per role; 403 vs 401; user delete
  removes the user's sessions and API token.
- Storage round-trip: file load, save, torn-write recovery, file-permission
  check, weak/over-long passwords rejected.
- Migration: shared token still works during Phase 1–2; removed cleanly
  afterwards.
- Concurrency: user creation/revocation while jobs are in flight.

## Open questions

- **Storage**: JSON file vs. TOML vs. SQLite? Recommend JSON (stdlib-ish,
  easy to diff) unless multi-node arrives.
- **Login flow for API clients**: bearer tokens (per-user, revocable) vs.
  short-lived tokens from a password. Recommend per-user bearer for
  scripts.
- **Session storage**: in-memory (simple, dies on restart) vs. persisted
  (survive restart). Recommend in-memory + documented re-login; users
  re-authenticate after a restart.
- **OIDC/SSO**: ✅ **done** (2026-11-29). `src/oidc.rs` implements
  authorization-code + PKCE against any OIDC provider (Keycloak-style), with
  an in-memory session cookie and role mapping from userinfo groups
  (`admin`/`operator`/`viewer`). The shared token remains as a break-glass
  admin path. Remaining work for this plan is the per-user RBAC table
  (routes checked per-role) and the user store — OIDC delivers the identity
  side only.
- **Bootstrap page**: expose `/dashboard/setup` only when zero users exist.
  Recommend yes; remove it once the first admin is created.
- **Audit log**: when? Logs today go to stdout; a dedicated append-only log
  file is a later phase. At minimum, log every mutating dashboard action
  with user id + role + outcome.
- **Rate limits**: lockout by failure count vs. time-based backoff. Leave as
  an implementation decision within Phase 4.
- **Token hashing for API tokens**: argon2 or plain HMAC? HMAC-SHA256 is
  fine for high-entropy bearer tokens (no brute-force risk) and lets the
  file be checked cheaply. Passwords still argon2.
- **Reclaiming the shared token**: keep it only as the bootstrap credential
  until the first user is created, then document its removal.

## Threat model / notes

- The dashboard is for operators on a trusted network (LAN/VPN), not the
  public internet. TLS is still the deployment's job — the cookie and bearer
  token travel over the wire; do not route this through an untrusted network.
- Password hashes in the file are protected by file permissions (`0600`) and
  by never serving the file.
- Sessions are only as strong as their storage and transport; the cookie is
  `HttpOnly; SameSite=Lax`; HTTPS is required for anything beyond a trusted
  network.
- The setup page is a bootstrap surface — accepted for a single-node tool,
  and self-disabling after first setup.
- Deleting or weakening a user's password must be a logged event.
