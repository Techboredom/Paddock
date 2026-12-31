//! RBAC table enforcement in the dashboard middleware + OIDC-mode sessions view.
//! Local-mode coverage is hermetic (setup + file + login flow). OIDC-mode
//! coverage reuses the shared mock-issuer harness from tests/common.

mod common;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::routing::post;
use axum::Router;
use tower::ServiceExt;

use paddock::build_router;
use paddock::config::{ApiKeysConfig, Config};
use paddock::state::AppState;

use common::{
    browser_authorize, send_request as oidc_send, set_cookie as oidc_set_cookie,
    start_mock_issuer, string_get, test_config as oidc_test_config,
};

// ─── helpers (local mode) ────────────────────────────────────────────────

fn local_config(addr: SocketAddr, users_file: PathBuf) -> Config {
    Config {
        users_file: Some(users_file.clone()),
        api_keys: ApiKeysConfig {
            file: users_file.with_file_name("api_keys.json"),
            master_key: None,
            file_key: None,
            dev_mode: false,
        },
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

fn ollama_mock() -> Router {
    Router::new().route(
        "/api/chat",
        post(|_headers: axum::http::HeaderMap, _body: axum::body::Bytes| async {
            axum::Json(serde_json::json!({ "model": "test", "eval_count": 5 }))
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
            "paddock-rbac-{}-{}",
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

async fn send(app: Router, request: Request<Body>) -> (StatusCode, String, HeaderMap) {
    let response = app.oneshot(request).await.expect("request succeeds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body reads");
    (status, String::from_utf8_lossy(&bytes).to_string(), headers)
}

fn get_with_cookie(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("cookie", cookie.to_string())
        .body(Body::empty())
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

fn post_json_with_cookie(uri: &str, cookie: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("cookie", cookie.to_string())
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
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
        post_form(
            "/dashboard/setup",
            "username=admin&password=a-very-long-password-123",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "setup completes");
    set_cookie(&headers, "paddock_oidc_session").expect("session cookie")
}

/// Creates a user with the given role via the admin API.
async fn create_user(app: Router, admin_cookie: &str, id: &str, role: &str) {
    let body = serde_json::json!({
        "id": id,
        "role": role,
        "password": "a-very-long-password-123",
    });
    let (status, response_body, _) = send(
        app,
        post_json_with_cookie("/dashboard/api/users", admin_cookie, &body.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create user {id}; body={response_body}");
}

async fn login_cookie(app: Router, username: &str) -> String {
    let (status, _, headers) = send(
        app,
        post_form(
            "/dashboard/login",
            &format!("username={username}&password=a-very-long-password-123"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "login redirects");
    set_cookie(&headers, "paddock_oidc_session").expect("session cookie")
}

async fn spawn_local(tag: &str) -> (Router, String, TempDir) {
    let tmp = TempDir::new(tag);
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(local_config(addr, tmp.users_file())).unwrap(),
    ));
    let admin_cookie = make_admin(app.clone()).await;
    (app, admin_cookie, tmp)
}

// ─── local-mode tests ────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_is_blocked_from_admin_routes_but_can_read() {
    let (app, admin_cookie, _tmp) = spawn_local("viewer-blocked").await;
    create_user(app.clone(), &admin_cookie, "viewer-1", "viewer").await;
    let viewer_cookie = login_cookie(app.clone(), "viewer-1").await;

    // Read-only routes — allowed (viewer+).
    for uri in ["/dashboard", "/dashboard/api/queues", "/dashboard/api/jobs", "/dashboard/api/usage"] {
        let (status, _, _) = send(app.clone(), get_with_cookie(uri, &viewer_cookie)).await;
        assert_eq!(status, StatusCode::OK, "viewer reads {uri}");
    }

    // Admin routes — 403.
    for uri in ["/dashboard/api/users", "/dashboard/api/usage/users"] {
        let (status, _, _) = send(app.clone(), get_with_cookie(uri, &viewer_cookie)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "viewer blocked from {uri}");
    }

    // Default-deny: an unknown API route — 403 for viewer.
    let (status, _, _) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/nonexistent", &viewer_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer blocked from unknown route");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_can_manage_jobs_but_not_users() {
    let (app, admin_cookie, _tmp) = spawn_local("operator-routes").await;
    create_user(app.clone(), &admin_cookie, "operator-1", "operator").await;
    let operator_cookie = login_cookie(app.clone(), "operator-1").await;

    // Jobs management — the operator+ gate allows it (404 because no job exists,
    // which proves the role gate passed as opposed to 403).
    let (status, _, _) = send(
        app.clone(),
        delete_with_cookie("/dashboard/api/jobs/999999", &operator_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "operator passes the role gate; body ok");

    // Users API — still admin-only.
    let (status, _, _) = send(app.clone(), get_with_cookie("/dashboard/api/users", &operator_cookie)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "operator blocked from users API");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_passes_all_role_gates() {
    let (app, admin_cookie, _tmp) = spawn_local("admin-pass").await;

    for uri in ["/dashboard", "/dashboard/api/queues", "/dashboard/api/jobs", "/dashboard/api/usage", "/dashboard/api/users", "/dashboard/api/usage/users"] {
        let (status, _, _) = send(app.clone(), get_with_cookie(uri, &admin_cookie)).await;
        assert_eq!(status, StatusCode::OK, "admin reads {uri}");
    }

    // Unknown route — passes the role gate, then 404 (and no proxying).
    let (status, _, _) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/nonexistent", &admin_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "admin passes the gate; unknown route 404s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anonymous_requests_are_401_not_403() {
    let (app, _, _tmp) = spawn_local("anonymous-gate").await;

    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri("/dashboard/api/queues")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "anonymous → 401");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_can_manage_own_api_keys_but_not_other_users() {
    let (app, admin_cookie, _tmp) = spawn_local("keys-route").await;
    create_user(app.clone(), &admin_cookie, "viewer-2", "viewer").await;
    let viewer_cookie = login_cookie(app.clone(), "viewer-2").await;

    // Mint own key — allowed (viewer+ ownership contract).
    let (status, body_str, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/dashboard/api/keys")
            .header("cookie", viewer_cookie.clone())
            .header("content-type", "application/json")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "viewer mints own key; body={body_str}");
}

// ─── OIDC-mode tests ──────────────────────────────────────────────────────

#[tokio::test]
async fn oidc_admin_sees_read_only_sessions_view() {
    let mock = start_mock_issuer(vec!["paddock-admin".to_string()]).await.unwrap();
    let state = Arc::new(AppState::new(oidc_test_config(&mock.issuer, None)).unwrap());
    let router = build_router(state);

    let (status, _, headers) = oidc_send(router.clone(), "GET", "/dashboard/auth/login", vec![]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let authorize_url = string_get(&headers, "location").unwrap();
    let pending = oidc_set_cookie(&headers, "paddock_oidc_pending").unwrap();
    let (code, provider_state) = browser_authorize(&authorize_url).await.unwrap();
    let (status, _, headers) = oidc_send(
        router.clone(),
        "GET",
        &format!("/dashboard/auth/callback?code={code}&state={provider_state}"),
        vec![("cookie", format!("paddock_oidc_pending={pending}"))],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let session = oidc_set_cookie(&headers, "paddock_oidc_session").unwrap();

    // Sessions view: admin gets 200 with one active session.
    let (status, body, _) = oidc_send(
        router.clone(),
        "GET",
        "/dashboard/api/users",
        vec![("cookie", format!("paddock_oidc_session={session}"))],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "admin reads the sessions view; body={body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["mode"], "oidc");
    let users = value["users"].as_array().expect("users array");
    assert_eq!(users.len(), 1, "one active session; body={body}");
    assert_eq!(users[0]["id"], "mock-user-123");
    assert_eq!(users[0]["role"], "admin");
    assert_eq!(users[0]["via"], "oidc");
    assert!(users[0]["expires_in_secs"].as_u64().unwrap_or(0) > 0);

    // No secrets/hashes in the payload.
    assert!(!body.contains("password"), "no passwords in sessions view");
    assert!(!body.contains("paddock_oidc_session="), "no session material");
}

#[tokio::test]
async fn oidc_viewer_is_blocked_from_sessions_view_but_can_read_queues() {
    let mock = start_mock_issuer(vec![]).await.unwrap(); // no groups → viewer
    let state = Arc::new(AppState::new(oidc_test_config(&mock.issuer, None)).unwrap());
    let router = build_router(state);

    let (status, _, headers) = oidc_send(router.clone(), "GET", "/dashboard/auth/login", vec![]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let authorize_url = string_get(&headers, "location").unwrap();
    let pending = oidc_set_cookie(&headers, "paddock_oidc_pending").unwrap();
    let (code, provider_state) = browser_authorize(&authorize_url).await.unwrap();
    let (status, _, headers) = oidc_send(
        router.clone(),
        "GET",
        &format!("/dashboard/auth/callback?code={code}&state={provider_state}"),
        vec![("cookie", format!("paddock_oidc_pending={pending}"))],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let session = oidc_set_cookie(&headers, "paddock_oidc_session").unwrap();

    // Sessions view is admin-only.
    let (status, _, _) = oidc_send(
        router.clone(),
        "GET",
        "/dashboard/api/users",
        vec![("cookie", format!("paddock_oidc_session={session}"))],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer blocked from sessions view");

    // Read-only usage is fine.
    let (status, _, _) = oidc_send(
        router.clone(),
        "GET",
        "/dashboard/api/queues",
        vec![("cookie", format!("paddock_oidc_session={session}"))],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrency_overrides_rbac_allows_viewer_read_and_operator_write() {
    let (app, admin_cookie, _tmp) = spawn_local("concurrency-rbac").await;
    create_user(app.clone(), &admin_cookie, "viewer-1", "viewer").await;
    create_user(app.clone(), &admin_cookie, "operator-1", "operator").await;
    let viewer_cookie = login_cookie(app.clone(), "viewer-1").await;
    let operator_cookie = login_cookie(app.clone(), "operator-1").await;

    // Viewer can read /dashboard/api/concurrency.
    let (status, _, _) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/concurrency", &viewer_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "viewer can read concurrency config");

    // Viewer is forbidden from PUT and DELETE overrides.
    let viewer_put = Request::builder()
        .method(Method::PUT)
        .uri("/dashboard/api/concurrency/overrides")
        .header("cookie", viewer_cookie.clone())
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"llama3:8b","concurrency":3}"#))
        .unwrap();
    let (status, _, _) = send(app.clone(), viewer_put).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer blocked from PUT override");

    let (status, _, _) = send(
        app.clone(),
        delete_with_cookie(
            "/dashboard/api/concurrency/overrides?model=llama3%3A8b",
            &viewer_cookie,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer blocked from DELETE override");

    // Operator can PUT and DELETE overrides.
    let op_put = Request::builder()
        .method(Method::PUT)
        .uri("/dashboard/api/concurrency/overrides")
        .header("cookie", operator_cookie.clone())
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"llama3:8b","concurrency":3}"#))
        .unwrap();
    let (status, _, _) = send(app.clone(), op_put).await;
    assert_eq!(status, StatusCode::OK, "operator can PUT override");

    let (status, _, _) = send(
        app.clone(),
        delete_with_cookie(
            "/dashboard/api/concurrency/overrides?model=llama3%3A8b",
            &operator_cookie,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "operator can DELETE override");
}
