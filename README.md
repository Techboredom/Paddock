# Paddock

A request-queueing reverse proxy for LLM servers — [Ollama](https://ollama.com),
[vLLM](https://vllm.ai), and [llama.cpp](https://github.com/ggml-org/llama.cpp) —
written in Rust.

When coding agents (or any client) fire multiple LLM requests at a model server simultaneously,
the server can get overwhelmed: duplicated model contexts in memory, scheduler thrash,
timeouts, or outright OOM. Paddock sits in front of the server and turns those chaotic
bursts into a predictable, bounded queue.

## How it works

Every inference request (`POST /api/chat`, `POST /api/generate`,
`POST /api/embed`, `POST /api/embeddings`,
`POST /v1/chat/completions`, `POST /v1/completions`, `POST /v1/embeddings`,
`POST /v1/responses`) is:

1. **Classified by model** — the `model` field of the JSON body picks the queue
   (and the backend it is routed to).
2. **Admitted only if the queue has room** — otherwise it gets a fast `503` with
   `Retry-After` (backpressure instead of unbounded pile-up).
3. **Served FIFO, one at a time per (backend, model)** (or `PADDOCK_MODEL_CONCURRENCY` at a time).
4. **Capped globally** — at most `PADDOCK_GLOBAL_CONCURRENCY` requests are in flight
   across all backends.
5. **Deadline-checked** — a request that waits in the queue longer than
   `PADDOCK_QUEUE_WAIT_TIMEOUT_SECS` is rejected with `504`, so agents fail fast
   instead of hanging.

Concurrency slots are held until the response stream has actually been delivered to the
client (or the client disconnects), so the proxy's accounting matches what the server
is doing server-side. All other endpoints (model listing, pull, show, …) are proxied
directly without queueing — to the default (Ollama) backend, which is optional.
Payloads pass through unmodified.

## Backends

Paddock can serve requests across multiple model servers:

| Endpoint | Ollama (default) | vLLM | llama.cpp |
| --- | --- | --- | --- |
| `POST /api/chat` | ✓ | ✗ (`400`) | ✗ (`400`) |
| `POST /api/generate` | ✓ | ✗ (`400`) | ✗ (`400`) |
| `POST /v1/chat/completions` | ✓ | ✓ | ✓ |
| `POST /v1/completions` | ✓ | ✓ | ✓ |
| `POST /v1/embeddings` | ✓ | ✓ | ✓ |
| `POST /v1/responses` | ✓ | ✓ | ✓ |
| `GET /v1/models`, `GET /v1/models/{id}` | ✓ | ✓ | ✓ |

Routing is by the `model` field of the JSON body:

- If the model is listed for a named backend (`PADDOCK_VLLM_MODELS` /
  `PADDOCK_CPP_MODELS`, comma-separated), the request is routed to that backend.
- Otherwise it falls back to the default Ollama backend (`OLLAMA_URL`) — **if Ollama is
  configured**. Ollama is optional: when `OLLAMA_URL` is unset, there is no catch-all,
  and requests for unlisted models are rejected with `400`.

vLLM and llama.cpp only expose the OpenAI-compatible API, so native Ollama paths
(`/api/chat`, `/api/generate`) are rejected with `400` for models routed to them.
OpenAI-compatible endpoints work on every backend.

Non-inference endpoints (`/api/tags`, `/api/pull`, `/api/show`, …) are Ollama-specific:
they forward to the Ollama backend, and return `503` when Ollama is not configured.

Each backend gets its own FIFO queue per model (keyed by backend+model), with one
global concurrency cap across all backends. Backend-specific health is reported on
`GET /ready`.

A half-configured backend — URL without models, models without URL, a model claimed
by two backends, or a URL that is not http(s) — is a startup error, not a silent
misroute. With no backends configured at all, startup also fails fast.

### Example: Ollama + vLLM + llama.cpp

```bash
export OLLAMA_URL=http://127.0.0.1:11434
export PADDOCK_VLLM_URL=http://127.0.0.1:8000
export PADDOCK_VLLM_MODELS=qwen-32b,deepseek-v3
export PADDOCK_CPP_URL=http://127.0.0.1:8080
export PADDOCK_CPP_MODELS=llama-70b

cargo run
# => requests with model=qwen-32b or deepseek-v3 go to vLLM,
#    requests with model=llama-70b go to llama.cpp,
#    everything else goes to Ollama
```

Note that the examples use the OpenAI-compatible API; native Ollama paths (`/api/chat`)
only work for Ollama-routed models.

### Example: vLLM-only (no Ollama)

```bash
export PADDOCK_VLLM_URL=http://127.0.0.1:8000
export PADDOCK_VLLM_MODELS=qwen-32b,deepseek-v3

cargo run
# => requests with model=qwen-32b or deepseek-v3 go to vLLM,
#    requests for anything else are rejected with 400
```

## Quick start

### From source

```bash
cargo run
# => listening on 0.0.0.0:8080
#    (Ollama is optional; without it, models must be listed for a named backend)
```

Point your client at the proxy:

```bash
curl http://localhost:8080/api/chat -d '{
  "model": "llama3",
  "messages": [{"role": "user", "content": "hi"}],
  "stream": false
}'
```

For the OpenAI-compatible API, use `http://localhost:8080/v1` as the base URL
(e.g. `http://localhost:8080/v1/chat/completions`).

### Docker

```bash
docker build -t paddock .

# macOS / Windows (Ollama running on the host):
docker run --rm -p 8080:8080 \
  -e OLLAMA_URL=http://host.docker.internal:11434 \
  paddock

# Linux, Ollama on the same host, host networking:
docker run --rm --network host \
  -e OLLAMA_URL=http://127.0.0.1:11434 \
  paddock
```

Or use the provided compose file:

```bash
docker compose up --build
```

### Kubernetes

See `k8s/` — it holds SANITIZED TEMPLATES (placeholder image, placeholder
backend URLs). Real values live in gitignored `k8s/*.local.yaml` files (see
k8s/README.md); note that the repo is mirrored to a public GitHub repo, so
internal details (registry hostname, internal backend addresses) must never
be committed.

```bash
kubectl apply -f k8s/namespace.yaml
kubectl -n paddock create secret generic paddock-secrets \
  --from-literal=PADDOCK_DASHBOARD_TOKEN='change-me-at-least-16-chars' \
  --from-literal=PADDOCK_OIDC_CLIENT_SECRET=''
# Pull secret for the registry (see k8s/README.md for details):
kubectl -n paddock create secret docker-registry paddock-registry \
  --docker-server=<your-registry-host> \
  --docker-username=<registry-username> \
  --docker-password=<registry-password>
# Then create local real overrides (gitignored) and apply them — never
# commit real infrastructure values:
#   cp k8s/configmap.yaml k8s/configmap.local.yaml   # set real backend URLs
#   cp k8s/deployment.yaml k8s/deployment.local.yaml # set the real image
kubectl apply -f k8s/namespace.yaml -f k8s/service.yaml \
  -f k8s/configmap.local.yaml -f k8s/deployment.local.yaml
```

- One replica by default — sessions and the job queue are in-memory, so
  multiple replicas would split state. (Horizontal scaling is out of scope.)
- `/health` gates liveness, `/ready` gates readiness.
- The `paddock` Service is `type: LoadBalancer` — MetalLB assigns an external
  IP. Note that Paddock's proxy API (`/v1`, `/api/chat`) is unauthenticated,
  so anyone who can reach the IP can use it; protect that network path or
  keep the service as ClusterIP. No ingress/TLS is included; the dashboard
  should be protected (OIDC or `PADDOCK_DASHBOARD_TOKEN`) before you expose
  the LoadBalancer.

## Build pipeline (Forgejo)

`.forgejo/workflows/build.yml` builds and pushes the container image on every
push to `main` (squash/rebase/merge commits all land as pushes, so merges are
covered). It also supports manual runs (`workflow_dispatch`).

Required repo configuration before the first run (Forgejo UI → Repo →
Settings → Actions):

- **Variables** `REGISTRY` (e.g. `registry.example.com:8443`) and `IMAGE_NAME`
  (e.g. `registry.example.com:8443/paddock/paddock-server`).
- **Secrets** `REGISTRY_USERNAME` and `REGISTRY_PASSWORD` — credentials for
  `docker login` (or an access token with push rights to the image).

Jobs run on the `docker` label and execute on the host (not inside a
container), so the host needs node, the docker CLI, and access to the host's
docker socket (the standard self-hosted setup). Do NOT add a custom
`container:` block with a CLI-only image (e.g. `docker:27-cli`) — that image
lacks `node` and the checkout action will fail with
`node: executable file not found in $PATH`.

If the Forgejo instance cannot reach `data.forgejo.org`, replace the checkout
action in the workflow with a local one
(`./.forgejo/actions/checkout@...`) or set the instance's `DEFAULT_ACTIONS_URL`.

## Configuration

Everything is configured via environment variables:

| Variable | Default | Description |
| --- | --- | --- |
| `PADDOCK_LISTEN` | `0.0.0.0:8080` | Address the proxy binds to. |
| `OLLAMA_URL` | unset | Base URL of the default (Ollama) catch-all backend (optional). |
| `PADDOCK_VLLM_URL` | unset | Base URL of the vLLM backend (optional). |
| `PADDOCK_VLLM_MODELS` | unset | Comma-separated vLLM models to route to this backend. |
| `PADDOCK_CPP_URL` | unset | Base URL of the llama.cpp backend (optional). |
| `PADDOCK_CPP_MODELS` | unset | Comma-separated llama.cpp models to route to this backend. |
| `PADDOCK_GLOBAL_CONCURRENCY` | `4` | Max requests in flight across all backends. |
| `PADDOCK_MODEL_CONCURRENCY` | `1` | Default max concurrent requests per model; the rest wait FIFO. |
| `PADDOCK_OLLAMA_CONCURRENCY` | unset | Optional per-model concurrency override for the Ollama backend (defaults to `PADDOCK_MODEL_CONCURRENCY`). |
| `PADDOCK_VLLM_CONCURRENCY` | unset | Optional per-model concurrency override for the vLLM backend (defaults to `PADDOCK_MODEL_CONCURRENCY`). |
| `PADDOCK_CPP_CONCURRENCY` | unset | Optional per-model concurrency override for the llama.cpp backend (defaults to `PADDOCK_MODEL_CONCURRENCY`). |
| `PADDOCK_MODEL_CONCURRENCY_OVERRIDES` | unset | Optional comma-separated `model=N` concurrency overrides by exact model name (e.g. `llama3:8b=4,qwen2.5:72b=1`). Takes precedence over per-backend overrides and `PADDOCK_MODEL_CONCURRENCY`. |
| `PADDOCK_CONCURRENCY_FILE` | unset | Optional JSON file path (e.g. `/var/lib/paddock/concurrency.json`, mode 0600) to persist dashboard/API per-model concurrency overrides across restarts. Unset = in-memory only. Once written, the file supersedes `PADDOCK_MODEL_CONCURRENCY_OVERRIDES` on restart. |
| `PADDOCK_MAX_QUEUE_PER_MODEL` | `32` | Queue depth per (backend, model) before `503` backpressure. |
| `PADDOCK_QUEUE_WAIT_TIMEOUT_SECS` | `120` | Max time a request may wait in the queue before `504`. |
| `PADDOCK_UPSTREAM_TIMEOUT_SECS` | `600` | Idle/read timeout for upstream responses (covers TTFT and gaps between streaming chunks). |
| `PADDOCK_UPSTREAM_MAX_DURATION_SECS` | unset (`0`) | Optional hard total duration cap for a single upstream request; unset/`0` allows streaming runs to continue indefinitely as long as chunks arrive within `PADDOCK_UPSTREAM_TIMEOUT_SECS`. |
| `PADDOCK_REQUIRE_INFERENCE_AUTH` | `false` | When `true`/`1`, inference and `/v1/models` endpoints reject unauthenticated callers with `401` instead of attributing them to `anonymous`. |
| `PADDOCK_ALLOW_ADMIN_PASSTHROUGH` | `false` | When `true`/`1`, allows mutating Ollama management passthrough routes (`/api/pull`, `/api/delete`, …) without dashboard operator/admin auth. |
| `PADDOCK_DASHBOARD_TOKEN` | unset | Token required to reach the dashboard and its API (`/dashboard`, `/dashboard/api/*`). **At least 16 characters** (`A-Za-z0-9_-` only); unset = dashboard is unauthenticated. |
| `PADDOCK_OIDC_ISSUER_URL` | unset | OIDC provider URL (e.g. `https://keycloak.example.com/realms/paddock`). Enabled when set. |
| `PADDOCK_OIDC_CLIENT_ID` | unset | OIDC client id. Required when OIDC is enabled. |
| `PADDOCK_OIDC_CLIENT_SECRET` | unset | OIDC client secret. Optional — omitted for public (PKCE-only) clients such as a browser-based SPA. |
| `PADDOCK_OIDC_REDIRECT_URI` | unset | Redirect URI registered with the provider. Required when OIDC is enabled (e.g. `http://paddock.internal:8080/dashboard/auth/callback`). |
| `PADDOCK_OIDC_SCOPES` | `openid,profile,email` | Comma-separated scopes requested at login (`openid` is added automatically). |
| `PADDOCK_OIDC_ADMIN_GROUP` | `paddock-admin` | Keycloak group mapped to the `admin` role. |
| `PADDOCK_OIDC_OPERATOR_GROUP` | `paddock-operator` | Keycloak group mapped to the `operator` role. |
| `PADDOCK_OIDC_SESSION_TTL_SECS` | `28800` (8h) | OIDC session lifetime in seconds. |
| `PADDOCK_LOCAL_SESSION_TTL_SECS` | `28800` (8h) | Local-mode session lifetime in seconds (local mode only). |
| `PADDOCK_AUDIT_FILE` | unset | Optional audit log file path (JSON lines, mode 0600). Unset → no file sink (stdout only). |
| `PADDOCK_AUDIT_MAX_BYTES` | `5242880` (5 MiB) | Audit file rotation cap; at the cap the file rotates to `<file>.1` (one backup) and starts fresh. |
| `PADDOCK_USERS_FILE` | unset | Path to the local-mode users file (e.g. `/var/lib/paddock/users.json`). **Opt-in**: unset = local mode disabled. When set, local mode is active **only if OIDC is not configured** — set alongside OIDC the file is ignored (loudly) and users are managed in the provider. |
| `PADDOCK_KEYS_FILE` | `/var/lib/paddock/api_keys.json` | Path of the encrypted API keys file. Unused in in-memory mode. |
| `PADDOCK_KEYS_FILE_KEY` | unset | Optional 32-byte AES file-encryption key (hex or base64). Defaults to `PADDOCK_KEYS_MASTER_KEY`. Set this to rotate the file encryption key without invalidating tokens (the HMAC verifier key is unchanged). |
| `PADDOCK_KEYS_MASTER_KEY` | unset | 32-byte master key (hex or base64) for encrypting the API keys file at rest. Unset (or `PADDOCK_KEYS_DEV_MODE=1`) = in-memory dev mode, loudly warned at startup, never persisted, restart invalidates all keys. |
| `PADDOCK_KEYS_DEV_MODE` | unset | `1`/`true` forces in-memory mode even when a master key is set. |
| `PADDOCK_ASYNC_JOBS_TTL_SECS` | `600` | How long a stored async job stays retrievable (after which it returns 404). |
| `PADDOCK_ASYNC_JOBS_MAX` | `512` | Max stored async jobs; the oldest are evicted beyond this. |
| `PADDOCK_ASYNC_JOBS_MAX_BODY_BYTES` | `16777216` (16 MiB) | Hard cap on the buffered body per async job; larger responses are stored as a 502-style error envelope. |
| `PADDOCK_ASYNC_JOBS_MAX_TOTAL_BYTES` | `134217728` (128 MiB) | Aggregate in-memory byte cap across all stored async job responses; oldest completed/failed responses are evicted first when exceeded. |
| `RUST_LOG` | `info,paddock=debug` | Log filter (e.g. `debug`, `paddock=trace`). |

The legacy `PADDOK_*` spellings are still honored (with a warning logged) for
backwards compatibility; prefer the `PADDOCK_*` names. `PADDOCK_UPSTREAM_TIMEOUT_SECS`
is an idle/read timeout (TTFT + gap between streaming chunks), so long reasoning
streams stay alive while tokens keep flowing; set `PADDOCK_UPSTREAM_MAX_DURATION_SECS`
if you also want a hard total-duration ceiling.

## Async jobs

Clients can fire an inference request, disconnect, and pick the result up
later — the job is queued, forwarded, buffered, and stored. The sync path
(`POST /api/chat`, `/v1/chat/completions`, …) is unchanged and remains the
default.

- `POST /v1/jobs` — submits an inference request. Body: the same JSON a sync
  request accepts (`model` + messages). **Async jobs target the
  OpenAI-compatible endpoint `/v1/chat/completions`** — native Ollama paths
  are not supported on the async path (phase 1). Returns `202` immediately
  with `{"job_id", "status": "queued", "poll_url", "expires_in_secs"}`. No
  client connection is held — a disconnect is harmless.
- `GET /v1/jobs/{token}` — retrieves the job. `200` with
  `{"job_id", "status", "created_at", "updated_at", "response"?}` where
  `status` is `queued`/`running`/`completed`/`failed` and `response` (only
  when completed) carries `{status_code, content_type, body, body_encoding}`
  — body as `utf8` when valid, else `base64`. `404` for unknown, expired, or
  foreign tokens (never distinguishes). Jobs submitted with an authenticated
  credential (session or API key) are owner-bound: only the caller whose
  identity owns the job can read or delete it — a mismatch returns 404
  exactly like an unknown token. Anonymous/break-glass submissions remain
  capability-token-only (the caller has no identity to bind).
- `GET /v1/jobs/{token}?status=min` — cheap polling: `200` with just
  `{"job_id", "status"}` (no timestamps, no buffered body). Any other
  explicit `status` value → `400`. The owner-binding rule applies unchanged.
- `DELETE /v1/jobs/{token}` — the capability-holding caller rescinds the
  job. If the job is still waiting, it is cancelled through the same
  mechanism as the admin dashboard cancel: `200` with
  `{"cancelled": true, "job_id": token}`, the record stays (so the caller can
  poll and see the 410 envelope the collector stores). If the job is
  already running or resolved, the record is simply removed: `200` with
  `{"deleted": true, "job_id": token}` (the underlying work is not
  interrupted). `404` for unknown/expired/foreign tokens. Waiting jobs
  submitted via the async path are marked `async` in the dashboard's
  waiting-jobs table.

The store is in-memory, bounded (`PADDOCK_ASYNC_JOBS_MAX`), TTL'd
(`PADDOCK_ASYNC_JOBS_TTL_SECS`), and crash-losing (restart → 404) — the same
contract as sessions and the metrics state. Retrieval is unguessable (128-bit
capability token) but is **trusted-network-only**: the token authenticates
nothing, so the dashboard, the inference path, and the jobs endpoints share
the same network-trust boundary. Concurrency, queueing, deadlines, dashboard
cancellation and per-user attribution are inherited unchanged from the sync
path — an async job is an ordinary queued job plus a background collector.

## Observability

### Dashboard authentication

The dashboard is an internal ops surface. There are two ways in:

- **OIDC (Keycloak)** when `PADDOCK_OIDC_ISSUER_URL` is set. The browser
  goes through an authorization-code + PKCE flow: Paddock redirects to the
  provider's authorize endpoint (`/dashboard/auth/login`), the provider
  redirects back to `/dashboard/auth/callback`, and Paddock verifies the
  ID token (signature, nonce, expiry, issuer) and issues an in-memory
  session cookie (`paddock_oidc_session`). Roles come from the user's
  Keycloak group membership (read from the userinfo endpoint, mapped to
  `admin`/`operator`/`viewer`). Log out at `/dashboard/auth/logout`.
- **Shared token** (`PADDOCK_DASHBOARD_TOKEN`) when set — a break-glass admin
  fallback that always works, even when the OIDC provider is unreachable:
  **Browsers** — open `/dashboard`, get redirected to `/dashboard/login`,
  enter the token; Paddock sets an `HttpOnly; SameSite=Lax` cookie
  (`paddock_dashboard_token`) and redirects back. **API clients** — send
  `Authorization: Bearer <token>`.

When neither is configured (the default), the dashboard is unauthenticated —
do not expose the port to untrusted networks in that case. OIDC sessions are
in-memory and die on restart; that is deliberate for a single-node ops tool.

**API keys** (`PADDOCK_KEYS_MASTER_KEY` set): per-user bearer credentials
for the inference path. Any authenticated user (OIDC or local mode) mints
their own keys via the dashboard (own-keys card) or `POST /dashboard/api/keys`;
admins see every key in the dashboard (admin-keys section) via
`GET /dashboard/api/admin/keys` and can revoke any of them with
`DELETE /dashboard/api/admin/keys/{id}`;
the plaintext token
(`paddock_<id>_<secret>`) is shown exactly once. Keys are attributed per
user on the inference path (same per-user dashboard view as sessions).
At rest, only an HMAC-SHA256 of the secret (keyed by the master key) plus a
random salt is stored, inside an AES-256-GCM-encrypted file (mode `0600`)
written atomically — the file never contains the token or anything readable
without the master key. Revoking is immediate; restarting no longer affects
valid keys (they persist). When the master key is unset (or
`PADDOCK_KEYS_DEV_MODE=1`), keys fall back to in-memory mode: issued and
held in memory only, nothing persisted, and every key is invalidated on
restart — startup logs a loud warning, the dashboard shows a warning in the
keys card, and the mode is surfaced via `in_memory: true` on the keys list.
`PADDOCK_KEYS_FILE` overrides the default file path
(`/var/lib/paddock/api_keys.json`). The shared break-glass token never
mints or owns keys.

**Rotating the keys file encryption key** (operator runbook): mint nothing new — the files are re-encrypted in place.
1. `POST /dashboard/api/admin/keys/rotate` with `{"new_file_key":"<64-char hex|44-char base64>"}`. The file is re-encrypted atomically (0600) under the new AES key; the token verifier (HMAC on `PADDOCK_KEYS_MASTER_KEY`) is unchanged, so existing keys keep working.
2. Set `PADDOCK_KEYS_FILE_KEY` to the new key (or update `PADDOCK_KEYS_MASTER_KEY` for the next boot) and restart Paddock.
3. The rotation is audited in the logs (records count, no key material). Rotating in-memory mode or to the current key is rejected with 400.

**Rate limiting**: an in-process per-client-IP limiter (`src/ratelimit.rs`)
slows brute force and retry storms. `/dashboard/login` + `/dashboard/setup`
lock out after 5 failed attempts in 60s (60s lockout — 429 + `Retry-After`;
the HTML page renders the message; success resets the counter). `POST
/v1/jobs` and `/dashboard/auth/login` are capped at 30 requests/min per IP
(429 + `Retry-After`; JSON body for jobs). A locked bucket never affects
other IPs. This is a speed bump, not a WAF — provider-side and network
limits still apply. Deliberately not limited: the break-glass token path.

**Audit log**: opt-in structured audit trail at `PADDOCK_AUDIT_FILE`
(JSON lines, mode 0600, rotated to `<file>.1` at the cap). Events:
setup/first admin, local login success/failure, break-glass token failure,
OIDC callback success, user created / role updated / deleted, API key
minted / revoked (owner + admin), keys-file rotation, job cancellation.
Stdout (`tracing`) stays primary and unchanged; the file is an additional
opt-in sink. Write failures fall back to a stdout warning — never panic.

**Local mode** (`PADDOCK_USERS_FILE` set, OIDC not configured): a file of
argon2id-hashed users is the identity source. The dashboard is seeded by a
one-time setup page (`/dashboard/setup` — creates the first admin, then
disables itself) and managed in the app (`/dashboard/api/users*`, admin-only,
with an in-app Users section). Passwords are never stored or logged in
plaintext; the file is mode `0600`. Roles (`viewer`/`operator`/`admin`) are
enforced per-route (`viewer` read-only, `operator`+ mutations, admin-only
user management) and are never promoted below the last admin. Both the
dashboard and the inference path work for local users. When `PADDOCK_USERS_FILE`
is set alongside OIDC, local mode is disabled loudly: startup logs a warning,
the file is never read or served, and users are managed in the provider.

The role is enforced per-route by an explicit default-deny table in the
dashboard middleware (`src/auth.rs`): `viewer` read-only routes, `operator`
mutations on jobs, admin-only user management and per-user usage. Unknown
dashboard paths require Admin (default-deny); any `/dashboard/*` path never
leaks to the inference proxy. The role is logged on successful login
(`subject`, `email`, `role`). The dashboard routes get no permissive CORS, so
browsers cannot read them cross-origin; the rest of the proxy keeps
permissive CORS. `/metrics` and `/ready` remain unauthenticated either way —
treat the port as internal.

#### Keycloak setup

1. Create a client in the realm (openid-connect, **confidential** or
   **public** with PKCE).
2. Add `http://<host>:<port>/dashboard/auth/callback` to its Valid Redirect
   URIs.
3. Add the `groups` claim to the userinfo response (e.g. via a **Group
   Membership** protocol mapper) if you want role mapping from groups.
4. Set the `PADDOCK_OIDC_*` variables above. For the common case of a
   confidential client, also set `PADDOCK_OIDC_CLIENT_SECRET`.

Verified roles are logged on successful login (`subject`, `email`, `role`).

- `GET /health` — liveness probe; always `200` while the proxy is serving,
  with no upstream probe. Safe for frequent use.
- `GET /ready` — readiness probe; `200` once the default (Ollama) backend answers,
  otherwise `503`. When no Ollama backend is configured, `200` once **any**
  configured backend answers. The body reports per-backend `reachable` flags.
- `GET /metrics` — Prometheus text format:

  ```text
  paddock_requests_total 148
  paddock_queued_total 139
  paddock_rejected_total 3
  paddock_queue_timeouts_total 1
  paddock_upstream_errors_total 0
  paddock_active_requests 2
  paddock_waiting_requests 1
  paddock_queue_depth{backend="ollama",model="llama3"} 1
  paddock_model_active_requests{backend="ollama",model="llama3"} 1
  ```

- `GET /dashboard` — a self-contained web UI (no external assets): queue status
  (waiting / active / enqueued / served / cancelled), recent wait times
  (avg / max), per-model token usage (prompt / completion), and a live list of
  waiting jobs with a per-job Cancel button. Auto-refreshes every 2 seconds.
  JSON API (consumed by the UI, handy for scripts):

  | Endpoint | Description |
  | --- | --- |
  | `GET /dashboard/api/queues` | Per-queue stats + totals (waiting, active, concurrency limit, enqueued, served, cancelled, avg/max wait). |
  | `GET /dashboard/api/concurrency` | Global concurrency cap, per-backend defaults, and active per-model overrides (viewer+). |
  | `PUT /dashboard/api/concurrency/overrides` | Sets or updates a per-model concurrency override at runtime (`{"model", "concurrency"}`), applying immediately to live queues (operator+; persisted when `PADDOCK_CONCURRENCY_FILE` is set). |
  | `DELETE /dashboard/api/concurrency/overrides?model=<name>` | Removes a per-model override and reverts live queues back to their backend default (operator+; persisted when `PADDOCK_CONCURRENCY_FILE` is set). |
  | `GET /dashboard/api/jobs` | The currently waiting jobs (id, backend, model, age, deadline remaining). |
  | `DELETE /dashboard/api/jobs/{id}` | Cancels a waiting job. The waiting client sees `410` and the queue records the cancellation. Jobs already in flight cannot be cancelled (`404`). |
  | `GET /dashboard/api/usage` | Token counts from queued responses: totals and per-(backend, model) prompt/completion/total tokens. |
  | `GET /dashboard/api/usage/users` | Per-user attribution (admin-only): requests/queued/rejected/timeouts/errors/cancellations, `owner_cancellations`, `last_active_at`, prompt/completion tokens, live `waiting_jobs`, plus a top-level `evicted_buckets` counter. |

  Per-user totals are bounded (256 buckets); at the cap the stalest bucket
  (oldest `last_active_at`) is evicted — the dashboard table shows the most
  recent activity and displays a hint pill when evictions have happened.
  The `last seen` pill per row is `last_active_at` (full ISO in the tooltip);
  no buckets are dropped for decay — staleness is labelled, not deleted.
  Cancellation attribution: the acting admin's `cancellations` (operator-side)
  and the job owner's `owner_cancellations` (owner-side, API-visible); the
  caller-side async cancel attributes both to the owner.

  Token usage is decoded from the response bodies — Ollama's `eval_count` /
  `prompt_eval_count` (native) and OpenAI's `usage.prompt_tokens` /
  `completion_tokens` (both streaming and non-streaming). Streaming OpenAI
  responses only report usage when the client sends
  `stream_options: {include_usage: true}`; anything else is recorded as unknown.

- Every queued response carries `X-Paddock-Queue-Wait-Ms` (how long it waited) and
  `X-Paddock-Model`.
- Structured `tracing` logs: dispatcher lifecycle, queue-full rejections, wait
  timeouts, upstream errors.

## Failure semantics

| Situation | Response |
| --- | --- |
| Model queue full | `503` + `Retry-After: 2` + JSON error |
| Queue wait timeout | `504` + JSON error |
| Job cancelled by an admin (dashboard) | `410` + JSON error |
| Endpoint not supported by the routed backend (e.g. Ollama-native path to vLLM) | `400` + JSON error |
| Model not served by any configured backend (no Ollama catch-all, model unlisted) | `400` + JSON error |
| Non-inference endpoint with no Ollama backend configured | `503` + JSON error |
| Upstream unreachable / error | `502` + JSON error |
| Backend's own error (e.g. model not found) | passed through with the backend's status and body |

## Tuning for agents

- **One model, chatty agent** — the defaults are right: strict per-model FIFO keeps
  Ollama from duplicating context for the same model.
- **Multiple models in parallel** — raise `PADDOCK_GLOBAL_CONCURRENCY` to the number
  of models you expect to hit at once; Ollama can hold several models in memory
  concurrently (watch `keep_alive` and RAM).
- **Long generations + impatient clients** — raise `PADDOCK_QUEUE_WAIT_TIMEOUT_SECS`
  so queued requests are not rejected while a long stream is in flight, and raise
  `PADDOCK_MAX_QUEUE_PER_MODEL` to absorb deeper bursts.
- **Want some per-model parallelism** — set `PADDOCK_MODEL_CONCURRENCY=2` if your
  GPU/VRAM can handle two streams of the same model at once.

## Development

```bash
cargo test          # unit + queueing integration tests (mock Ollama)
cargo clippy --all-targets
```

The integration tests in `tests/queueing.rs` spin up a mock Ollama and assert:

- concurrent requests for one model never overlap (peak in-flight = 1),
- the queue rejects with `503` when full,
- requests that exceed their wait deadline are rejected with `504`.

## Limitations

- Named backends are explicit: a model must be listed for a backend to be routed
  there, or it goes to the default Ollama backend. Non-inference endpoints
  (`/api/tags`, `/api/pull`, …) are Ollama-specific and always forward to the
  default backend; when no Ollama backend is configured they return `503`.
- Inbound client connections are served over plain HTTP (no TLS termination);
  put Paddock behind a TLS-terminating proxy if you expose it beyond a LAN.
  Outbound upstream/OIDC requests support both `http://` and `https://` via `rustls`.
- Request bodies are buffered in memory (bounded to 64 MB) — inference payloads are
  small JSON, so this is not an issue in practice.
- Queues are in-memory: restarting Paddock drops waiting requests.
