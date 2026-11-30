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
//! Inference endpoints (`/api/chat`, `/api/generate`, `/v1/chat/completions`,
//! `/v1/completions`) are queued. Each request is routed by its `model`
//! field to the backend that serves it (vLLM and llama.cpp are supported in
//! addition to Ollama; Ollama is optional — it is the catch-all backend when
//! configured, otherwise models must be explicitly listed for a named backend).
//! Everything else is proxied straight through to the default (Ollama) backend.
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

pub mod auth;
pub mod config;
pub mod dashboard;
pub mod oidc;
pub mod proxy;
pub mod queue;
pub mod state;

use std::sync::Arc;

use axum::middleware;
use axum::routing::{delete, get, post};
use axum::Router;
use tower_http::cors::CorsLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

use crate::state::AppState;

/// Builds the full HTTP application around `state`.
///
/// The dashboard routes live in a separate router so they can get a stricter
/// treatment: an auth middleware (when the token is configured) and no
/// permissive CORS layer — the dashboard is same-origin only. Everything else
/// (inference, health, metrics, passthrough) keeps the permissive CORS so
/// browser clients can talk to it from anywhere.
pub fn build_router(state: Arc<AppState>) -> Router {
    let base = Router::new()
        .route("/", get(proxy::root))
        .route("/health", get(proxy::health))
        .route("/ready", get(proxy::ready))
        .route("/metrics", get(proxy::metrics))
        .route("/api/chat", post(proxy::queued_inference))
        .route("/api/generate", post(proxy::queued_inference))
        .route("/v1/chat/completions", post(proxy::queued_inference))
        .route("/v1/completions", post(proxy::queued_inference))
        .fallback(proxy::passthrough)
        .layer(CorsLayer::permissive());

    let dashboard = Router::new()
        .route("/dashboard", get(dashboard::dashboard_page))
        .route(
            "/dashboard/login",
            get(auth::login_page).post(auth::login_submit),
        )
        .route("/dashboard/auth/login", get(oidc::oidc_login))
        .route("/dashboard/auth/callback", get(oidc::oidc_callback))
        .route("/dashboard/auth/logout", get(oidc::oidc_logout))
        .route("/dashboard/api/queues", get(dashboard::queues))
        .route("/dashboard/api/jobs", get(dashboard::jobs))
        .route("/dashboard/api/jobs/{id}", delete(dashboard::cancel_job))
        .route("/dashboard/api/usage", get(dashboard::usage))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            auth::require_dashboard_auth,
        ));

    Router::new()
        .merge(base)
        .merge(dashboard)
        .layer(RequestBodyLimitLayer::new(64 * 1024 * 1024))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
