use std::sync::Arc;

use anyhow::{Context, Result};
use paddock::build_router;
use paddock::config::Config;
use paddock::state::AppState;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,paddock=debug")),
        )
        .init();

    let cfg = Config::from_env().context("invalid configuration")?;
    tracing::info!(
        listen = %cfg.listen,
        ollama_url = ?cfg.upstream_url,
        vllm_url = ?cfg.vllm_url,
        cpp_url = ?cfg.cpp_url,
        global_concurrency = cfg.global_concurrency,
        model_concurrency = cfg.model_concurrency,
        model_concurrency_overrides = ?cfg.model_concurrency_overrides,
        concurrency_file = ?cfg.concurrency_file,
        max_queue_per_model = cfg.max_queue_per_model,
        wait_timeout_secs = cfg.wait_timeout.as_secs(),
        dashboard_auth = cfg.dashboard_token.is_some(),
        "paddock starting"
    );

    let state = Arc::new(AppState::new(cfg.clone()).context("failed to initialize application state")?);
    let app = build_router(state);

    let listener = tokio::net::TcpListener::bind(&cfg.listen)
        .await
        .context("failed to bind listen address")?;
    let addr = listener
        .local_addr()
        .context("listener has no local address")?;
    tracing::info!(%addr, "listening");

    // Connection info is plumbed for the rate limiter (per-client-IP keys).
    let listener_with_info = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    axum::serve(listener, listener_with_info)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("server failed")?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(%err, "failed to install ctrl-c handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                tracing::error!(%err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {
            tracing::info!("SIGINT received; finishing in-flight requests");
        }
        () = terminate => {
            tracing::info!("SIGTERM received; finishing in-flight requests");
        }
    }
}
