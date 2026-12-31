//! Audit log file sink: opt-in JSON-lines audit trail.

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
        let path = std::env::temp_dir().join(format!("paddock-audit-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        TempDir(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn audit_config(addr: SocketAddr, tmp: &TempDir) -> Config {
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
        users_file: Some(tmp.path().join("users.json")),
        api_keys: paddock::config::ApiKeysConfig { file: tmp.path().join("api_keys.json"), master_key: None, file_key: None, dev_mode: false },
        async_jobs_ttl: Duration::from_secs(600),
        async_jobs_max: 512,
        async_jobs_max_body_bytes: 16 * 1024 * 1024,
        async_jobs_max_total_bytes: 128 * 1024 * 1024,
        local_session_ttl_secs: 8 * 60 * 60,
        audit_file: Some(tmp.path().join("audit.log")),
        audit_file_max_bytes: 256, // small cap for the rotation test
    }
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, String, HeaderMap) {
    let response = app.oneshot(request).await.expect("request succeeds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024).await.expect("body collects");
    (status, String::from_utf8_lossy(&bytes).to_string(), headers)
}

fn post_form(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .expect("valid request")
}

fn read_audit_events(path: &std::path::Path) -> Vec<serde_json::Value> {
    let content = std::fs::read_to_string(path).expect("audit file readable");
    content.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).expect("JSON line")).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_file_records_setup_login_and_failures() {
    let tmp = TempDir::new("audit-basic");
    let addr = spawn(mock()).await;
    let audit_path = tmp.path().join("audit.log");
    let app = build_router(Arc::new(AppState::new(audit_config(addr, &tmp)).unwrap()));

    // First admin created via setup (public bootstrap).
    let (status, _, _) = send(
        app.clone(),
        post_form("/dashboard/setup", "username=admin&password=a-very-long-password-123"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "setup redirects");

    // Successful local login.
    let (status, _, _) = send(
        app.clone(),
        post_form("/dashboard/login", "username=admin&password=a-very-long-password-123"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "login redirects");

    // Failed local login.
    let (status, _, _) = send(
        app.clone(),
        post_form("/dashboard/login", "username=admin&password=wrong-password-1234"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "bad login rejected");

    let events = read_audit_events(&audit_path);
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"setup_admin_created"), "setup event logged; kinds={kinds:?}");
    assert!(kinds.contains(&"local_login"), "login event logged; kinds={kinds:?}");
    assert!(kinds.contains(&"local_login_failed"), "login failure logged; kinds={kinds:?}");

    let failed = events.iter().find(|e| e["kind"] == "local_login_failed").unwrap();
    assert_eq!(failed["fields"]["username"], "admin", "failure carries the username");

    // File is 0600.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&audit_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "audit file is 0600");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_file_rotates_past_the_cap() {
    let tmp = TempDir::new("audit-rotate");
    let addr = spawn(mock()).await;
    let audit_path = tmp.path().join("audit.log");
    let app = build_router(Arc::new(AppState::new(audit_config(addr, &tmp)).unwrap()));

    // Small cap: each setup/login pair logs past the cap; rotation happens.
    send(app.clone(), post_form("/dashboard/setup", "username=admin&password=a-very-long-password-123")).await;
    for _ in 0..5 {
        send(
            app.clone(),
            post_form("/dashboard/login", "username=admin&password=a-very-long-password-123"),
        )
        .await;
    }

    let active = std::fs::metadata(&audit_path).unwrap().len();
    let backup = format!("{}.1", audit_path.display());
    let backup_size = std::fs::metadata(&backup).map(|m| m.len()).unwrap_or(0);
    assert!(active > 0, "active file exists");
    assert!(backup_size > 0, "rotation happened; backup={backup_size} bytes");
    // Rotation happens before append, so the active file is at most cap +
    // one event line; what matters is that it rotates.
    assert!(active <= 256 + 256, "active file bounded after rotation; active={active}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_disabled_by_default() {
    // No PADDOCK_AUDIT_FILE: no file is created anywhere and login still works.
    let tmp = TempDir::new("audit-disabled");
    let addr = spawn(mock()).await;
    let mut cfg = audit_config(addr, &tmp);
    cfg.audit_file = None;
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, _, _) = send(
        app.clone(),
        post_form("/dashboard/setup", "username=admin&password=a-very-long-password-123"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    assert!(!tmp.path().join("audit.log").exists(), "no audit file when disabled");
}
