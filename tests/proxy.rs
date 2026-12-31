//! End-to-end tests for the passthrough path and the health/metrics endpoints.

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

/// A mock Ollama that echoes its incoming `host`, `cookie` and `x-client-marker`
/// headers back as JSON, and marks its responses with an upstream header.
fn mock_ollama() -> Router {
    async fn echo(headers: HeaderMap) -> Response {
        let host = headers
            .get("host")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let marker = headers
            .get("x-client-marker")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let cookie = headers
            .get("cookie")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        Response::builder()
            .status(StatusCode::OK)
            .header("x-upstream-marker", "yes")
            .header("etag", "\"abc\"")
            .body(Body::from(
                json!({ "host": host, "client_marker": marker, "cookie": cookie }).to_string(),
            ))
            .expect("mock response")
    }
    let tags = |headers: HeaderMap| async move { echo(headers).await };
    let chat = |headers: HeaderMap, _body: Bytes| async move { echo(headers).await };
    Router::new()
        .route("/api/tags", get(tags))
        .route("/api/chat", post(chat))
        .route(
            "/api/version",
            get(|| async { Json(json!({ "version": "v0.1.0" })) }),
        )
}

async fn spawn_mock() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock listener address");
    tokio::spawn(async move {
        axum::serve(listener, mock_ollama())
            .await
            .expect("mock serves");
    });
    addr
}

fn test_config(addr: SocketAddr) -> Config {
    Config {
        listen: "127.0.0.1:0".into(),
        upstream_url: Some(format!("http://{addr}")),
        vllm_url: None,
        vllm_models: Vec::new(),
        cpp_url: None,
        cpp_models: Vec::new(),
        global_concurrency: 2,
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

async fn send(app: Router, request: Request<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
    let response = app.oneshot(request).await.expect("request succeeds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (
        status,
        headers,
        String::from_utf8(bytes.to_vec()).expect("utf-8 body"),
    )
}

fn get_request(uri: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .expect("valid request")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_forwards_response_headers_and_strips_host() {
    let addr = spawn_mock().await;
    let state = Arc::new(AppState::new(test_config(addr)).unwrap());
    let app = build_router(state);

    let request = Request::builder()
        .method(Method::GET)
        .uri("/api/tags")
        .header("host", "client-host.example.com")
        .header("cookie", "paddock_dashboard_token=super-secret-token")
        .header("x-client-marker", "hello")
        .body(Body::empty())
        .expect("valid request");
    let (status, headers, body) = send(app, request).await;

    assert_eq!(status, StatusCode::OK);
    // Upstream response headers are forwarded to the client.
    assert_eq!(
        headers
            .get("x-upstream-marker")
            .map(|v| v.to_str().unwrap()),
        Some("yes")
    );
    assert_eq!(
        headers.get("etag").map(|v| v.to_str().unwrap()),
        Some("\"abc\"")
    );
    // The upstream saw the proxy's host (re-set from the URL), never the
    // client's host or cookies, and did receive the arbitrary client header.
    assert!(
        body.contains("127.0.0.1"),
        "mock saw the upstream host: {body}"
    );
    assert!(
        !body.contains("client-host.example.com"),
        "client host was stripped: {body}"
    );
    assert!(
        !body.contains("super-secret-token"),
        "client cookie was stripped: {body}"
    );
    assert!(
        body.contains("hello"),
        "arbitrary client headers are forwarded: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_blocks_destructive_admin_endpoints_by_default() {
    let addr = spawn_mock().await;
    let state = Arc::new(AppState::new(test_config(addr)).unwrap());
    let app = build_router(state);

    for (method, uri) in [
        (Method::DELETE, "/api/delete"),
        (Method::POST, "/api/pull"),
        (Method::POST, "/api/create"),
        (Method::POST, "/api/push"),
        (Method::POST, "/api/copy"),
    ] {
        let request = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name":"llama3"}"#))
            .expect("valid request");
        let (status, _headers, body) = send(app.clone(), request).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{method} {uri} should be blocked by default: {body}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_inference_rejects_overly_long_or_empty_model_names() {
    let addr = spawn_mock().await;
    let state = Arc::new(AppState::new(test_config(addr)).unwrap());
    let app = build_router(state.clone());

    let long_model = "m".repeat(300);
    for bad_model in ["", "   ", long_model.as_str()] {
        let payload = json!({ "model": bad_model, "messages": [] }).to_string();
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/chat")
            .header("content-type", "application/json")
            .body(Body::from(payload))
            .expect("valid request");
        let (status, _headers, _body) = send(app.clone(), request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    assert!(
        state.all_queues().is_empty(),
        "rejected model names must not allocate queues"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_request_forwards_headers_and_marks_response() {
    let addr = spawn_mock().await;
    let state = Arc::new(AppState::new(test_config(addr)).unwrap());
    let app = build_router(state);

    let payload = json!({ "model": "test", "messages": [] }).to_string();
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .header("host", "client-host.example.com")
        .header("x-client-marker", "hello")
        .body(Body::from(payload))
        .expect("valid request");
    let (status, headers, body) = send(app, request).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get("x-paddock-model").map(|v| v.to_str().unwrap()),
        Some("test")
    );
    assert!(headers.get("x-paddock-queue-wait-ms").is_some());
    // The upstream's own response headers are still forwarded.
    assert_eq!(
        headers
            .get("x-upstream-marker")
            .map(|v| v.to_str().unwrap()),
        Some("yes")
    );
    // The mock echoed the host it received; it must not be the client's host.
    assert!(
        body.contains("127.0.0.1"),
        "mock saw the upstream host: {body}"
    );
    assert!(!body.contains("client-host.example.com"));
    assert!(body.contains("hello"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_is_always_ok_and_ready_reports_upstream() {
    let addr = spawn_mock().await;
    let state = Arc::new(AppState::new(test_config(addr)).unwrap());
    let app = build_router(state);

    let (status, _headers, body) = send(app.clone(), get_request("/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("\"ok\""),
        "health is a plain liveness probe: {body}"
    );

    let (status, _headers, body) = send(app, get_request("/ready")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("\"ready\""),
        "readiness reflects upstream: {body}"
    );
    assert!(
        !body.contains(&addr.to_string()),
        "ready endpoint does not disclose internal upstream URL: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readiness_is_503_when_upstream_is_unreachable() {
    // Grab a port, then close it so the upstream is unreachable.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let dead_addr = listener.local_addr().expect("listener address");
    drop(listener);

    let state = Arc::new(AppState::new(test_config(dead_addr)).unwrap());
    let app = build_router(state);

    let (status, _headers, body) = send(app.clone(), get_request("/health")).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "liveness is unaffected by the dead upstream: {body}"
    );

    let (status, _headers, body) = send(app, get_request("/ready")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("not_ready"), "body explains why: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metrics_reports_counters_and_label_escapes() {
    let addr = spawn_mock().await;
    let state = Arc::new(AppState::new(test_config(addr)).unwrap());
    let app = build_router(state);

    let payload = json!({ "model": "test\nmodel", "messages": [] }).to_string();
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .body(Body::from(payload))
        .expect("valid request");
    let (status, _headers, _body) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::OK);

    let (status, _headers, body) = send(app, get_request("/metrics")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("paddock_requests_total 1"),
        "counters present: {body}"
    );
    // A model containing a newline must be escaped in the label, not break
    // the Prometheus text format.
    assert!(body.contains("test\\nmodel"), "label is escaped: {body}");
    assert!(
        !body.contains("model=\"test\nmodel\""),
        "no raw newline in label: {body}"
    );
}
