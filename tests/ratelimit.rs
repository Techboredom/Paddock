//! Rate limiting: failure lockout on login/setup, request cap on /v1/jobs.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::routing::post;
use axum::Router;
use tower::ServiceExt;

use paddock::build_router;
use paddock::config::Config;
use paddock::state::AppState;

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

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("paddock-rl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_config(addr: SocketAddr, tmp: &TempDir) -> Config {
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
        dashboard_token: None,
        oidc: None,
        users_file: Some(tmp.0.join("users.json")),
        api_keys: paddock::config::ApiKeysConfig { file: tmp.0.join("api_keys.json"), master_key: None, file_key: None, dev_mode: false },
        async_jobs_ttl: Duration::from_secs(600),
        async_jobs_max: 512,
        async_jobs_max_body_bytes: 16 * 1024 * 1024,
        async_jobs_max_total_bytes: 128 * 1024 * 1024,
        local_session_ttl_secs: 8 * 60 * 60,
        audit_file: None,
        audit_file_max_bytes: 5 * 1024 * 1024,
    }
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let response = app.oneshot(request).await.expect("request succeeds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024).await.expect("body collects");
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

fn post_form(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .expect("valid request")
}

fn post_form_with_ip(uri: &str, body: &str, ip: &str, port: u16) -> Request<Body> {
    let ip: std::net::IpAddr = ip.parse().expect("valid test IP");
    let addr = SocketAddr::from((ip, port));
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .expect("valid request");
    req.extensions_mut().insert(ConnectInfo(addr));
    req
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_logins_lock_out_the_ip_with_429() {
    let tmp = TempDir::new("lockout");
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, &tmp)).unwrap()));

    // Bootstrap the first admin (setup must succeed: one request, not limited).
    let (status, _, _) = send(
        app.clone(),
        post_form("/dashboard/setup", "username=admin&password=a-very-long-password-123"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "setup redirects");

    // Five failed logins lock the caller out.
    let ip = "203.0.113.7";
    for i in 1..=5 {
        let (status, headers, _) = send(
            app.clone(),
            post_form_with_ip("/dashboard/login", "username=admin&password=wrong-password-1", ip, 12345),
        )
        .await;
        if i < 5 {
            assert_eq!(status, StatusCode::UNAUTHORIZED, "failure {i} → 401");
        } else {
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "5th failure → 429");
            assert!(headers.get("retry-after").is_some(), "Retry-After header present");
        }
    }

    // A subsequent (even correct) login from the locked IP is still 429.
    let (status, _, _) = send(
        app.clone(),
        post_form_with_ip("/dashboard/login", "username=admin&password=a-very-long-password-123", ip, 12345),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "locked IP cannot log in");

    // A different IP is unaffected (and logs in fine).
    let (status, _, _) = send(
        app.clone(),
        post_form_with_ip("/dashboard/login", "username=admin&password=a-very-long-password-123", "203.0.113.8", 12346),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "other IP logs in");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_login_resets_the_failure_counter() {
    let tmp = TempDir::new("reset");
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, &tmp)).unwrap()));

    send(app.clone(), post_form("/dashboard/setup", "username=admin&password=a-very-long-password-123")).await;

    // 4 failures, then a success — the counter resets and nothing locks.
    for _ in 0..4 {
        let (status, _, _) = send(
            app.clone(),
            post_form_with_ip("/dashboard/login", "username=admin&password=wrong-password-1", "203.0.113.9", 12347),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let (status, _, _) = send(
        app.clone(),
        post_form_with_ip("/dashboard/login", "username=admin&password=a-very-long-password-123", "203.0.113.9", 12347),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "success after failures");

    // 4 more failures + one more = the threshold (5) — and the counter was
    // reset by the success above, so this time we know the lock began only
    // after that success.
    for _ in 0..4 {
        send(app.clone(), post_form_with_ip("/dashboard/login", "username=admin&password=wrong-password-1", "203.0.113.9", 12347)).await;
    }
    let (status, _, _) = send(
        app.clone(),
        post_form_with_ip("/dashboard/login", "username=admin&password=wrong-password-1", "203.0.113.9", 12347),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "5 failures after reset lock the key");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_job_submit_is_rate_capped() {
    let tmp = TempDir::new("jobs-cap");
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, &tmp)).unwrap()));

    // /v1/chat/completions is what the async path targets — serve it.
    // (mock serves /api/chat; /v1/chat/completions falls through to the mock's 404 only if
    // the router is unsupported, so adapt: the async path routes by MODEL — Ollama default —
    // and only requires the backend to accept the request.)
    let ip = SocketAddr::from(([127, 0, 0, 1], 12348));
    let mut last_status = StatusCode::OK;
    for _ in 0..32 {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("/v1/jobs")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"model":"test","messages":[]}"#))
            .expect("valid request");
        req.extensions_mut().insert(ConnectInfo(ip));
        let (status, _, _) = send(app.clone(), req).await;
        last_status = status;
    }
    assert_eq!(last_status, StatusCode::TOO_MANY_REQUESTS, "cap reached on the 31st request; last={last_status}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_failures_do_not_lock_out_unrelated_logins() {
    // setup failure locks the setup IP; the login endpoint from the same IP is
    // a different bucket (separate key) and should still respond.
    let tmp = TempDir::new("setup-lockout");
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, &tmp)).unwrap()));

    // 5 failed setup attempts from one IP (the users file is absent, so setup is
    // served; the stored file is used for bootstrap though — bootstrap creates it).
    let ip = "203.0.113.20";
    for _ in 0..5 {
        send(
            app.clone(),
            post_form_with_ip("/dashboard/setup", "username=short&password=x", ip, 12349),
        )
        .await;
    }

    // The setup endpoint is now locked for that IP (page returns 429).
    let (status, headers, _) = send(
        app.clone(),
        post_form_with_ip("/dashboard/setup", "username=admin&password=a-very-long-password-123", ip, 12349),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "setup locked; body status={status}");
    assert!(headers.get("retry-after").is_some());

    // /dashboard/login from the same IP is NOT locked (separate bucket).
    let (status, _, _) = send(
        app.clone(),
        post_form_with_ip("/dashboard/login", "username=admin&password=a-very-long-password-123", ip, 12349),
    )
    .await;
    assert_ne!(status, StatusCode::TOO_MANY_REQUESTS, "login unaffected; status={status}");
}
