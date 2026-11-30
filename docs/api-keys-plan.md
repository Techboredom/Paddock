# Per-user API keys — design notes

Status: **proposal / planning**. This covers issuing API keys to OIDC-authenticated
users for their clients (and the storage/at-rest story), unblocking the
per-user attribution path from `docs/per-user-tracking-plan.md` (Option B).

This builds on, and does not replace, the user-model plan (which proposes the
same per-user-API-token feature in its Phase 3) — this plan is the focused
version of that feature for the current OIDC-session world.

## Goals

1. An OIDC-authenticated user can create an API key from the dashboard, shown
   **exactly once** at creation.
2. The key is used by the user's clients on the inference path as
   `Authorization: Bearer <key>` — giving per-user attribution (see
   `docs/per-user-tracking-plan.md`) instead of the anonymous bucket, and
   unblocking Scope B for non-browser callers.
3. Keys are revocable by their owner (and by an admin), and revocation takes
   effect immediately on the next request.
4. **Keys at rest are not readable.** The file is never a list of usable
   secrets, and even a complete file theft does not yield working credentials.

Non-goals (out of scope): minting keys via CLI/Kubernetes operator, short-lived
keys, per-key rate limits or quotas, automatic expiry/refresh, multi-node key
sync (single-node, in-memory-ish like everything else), self-service key
rotation UI (only owner-create and owner-revoke + admin revoke).

## Design

### Key format

`paddock_<id>_<secret>` — e.g. `paddock_Z6k3v1wQ_9x4…`

- `<secret>` — 32 random bytes (256-bit entropy), base64url-encoded
  (no `=` padding). This is the only high-entropy part; it is shown to the
  user exactly once and never stored.
- `<id>` — short, random 6-char base64url identifier used as an O(1)
  lookup tag so validation needs a single HMAC verify, never a scan of
  salted hashes. It is deliberately NOT a secret: it appears in the file,
  audit logs, and every stored record. Do not use it to authenticate.

### Storage

`PADDOCK_KEYS_FILE` (default `/var/lib/paddock/api_keys.json`). One file, mode
`0600`, in a directory owned by the service account. In-memory cache at
runtime (like the session store), written on every mutation.

**At-rest protection — this is the requirement.** The file must not be a list
of usable secrets, and even a complete copy must not yield working credentials.
Layered design:

1. **Each stored key is only ever a keyed hash** — never the secret.
   - Hash: `HMAC-SHA256(master_key, record_salt || secret)` where `master_key`
     is the same `PADDOCK_KEYS_MASTER_KEY` used for file encryption (see
     below) — one secret, two uses. The record carries
     `{id, subject, email, role, created_at, created_by, last_used_at, salt}` —
     no key material, no hash inputs the attacker can verify offline without
     the master key.
   - `master_key` is a server-held secret, **not** derived from the key file,
     stored in an env/k8s secret. Without it, stored records are worthless
     even if the whole file is stolen.
2. **The file itself is encrypted** (recommended for production):
   - The JSON payload is encrypted with AES-256-GCM under a master key held in
     `PADDOCK_KEYS_MASTER_KEY` (32-byte random, hex/base64 in an env var or
     k8s secret — never written to the file or logged).
   - The on-disk file is `{nonce, ciphertext}`. If the file is found —
     disk leak, backups, a stolen volume — it is ciphertext, not a list of
     users, emails, or hashes.
   - New dependency: `aes-gcm` (or `chacha20poly1305`) + `rand`. `hmac`/`sha2`
     are already in the tree via existing transitive deps — keep them as a
     direct dependency.
3. **Password-style salt:** the `salt` per record is kept because argon2-style
   hashing additionally protects low-entropy values — not needed for 256-bit
   random tokens, but kept as defense-in-depth and so the record shape is
   identical if stronger hashing is adopted later.

**Fallback (dev/CI, explicitly not for production):** when
`PADDOCK_KEYS_MASTER_KEY` is unset, the app **refuses to persist keys** to
disk. Keys are issued and held **in memory only** (like sessions), hashed
with a throwaway in-process master key (random per boot, never written
anywhere), so validation works but nothing is persisted — a restart loses
all keys. Startup logs a loud warning. This keeps `paddock` runnable in dev
while guaranteeing the file is never left unencrypted at rest.

**Password-vs-API-key hashing.** The existing user-model plan proposes
argon2id for passwords; API keys are high-entropy random values, for which
HMAC-SHA256 is the standard and cheap choice (no brute-force risk from the
token alone). Do NOT argon2 the API secrets — the cost (~50–100ms/verify)
buys nothing at 256-bit entropy; keep argon2 for passwords (user model plan).

### Issuance flow

1. OIDC-authenticated dashboard user clicks **Create API key** (a small form,
   no per-user admin restriction beyond OIDC login — any authenticated user
   may mint their own keys).
2. Server mints a random token, shows it **exactly once** (one flash page /
   the response body), then stores only
   `{id, subject, email, role, created_at, created_by, salt}`.
3. Record is persisted to the file (atomic save — see below).
4. Audit log: `info` — `key_issued kid=<id> subject=<subject> by=<subject>`.

### Validation flow (inference path)

- Added to `queued_inference` (`src/proxy.rs`), before any queueing:
  - If `Authorization: Bearer <token>` is present:
    1. Parse `<prefix>_<id>_<secret>`; if unparseable → `401`.
    2. Load the record by `id` — or, if the id is unknown, use a fixed dummy
       salt and verify the presented secret anyway (constant-time compare).
       Result: every request with a well-formed token takes the same amount
       of work (one HMAC verify), so a valid-looking id cannot be probed by
       timing. No early-exit on id match.
    3. Resolve `CallerIdentity { subject, email }` and thread it through the
       existing per-user tracking path (`docs/per-user-tracking-plan.md`).
  - If no bearer header: fall back to OIDC session cookie resolution, then
    `anonymous` (unchanged).
- A bad key is rejected at the edge with `401` and never queued
  (`{"error": "invalid or revoked API key"}`). Rate-limit this path to guard
  against online brute force (the token is 256-bit random, but a single-shot
  counter is cheap insurance and matches the "no client retry hammering"
  design).

### Revocation

- Owner-revocation: `DELETE /dashboard/api/users/{id}/keys/{kid}` (own key) —
  200; next request with that key → 401.
- Admin-revocation: same route, admin path in addition to owner.
- `last_used_at` is updated on every validation (best-effort, non-blocking;
  no synchronous disk write per request — a periodic flush on mutation is
  enough; document the trade-off).

### Storage rotation / failure modes

- **File missing / empty**: start with an empty key store (no keys exist) —
  same shape as the OIDC session store at boot.
- **File unreadable / corrupt** (parse/decrypt failure): **fail fast at
  startup** with a clear error — never silently drop keys (that would
  silently break clients). Log the path and the parse error.
- **Master key missing in production**: refuse to persist; fall back to
  in-memory-only with a loud warning and a visible health signal on the
  dashboard (e.g. "keys are in-memory only" banner).
- **Atomic writes**: write to `*.tmp`, fsync, rename; mode `0600` enforced at
  write time.
- **Concurrency**: a single `Mutex` around the store (in-memory), like the
  session store; writes happen only on issuance/revocation, never per
  request, so contention is not an issue.

### Files to touch (approx.)

- `src/api_keys.rs` (new) — `KeyRecord`, `KeyStore`, mint, validate, revoke,
  disk persistence (`load`/`save`), atomic writes, mode 0600.
- `src/config.rs` — `PADDOCK_KEYS_FILE` (default), `PADDOCK_KEYS_MASTER_KEY`
  (optional; presence toggles encryption), `PADDOCK_KEYS_DEV_MODE` semantics.
- `src/proxy.rs` — `queued_inference` bearer resolution (reject early),
  thread `CallerIdentity` into the queue job.
- `src/dashboard.rs` — issue/revoke routes + a small "API keys" card (own
  keys + revoke button; admin view optional).
- `src/state.rs` — `AppState` gains the key store; init from config.
- Tests in `tests/api_keys.rs` — mint/validate/revoke/rotation/file-handling.
- `docs/` — this plan + the user-model plan's Phase 3 pointer.

## Phases

1. **Storage + validation (no UI)**: key minting API + validation in
   `queued_inference`; in-memory store + encryption-at-rest; atomic save;
   per-user tracking attribute requests. Tests cover mint/validate/revoke
   and file-handling failure modes.
2. **Dashboard UX**: "API keys" card (create/revoke own keys), admin revoke,
   last-used display.
3. **Hardening**: master-key rotation, in-memory fallback semantics, docs,
   audit-log entries, rate limiting, write-once UI.

## Testing notes

- Mint/validate/revoke: happy path; validation succeeds before, fails after
  revoke; revocation by owner and by admin.
- Wrong-key rejection: no timing oracle (constant-time compare), no queueing.
- Wrong kid (unknown id) → 401 with the same hash-verify work as a valid id
  (no id-existence oracle).
- Encryption: round-trip of the file (encrypt→decrypt→same records); tampered
  file → parse failure at startup (fail fast, not silent drop);
  permissions are `0600`.
- File failure modes: missing file → empty store; corrupt file → startup
  error; master key unset → in-memory fallback with loud log + banner.
- Per-user tracking end-to-end: request with bearer → `CallerIdentity`
  resolves → per-user metrics bucket created (no separate test file needed,
  rides the Scope B tests).
- No regressions: existing `tests/` (dashboard, proxy, queueing, oidc) pass
  unchanged.

## Open questions (decide in implementation)

- **Key id granularity**: `<id>` exists only for O(1) lookup — is it
  acceptable that it is not secret? Recommend yes (the record is created
  from the server; the id is a routing tag, not an identity claim).
- **Visible rate limit**: do we want a small per-key request limiter (e.g.
  100/min) in phase 1, or defer? Recommend defer — it is an easy follow-up;
  Scope B already covers attribution.
- **Key format prefix**: `paddock_<id>_<secret>` vs. other schemes (e.g.
  Stripe-style). Recommend `paddock_<id>_<secret>` — self-describing
  (pasteable into logs), no ambiguity.
- **Dashboard page scope**: "own keys" vs. "admin sees all". Recommend
  owner-only in phase 2; admin view as a follow-up.
- **File retention on restart**: no max-age; users revoke. (No automatic
  expiry — documented.)
- **Master key rotation**: defer (phase 3) — rotation would need a
  re-encryption pass; document as manual.

## Threat model / notes

- Keys are bearer secrets: treat the dashboard's key-minting UI and the file
  like password material. Never log the secret (the only log line that
  includes a key is the issue audit entry, which logs only the id).
- The inference path validates with a constant-time compare; unknown
  ids are rejected without a hash verify.
- The break-glass shared token is unaffected — it remains the admin
  escape hatch and remains unauthenticated for the dashboard only.
- The encryption master key is the single most sensitive secret; it lives
  in env/k8s secret, is never written to the file or logged, and dev mode
  refuses to persist keys to disk.
