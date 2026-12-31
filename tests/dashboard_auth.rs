//! End-to-end tests for the dashboard token gate.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::routing::post;
use axum::Router;
use tower::ServiceExt;

use paddock::build_router;
use paddock::config::Config;
use paddock::state::AppState;

/// Mock Ollama-style upstream with a trivial JSON body.
fn mock() -> Router {
    Router::new().route(
        "/api/chat",
        post(|_headers: HeaderMap, _body: Bytes| async {
            axum::Json(serde_json::json!({ "done": true }))
        }),
    )
}

async fn spawn(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("listener address");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serves");
    });
    addr
}

fn token_config(addr: SocketAddr, token: Option<&str>) -> Config {
    Config {
        listen: "127.0.0.1:0".into(),
        upstream_url: Some(format!("http://{addr}")),
        vllm_url: None,
        vllm_models: Vec::new(),
        cpp_url: None,
        cpp_models: Vec::new(),
        global_concurrency: 1,
        model_concurrency: 1,
        ollama_concurrency: None,
        vllm_concurrency: None,
        cpp_concurrency: None,
        model_concurrency_overrides: std::collections::HashMap::new(),
        concurrency_file: None,
        max_queue_per_model: 16,
        wait_timeout: Duration::from_secs(30),
        upstream_timeout: Duration::from_secs(30),
        upstream_max_duration: None,
        allow_admin_passthrough: false,
        require_inference_auth: false,
        dashboard_token: token.map(|t| t.to_string()),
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

async fn send(app: Router, request: Request<Body>) -> (StatusCode, String, HeaderMap) {
    let response = app.oneshot(request).await.expect("request succeeds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body collects");
    (
        status,
        String::from_utf8(bytes.to_vec()).expect("utf-8 body"),
        headers,
    )
}

fn get(uri: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .expect("valid request")
}

fn post_form(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .expect("valid request")
}

const GOOD_TOKEN: &str = "test-token-1234567890";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unset_token_keeps_dashboard_open() {
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(AppState::new(token_config(addr, None)).unwrap()));

    let (status, _, _) = send(app, get("/dashboard")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn page_redirects_to_login_and_api_is_401_when_token_set() {
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(token_config(
            addr,
            Some(GOOD_TOKEN),
        ))
        .unwrap(),
    ));

    let (status, _, headers) = send(app.clone(), get("/dashboard")).await;
    assert_eq!(
        status,
        StatusCode::SEE_OTHER,
        "page should redirect to login"
    );
    assert_eq!(
        headers.get("location").map(|v| v.to_str().unwrap()),
        Some("/dashboard/login")
    );

    let (status, _, _) = send(app.clone(), get("/dashboard/api/queues")).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "API should be 401 without auth"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_accepts_bearer_header_and_cookie() {
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(token_config(
            addr,
            Some(GOOD_TOKEN),
        ))
        .unwrap(),
    ));

    // Bearer header works.
    let request = Request::builder()
        .method(Method::GET)
        .uri("/dashboard/api/queues")
        .header("authorization", format!("Bearer {GOOD_TOKEN}"))
        .body(Body::empty())
        .expect("valid request");
    let (status, _, _) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::OK);

    // A bogus bearer token does not.
    let request = Request::builder()
        .method(Method::GET)
        .uri("/dashboard/api/queues")
        .header("authorization", "Bearer nope")
        .body(Body::empty())
        .expect("valid request");
    let (status, _, _) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Cookie works.
    let request = Request::builder()
        .method(Method::GET)
        .uri("/dashboard/api/queues")
        .header("cookie", format!("paddock_dashboard_token={GOOD_TOKEN}"))
        .body(Body::empty())
        .expect("valid request");
    let (status, _, _) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_submit_sets_cookie_and_redirects() {
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(token_config(
            addr,
            Some(GOOD_TOKEN),
        ))
        .unwrap(),
    ));

    let (status, _, headers) = send(
        app.clone(),
        post_form("/dashboard/login", format!("token={GOOD_TOKEN}").as_str()),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get("location").map(|v| v.to_str().unwrap()),
        Some("/dashboard")
    );
    let set_cookie = headers
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .expect("set-cookie header");
    assert!(
        set_cookie.contains("paddock_dashboard_token="),
        "cookie: {set_cookie}"
    );
    assert!(
        set_cookie.contains("HttpOnly"),
        "httponly cookie: {set_cookie}"
    );

    // The login page is public.
    let (status, body, _) = send(app.clone(), get("/dashboard/login")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Paddock"), "login page shown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_submit_rejects_wrong_token() {
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(token_config(
            addr,
            Some(GOOD_TOKEN),
        ))
        .unwrap(),
    ));

    let (status, body, headers) = send(
        app.clone(),
        post_form("/dashboard/login", "token=wrong-token-123456"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        body.contains("not recognised"),
        "failure message shown: {body}"
    );
    assert!(headers.get("set-cookie").is_none(), "no cookie on failure");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_job_and_usage_are_gated_too() {
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(token_config(
            addr,
            Some(GOOD_TOKEN),
        ))
        .unwrap(),
    ));

    // Without auth, usage and jobs listing are rejected.
    for uri in ["/dashboard/api/usage", "/dashboard/api/jobs"] {
        let (status, _, _) = send(app.clone(), get(uri)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} gated");
    }

    // With auth, usage works.
    let request = Request::builder()
        .method(Method::GET)
        .uri("/dashboard/api/usage")
        .header("authorization", format!("Bearer {GOOD_TOKEN}"))
        .body(Body::empty())
        .expect("valid request");
    let (status, body, _) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("totals"), "usage body: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashboard_page_with_valid_cookie_renders() {
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(token_config(
            addr,
            Some(GOOD_TOKEN),
        ))
        .unwrap(),
    ));

    let request = Request::builder()
        .method(Method::GET)
        .uri("/dashboard")
        .header("cookie", format!("paddock_dashboard_token={GOOD_TOKEN}"))
        .body(Body::empty())
        .expect("valid request");
    let (status, body, _) = send(app, request).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<title>Paddock dashboard</title>"));
}
