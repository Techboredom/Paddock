//! End-to-end tests for per-user attribution on the inference path.

use std::net::SocketAddr;
use std::path::PathBuf;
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

/// Mock Ollama-style upstream with eval counts.
fn ollama_mock() -> Router {
    Router::new().route(
        "/api/chat",
        post(|_headers: HeaderMap, _body: Bytes| async {
            axum::Json(serde_json::json!({
                "model": "test",
                "eval_count": 5,
                "prompt_eval_count": 7,
                "done": true
            }))
        }),
    )
}

/// Slow mock that holds requests open (so jobs can be observed waiting).
fn slow_mock(delay: Duration) -> Router {
    Router::new().route(
        "/api/chat",
        post(move |_headers: HeaderMap, _body: Bytes| {
            let delay = delay;
            async move {
                tokio::time::sleep(delay).await;
                axum::Json(serde_json::json!({
                    "model": "test",
                    "eval_count": 5,
                    "prompt_eval_count": 7,
                    "done": true
                }))
            }
        }),
    )
}

async fn spawn(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serves");
    });
    addr
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "paddock-per-user-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn users_file(&self) -> PathBuf {
        self.0.join("users.json")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn local_config(addr: SocketAddr, users_file: PathBuf) -> Config {
    Config {
        users_file: Some(users_file),
        api_keys: paddock::config::ApiKeysConfig { file: std::path::PathBuf::from("/var/lib/paddock/api_keys.json"), master_key: None, file_key: None, dev_mode: false },
        async_jobs_ttl: Duration::from_secs(600),
        async_jobs_max: 512,
        async_jobs_max_body_bytes: 16 * 1024 * 1024,
        async_jobs_max_total_bytes: 128 * 1024 * 1024,
        local_session_ttl_secs: 8 * 60 * 60,
        audit_file: None,
        audit_file_max_bytes: 5 * 1024 * 1024,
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
    }
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, String, HeaderMap) {
    let response = app.oneshot(request).await.expect("request succeeds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.expect("body reads");
    (status, String::from_utf8_lossy(&bytes).to_string(), headers)
}

fn get_request(uri: &str) -> Request<Body> {
    Request::builder().method(Method::GET).uri(uri).body(Body::empty()).expect("request")
}

fn get_with_cookie(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("cookie", cookie.to_string())
        .body(Body::empty())
        .expect("request")
}

fn post_form(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .expect("request")
}

fn chat_request(model: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::json!({ "model": model, "messages": [] }).to_string()))
        .expect("request")
}

fn chat_request_with_cookie(model: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .header("cookie", cookie.to_string())
        .body(Body::from(serde_json::json!({ "model": model, "messages": [] }).to_string()))
        .expect("request")
}

fn delete_with_cookie(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::DELETE)
        .uri(uri)
        .header("cookie", cookie.to_string())
        .body(Body::empty())
        .expect("request")
}

fn set_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with(name))
        .and_then(|v| v.split(';').next())
        .map(|s| s.to_string())
}

async fn make_admin(app: Router) -> String {
    let (status, _, headers) = send(
        app,
        post_form("/dashboard/setup", "username=admin&password=a-very-long-password-123"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "setup redirects");
    set_cookie(&headers, "paddock_oidc_session")
        .expect("session cookie")
}

async fn per_user_snapshot(app: Router, cookie: &str) -> serde_json::Value {
    let request = get_with_cookie("/dashboard/api/usage/users", cookie);
    let (status, body, _) = send(app, request).await;
    assert_eq!(status, StatusCode::OK, "per-user usage reads; body={body}");
    serde_json::from_str(&body).expect("JSON body")
}

fn get_request_with_bearer(uri: &str, bearer: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::empty())
        .expect("request")
}

/// First named-row entry in a snapshot (anonymous/break-glass rows excluded).
fn named_rows(snapshot: &serde_json::Value) -> Vec<&serde_json::Value> {
    snapshot["users"]
        .as_array()
        .expect("users array")
        .iter()
        .filter(|u| u["kind"] == "named")
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn valid_session_is_attributed_to_subject() {
    let tmp = TempDir::new("named");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(local_config(addr, tmp.users_file())).unwrap()));
    let cookie = make_admin(app.clone()).await;

    // One request with the admin session cookie.
    let (status, _, _) = send(app.clone(), chat_request_with_cookie("test", &cookie)).await;
    assert_eq!(status, StatusCode::OK);

    let snapshot = per_user_snapshot(app.clone(), &cookie).await;
    let named = named_rows(&snapshot);
    assert_eq!(named.len(), 1, "one named row, body={snapshot}");
    assert_eq!(named[0]["subject"], "admin");
    assert_eq!(named[0]["requests"].as_u64(), Some(1));
    assert_eq!(named[0]["queued"].as_u64(), Some(1));
    assert_eq!(named[0]["prompt"].as_u64(), Some(7));
    assert_eq!(named[0]["completion"].as_u64(), Some(5));
    assert_eq!(named[0]["waiting_jobs"].as_u64(), Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_session_attributes_to_anonymous() {
    let tmp = TempDir::new("anon");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(local_config(addr, tmp.users_file())).unwrap()));
    let admin_cookie = make_admin(app.clone()).await;

    // The inference request carries NO credentials — it is anonymous.
    let (status, _, _) = send(app.clone(), chat_request("test")).await;
    assert_eq!(status, StatusCode::OK);

    // The admin reads the snapshot (endpoint is admin-only).
    let snapshot = per_user_snapshot(app.clone(), &admin_cookie).await;
    let users = snapshot["users"].as_array().expect("users array");
    let anonym = users.iter().find(|u| u["subject"] == "anonymous").expect("anonymous row");
    assert_eq!(anonym["requests"].as_u64(), Some(1));
    assert_eq!(anonym["queued"].as_u64(), Some(1));
    assert_eq!(anonym["prompt"].as_u64(), Some(7));
    assert_eq!(anonym["completion"].as_u64(), Some(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn break_glass_token_attributes_to_break_glass_not_named() {
    let tmp = TempDir::new("breakglass");
    let addr = spawn(ollama_mock()).await;
    let mut cfg = local_config(addr, tmp.users_file());
    cfg.dashboard_token = Some("break-glass-token-123456".to_string());
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    // No session; the shared token is bearer-only.
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .header("authorization", "Bearer break-glass-token-123456")
        .body(Body::from(serde_json::json!({ "model": "test", "messages": [] }).to_string()))
        .expect("request");
    let (status, _, _) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::OK);

    let request = get_request_with_bearer("/dashboard/api/usage/users", "break-glass-token-123456");
    let (status, body, _) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::OK, "break-glass admin reads the snapshot; body={body}");
    let snapshot: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rows = snapshot["users"].as_array().expect("users array");
    let break_glass = rows.iter().find(|u| u["subject"] == "break-glass").expect("break-glass row");
    assert_eq!(break_glass["kind"], "break-glass");
    assert_eq!(break_glass["requests"].as_u64(), Some(1));
    // Nobody named, and the break-glass token is never a named identity.
    assert!(named_rows(&snapshot).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_request_is_attributed() {
    let tmp = TempDir::new("rejected");
    let addr = spawn(slow_mock(Duration::from_millis(500))).await;
    let mut cfg = local_config(addr, tmp.users_file());
    cfg.max_queue_per_model = 1;
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));
    let admin_cookie = make_admin(app.clone()).await;

    // Occupy the single global slot.
    let first = tokio::spawn(send(app.clone(), chat_request("test")));
    tokio::time::sleep(Duration::from_millis(80)).await;

    // This request queues; the mock holds it so the queue stays one-deep.
    let second = tokio::spawn(send(app.clone(), chat_request("test")));
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Third request is queued (max_queue_per_model=1)...
    let third = tokio::spawn(send(app.clone(), chat_request("test")));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Fourth request: queue full → 503.
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::json!({ "model": "test", "messages": [] }).to_string()))
        .expect("request");
    let (status, _, _) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "queue full rejects");

    // The anonymous bucket saw one rejected request. The named bucket saw zero.
    let snapshot = per_user_snapshot(app.clone(), &admin_cookie).await;
    let anonymous = snapshot["users"]
        .as_array()
        .expect("users")
        .iter()
        .find(|u| u["subject"] == "anonymous")
        .expect("anonymous row");
    assert_eq!(anonymous["rejected"].as_u64(), Some(1), "one rejected; body={snapshot}");

    // Clean up the in-flight requests.
    let _ = first.await;
    let _ = second.await;
    let _ = third.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_is_attributed_to_the_acting_admin() {
    let tmp = TempDir::new("cancel");
    let addr = spawn(slow_mock(Duration::from_millis(500))).await;
    let app = build_router(Arc::new(
        AppState::new(local_config(addr, tmp.users_file())).unwrap(),
    ));
    let cookie = make_admin(app.clone()).await;

    // Occupy the single global slot.
    let first = tokio::spawn(send(app.clone(), chat_request_with_cookie("test", &cookie)));
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Cancel the second waiting job.
    let second = tokio::spawn(send(app.clone(), chat_request_with_cookie("test", &cookie)));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (status, body, _) = send(app.clone(), get_with_cookie("/dashboard/api/jobs", &cookie)).await;
    assert_eq!(status, StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    let waiting: Vec<u64> = body["jobs"]
        .as_array()
        .expect("jobs")
        .iter()
        .filter_map(|j| j["id"].as_u64())
        .collect();
    assert!(!waiting.is_empty(), "a waiting job exists");

    for job_id in waiting {
        let (status, _, _) = send(
            app.clone(),
            delete_with_cookie(&format!("/dashboard/api/jobs/{job_id}"), &cookie),
        )
        .await;
        assert!(
            status == StatusCode::OK || status == StatusCode::NOT_FOUND,
            "cancel returns 200 or 404; got {status}"
        );
    }

    let snapshot = per_user_snapshot(app.clone(), &cookie).await;
    let admin = named_rows(&snapshot);
    assert!(!admin.is_empty(), "admin row exists");
    let cancelled = admin.iter().find(|u| u["subject"] == "admin").expect("admin row");
    assert!(
        cancelled["cancellations"].as_u64().unwrap_or(0) >= 1,
        "cancellation attributed to admin; body={snapshot}"
    );

    let _ = first.await;
    let _ = second.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_user_endpoint_is_admin_only() {
    let tmp = TempDir::new("admin-gate");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(local_config(addr, tmp.users_file())).unwrap(),
    ));
    let cookie = make_admin(app.clone()).await;

    // Admin can read it.
    let (status, _, _) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/usage/users", &cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Unauthenticated → 401 (middleware).
    let (status, _, _) = send(app.clone(), get_request("/dashboard/api/usage/users")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_snapshot_when_no_requests_yet() {
    let tmp = TempDir::new("empty");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(local_config(addr, tmp.users_file())).unwrap(),
    ));
    let cookie = make_admin(app.clone()).await;

    let snapshot = per_user_snapshot(app.clone(), &cookie).await;
    assert_eq!(snapshot["users"].as_array().expect("users").len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_side_cancellation_and_last_seen() {
    let tmp = TempDir::new("owner-cancel");
    let addr = spawn(slow_mock(Duration::from_millis(500))).await;
    let app = build_router(Arc::new(
        AppState::new(local_config(addr, tmp.users_file())).unwrap(),
    ));
    let admin = make_admin(app.clone()).await;

    // Create a named user and log in as them.
    let (status, body, _headers) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/dashboard/api/users")
            .header("content-type", "application/json")
            .header("cookie", admin.to_string())
            .body(Body::from(
                "{\"id\":\"alice\",\"password\":\"alice-password-123456\",\"role\":\"viewer\"}",
            ))
            .unwrap(),
    )
    .await;
    assert!(status.is_success(), "alice created: status={status} body={body}");
    let (_, _, headers) = send(
        app.clone(),
        post_form("/dashboard/login", "username=alice&password=alice-password-123456"),
    )
    .await;
    let alice = set_cookie(&headers, "paddock_oidc_session").expect("alice cookie");

    // Occupy the single global slot with the admin so alice's job queues.
    let first = tokio::spawn(send(app.clone(), chat_request_with_cookie("test", &admin)));
    tokio::time::sleep(Duration::from_millis(80)).await;

    let second = tokio::spawn(send(app.clone(), chat_request_with_cookie("test", &alice)));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Admin cancels alice's waiting job.
    let (_, body, _) = send(app.clone(), get_with_cookie("/dashboard/api/jobs", &admin)).await;
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    let waiting: Vec<u64> = body["jobs"]
        .as_array()
        .expect("jobs")
        .iter()
        .filter_map(|j| j["id"].as_u64())
        .collect();
    assert!(!waiting.is_empty(), "a waiting job exists");

    for job_id in waiting {
        let (status, _, _) = send(
            app.clone(),
            delete_with_cookie(&format!("/dashboard/api/jobs/{job_id}"), &admin),
        )
        .await;
        assert!(
            status == StatusCode::OK || status == StatusCode::NOT_FOUND,
            "cancel returns 200 or 404; got {status}"
        );
    }

    let snapshot = per_user_snapshot(app.clone(), &admin).await;
    let rows = named_rows(&snapshot);
    let alice_row = rows.iter().find(|u| u["subject"] == "alice").expect("alice row");
    let last_seen = alice_row["last_active_at"].as_str().map(str::to_string);
    assert!(
        last_seen.is_some(),
        "last_active_at exposed for alice; body={snapshot}"
    );
    assert!(
        alice_row["owner_cancellations"].as_u64().unwrap_or(0) >= 1,
        "owner-side cancellation attributed to alice; body={snapshot}"
    );
    let admin_row = rows.iter().find(|u| u["subject"] == "admin").expect("admin row");
    assert!(
        admin_row["cancellations"].as_u64().unwrap_or(0) >= 1,
        "operator-side cancellation attributed to admin; body={snapshot}"
    );

    let _ = first.await;
    let _ = second.await;
}
