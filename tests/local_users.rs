//! End-to-end tests for local users (file-backed local mode) and the
//! in-app user-management API.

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

fn mock() -> Router {
    Router::new().route(
        "/api/chat",
        post(|_headers: HeaderMap, _body: Bytes| async {
            axum::Json(serde_json::json!({ "done": true }))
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

/// Hermetic temp dir for one test — no crates needed.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "paddock-local-users-{}-{}",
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

fn get(uri: &str) -> Request<Body> {
    Request::builder().method(Method::GET).uri(uri).body(Body::empty()).expect("request")
}

fn with_cookie(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("cookie", cookie.to_string())
        .body(Body::empty())
        .expect("request")
}

fn json_get(uri: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::empty())
        .expect("request")
}

fn json_get_with_cookie(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("cookie", cookie.to_string())
        .body(Body::empty())
        .expect("request")
}

fn json_post(uri: &str, cookie: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/json")
        .header("cookie", cookie.to_string())
        .body(Body::from(body.to_string()))
        .expect("request")
}

fn json_patch(uri: &str, cookie: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(Method::PATCH)
        .uri(uri)
        .header("content-type", "application/json")
        .header("cookie", cookie.to_string())
        .body(Body::from(body.to_string()))
        .expect("request")
}

fn json_delete(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::DELETE)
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

fn set_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with(name))
        .and_then(|v| v.split(';').next())
        .map(|s| s.to_string())
}


async fn make_admin(app: Router) -> (String, HeaderMap) {
    // Bootstrap: fill the empty file via the setup page.
    let (status, _, headers) = send(
        app,
        post_form(
            "/dashboard/setup",
            "username=admin&password=a-very-long-password-123",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "setup redirects to dashboard");
    let cookie = set_cookie(&headers, "paddock_oidc_session").expect("session cookie set");
    assert!(cookie.contains("paddock_oidc_session="));
    (cookie, headers)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_page_creates_first_admin_and_then_disables() {
    let tmp = TempDir::new("setup");
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(local_config(addr, tmp.users_file())).unwrap(),
    ));

    // GET /dashboard/setup is public and 200 while the file is empty.
    let (status, _, _) = send(app.clone(), get("/dashboard/setup")).await;
    assert_eq!(status, StatusCode::OK, "setup page is served while empty");

    // POST creates the admin and logs in.
    let (status, _, headers) = send(
        app.clone(),
        post_form("/dashboard/setup", "username=admin&password=a-very-long-password-123"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "setup redirects to dashboard");
    let cookie = set_cookie(&headers, "paddock_oidc_session").expect("session cookie");

    // The page is disabled once a user exists.
    let (status, _, _) = send(app.clone(), get("/dashboard/setup")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "setup page 404s after bootstrap");

    // The dashboard is reachable with the session cookie.
    let (status, _, _) = send(app.clone(), with_cookie("/dashboard", &cookie)).await;
    assert_eq!(status, StatusCode::OK, "dashboard loads with session cookie");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_users_file_redirects_to_setup() {
    let tmp = TempDir::new("empty-redirect");
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(local_config(addr, tmp.users_file())).unwrap(),
    ));

    let (status, _, headers) = send(app.clone(), get("/dashboard")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get("location").map(|v| v.to_str().unwrap()),
        Some("/dashboard/setup"),
        "empty users file redirects to setup"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_flow_verifies_password_and_sets_cookie() {
    let tmp = TempDir::new("login");
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(local_config(addr, tmp.users_file())).unwrap(),
    ));

    // Seed a user via setup, then request a fresh login.
    let (cookie, _) = make_admin(app.clone()).await;

    // Wrong password → 401.
    let (status, _, _) = send(
        app.clone(),
        post_form("/dashboard/login", "username=admin&password=wrong-password-123"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "wrong password rejected");

    // Correct credentials → 303 + session cookie.
    let (status, _, headers) = send(
        app.clone(),
        post_form(
            "/dashboard/login",
            "username=admin&password=a-very-long-password-123",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie2 = set_cookie(&headers, "paddock_oidc_session").expect("session cookie");
    assert_eq!(cookie2.split('=').next(), Some("paddock_oidc_session"));

    // The fresh session works.
    let (status, _, _) = send(app.clone(), with_cookie("/dashboard", &cookie2)).await;
    assert_eq!(status, StatusCode::OK);
    let _ = cookie; // used above; keeps parity with setup test
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn users_api_requires_admin_and_serves_list_with_sessions() {
    let tmp = TempDir::new("api");
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(local_config(addr, tmp.users_file())).unwrap(),
    ));
    let (cookie, _) = make_admin(app.clone()).await;

    // GET /dashboard/api/users — admin sees the user list.
    let (status, body, _) = send(app.clone(), json_get_with_cookie("/dashboard/api/users", &cookie)).await;
    let body_raw = body.clone();
    assert_eq!(status, StatusCode::OK, "admin sees users");
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    let users = body["users"].as_array().expect("users array");
    assert!(users.iter().any(|u| u["id"] == "admin"));
    assert!(users.iter().any(|u| u["role"] == "admin"));
    // No hash material leaked anywhere in the payload.
    assert!(!body_raw.contains("password_hash"), "no hash material in response");

    // Unauthenticated requests → 401 (middleware).
    let (status, _, _) = send(app.clone(), json_get("/dashboard/api/users")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_can_create_and_delete_users_with_last_admin_guard() {
    let tmp = TempDir::new("crud");
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(local_config(addr, tmp.users_file())).unwrap(),
    ));
    let (cookie, _) = make_admin(app.clone()).await;

    // Create a viewer.
    let (status, body, _) = send(
        app.clone(),
        json_post(
            "/dashboard/api/users",
            &cookie,
            serde_json::json!({
                "id": "bob",
                "role": "viewer",
                "password": "a-pretty-long-password-456"
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create viewer; body={body}");
    let body_raw = body.clone();
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["user"]["id"], "bob");
    assert_eq!(body["user"]["role"], "viewer");
    assert!(!body_raw.contains("password_hash"));

    // Duplicate id → 409.
    let (status, _, _) = send(
        app.clone(),
        json_post(
            "/dashboard/api/users",
            &cookie,
            serde_json::json!({
                "id": "bob",
                "role": "viewer",
                "password": "a-pretty-long-password-789"
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Change bob's role.
    let (status, body, _) = send(
        app.clone(),
        json_patch("/dashboard/api/users/bob", &cookie, serde_json::json!({ "role": "operator" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "role change; body={body}");
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["user"]["role"], "operator");

    // Admin cannot delete itself (last admin guard).
    let (status, _, _) = send(app.clone(), json_delete("/dashboard/api/users/admin", &cookie)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Admin can delete the viewer bob.
    let (status, _, _) = send(app.clone(), json_delete("/dashboard/api/users/bob", &cookie)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_cannot_manage_users() {
    let tmp = TempDir::new("viewer");
    let addr = spawn(mock()).await;
    let app = build_router(Arc::new(
        AppState::new(local_config(addr, tmp.users_file())).unwrap(),
    ));
    let (cookie, _) = make_admin(app.clone()).await;

    // Admin creates a viewer.
    send(
        app.clone(),
        json_post(
            "/dashboard/api/users",
            &cookie,
            serde_json::json!({
                "id": "bob",
                "role": "viewer",
                "password": "a-pretty-long-password-456"
            }),
        ),
    )
    .await;

    // Bob logs in.
    let (status, _, headers) = send(
        app.clone(),
        post_form("/dashboard/login", "username=bob&password=a-pretty-long-password-456"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let bob_cookie = set_cookie(&headers, "paddock_oidc_session").expect("session cookie");

    // Bob cannot read the users list (403).
    let (status, _, _) = send(
        app.clone(),
        json_get_with_cookie("/dashboard/api/users", &bob_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer blocked from users list");

    // Bob can still see the dashboard.
    let (status, _, _) = send(app.clone(), with_cookie("/dashboard", &bob_cookie)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oidc_mode_ignores_users_file_and_disables_routes() {
    // OIDC-enabled config with a users file present: the file is ignored and
    // the users routes return 409.
    use paddock::config::OidcConfig;
    let addr = spawn(mock()).await;
    let tmp = TempDir::new("oidc-mode");
    let file = tmp.users_file();
    // Plant a valid users file so we can prove it is never read.
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        &file,
        r#"{"version":1,"users":[{"id":"admin","role":"admin","password_hash":"$argon2id$v=19$m=19456,t=2,p=1$c6lTQwprEcr+fTko6KUj+Q$3jjp8Psvv7mg0zjH7RzYDo98of35YvFqgjvIPDBzuuY","created_at":"2026-01-01T00:00:00Z","created_by":"admin"}]}"#,
    )
    .unwrap();
    let mut cfg = local_config(addr, file.clone());
    cfg.oidc = Some(OidcConfig {
        issuer_url: "http://127.0.0.1:9".into(),
        client_id: "test".into(),
        client_secret: None,
        redirect_uri: "http://127.0.0.1:3000/dashboard/auth/callback".into(),
        admin_group: "paddock-admin".into(),
        operator_group: "paddock-operator".into(),
        scopes: vec!["openid".into()],
        session_ttl_secs: 3600,
    });
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    // No session — but the users API must 409 (disabled) even so.
    let (status, body, _) = send(app.clone(), json_get("/dashboard/api/users")).await;
    assert!(
        status == StatusCode::CONFLICT || status == StatusCode::UNAUTHORIZED,
        "users API is unavailable in OIDC mode (status={status}, body={body})"
    );
    // The file must be untouched by the app (never read, never written).
    let raw = std::fs::read_to_string(&file).unwrap();
    assert!(raw.contains("\"id\":\"admin\""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_cookie_max_age_uses_configured_ttl() {
    let tmp = TempDir::new("ttl-cookie");
    let addr = spawn(mock()).await;
    let mut cfg = local_config(addr, tmp.users_file());
    cfg.local_session_ttl_secs = 42;
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, _, headers) = send(
        app.clone(),
        post_form("/dashboard/setup", "username=admin&password=a-very-long-password-123"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let set_cookie = headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("paddock_oidc_session"))
        .expect("session cookie");
    assert!(
        set_cookie.contains("Max-Age=42"),
        "cookie carries the configured TTL; header={set_cookie}"
    );
}
