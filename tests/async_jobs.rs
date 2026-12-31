//! End-to-end tests for async jobs (`POST /v1/jobs`, `GET /v1/jobs/{token}`).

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
use paddock::config::{ApiKeysConfig, Config};
use paddock::state::AppState;

// ─── mocks ────────────────────────────────────────────────────────────

fn ollama_mock() -> Router {
    Router::new()
        .route(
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
        .route(
            "/v1/chat/completions",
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

/// Slow mock — holds every request open for `delay`.
fn slow_mock(delay: Duration) -> Router {
    Router::new()
        .route(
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
        .route(
            "/v1/chat/completions",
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

/// Mock that echoes back a large body (used for the oversize test).
fn big_mock(total_bytes: usize) -> Router {
    Router::new()
        .route(
            "/api/chat",
            post(move |_headers: HeaderMap, _body: Bytes| async move {
                let body = "x".repeat(total_bytes);
                axum::Json(serde_json::json!({ "model": "test", "padding": body }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |_headers: HeaderMap, _body: Bytes| async move {
                let body = "x".repeat(total_bytes);
                axum::Json(serde_json::json!({ "model": "test", "padding": body }))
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
            "paddock-async-jobs-{}-{}",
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

/// Mirrors `tests/per_user_tracking.rs` config with sensible defaults.
fn test_config(addr: SocketAddr, users_file: PathBuf) -> Config {
    Config {
        users_file: Some(users_file.clone()),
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
        max_queue_per_model: 4,
        wait_timeout: Duration::from_secs(30),
        upstream_timeout: Duration::from_secs(10),
        upstream_max_duration: None,
        allow_admin_passthrough: false,
        require_inference_auth: false,
        dashboard_token: None,
        oidc: None,
        api_keys: ApiKeysConfig {
            file: users_file.with_file_name("api_keys.json"),
            master_key: None,
            file_key: None,
            dev_mode: false,
        },
        async_jobs_ttl: Duration::from_secs(60),
        async_jobs_max: 512,
        async_jobs_max_body_bytes: 16 * 1024 * 1024,
        async_jobs_max_total_bytes: 128 * 1024 * 1024,
        local_session_ttl_secs: 8 * 60 * 60,
        audit_file: None,
        audit_file_max_bytes: 5 * 1024 * 1024,
    }
}

// ─── request helpers ─────────────────────────────────────────────────

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let response = app.oneshot(request).await.expect("request succeeds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024)
        .await
        .expect("body reads");
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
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

fn sync_chat(model: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "model": model, "messages": [] }).to_string(),
        ))
        .expect("request")
}

fn post_job(model: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/v1/jobs")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "model": model, "messages": [] }).to_string(),
        ))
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
    let (status, headers, _) = send(
        app,
        post_form(
            "/dashboard/setup",
            "username=admin&password=a-very-long-password-123",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    set_cookie(&headers, "paddock_oidc_session").expect("session cookie")
}

async fn submit_job(app: Router, model: &str) -> (String, serde_json::Value) {
    let (status, _, body) = send(app, post_job(model)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "submit returns 202; body={body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("JSON envelope");
    (value["job_id"].as_str().unwrap().to_string(), value)
}

/// Polls `GET /v1/jobs/{token}` until the job leaves `queued` or the budget
/// runs out. Anonymous jobs are capability-only; owner-bound jobs need the
/// owner's cookie.
async fn poll_until_done(app: Router, token: &str) -> serde_json::Value {
    poll_until_done_with_cookie(app, token, None).await
}

async fn poll_until_done_with_cookie(
    app: Router,
    token: &str,
    cookie: Option<&str>,
) -> serde_json::Value {
    let uri = format!("/v1/jobs/{token}");
    for _ in 0..200 {
        let mut builder = Request::builder().method(Method::GET).uri(&uri);
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie.to_string());
        }
        let request = builder.body(Body::empty()).expect("request");
        let (status, _, body) = send(app.clone(), request).await;
        assert_eq!(status, StatusCode::OK, "get job returns 200; body={body}");
        let value: serde_json::Value = serde_json::from_str(&body).expect("JSON");
        if matches!(value["status"].as_str(), Some("completed") | Some("failed")) {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("job never left queued within budget");
}

// ─── tests ───────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn happy_path_submit_then_retrieve() {
    let tmp = TempDir::new("happy");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    let (token, envelope) = submit_job(app.clone(), "test").await;
    assert_eq!(envelope["status"], "queued");
    assert_eq!(envelope["job_id"], token);
    assert_eq!(envelope["poll_url"], format!("/v1/jobs/{token}"));
    assert!(envelope["expires_in_secs"].is_u64(), "expires_in_secs present");

    let job = poll_until_done(app.clone(), &token).await;
    assert_eq!(job["status"], "completed");
    assert_eq!(job["job_id"], token, "token is the only id exposed");
    assert!(job["internal_id"].is_null(), "internal id is never exposed");
    let response = job["response"].as_object().expect("response stored");
    assert_eq!(response["status_code"].as_u64(), Some(200));
    assert_eq!(response["body_encoding"], "utf8");
    let stored_body: serde_json::Value = serde_json::from_str(
        response["body"].as_str().expect("body is present"),
    )
    .expect("stored body is valid JSON");
    assert_eq!(stored_body["eval_count"], 5);
    assert_eq!(stored_body["prompt_eval_count"], 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submit_returns_202_before_any_assignment() {
    let tmp = TempDir::new("immediate");
    let addr = spawn(slow_mock(Duration::from_millis(400))).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file())).unwrap(),
    ));

    // The submit handler returns immediately even with the single global
    // slot saturated — the client is NOT held.
    let (status, _, _) = send(app.clone(), post_job("test")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_token_is_404() {
    let tmp = TempDir::new("unknown");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri("/v1/jobs/nope")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("unknown job"), "body={body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashboard_cancel_of_waiting_async_job_stores_cancelled_response() {
    let tmp = TempDir::new("cancel");
    let addr = spawn(slow_mock(Duration::from_millis(800))).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));
    let cookie = make_admin(app.clone()).await;

    // Saturate the single global slot with a sync request.
    let sync_task = tokio::spawn(send(app.clone(), sync_chat("test")));
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Submit the async job — it queues behind the sync request.
    let (token, _) = submit_job(app.clone(), "test").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The async job is listed in the waiting-jobs registry.
    let (status, _, body) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/jobs", &cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listing: serde_json::Value = serde_json::from_str(&body).unwrap();
    let waiting: Vec<u64> = listing["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|j| j["id"].as_u64())
        .collect();
    assert!(!waiting.is_empty(), "async job waits; listing={body}");
    assert_eq!(waiting.len(), 1, "only the async job waits; listing={body}");

    // Admin cancels it.
    let (status, _, _) = send(
        app.clone(),
        delete_with_cookie(&format!("/dashboard/api/jobs/{}", waiting[0]), &cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // GET now returns the cancelled response (stored), completed-ish.
    let job = poll_until_done(app.clone(), &token).await;
    assert_eq!(job["status"], "completed");
    let response = job["response"].as_object().expect("cancelled response stored");
    assert_eq!(
        response["status_code"].as_u64(),
        Some(410),
        "cancelled response is the dashboard 410 envelope"
    );

    let _ = sync_task.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_response_is_stored_as_error_envelope() {
    let tmp = TempDir::new("oversize");
    // ~64 KiB of body, cap at 1 KiB.
    let addr = spawn(big_mock(64 * 1024)).await;
    let mut cfg = test_config(addr, tmp.users_file());
    cfg.async_jobs_max_body_bytes = 1024;
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (token, _) = submit_job(app.clone(), "test").await;
    let job = poll_until_done(app.clone(), &token).await;

    assert_eq!(job["status"], "failed", "oversized response fails; job={job}");
    assert_eq!(
        job["failure_reason"], "response too large to store",
        "failure reason; job={job}"
    );
    let response = job["response"].as_object().expect("error envelope stored");
    assert_eq!(response["status_code"].as_u64(), Some(502));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_job_is_404() {
    let tmp = TempDir::new("expired");
    let addr = spawn(ollama_mock()).await;
    let mut cfg = test_config(addr, tmp.users_file());
    cfg.async_jobs_ttl = Duration::from_secs(1);
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (token, _) = submit_job(app.clone(), "test").await;
    let _ = poll_until_done(app.clone(), &token).await;

    // Wait past the 1-second TTL, then the token is unknown again.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/jobs/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "expired job is unknown; body={body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_job_is_attributed_to_caller() {
    let tmp = TempDir::new("attribution");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));
    let cookie = make_admin(app.clone()).await;

    // Session-carrying submit attributes to the admin.
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/jobs")
        .header("cookie", cookie.clone())
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "model": "test", "messages": [] }).to_string(),
        ))
        .expect("request");
    let (status, _, body) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
    let token = envelope["job_id"].as_str().unwrap().to_string();
    let _ = poll_until_done_with_cookie(app.clone(), &token, Some(&cookie)).await;

    // The admin's bucket saw the request.
    let (status, _, body) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/usage/users", &cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let snapshot: serde_json::Value = serde_json::from_str(&body).unwrap();
    let admin = snapshot["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["subject"] == "admin")
        .expect("admin row");
    assert_eq!(admin["requests"].as_u64(), Some(1));
    assert_eq!(admin["queued"].as_u64(), Some(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_timeout_stores_504_response() {
    let tmp = TempDir::new("wait-timeout");
    // 600 ms deadline, 1.5 s slow mock, 1 global slot saturated by a sync job
    // (the sync job outlives the async job's deadline).
    let addr = spawn(slow_mock(Duration::from_millis(1500))).await;
    let mut cfg = test_config(addr, tmp.users_file());
    cfg.wait_timeout = Duration::from_millis(600);
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let sync_task = tokio::spawn(send(app.clone(), sync_chat("test")));
    tokio::time::sleep(Duration::from_millis(100)).await;

    let (token, _) = submit_job(app.clone(), "test").await;

    // The async job waits ~1s (its deadline), then the dispatcher rejects it.
    let job = poll_until_done(app.clone(), &token).await;
    assert_eq!(job["status"], "completed", "job resolves; job={job}");
    let response = job["response"].as_object().expect("response stored");
    assert_eq!(
        response["status_code"].as_u64(),
        Some(504),
        "wait-timeout 504 stored; response={response:?}"
    );

    let _ = sync_task.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_removes_stored_job_and_404s_afterwards() {
    let tmp = TempDir::new("delete");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    let (token, _) = submit_job(app.clone(), "test").await;
    let _ = poll_until_done(app.clone(), &token).await;

    // DELETE → 200 + deleted marker.
    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::DELETE)
            .uri(format!("/v1/jobs/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "delete returns 200; body={body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["deleted"], true);
    assert_eq!(value["job_id"], token);

    // GET afterwards → 404.
    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/jobs/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "deleted job is unknown; body={body}");

    // DELETE again → 404 (nothing to delete).
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::DELETE)
            .uri(format!("/v1/jobs/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "repeat delete is 404");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_unknown_token_returns_404() {
    let tmp = TempDir::new("delete-unknown");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::DELETE)
            .uri("/v1/jobs/aaaaaaaaaaaaaaaaaaaaaa")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown token → 404; body={body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_jobs_listing_marks_async_jobs() {
    let tmp = TempDir::new("async-marker");
    let addr = spawn(slow_mock(Duration::from_millis(500))).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));
    let cookie = make_admin(app.clone()).await;

    // Saturate the global slot so the async job queues.
    let sync_task = tokio::spawn(send(app.clone(), sync_chat("test")));
    tokio::time::sleep(Duration::from_millis(120)).await;
    let (token, _) = submit_job(app.clone(), "test").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let (status, _, body) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/jobs", &cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listing: serde_json::Value = serde_json::from_str(&body).unwrap();
    let waiting = listing["jobs"].as_array().expect("jobs array");
    assert_eq!(waiting.len(), 1, "only the async job waits; listing={body}");
    assert_eq!(waiting[0]["is_async"], true, "async job carries the marker; listing={body}");

    let _ = sync_task.await;
    let _ = poll_until_done(app.clone(), &token).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_status_is_visible_while_forwarding() {
    let tmp = TempDir::new("running-status");
    let addr = spawn(slow_mock(Duration::from_millis(700))).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    // Saturate the single global slot so the async job queues first.
    let sync_task = tokio::spawn(send(app.clone(), sync_chat("test")));
    tokio::time::sleep(Duration::from_millis(120)).await;
    let (token, envelope) = submit_job(app.clone(), "test").await;
    assert_eq!(envelope["status"], "queued");

    // Poll until the job leaves the queued state — it should pass through
    // "running" while the upstream call is in flight.
    let uri = format!("/v1/jobs/{token}");
    let mut saw_running = false;
    for _ in 0..300 {
        let request = Request::builder()
            .method(Method::GET)
            .uri(&uri)
            .body(Body::empty())
            .expect("request");
        let (_, _, body) = send(app.clone(), request).await;
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        match value["status"].as_str() {
            Some("running") => {
                saw_running = true;
                break;
            }
            Some("completed") => break,
            Some("failed") => panic!("async job failed unexpectedly: {body}"),
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = sync_task.await;

    assert!(saw_running, "job must pass through running while forwarding; token={token}");

    // Final state: completed with the upstream body.
    let job = poll_until_done(app.clone(), &token).await;
    assert_eq!(job["status"], "completed");
    assert_eq!(job["response"]["status_code"], 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_can_cancel_a_waiting_async_job() {
    let tmp = TempDir::new("delete-cancels");
    let addr = spawn(slow_mock(Duration::from_millis(700))).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    // Saturate the single global slot so the async job queues behind it.
    let sync_task = tokio::spawn(send(app.clone(), sync_chat("test")));
    tokio::time::sleep(Duration::from_millis(120)).await;
    let (token, _) = submit_job(app.clone(), "test").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Caller cancels the waiting job.
    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::DELETE)
            .uri(format!("/v1/jobs/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "delete cancels; body={body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["cancelled"], true, "cancelled marker; body={body}");

    // The record stays; the collector stores the 410 envelope.
    let job = poll_until_done(app.clone(), &token).await;
    assert_eq!(job["status"], "completed");
    let response = job["response"].as_object().expect("cancelled response stored");
    assert_eq!(response["status_code"].as_u64(), Some(410), "410 envelope; job={job}");

    let _ = sync_task.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_removes_record_for_non_waiting_job() {
    let tmp = TempDir::new("delete-final");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    let (token, _) = submit_job(app.clone(), "test").await;
    let _ = poll_until_done(app.clone(), &token).await;

    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::DELETE)
            .uri(format!("/v1/jobs/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "delete returns 200; body={body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["deleted"], true);

    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/jobs/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "deleted job is unknown afterwards");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_bound_job_rejects_foreign_caller_and_anonymous() {
    let tmp = TempDir::new("owner-binding");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    // Admin submits an owner-bound job (session cookie → named caller).
    let admin_cookie = make_admin(app.clone()).await;
    let submit_request = Request::builder()
        .method(Method::POST)
        .uri("/v1/jobs")
        .header("cookie", admin_cookie.clone())
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "model": "test", "messages": [] }).to_string(),
        ))
        .expect("request");
    let (status, _, body) = send(app.clone(), submit_request).await;
    assert_eq!(status, StatusCode::ACCEPTED, "submit; body={body}");
    let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
    let token = envelope["job_id"].as_str().unwrap().to_string();

    // Create a second, viewer user and log in as them.
    let admin_users = Request::builder()
        .method(Method::POST)
        .uri("/dashboard/api/users")
        .header("cookie", admin_cookie.clone())
        .header("content-type", "application/json")
        .body(Body::from(
            "{\"id\":\"viewer\",\"password\":\"viewer-password-123456\",\"role\":\"viewer\"}",
        ))
        .expect("request");
    let (status, _, body) = send(app.clone(), admin_users).await;
    assert_eq!(status, StatusCode::CREATED, "create viewer; body={body}");

    let (status, headers, _) = send(
        app.clone(),
        post_form(
            "/dashboard/login",
            "username=viewer&password=viewer-password-123456",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "viewer login redirects");
    let viewer_cookie = set_cookie(&headers, "paddock_oidc_session").expect("viewer cookie");

    // The owner (admin) reads the job.
    let (status, _, _) = send(
        app.clone(),
        get_with_cookie(&format!("/v1/jobs/{token}"), &admin_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner reads the job");

    // The foreign viewer → 404 (never distinguishes ownership from absence).
    let (status, _, body) = send(
        app.clone(),
        get_with_cookie(&format!("/v1/jobs/{token}"), &viewer_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "foreign caller is 404; body={body}");

    // An anonymous request → 404 too (the job is owner-bound).
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/jobs/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "anonymous caller is 404");

    // The owner cancels via DELETE — the viewer gets 404 on the same delete.
    let (status, _, _) = send(
        app.clone(),
        delete_with_cookie(&format!("/v1/jobs/{token}"), &viewer_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "foreign viewer cannot delete");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anonymous_job_stays_capability_only() {
    let tmp = TempDir::new("anon-capability");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    // No auth at submit → the job has no owner and stays capability-only.
    let (token, _) = submit_job(app.clone(), "test").await;
    let job = poll_until_done(app.clone(), &token).await;
    assert_eq!(job["status"], "completed");

    // Anonymous retrieval works.
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/jobs/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "capability-only job is readable anonymously");

    // And the record can still be deleted anonymously.
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::DELETE)
            .uri(format!("/v1/jobs/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "capability-only job can be deleted anonymously");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cheap_poll_returns_status_only() {
    let tmp = TempDir::new("cheap-poll");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    let (token, _) = submit_job(app.clone(), "test").await;
    let _ = poll_until_done(app.clone(), &token).await;

    // status=min → minimal envelope.
    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/jobs/{token}?status=min"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "min poll; body={body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["job_id"], token);
    assert_eq!(value["status"], "completed");
    assert!(value.get("response").is_none(), "no buffered body; body={body}");
    assert!(value.get("created_at").is_none(), "no timestamps; body={body}");
    assert!(value.get("updated_at").is_none(), "no timestamps; body={body}");

    // A full poll still carries the full envelope.
    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/jobs/{token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["status"], "completed");
    assert!(value["response"].is_object(), "full poll still returns the stored body");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cheap_poll_rejects_unknown_status_values() {
    let tmp = TempDir::new("cheap-poll-bad");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    let (token, _) = submit_job(app.clone(), "test").await;
    let _ = poll_until_done(app.clone(), &token).await;

    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/jobs/{token}?status=bogus"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "bogus status mode; body={body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cheap_poll_respects_owner_binding() {
    let tmp = TempDir::new("cheap-poll-owner");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));

    // Owner-bound job (session cookie at submit → named caller).
    let cookie = make_admin(app.clone()).await;
    let submit_request = Request::builder()
        .method(Method::POST)
        .uri("/v1/jobs")
        .header("cookie", cookie.clone())
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "model": "test", "messages": [] }).to_string(),
        ))
        .expect("request");
    let (status, _, body) = send(app.clone(), submit_request).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
    let token = envelope["job_id"].as_str().unwrap().to_string();
    let _ = poll_until_done_with_cookie(app.clone(), &token, Some(&cookie)).await;

    // Owner's min-poll works.
    let (status, _, body) = send(
        app.clone(),
        get_with_cookie(&format!("/v1/jobs/{token}?status=min"), &cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner min-polls; body={body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["status"], "completed");

    // Anonymous min-poll → 404.
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/jobs/{token}?status=min"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "anonymous cannot cheap-poll an owned job");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_cancel_is_attributed_to_owner() {
    let tmp = TempDir::new("owner-cancel");
    let addr = spawn(slow_mock(Duration::from_millis(700))).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr, tmp.users_file())).unwrap()));
    let admin_cookie = make_admin(app.clone()).await;

    // Saturate the single global slot so the async job queues behind it.
    let sync_task = tokio::spawn(send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/api/chat")
            .header("cookie", admin_cookie.clone())
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "model": "test", "messages": [] }).to_string(),
            ))
            .expect("request"),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Admin submits an owner-bound job.
    let submit_request = Request::builder()
        .method(Method::POST)
        .uri("/v1/jobs")
        .header("cookie", admin_cookie.clone())
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "model": "test", "messages": [] }).to_string(),
        ))
        .expect("request");
    let (status, _, body) = send(app.clone(), submit_request).await;
    assert_eq!(status, StatusCode::ACCEPTED, "submit; body={body}");
    let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
    let token = envelope["job_id"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Owner cancels via the DELETE path.
    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::DELETE)
            .uri(format!("/v1/jobs/{token}"))
            .header("cookie", admin_cookie.clone())
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "delete cancels; body={body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["cancelled"], true);

    // The record stays; the owner can still poll and sees the 410 envelope.
    let job = poll_until_done_with_cookie(app.clone(), &token, Some(&admin_cookie)).await;
    assert_eq!(job["status"], "completed");
    assert_eq!(job["response"]["status_code"].as_u64(), Some(410));

    // The per-user snapshot shows the owner-side cancellation.
    let (status, _, body) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/usage/users", &admin_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "snapshot reads; body={body}");
    let snapshot: serde_json::Value = serde_json::from_str(&body).unwrap();
    let admin = snapshot["users"]
        .as_array()
        .expect("users")
        .iter()
        .find(|u| u["subject"] == "admin")
        .expect("admin row");
    assert!(
        admin["owner_cancellations"].as_u64().unwrap_or(0) >= 1,
        "owner-side cancellation attributed to admin; body={snapshot}"
    );
    assert!(
        admin["last_active_at"].as_str().is_some(),
        "last_active_at exposed; body={snapshot}"
    );

    let _ = sync_task.await;
}
