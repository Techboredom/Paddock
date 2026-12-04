# Per-user API keys — detailed implementation plan

Status: **implemented** (2026-12-04; phase 3 — admin global view + admin revoke — shipped the same day, see `docs/plans/phase-3-plan.md` §3.1). Companion design notes:
`docs/api-keys-plan.md`. This is the focused version of the user-model plan's
Phase 3 for the current OIDC-session world.

## 1. Goal

An authenticated user (OIDC session or local-password session — see the
user-model plan) can mint a revocable API key from the dashboard;
clients use `Authorization: Bearer <key>` on `/v1/*` to be attributed
(Scope B of `docs/per-user-tracking-plan.md`). Keys at rest are never usable
secrets and never readable even if the file is stolen.

## 2. Non-goals

CLI/operator key minting, short-lived keys, per-key rate limits/quotas,
automatic expiry, multi-node key sync (single-node), self-service rotation.

## 3. Current state (verified)

- Inference path: `src/proxy.rs::queued_inference` — unauthenticated; the
  caller is currently resolved nowhere (see per-user-tracking plan 5.2).
- `src/state.rs`: `AppState` holds `sessions` (OIDC) and `oidc_runtime`;
  no key store.
- `src/oidc.rs::session_for_request` — the only session resolver; returns
  `(session_id, Session)`.
- `src/dashboard.rs`: admin/owner-facing JSON handlers + HTML pages; route
  registration in `src/lib.rs` (dashboard router, gated by
  `require_dashboard_auth`).
- `src/auth.rs`: `Role::{Viewer, Operator, Admin}`; `authenticated_role`;
  `constant_time_eq` for constant-time compares.
- `Cargo.toml`: `reqwest`, `axum`, `tokio`, `tracing` deps; no crypto crates
  yet — **new dependencies needed** (see 5.1).

## 4. Design decisions (resolved)

| Question | Decision |
| --- | --- |
| Key id secrecy | Not secret; a routing tag only, `paddock_<id>_<secret>` format. |
| Rate limit on bearer path | **Defer** (follow-up); 256-bit tokens make it low-value. |
| Dashboard scope phase 2 | Owner-only keys; admin view is a follow-up. |
| Master key rotation | **Shipped (2026-12-04)**: `PADDOCK_KEYS_FILE_KEY` + in-app rotate route — see `docs/plans/phase-3-plan.md` §3.8. |

## 5. Implementation

### 5.1 Dependencies (`Cargo.toml`)

```toml
rand = "0.8"            # already dev-only; move to [dependencies]
hmac = "0.12"
sha2 = "0.10"
base64 = "0.23"         # already in dev-deps; move to [dependencies]
serde_json = "1"        # already present
hex = "0.4"             # master key parsing (hex form)
```

Optional (production encryption):

```toml
aes-gcm = "0.10"
```

Note: with AES-GCM, `rand` is used for the nonce and the key material.
Use `aes-gcm`'s `Aes256Gcm` API; keep the encryption optional so dev/CI
builds stay lean.

### 5.2 `src/api_keys.rs` (new module)

```rust
pub struct KeyRecord {
    pub id: String,              // 6-char base64url kid
    pub subject: String,         // OIDC subject of the owner
    pub email: Option<String>,
    pub role: String,            // owner's role at mint time (display only)
    pub created_at: String,      // RFC3339 UTC
    pub created_by: String,      // subject of the creator (== subject normally)
    pub last_used_at: Option<String>,
    pub salt: String,            // 16 random bytes, base64url
    // Never stored: the secret, or anything derived from it except the HMAC.
}

pub struct KeyStore {
    inner: Mutex<HashMap<String, StoredRecord>>,  // id -> record + hmac
    master_key: Option<Vec<u8>>,                  // None => in-memory-only mode
    file_path: PathBuf,
    in_memory_only: bool,
}

pub struct MintResult { pub id: String, pub secret: String, pub token: String }

impl KeyStore {
    pub fn load(path: &Path, master_key: Option<&[u8]>) -> anyhow::Result<KeyStore>;
    pub fn mint(&self, subject: &str, email: Option<&str>, role: &str, created_by: &str) -> anyhow::Result<MintResult>;
    pub fn validate(&self, token: &str) -> Option<KeyRecord>;  // constant-time
    pub fn revoke(&self, id: &str) -> bool;
    pub fn list_for(&self, subject: &str) -> Vec<KeyRecord>;   // never secrets
    pub fn mark_used(&self, id: &str);                          // best-effort
    pub fn admin_all(&self) -> Vec<KeyRecord>;                  // admin only
}
```

Key format: `paddock_<id>_<secret>`

- `<secret>` = 32 random bytes, base64url (no padding). 256-bit entropy.
- `<id>` = 6-char base64url (9 bytes → 12 chars, truncated), a routing tag.
- Hash: `HMAC-SHA256(master_key, salt || secret)`; stored as hex.
- Mint flow: generate `id` + `secret`, verify nothing, persist record
  `{..., salt, hmac}` (never the secret), return `{secret, token}` once.
- Validate: parse `paddock_<id>_<secret>`; unknown id → verify against a
  fixed dummy record/salt anyway (same work), then `None`; known id →
  constant-time compare of the presented HMAC.
- Persistence: atomic write — write `*.tmp`, fsync, rename, `0600`.
  - **Encrypted mode** (master key set): payload = JSON of `{id: hmac,
    records: [...]}` encrypted with AES-256-GCM under the master key;
    file on disk = `{nonce, ciphertext}` (serde JSON).
  - **In-memory mode** (master key unset): refuse to persist; store in
    `HashMap` only; log loud warning at startup; `in_memory_only = true`.
- `load`: missing file → empty store. Corrupt/unparseable file → hard
  startup error (fail fast, never silently drop keys).
- Startup log: `keys_mode = "encrypted" | "in-memory"`; in-memory mode also
  logs `"API keys are in-memory only (no PADDOCK_KEYS_MASTER_KEY) — keys
  will not survive a restart"`.

### 5.3 `src/config.rs` additions

```rust
pub struct ApiKeysConfig {
    pub file: PathBuf,                    // PADDOCK_KEYS_FILE, default /var/lib/paddock/api_keys.json
    pub master_key: Option<Vec<u8>>,      // PADDOCK_KEYS_MASTER_KEY, hex or base64
    pub dev_mode: bool,                   // PADDOCK_KEYS_DEV_MODE=1 => force in-memory
}
```

- `PADDOCK_KEYS_FILE`: default `/var/lib/paddock/api_keys.json`.
- `PADDOCK_KEYS_MASTER_KEY`: optional; 32 bytes as hex or base64 (either
  accepted; decode, reject anything else with a clear error).
- `PADDOCK_KEYS_DEV_MODE`: when set, force in-memory mode even if the
  master key is present (explicit dev opt-in; still logs loudly).
- Validation: master key length must be 32 bytes (decoded) or fail fast.

### 5.4 `src/state.rs` — `AppState` gains the key store

```rust
pub api_keys: Option<Arc<KeyStore>>,   // None when keys are disabled??
```

Decide: keep keys always-on (in-memory mode) rather than a config toggle —
matches session behavior. `Option` is not needed; always construct.
`AppState::new` calls `KeyStore::load`; on `Err`, log and **panic/fail
startup** (fail fast at startup — do not degrade silently).

### 5.5 `src/proxy.rs` — bearer validation in `queued_inference`

New step right after model parsing, before `requests_total` increment:

```rust
let caller = match resolve_caller(state, &headers).await {
    Ok(caller) => caller,
    Err(rejection) => return rejection,   // 401, never queued
};
```

`resolve_caller` now has three modes (per the per-user plan 5.2):

1. `Authorization: Bearer <token>` → `KeyStore::validate(token)`:
   - parse + validate; on failure → `401 {"error":"invalid or revoked API key"}`
     (constant-time, no id oracle).
   - success → `CallerIdentity { subject: record.subject, email: record.email }`.
2. OIDC session cookie → session subject (existing behavior).
3. Else → anonymous / break-glass per per-user plan 5.2.

Bearer wins over cookie (an explicit credential is stronger than a stale
cookie). `last_used_at` update is best-effort on success.

### 5.6 Dashboard routes (implemented as `GET/POST /dashboard/api/keys` + `DELETE /dashboard/api/keys/{id}`)

New module/route group (`src/dashboard.rs` + `src/lib.rs`):

```
GET    /dashboard/api/keys               → own keys (any authenticated user)
POST   /dashboard/api/keys               → mint { } (any authenticated user)
DELETE /dashboard/api/keys/{kid}         → owner revoke (own key only in phase 2; admin revoke follows)
```

- POST mints; response body contains the secret **once**; audit log
  `key_issued kid=<id> subject=<subject> by=<subject>`. `subject` is the
  OIDC subject in OIDC mode, the local username in local mode — local
  users (browser and inference path) may mint keys just like OIDC users.
- GET lists own `KeyRecord`s (never secrets); "own" means the key's subject
  matches the caller's resolved subject.
- DELETE: owner-only in phase 2; admin revoke shipped in phase 3
  (`DELETE /dashboard/api/admin/keys/{kid}`, see
  `docs/plans/phase-3-plan.md` §3.1).
- HTML: small "API keys" card on the dashboard (create form + table of
  own keys + revoke buttons), gated by role — visible to any authenticated
  user; admin gets the admin list in a phase-3 follow-up.
- Dashboard banner when `in_memory_only`: "API keys are in-memory only —
  restart loses them" (visible in the keys card + health signal).

### 5.7 Audit log

- `key_issued`, `key_revoked` (owner), `key_validate_failure` (rate-limited
  debug log; not per-request info). Never log the secret — only the id.

## 6. Files to touch (summary)

| File | Change |
| --- | --- |
| `src/api_keys.rs` | new module — `KeyRecord`, `KeyStore`, mint/validate/revoke, disk load/save, atomic writes |
| `src/config.rs` | `ApiKeysConfig` + env parsing + validation |
| `src/state.rs` | `AppState.api_keys`, init from config |
| `src/proxy.rs` | bearer resolution step; `last_used_at` touch; thread `CallerIdentity` |
| `src/dashboard.rs` | key card routes + handlers + HTML |
| `src/lib.rs` | route registration |
| `src/oidc.rs` | (maybe) session cookie path — same decision as per-user plan |
| `Cargo.toml` | `rand`/`base64` moved to `[dependencies]`; `hmac`, `sha2`, `hex`, `aes-gcm` |
| `tests/api_keys.rs` | new test file |
| `docs/` | this plan + per-user-tracking plan cross-refs |

## 7. Tests (acceptance)

Unit (`src/api_keys.rs`):

- mint → validate succeeds; wrong secret → `None`; unknown id → `None`
  (same hash work as valid id — no id oracle).
- revoke → validation fails immediately.
- file round-trip: encrypted store, save, load, records identical.
- tampered file → `load` errors (fail fast, not silent drop).
- missing file → empty store.
- master key unset → in-memory mode: mint/validate work; no disk write
  attempted; loud warning logged.
- file permissions are `0600`.
- encryption: tampered ciphertext → parse error; wrong master key → error.

Integration (`tests/api_keys.rs`):

- Full flow: mint via dashboard route → bearer on `/v1/chat/completions` →
  200/502-equivalent + per-user bucket created for owner subject
  (rides the Scope B per-user tests).
- Revoked key → 401 (no queueing).
- Bad-format token → 401.
- `GET /dashboard/api/keys` lists own keys only (no other users').
- Dashboard card renders for authenticated users.

## 8. Definition of done

- All acceptance tests green; `cargo test` passes.
- README documents env vars (`PADDOCK_KEYS_FILE`, `PADDOCK_KEYS_MASTER_KEY`,
  `PADDOCK_KEYS_DEV_MODE`) and the in-memory-only mode.
- Per-user plan's phase-2 note updated to reflect Scope B now shipped.

## 9. Risks / open questions

- **Master key ops**: must live in env/k8s secret; rotation is operator-
  driven via `POST /dashboard/api/admin/keys/rotate` (see
  `docs/plans/phase-3-plan.md` §3.8) — in-memory rotations apply immediately
  to new writes; the file is durable on the next restart.
- **`last_used_at` best-effort**: only written on mint/revoke/startup;
  per-request touch is in-memory only (no synchronous disk write) — the
  trade-off is documented, not hidden.
- **Admin revoke route** — shipped in phase 3 (see
  `docs/plans/phase-3-plan.md` §3.1).
- **Timing oracle**: unknown-id path intentionally runs the same hash
  work; don't add early-exit — it would re-open the id-existence oracle.
