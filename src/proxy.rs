use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::OwnedSemaphorePermit;

use crate::config::Backend;
use crate::queue::{Job, ModelQueue, ModelSlotPermit, SharedResponse, StreamingBody};
use crate::state::{CallerEvent, CallerIdentity, AppState, Metrics};

/// Maximum length in bytes of a `model` identifier accepted from a request body.
pub const MAX_MODEL_NAME_LEN: usize = 256;

/// Guard that aborts a queued job if the HTTP client disconnects before the
/// job's response is completed.
struct QueuedJobGuard {
    state: Arc<AppState>,
    job_id: u64,
    respond: SharedResponse,
    disarmed: bool,
}

impl Drop for QueuedJobGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.respond.abort();
            if let Some(pending) = self.state.abort_waiting_job(self.job_id) {
                tracing::debug!(
                    id = self.job_id,
                    backend = %pending.backend,
                    model = %pending.model,
                    "client disconnected while waiting in queue; job aborted"
                );
            }
        }
    }
}

/// What a valid bearer-or-session credential resolves to.
/// `strip_auth` is true when the credential came from an `Authorization`
/// header consumed for authentication — such tokens must never leak to the
/// upstream (they are Paddock-local credentials).
pub(crate) struct CallerResolution {
    pub identity: CallerIdentity,
    pub strip_auth: bool,
}

/// Resolves the caller identity for an inference request:
/// 1. `Authorization: Bearer <api-key>` → the key owner. An unrecognized
///    bearer token that is not the shared break-glass token is rejected
///    (401) — a garbage credential is a failed identity check, not an
///    anonymous request.
/// 2. `Authorization: Bearer <shared break-glass>` → the `break-glass`
///    sentinel bucket (the shared token is never an identity).
/// 3. a valid session cookie (OIDC or local password) → (subject, email)
/// 4. anything else → the `anonymous` sentinel bucket
#[allow(clippy::result_large_err)]
pub(crate) fn resolve_caller(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<CallerResolution, Response> {
    if let Some(token) = crate::auth::bearer_token(headers) {
        if let Some(record) = state.api_keys.validate(&token) {
            return Ok(CallerResolution {
                identity: CallerIdentity::named(record.subject.as_str(), record.email.as_deref()),
                strip_auth: true,
            });
        }
        if crate::auth::break_glass_presented(state, headers) {
            return Ok(CallerResolution {
                identity: CallerIdentity::break_glass(),
                strip_auth: true,
            });
        }
        return Err(error_json(
            StatusCode::UNAUTHORIZED,
            "invalid or revoked API key",
        ));
    }
    if let Some((_, session)) = crate::oidc::session_for_request(state, headers) {
        return Ok(CallerResolution {
            identity: CallerIdentity::named(session.subject.as_str(), session.email.as_deref()),
            strip_auth: false,
        });
    }
    if state.require_inference_auth {
        return Err(error_json(
            StatusCode::UNAUTHORIZED,
            "authentication required",
        ));
    }
    Ok(CallerResolution {
        identity: CallerIdentity::anonymous(),
        strip_auth: false,
    })
}

/// Minimal deserialization target for `extract_model` so serde skips all other
/// JSON fields (including large multimodal/base64 payloads) without building a
/// full DOM tree.
#[derive(Deserialize)]
struct ModelOnly<'a> {
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
}

/// Returns the `model` field of an inference JSON body, or `"unknown"`.
pub(crate) fn extract_model(body: &Bytes) -> String {
    serde_json::from_slice::<ModelOnly<'_>>(body)
        .ok()
        .and_then(|parsed| parsed.model)
        .map(Cow::into_owned)
        .unwrap_or_else(|| "unknown".to_string())
}

/// Returns the request path (including the query string) from the URI.
pub(crate) fn path_of(uri: &Uri) -> String {
    uri.path_and_query()
        .map(|path_and_query| path_and_query.as_str().to_string())
        .unwrap_or_else(|| uri.path().to_string())
}

/// Headers describing the connection itself, not the payload. Neither
/// request- nor response-side proxying may forward these: framing is
/// re-computed by the client and the HTTP stack.
fn is_hop_by_hop(key: &HeaderName) -> bool {
    matches!(
        key.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// Strips connection-specific and browser-cookie headers before forwarding to
/// the upstream. Host and content-length are re-set by the HTTP stack from the
/// actual URL and body, and browser cookies (e.g. dashboard session/token
/// cookies) must never leak to upstream model servers.
pub(crate) fn filter_headers(headers: &HeaderMap) -> HeaderMap {
    let mut forwarded = HeaderMap::new();
    for (key, value) in headers {
        if is_hop_by_hop(key)
            || key == header::HOST
            || key == header::CONTENT_LENGTH
            || key == header::COOKIE
        {
            continue;
        }
        forwarded.append(key, value.clone());
    }
    forwarded
}

/// True when `path` is a native Ollama inference endpoint (not part of the
/// OpenAI-compatible `/v1/*` API).
pub(crate) fn is_native_ollama_inference_path(path: &str) -> bool {
    matches!(
        path,
        "/api/chat" | "/api/generate" | "/api/embed" | "/api/embeddings"
    )
}

/// Strips the `authorization` header from `headers` — used when the token
/// carried an endpoint-specific credential that must not leak upstream.
pub(crate) fn strip_authorization(headers: &HeaderMap) -> HeaderMap {
    let mut stripped = headers.clone();
    stripped.remove(header::AUTHORIZATION);
    stripped
}

/// True when a passthrough request targets a mutating/destructive Ollama
/// management endpoint (`/api/delete`, `/api/pull`, `/api/push`,
/// `/api/create`, `/api/copy`, `/api/blobs/*`, or any `DELETE` request).
fn is_mutating_admin_passthrough(method: &Method, path: &str) -> bool {
    if *method == Method::DELETE {
        return true;
    }
    matches!(
        path,
        "/api/delete" | "/api/pull" | "/api/push" | "/api/create" | "/api/copy"
    ) || (path.starts_with("/api/blobs") && !matches!(*method, Method::GET | Method::HEAD))
}

/// Mutating Ollama management endpoints are blocked by default unless
/// `PADDOCK_ALLOW_ADMIN_PASSTHROUGH=true` is set or dashboard authentication
/// is configured and the request presents valid operator/admin credentials.
fn admin_passthrough_allowed(state: &AppState, headers: &HeaderMap) -> bool {
    if state.allow_admin_passthrough {
        return true;
    }
    let dashboard_auth_configured = state.dashboard_token.is_some()
        || state.oidc_runtime.is_some()
        || state.users.is_some();
    if dashboard_auth_configured {
        return crate::auth::authenticated_role(state, headers)
            .is_some_and(|role| role.can_mutate());
    }
    false
}

/// Inference endpoint handler: the request is queued per (backend, model)
/// and only forwarded to the resolved backend once a concurrency slot is free.
pub async fn queued_inference(
    State(state): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = path_of(&uri);
    let model = extract_model(&body);
    if model.trim().is_empty() || model.len() > MAX_MODEL_NAME_LEN {
        tracing::warn!(
            len = model.len(),
            "rejecting invalid or overly long model name"
        );
        return error_json(
            StatusCode::BAD_REQUEST,
            format!("invalid model name: must be non-empty and at most {MAX_MODEL_NAME_LEN} bytes"),
        );
    }

    let Some(backend) = state.select_backend(&model) else {
        tracing::warn!(model = %model, "no backend serves this model");
        return unroutable_model_response(&model, &state);
    };

    // Native Ollama paths only exist on Ollama. vLLM and llama.cpp only
    // expose the OpenAI-compatible API, so sending an Ollama-native request
    // to them would fail upstream with a confusing error.
    if !backend.native_paths && is_native_ollama_inference_path(uri.path()) {
        tracing::warn!(
            model = %model,
            backend = %backend.name,
            path = %uri.path(),
            "endpoint not supported by routed backend"
        );
        return incompatible_endpoint_response(&model, &backend, uri.path());
    }

    let caller_resolution = match resolve_caller(&state, &headers) {
        Ok(resolution) => resolution,
        Err(response) => return response,
    };
    let caller = caller_resolution.identity.clone();
    let forwarded_headers = if caller_resolution.strip_auth {
        strip_authorization(&headers)
    } else {
        headers.clone()
    };
    state.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
    state.metrics.attribute(&caller, CallerEvent::Requested);
    let Some(queue) = state.try_queue_for(&backend, &model) else {
        state.metrics.rejected_total.fetch_add(1, Ordering::Relaxed);
        state.metrics.attribute(&caller, CallerEvent::Rejected);
        tracing::warn!(
            model = %model,
            backend = %backend.name,
            "maximum number of active model queues reached; rejecting request"
        );
        return too_many_model_queues_response();
    };

    let respond = SharedResponse::new();
    let job = Job {
        id: state.next_job_id.fetch_add(1, Ordering::SeqCst),
        method,
        path,
        model: model.clone(),
        backend: Arc::clone(&backend),
        headers: filter_headers(&forwarded_headers),
        body,
        deadline: Instant::now() + state.wait_timeout,
        enqueued_at: Instant::now(),
        respond: respond.clone(),
        user: caller.clone(),
    };

    // Register the job as pending before it can be seen by the dispatcher,
    // so the dashboard can list and cancel it.
    let job_id = job.id;
    state.register_pending(
        job.id,
        crate::state::PendingJob {
            backend: backend.name.clone(),
            model: model.clone(),
            enqueued_at: job.enqueued_at,
            deadline: job.deadline,
            respond: respond.clone(),
            queue: Arc::clone(&queue),
            user: caller.clone(),
            is_async: false,
        },
    );

    if !queue.try_push(job, state.max_queue_per_model) {
        // Queue is full: unregister the orphan entry.
        state.take_pending(job_id);
        state.metrics.rejected_total.fetch_add(1, Ordering::Relaxed);
        state.metrics.attribute(&caller, CallerEvent::Rejected);
        let depth = queue.depth();
        tracing::warn!(
            model = %model,
            backend = %backend.name,
            depth,
            "queue full; rejecting request"
        );
        return queue_full_response(&model, depth);
    }
    state.metrics.queued_total.fetch_add(1, Ordering::Relaxed);
    state.metrics.attribute(&caller, CallerEvent::Queued);

    let mut guard = QueuedJobGuard {
        state: Arc::clone(&state),
        job_id,
        respond: respond.clone(),
        disarmed: false,
    };
    let response = respond
        .wait()
        .await
        .unwrap_or_else(|| error_json(StatusCode::GONE, "request aborted"));
    guard.disarmed = true;
    response
}

/// 400 for a request whose endpoint is not supported by the routed backend.
pub(crate) fn incompatible_endpoint_response(model: &str, backend: &Backend, path: &str) -> Response {
    error_json(
        StatusCode::BAD_REQUEST,
        format!(
            "model '{model}' is routed to backend '{}', which only supports the OpenAI-compatible API ('/v1/chat/completions', '/v1/completions', '/v1/embeddings', '/v1/responses'); '{path}' is not supported there",
            backend.name
        ),
    )
}

/// 400 for a request whose model is served by no configured backend.
pub(crate) fn unroutable_model_response(model: &str, state: &AppState) -> Response {
    let descriptions: Vec<String> = state
        .all_backends()
        .iter()
        .map(|backend| {
            if backend.catch_all {
                format!("{} (catch-all)", backend.name)
            } else {
                format!("{} serves {}", backend.name, backend.models.join(", "))
            }
        })
        .collect();
    error_json(
        StatusCode::BAD_REQUEST,
        format!(
            "model '{model}' is not served by any configured backend ({})",
            descriptions.join("; ")
        ),
    )
}

/// Any other endpoint (e.g. `/api/tags`, `/api/show`): forwarded directly to
/// the default (Ollama) backend without queueing. Mutating management
/// endpoints (`/api/delete`, `/api/pull`, `/api/create`, `/api/copy`,
/// `/api/push`) are blocked by default unless authorized.
pub async fn passthrough(
    State(state): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = path_of(&uri);
    // Unmatched dashboard paths must never leak to upstream — return 404.
    if path.starts_with("/dashboard/") {
        return error_json(StatusCode::NOT_FOUND, "not found");
    }
    let Some(default) = state.default_backend.as_ref() else {
        tracing::warn!(path = %path, "passthrough endpoint with no Ollama backend configured");
        return error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "non-inference endpoints are Ollama-specific and the Ollama backend is not configured (OLLAMA_URL is unset)",
        );
    };

    if is_mutating_admin_passthrough(&method, uri.path())
        && !admin_passthrough_allowed(&state, &headers)
    {
        tracing::warn!(
            method = %method,
            path = %uri.path(),
            "blocked unauthenticated mutating Ollama management endpoint"
        );
        return error_json(
            StatusCode::FORBIDDEN,
            format!(
                "mutating Ollama management endpoint '{} {}' is blocked by default",
                method,
                uri.path()
            ),
        );
    }

    let url = format!("{}{}", default.base_url, path);

    // Strip Authorization so Paddock's break-glass dashboard token or API keys
    // never leak upstream on passthrough endpoints (e.g. /api/pull, /api/tags).
    let safe_headers = strip_authorization(&headers);
    let mut request = state.upstream.request(method, &url);
    for (key, value) in filter_headers(&safe_headers).iter() {
        request = request.header(key, value);
    }
    if !body.is_empty() {
        request = request.body(body);
    }

    match request.send().await {
        Ok(upstream) => upstream_response(
            Arc::clone(&state.metrics),
            None,
            upstream,
            Vec::new(),
            (None, None),
            &CallerIdentity::anonymous(),
        ),
        Err(err) => {
            state
                .metrics
                .upstream_errors_total
                .fetch_add(1, Ordering::Relaxed);
            tracing::warn!(path = %path, error = %err, "upstream request failed");
            upstream_error_response(&err)
        }
    }
}

/// Builds an axum response that streams the upstream body, optionally
/// holding the queue concurrency permits for the duration of the stream.
pub(crate) fn upstream_response(
    metrics: Arc<Metrics>,
    queue: Option<Arc<ModelQueue>>,
    upstream: reqwest::Response,
    extra_headers: Vec<(String, String)>,
    permits: (Option<OwnedSemaphorePermit>, Option<ModelSlotPermit>),
    user: &CallerIdentity,
) -> Response {
    let status = upstream.status();

    let mut builder = Response::builder().status(status);
    // Forward the upstream's response headers, minus hop-by-hop and
    // length-specifying ones; the HTTP stack re-computes framing from the
    // actual body.
    for (key, value) in upstream.headers() {
        if is_hop_by_hop(key) || key == header::HOST || key == header::CONTENT_LENGTH {
            continue;
        }
        builder = builder.header(key, value);
    }
    if !upstream.headers().contains_key(header::CONTENT_TYPE) {
        builder = builder.header(header::CONTENT_TYPE, "application/octet-stream");
    }
    for (name, value) in extra_headers {
        // Parsed defensively: untrusted input (e.g. a hostile `model` string)
        // must never be able to crash the proxy.
        let Ok(name) = name.parse::<HeaderName>() else {
            continue;
        };
        let Ok(value) = value.parse::<HeaderValue>() else {
            continue;
        };
        builder = builder.header(name, value);
    }

    let stream = upstream.bytes_stream();
    let body = Body::from_stream(StreamingBody::new(
        stream,
        metrics,
        queue,
        permits,
        user.clone(),
    ));
    builder
        .body(body)
        .expect("status and headers built above are always valid")
}

pub(crate) fn queue_full_response(model: &str, depth: usize) -> Response {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(header::RETRY_AFTER, "2")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(error_json_body(format!(
            "paddock queue for model '{model}' is full ({depth} requests waiting); try again shortly"
        ))))
        .expect("static response")
}

pub(crate) fn too_many_model_queues_response() -> Response {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(header::RETRY_AFTER, "2")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(error_json_body(
            "too many distinct model queues active concurrently; try again shortly",
        )))
        .expect("static response")
}

pub(crate) fn queue_wait_timeout_response() -> Response {
    error_json(
        StatusCode::GATEWAY_TIMEOUT,
        "request timed out waiting for a free slot in the paddock queue",
    )
}

pub(crate) fn upstream_error_response(err: &reqwest::Error) -> Response {
    let reason = if err.is_timeout() {
        "backend request timed out"
    } else if err.is_connect() {
        "could not connect to backend"
    } else {
        "backend communication error"
    };
    error_json(
        StatusCode::BAD_GATEWAY,
        format!("upstream request failed: {reason}"),
    )
}

pub(crate) fn error_json(status: StatusCode, message: impl Into<String>) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(error_json_body(message)))
        .expect("static response")
}

fn error_json_body(message: impl Into<String>) -> String {
    let message = message.into();
    serde_json::to_string(&json!({ "error": message })).expect("error payload always serializes")
}

/// Liveness probe: always `200` while the proxy itself is serving.
/// No upstream probe, so a dead Ollama never restarts the proxy.
pub async fn health() -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// `GET /v1/models` — aggregates OpenAI-compatible model listings across all
/// configured backends (Ollama, vLLM, llama.cpp), filtered to the models each
/// backend actually serves according to Paddock's routing table.
pub async fn models_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = resolve_caller(&state, &headers) {
        return response;
    }

    let backends = state.all_backends();
    let results = futures_util::future::join_all(
        backends
            .iter()
            .map(|backend| fetch_backend_models(&state.upstream, backend)),
    )
    .await;

    let mut seen: HashSet<String> = HashSet::new();
    let mut data: Vec<serde_json::Value> = Vec::new();

    for (backend, maybe_models) in backends.iter().zip(results) {
        let Some(upstream_models) = maybe_models else {
            continue;
        };
        for item in upstream_models {
            let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            // Only expose models that actually route to this backend.
            let routes_here = state
                .select_backend(id)
                .is_some_and(|routed| Arc::ptr_eq(&routed, backend));
            if routes_here && seen.insert(id.to_string()) {
                data.push(item);
            }
        }
        // For reachable named backends, synthesize minimal OpenAI entries for
        // any explicitly configured model not returned in the upstream list so
        // discovery stays consistent with routing.
        if !backend.catch_all {
            for model in &backend.models {
                if seen.insert(model.clone()) {
                    data.push(json!({
                        "id": model,
                        "object": "model",
                        "owned_by": backend.name,
                    }));
                }
            }
        }
    }

    data.sort_by(|a, b| {
        a.get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .cmp(b.get("id").and_then(|v| v.as_str()).unwrap_or(""))
    });

    Json(json!({
        "object": "list",
        "data": data,
    }))
    .into_response()
}

/// `GET /v1/models/{*id}` — returns metadata for a single model from the
/// backend that serves it (404 if unroutable or absent).
pub async fn model_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = resolve_caller(&state, &headers) {
        return response;
    }
    let Some(backend) = state.select_backend(&id) else {
        return error_json(StatusCode::NOT_FOUND, format!("model '{id}' not found"));
    };
    let Some(upstream_models) = fetch_backend_models(&state.upstream, &backend).await else {
        return error_json(
            StatusCode::BAD_GATEWAY,
            format!("backend '{}' is unreachable", backend.name),
        );
    };
    if let Some(found) = upstream_models
        .into_iter()
        .find(|item| item.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
    {
        return Json(found).into_response();
    }
    if !backend.catch_all && backend.models.iter().any(|m| m == &id) {
        return Json(json!({
            "id": id,
            "object": "model",
            "owned_by": backend.name,
        }))
        .into_response();
    }
    error_json(StatusCode::NOT_FOUND, format!("model '{id}' not found"))
}

/// Queries a backend's `/v1/models` endpoint (bounded to 5 seconds, no client
/// auth headers forwarded). Returns `None` if the backend is unreachable or
/// returned an error status.
async fn fetch_backend_models(
    client: &reqwest::Client,
    backend: &Backend,
) -> Option<Vec<serde_json::Value>> {
    let url = format!("{}/v1/models", backend.base_url);
    let response = tokio::time::timeout(Duration::from_secs(5), client.get(&url).send())
        .await
        .ok()?
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body = tokio::time::timeout(Duration::from_secs(5), response.bytes())
        .await
        .ok()?
        .ok()?;
    let parsed: serde_json::Value = serde_json::from_slice(&body).ok()?;
    let list = parsed
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Some(list)
}

/// Probes all configured backends concurrently and returns `(name, reachable)`
/// pairs plus the overall readiness verdict.
pub(crate) async fn probe_all_backends(
    state: &AppState,
) -> (bool, Vec<(String, bool)>) {
    let backends = state.all_backends();
    let results = futures_util::future::join_all(
        backends
            .iter()
            .map(|backend| probe_backend(&state.upstream, backend)),
    )
    .await;
    let mut statuses = Vec::with_capacity(backends.len());
    let mut any_reachable = false;
    let mut default_ready: Option<bool> = None;
    for (backend, reachable) in backends.iter().zip(results) {
        statuses.push((backend.name.clone(), reachable));
        if let Some(default) = &state.default_backend {
            if Arc::ptr_eq(backend, default) {
                default_ready = Some(reachable);
            }
        }
        any_reachable |= reachable;
    }
    let ready = default_ready.unwrap_or(any_reachable);
    (ready, statuses)
}

/// Readiness probe. When the default (Ollama) backend is configured, readiness
/// requires it to answer — the same contract as before Ollama became optional.
/// Otherwise the proxy reports ready once any configured backend is reachable.
/// The body always reports per-backend reachability without exposing internal
/// upstream URLs.
pub async fn ready(State(state): State<Arc<AppState>>) -> Response {
    let (ready, statuses) = probe_all_backends(&state).await;
    let mut report = serde_json::Map::new();
    for (name, reachable) in statuses {
        report.insert(name, json!({ "reachable": reachable }));
    }
    if ready {
        Json(json!({ "status": "ready", "backends": report })).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready", "backends": report })),
        )
            .into_response()
    }
}

/// Probes a single backend's readiness endpoint (bounded to 3 seconds).
async fn probe_backend(client: &reqwest::Client, backend: &Backend) -> bool {
    let probe = client
        .get(format!("{}{}", backend.base_url, backend.probe_path))
        .send();
    matches!(
        tokio::time::timeout(Duration::from_secs(3), probe).await,
        Ok(Ok(response)) if response.status().is_success()
    )
}

/// Prometheus-style metrics.
pub async fn metrics(State(state): State<Arc<AppState>>) -> Response {
    use std::fmt::Write;

    let m = &state.metrics;
    let queue_stats: Vec<_> = state.all_queues().into_iter().map(|q| q.stats()).collect();
    let waiting: usize = queue_stats.iter().map(|s| s.waiting).sum();

    let mut text = String::new();
    let _ = writeln!(
        text,
        "# HELP paddock_requests_total Inference requests received on queued endpoints."
    );
    let _ = writeln!(text, "# TYPE paddock_requests_total counter");
    let _ = writeln!(
        text,
        "paddock_requests_total {}",
        m.requests_total.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        text,
        "# HELP paddock_queued_total Requests accepted into a model queue."
    );
    let _ = writeln!(text, "# TYPE paddock_queued_total counter");
    let _ = writeln!(
        text,
        "paddock_queued_total {}",
        m.queued_total.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        text,
        "# HELP paddock_rejected_total Requests rejected because a model queue was full."
    );
    let _ = writeln!(text, "# TYPE paddock_rejected_total counter");
    let _ = writeln!(
        text,
        "paddock_rejected_total {}",
        m.rejected_total.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        text,
        "# HELP paddock_queue_timeouts_total Requests rejected after exceeding the queue wait timeout."
    );
    let _ = writeln!(text, "# TYPE paddock_queue_timeouts_total counter");
    let _ = writeln!(
        text,
        "paddock_queue_timeouts_total {}",
        m.queue_timeouts_total.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        text,
        "# HELP paddock_upstream_errors_total Requests that failed at the upstream."
    );
    let _ = writeln!(text, "# TYPE paddock_upstream_errors_total counter");
    let _ = writeln!(
        text,
        "paddock_upstream_errors_total {}",
        m.upstream_errors_total.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        text,
        "# HELP paddock_active_requests Requests currently being served by the upstream (streaming included)."
    );
    let _ = writeln!(text, "# TYPE paddock_active_requests gauge");
    let _ = writeln!(
        text,
        "paddock_active_requests {}",
        m.active.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        text,
        "# HELP paddock_waiting_requests Requests waiting across all model queues."
    );
    let _ = writeln!(text, "# TYPE paddock_waiting_requests gauge");
    let _ = writeln!(text, "paddock_waiting_requests {waiting}");
    let _ = writeln!(
        text,
        "# HELP paddock_prompt_tokens_total Prompt tokens observed in queued inference responses."
    );
    let _ = writeln!(text, "# TYPE paddock_prompt_tokens_total counter");
    let _ = writeln!(
        text,
        "paddock_prompt_tokens_total {}",
        m.prompt_tokens_total.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        text,
        "# HELP paddock_completion_tokens_total Completion tokens observed in queued inference responses."
    );
    let _ = writeln!(text, "# TYPE paddock_completion_tokens_total counter");
    let _ = writeln!(
        text,
        "paddock_completion_tokens_total {}",
        m.completion_tokens_total.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        text,
        "# HELP paddock_async_jobs_stored Async jobs currently stored in memory."
    );
    let _ = writeln!(text, "# TYPE paddock_async_jobs_stored gauge");
    let _ = writeln!(text, "paddock_async_jobs_stored {}", state.async_jobs.size());
    let _ = writeln!(
        text,
        "# HELP paddock_async_jobs_bytes Total buffered response bytes held by stored async jobs."
    );
    let _ = writeln!(text, "# TYPE paddock_async_jobs_bytes gauge");
    let _ = writeln!(
        text,
        "paddock_async_jobs_bytes {}",
        state.async_jobs.total_bytes()
    );
    let _ = writeln!(
        text,
        "# HELP paddock_async_jobs_evicted_total Async jobs evicted due to count or byte capacity limits."
    );
    let _ = writeln!(text, "# TYPE paddock_async_jobs_evicted_total counter");
    let _ = writeln!(
        text,
        "paddock_async_jobs_evicted_total {}",
        state.async_jobs.evicted_total()
    );
    let _ = writeln!(
        text,
        "# HELP paddock_per_user_evicted_buckets_total Stale per-user tracking buckets evicted at capacity."
    );
    let _ = writeln!(text, "# TYPE paddock_per_user_evicted_buckets_total counter");
    let _ = writeln!(
        text,
        "paddock_per_user_evicted_buckets_total {}",
        m.evicted_buckets()
    );
    let _ = writeln!(
        text,
        "# HELP paddock_queue_depth Requests waiting per (backend, model)."
    );
    let _ = writeln!(text, "# TYPE paddock_queue_depth gauge");
    for s in &queue_stats {
        let _ = writeln!(
            text,
            "paddock_queue_depth{{backend=\"{}\",model=\"{}\"}} {}",
            escape_label(&s.backend),
            escape_label(&s.model),
            s.waiting
        );
    }
    let _ = writeln!(
        text,
        "# HELP paddock_model_active_requests Requests currently being served per (backend, model) (streaming included)."
    );
    let _ = writeln!(text, "# TYPE paddock_model_active_requests gauge");
    for s in &queue_stats {
        let _ = writeln!(
            text,
            "paddock_model_active_requests{{backend=\"{}\",model=\"{}\"}} {}",
            escape_label(&s.backend),
            escape_label(&s.model),
            s.active
        );
    }
    let _ = writeln!(
        text,
        "# HELP paddock_model_served_total Requests forwarded upstream per (backend, model)."
    );
    let _ = writeln!(text, "# TYPE paddock_model_served_total counter");
    for s in &queue_stats {
        let _ = writeln!(
            text,
            "paddock_model_served_total{{backend=\"{}\",model=\"{}\"}} {}",
            escape_label(&s.backend),
            escape_label(&s.model),
            s.served
        );
    }
    let _ = writeln!(
        text,
        "# HELP paddock_model_cancelled_total Queued requests cancelled per (backend, model)."
    );
    let _ = writeln!(text, "# TYPE paddock_model_cancelled_total counter");
    for s in &queue_stats {
        let _ = writeln!(
            text,
            "paddock_model_cancelled_total{{backend=\"{}\",model=\"{}\"}} {}",
            escape_label(&s.backend),
            escape_label(&s.model),
            s.cancelled
        );
    }

    Response::builder()
        .header(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )
        .body(Body::from(text))
        .expect("metrics response")
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Service description / landing page. Internal backend URLs are omitted so
/// unauthenticated callers cannot enumerate internal network topology.
pub async fn root(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let backends: serde_json::Map<String, serde_json::Value> = state
        .all_backends()
        .iter()
        .map(|backend| {
            (
                backend.name.clone(),
                json!({
                    "catch_all": backend.catch_all,
                    "native_paths": backend.native_paths,
                    "models": backend.models,
                }),
            )
        })
        .collect();
    let direct_proxy = if state.default_backend.is_some() {
        "read-only Ollama endpoints (e.g. GET /api/tags, POST /api/show) — forwarded to the default (Ollama) backend".to_string()
    } else {
        "no Ollama backend configured — non-inference endpoints return 503".to_string()
    };
    Json(json!({
        "service": "paddock",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Request-queueing reverse proxy for Ollama, vLLM and llama.cpp",
        "backends": backends,
        "endpoints": {
            "queued inference": [
                "POST /api/chat (Ollama only)",
                "POST /api/generate (Ollama only)",
                "POST /api/embed (Ollama only)",
                "POST /api/embeddings (Ollama only)",
                "POST /v1/chat/completions",
                "POST /v1/completions",
                "POST /v1/embeddings",
                "POST /v1/responses"
            ],
            "models": [
                "GET /v1/models",
                "GET /v1/models/{id}"
            ],
            "async jobs": [
                "POST /v1/jobs",
                "GET /v1/jobs/{token}",
                "DELETE /v1/jobs/{token}"
            ],
            "direct proxy": direct_proxy,
            "health": "GET /health (liveness)",
            "ready": "GET /ready (readiness)",
            "metrics": "GET /metrics",
            "dashboard": "GET /dashboard (HTML UI + JSON API for queues, wait times, token usage, job cancellation)"
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_model_from_json_body() {
        let body = Bytes::from_static(br#"{"model":"llama3","messages":[]}"#);
        assert_eq!(extract_model(&body), "llama3");
    }

    #[test]
    fn model_extraction_falls_back_to_unknown() {
        assert_eq!(extract_model(&Bytes::from_static(b"not json")), "unknown");
        assert_eq!(
            extract_model(&Bytes::from_static(br#"{"model": 42}"#)),
            "unknown"
        );
        assert_eq!(extract_model(&Bytes::from_static(b"")), "unknown");
    }

    #[test]
    fn strips_connection_specific_and_cookie_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("host", "example.com".parse().unwrap());
        headers.insert("content-length", "12".parse().unwrap());
        headers.insert("transfer-encoding", "chunked".parse().unwrap());
        headers.insert("cookie", "paddock_dashboard_token=secret".parse().unwrap());
        headers.insert("authorization", "Bearer token".parse().unwrap());
        headers.insert("accept", "application/json".parse().unwrap());

        let forwarded = filter_headers(&headers);
        assert!(!forwarded.contains_key("host"));
        assert!(!forwarded.contains_key("content-length"));
        assert!(!forwarded.contains_key("transfer-encoding"));
        assert!(!forwarded.contains_key("cookie"));
        assert!(forwarded.contains_key("authorization"));
        assert!(forwarded.contains_key("accept"));
    }

    #[test]
    fn escape_label_escapes_newlines() {
        assert_eq!(escape_label("a\nb"), "a\\nb");
        assert_eq!(escape_label("a\\b"), "a\\\\b");
        assert_eq!(escape_label("a\"b"), "a\\\"b");
    }

    #[test]
    fn path_of_keeps_query_string() {
        let uri: Uri = "/api/chat?model=x&y=z".parse().unwrap();
        assert_eq!(path_of(&uri), "/api/chat?model=x&y=z");
        let absolute: Uri = "http://127.0.0.1:8080/v1/chat/completions".parse().unwrap();
        assert_eq!(path_of(&absolute), "/v1/chat/completions");
    }
}
