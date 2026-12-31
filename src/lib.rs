//! Paddock: a request-queueing reverse proxy for Ollama, vLLM and llama.cpp.
//!
//! When agents fire several LLM requests at a model server at once, the
//! server can get overwhelmed: duplicate model contexts in memory, scheduler
//! thrash, request timeouts, or outright OOM. Paddock sits in front of the
//! server and turns those chaotic bursts into a predictable, bounded queue:
//!
//! * **Per-model FIFO queues** — requests for the same model are served in
//!   order, one at a time by default (configurable).
//! * **Global concurrency cap** — at most N requests are in flight to Ollama
//!   across all models at once.
//! * **Backpressure** — when a model's queue is full, new requests get a fast
//!   `503` + `Retry-After` instead of piling up.
//! * **Wait deadline** — requests that sit in the queue too long are rejected
//!   with `504`, so agents fail fast instead of hanging.
//! * **Streaming-safe accounting** — concurrency slots are held until the
//!   response stream is actually delivered (or the client disconnects).
//!
//! Inference endpoints (`/api/chat`, `/api/generate`, `/api/embed`,
//! `/api/embeddings`, `/v1/chat/completions`, `/v1/completions`,
//! `/v1/embeddings`) are queued. Each request is routed by its `model`
//! field to the backend that serves it (vLLM and llama.cpp are supported in
//! addition to Ollama; Ollama is optional — it is the catch-all backend when
//! configured, otherwise models must be explicitly listed for a named backend).
//! Read-only non-inference endpoints are proxied to the default (Ollama)
//! backend; mutating management endpoints (`/api/delete`, `/api/pull`, …) are
//! blocked by default unless explicitly authorized.
//! `/health` is an always-200 liveness probe; `/ready` reports per-backend
//! reachability (503 until the default backend answers, or until any backend
//! answers when no default is configured).
//!
//! A self-contained dashboard (`/dashboard`) shows queue status, recent wait
//! times, token usage, and lets an operator cancel waiting jobs; its JSON API
//! lives under `/dashboard/api/*`. When `PADDOCK_DASHBOARD_TOKEN` is set the
//! dashboard is guarded by that token.
//!
//! OIDC (Keycloak) authentication for the dashboard is enabled by setting
//! `PADDOCK_OIDC_ISSUER_URL`, `PADDOCK_OIDC_CLIENT_ID` and
//! `PADDOCK_OIDC_REDIRECT_URI`. Users authenticate through the provider;
//! the shared token remains as a break-glass admin fallback that always works.

pub mod api_keys;
pub mod audit;
pub mod async_jobs;
pub mod auth;
pub mod users;
pub mod config;
pub mod dashboard;
pub mod oidc;
pub mod proxy;
pub mod ratelimit;
pub mod queue;
pub mod state;

use std::sync::Arc;

use axum::http::Method;
use axum::middleware;
use axum::routing::{delete, get, patch, post, put};
use axum::Router;
use tower_http::cors::{Any, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

use crate::state::AppState;

/// Builds the full HTTP application around `state`.
///
/// The dashboard routes live in a separate router so they can get a stricter
/// treatment: an auth middleware (when the token or OIDC is configured) and no
/// permissive CORS layer — the dashboard is same-origin only. Inference and
/// read-only endpoints allow cross-origin `GET`/`POST`/`HEAD`/`OPTIONS` (never
/// `DELETE`) so browser clients can talk to the inference API without enabling
/// cross-origin destructive calls.
pub fn build_router(state: Arc<AppState>) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::HEAD, Method::OPTIONS])
        .allow_headers(Any);

    let base = Router::new()
        .route("/", get(proxy::root))
        .route("/health", get(proxy::health))
        .route("/ready", get(proxy::ready))
        .route("/metrics", get(proxy::metrics))
        .route("/api/chat", post(proxy::queued_inference))
        .route("/api/generate", post(proxy::queued_inference))
        .route("/api/embed", post(proxy::queued_inference))
        .route("/api/embeddings", post(proxy::queued_inference))
        .route("/v1/chat/completions", post(proxy::queued_inference))
        .route("/v1/completions", post(proxy::queued_inference))
        .route("/v1/embeddings", post(proxy::queued_inference))
        .route("/v1/responses", post(proxy::queued_inference))
        .route("/v1/models", get(proxy::models_list))
        .route("/v1/models/{*id}", get(proxy::model_get))
        .route("/v1/jobs", post(async_jobs::submit_job))
        .route("/v1/jobs/{token}", get(async_jobs::get_job).delete(async_jobs::delete_job))
        .fallback(proxy::passthrough)
        .layer(cors);

    let dashboard = Router::new()
        .route("/dashboard", get(dashboard::dashboard_page))
        .route(
            "/dashboard/login",
            get(auth::login_page).post(auth::login_submit),
        )
        .route("/dashboard/logged-out", get(auth::logged_out_page))
        .route("/dashboard/auth/login", get(oidc::oidc_login))
        .route("/dashboard/auth/callback", get(oidc::oidc_callback))
        .route(
            "/dashboard/auth/logout",
            get(oidc::oidc_logout).post(oidc::oidc_logout),
        )
        .route("/dashboard/api/me", get(dashboard::me))
        .route("/dashboard/api/me/password", post(dashboard::me_change_password))
        .route("/dashboard/api/backends", get(dashboard::backends_status))
        .route("/dashboard/api/concurrency", get(dashboard::concurrency_status))
        .route(
            "/dashboard/api/concurrency/overrides",
            put(dashboard::set_model_concurrency_override)
                .delete(dashboard::delete_model_concurrency_override),
        )
        .route("/dashboard/api/queues", get(dashboard::queues))
        .route("/dashboard/api/jobs", get(dashboard::jobs))
        .route("/dashboard/api/jobs/{id}", delete(dashboard::cancel_job))
        .route("/dashboard/api/usage", get(dashboard::usage))
        .route(
            "/dashboard/api/usage/users",
            get(dashboard::users_usage),
        )
        .route(
            "/dashboard/api/users",
            get(dashboard::users_list).post(dashboard::users_create),
        )
        .route(
            "/dashboard/api/users/{id}",
            patch(dashboard::users_update).delete(dashboard::users_remove),
        )
        .route(
            "/dashboard/api/users/{id}/password",
            post(dashboard::users_reset_password),
        )
        .route(
            "/dashboard/api/keys",
            get(dashboard::keys_list).post(dashboard::keys_create),
        )
        .route(
            "/dashboard/api/keys/{id}",
            delete(dashboard::keys_revoke),
        )
        .route(
            "/dashboard/api/admin/keys",
            get(dashboard::admin_keys_list),
        )
        .route(
            "/dashboard/api/admin/keys/rotate",
            post(dashboard::admin_keys_rotate),
        )
        .route(
            "/dashboard/api/admin/keys/{id}",
            delete(dashboard::admin_keys_revoke),
        )
        .route(
            "/dashboard/setup",
            get(auth::setup_page).post(auth::setup_submit),
        );

    // The auth middleware lives at the top level so it runs for every
    // /dashboard/* path (including unmatched ones) — the role table is
    // default-deny, so an unknown dashboard route is never proxied to
    // Ollama by accident.
    Router::new()
        .merge(base)
        .merge(dashboard)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            auth::require_dashboard_auth,
        ))
        .layer(RequestBodyLimitLayer::new(64 * 1024 * 1024))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
