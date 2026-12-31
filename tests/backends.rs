//! End-to-end tests for multi-backend routing (Ollama, vLLM, llama.cpp).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Json;
use axum::Router;
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

use paddock::build_router;
use paddock::config::Config;
use paddock::state::AppState;

/// A mock model server. It echoes the incoming `host` header back as JSON,
/// so tests can tell exactly which server received the request.
fn mock_server() -> Router {
    async fn echo(headers: HeaderMap) -> Response {
        let host = headers
            .get("host")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "host": host }).to_string()))
            .expect("mock response")
    }

    let chat = |headers: HeaderMap, _body: Bytes| async move { echo(headers).await };
    let tags = |headers: HeaderMap| async move { echo(headers).await };
    let version = || async { Json(json!({ "version": "v0.1.0" })) };
    let models = || async { Json(json!({ "object": "list", "data": [] })) };

    Router::new()
        .route("/api/chat", post(chat))
        .route("/api/tags", get(tags))
        .route("/api/version", get(version))
        .route("/v1/chat/completions", post(chat))
        .route("/v1/models", get(models))
}

async fn spawn_mock() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock listener address");
    tokio::spawn(async move {
        axum::serve(listener, mock_server())
            .await
            .expect("mock serves");
    });
    addr
}

/// Spawns a mock that holds each request for `delay`.
async fn spawn_delayed_mock(delay: Duration) -> SocketAddr {
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::Arc;

    let inflight = Arc::new(AtomicIsize::new(0));
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |_headers: HeaderMap, _body: Bytes| {
            let inflight = inflight.clone();
            async move {
                let _now = inflight.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::time::sleep(delay).await;
                inflight.fetch_sub(1, Ordering::SeqCst);
                Json(json!({ "ok": true }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock listener address");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("mock serves");
    });
    addr
}

fn test_config(ollama_addr: SocketAddr) -> Config {
    Config {
        listen: "127.0.0.1:0".into(),
        upstream_url: Some(format!("http://{ollama_addr}")),
        vllm_url: None,
        vllm_models: Vec::new(),
        cpp_url: None,
        cpp_models: Vec::new(),
        global_concurrency: 4,
        model_concurrency: 1,
        ollama_concurrency: None,
        vllm_concurrency: None,
        cpp_concurrency: None,
        model_concurrency_overrides: std::collections::HashMap::new(),
        concurrency_file: None,
        max_queue_per_model: 8,
        wait_timeout: Duration::from_secs(30),
        upstream_timeout: Duration::from_secs(30),
        upstream_max_duration: None,
        allow_admin_passthrough: false,
        require_inference_auth: false,
        dashboard_token: None,
        oidc: None,
        users_file: None,
        api_keys: paddock::config::ApiKeysConfig { file: std::path::PathBuf::from("/var/lib/paddock/api_keys.json"), master_key: None, file_key: None, dev_mode: false },
        async_jobs_ttl: Duration::from_secs(600),
        async_jobs_max: 512,
        async_jobs_max_body_bytes: 16 * 1024 * 1024,
        async_jobs_max_total_bytes: 128 * 1024 * 1024,
        local_session_ttl_secs: 8 * 60 * 60,
        audit_file: None,
        audit_file_max_bytes: 5 * 1024 * 1024,
    }
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, String) {
    let response = app.oneshot(request).await.expect("request succeeds");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (
        status,
        String::from_utf8(bytes.to_vec()).expect("utf-8 body"),
    )
}

fn openai_request(model: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "model": model, "messages": [{"role": "user", "content": "hi"}] }).to_string(),
        ))
        .expect("valid request")
}

fn get_request(uri: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .expect("valid request")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_listed_for_vllm_is_routed_there() {
    let ollama_addr = spawn_mock().await;
    let vllm_addr = spawn_mock().await;

    let mut cfg = test_config(ollama_addr);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, body) = send(app, openai_request("qwen-32b")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(&vllm_addr.to_string()),
        "routed to vllm: {body}"
    );
    assert!(
        !body.contains(&ollama_addr.to_string()),
        "not routed to ollama: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlisted_model_falls_back_to_ollama() {
    let ollama_addr = spawn_mock().await;
    let vllm_addr = spawn_mock().await;

    let mut cfg = test_config(ollama_addr);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, body) = send(app, openai_request("some-other-model")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(&ollama_addr.to_string()),
        "routed to ollama: {body}"
    );
    assert!(
        !body.contains(&vllm_addr.to_string()),
        "not routed to vllm: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_path_on_vllm_is_rejected_with_400() {
    let ollama_addr = spawn_mock().await;
    let vllm_addr = spawn_mock().await;

    let mut cfg = test_config(ollama_addr);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "model": "qwen-32b", "messages": [] }).to_string(),
        ))
        .expect("valid request");
    let (status, body) = send(app, request).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("not supported"), "clear error: {body}");
    assert!(body.contains("vllm"), "error names the backend: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_path_on_ollama_still_works() {
    let ollama_addr = spawn_mock().await;
    let vllm_addr = spawn_mock().await;

    let mut cfg = test_config(ollama_addr);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "model": "unlisted-model", "messages": [] }).to_string(),
        ))
        .expect("valid request");
    let (status, body) = send(app, request).await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(&ollama_addr.to_string()),
        "routed to ollama: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_model_on_one_backend_is_serialized() {
    let ollama_addr = spawn_mock().await;
    let vllm_addr = spawn_delayed_mock(Duration::from_millis(400)).await;

    let mut cfg = test_config(ollama_addr);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let start = std::time::Instant::now();
    let (a, b) = tokio::join!(
        tokio::spawn(send(app.clone(), openai_request("qwen-32b"))),
        tokio::spawn(send(app.clone(), openai_request("qwen-32b"))),
    );
    let elapsed = start.elapsed();

    // Same model on the same backend is queued FIFO: roughly 2 x delay.
    assert!(
        elapsed >= Duration::from_millis(700),
        "same-model jobs are serialized: {elapsed:?}"
    );
    a.expect("task joins");
    b.expect("task joins");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn models_on_different_backends_run_concurrently() {
    let ollama_addr = spawn_mock().await;
    let vllm_addr = spawn_delayed_mock(Duration::from_millis(400)).await;
    let cpp_addr = spawn_delayed_mock(Duration::from_millis(400)).await;

    let mut cfg = test_config(ollama_addr);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    cfg.cpp_url = Some(format!("http://{cpp_addr}"));
    cfg.cpp_models = vec!["llama-70b".into()];

    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let start = std::time::Instant::now();
    let (a, b) = tokio::join!(
        tokio::spawn(send(app.clone(), openai_request("qwen-32b"))),
        tokio::spawn(send(app.clone(), openai_request("llama-70b"))),
    );
    let elapsed = start.elapsed();

    // Different models on different backends should overlap (roughly one
    // delay window, not two).
    assert!(
        elapsed < Duration::from_millis(700),
        "different backends run concurrently: {elapsed:?}"
    );
    let (status_a, _) = a.expect("task joins");
    let (status_b, _) = b.expect("task joins");
    assert_eq!(status_a, StatusCode::OK);
    assert_eq!(status_b, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readiness_reports_per_backend_reachability() {
    let ollama_addr = spawn_mock().await;
    let vllm_addr = spawn_mock().await;

    let mut cfg = test_config(ollama_addr);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, body) = send(app, get_request("/ready")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("\"ollama\""),
        "default backend reported: {body}"
    );
    assert!(body.contains("\"vllm\""), "named backend reported: {body}");
    assert!(body.contains("\"reachable\":true"), "both healthy: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metrics_labels_include_backend() {
    let ollama_addr = spawn_mock().await;
    let vllm_addr = spawn_mock().await;

    let mut cfg = test_config(ollama_addr);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, _body) = send(app.clone(), openai_request("qwen-32b")).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = send(app, get_request("/metrics")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("backend=\"vllm\""),
        "backend label present: {body}"
    );
    assert!(
        body.contains("model=\"qwen-32b\""),
        "model label present: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_stays_on_the_default_backend() {
    let ollama_addr = spawn_mock().await;
    let vllm_addr = spawn_mock().await;

    let mut cfg = test_config(ollama_addr);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, body) = send(app, get_request("/api/tags")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(&ollama_addr.to_string()),
        "passthrough targets ollama: {body}"
    );
    assert!(!body.contains(&vllm_addr.to_string()), "not vllm: {body}");
}

/// A config with no Ollama (default) backend at all — only named backends.
fn no_ollama_config(vllm_addr: SocketAddr) -> Config {
    let mut cfg = test_config(vllm_addr);
    cfg.upstream_url = None;
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    cfg
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_ollama_configured_still_routes_listed_models() {
    let vllm_addr = spawn_mock().await;
    let cfg = no_ollama_config(vllm_addr);
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, body) = send(app, openai_request("qwen-32b")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(&vllm_addr.to_string()), "routed to vllm: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_ollama_configured_unlisted_model_is_400_with_clear_error() {
    let vllm_addr = spawn_mock().await;
    let cfg = no_ollama_config(vllm_addr);
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, body) = send(app, openai_request("unlisted-model")).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("not served"), "clear error: {body}");
    assert!(body.contains("vllm"), "error names configured backend: {body}");
    assert!(body.contains("qwen-32b"), "error lists served models: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_ollama_configured_passthrough_is_503() {
    let vllm_addr = spawn_mock().await;
    let cfg = no_ollama_config(vllm_addr);
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, body) = send(app, get_request("/api/tags")).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body.contains("Ollama backend is not configured"),
        "clear error: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_ollama_configured_ready_when_a_backend_is_reachable() {
    let vllm_addr = spawn_mock().await;
    let cfg = no_ollama_config(vllm_addr);
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, body) = send(app, get_request("/ready")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"vllm\""), "named backend reported: {body}");
    assert!(!body.contains("ollama"), "ollama absent: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_ollama_configured_ready_503_when_nothing_is_reachable() {
    // Grab a port, then close it so the only backend is unreachable.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let dead_addr = listener.local_addr().expect("listener address");
    drop(listener);

    let cfg = no_ollama_config(dead_addr);
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, body) = send(app, get_request("/ready")).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("not_ready"), "clear error: {body}");
    assert!(body.contains("\"reachable\":false"), "backend reported down: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_ollama_configured_root_page_shows_named_backends_only() {
    let vllm_addr = spawn_mock().await;
    let cfg = no_ollama_config(vllm_addr);
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, body) = send(app, get_request("/")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"vllm\""), "named backend listed: {body}");
    assert!(!body.contains("\"ollama\""), "ollama absent: {body}");
}
