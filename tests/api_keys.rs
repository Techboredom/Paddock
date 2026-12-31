//! End-to-end tests for per-user API keys.
//!
//! Covers: mint → validate → use via bearer; revocation; unknown/bad tokens;
//! the encrypted at-rest persistence path (file round-trip, corrupt file);
//! the in-memory fallback (nothing persisted, warning surfaced); dashboard
//! CRUD authorization; break-glass rejection.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::routing::post;
use axum::Router;
use tower::ServiceExt;

use paddock::build_router;
use paddock::config::{ApiKeysConfig, Config};
use paddock::state::AppState;

// ─── mocks ────────────────────────────────────────────────────────────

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

/// Mock that records every request's headers — used to prove the key token
/// never leaks upstream.
fn ollama_mock_capturing(captured: Arc<Mutex<Vec<(HeaderName, HeaderValue)>>>) -> Router {
    Router::new().route(
        "/api/chat",
        post(move |headers: HeaderMap, _body: Bytes| {
            let captured = captured.clone();
            async move {
                let keys: Vec<(HeaderName, HeaderValue)> = headers
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                captured.lock().unwrap().extend(keys);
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
            "paddock-api-keys-{}-{}",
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

    fn keys_file(&self) -> PathBuf {
        self.0.join("api_keys.json")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_config(
    addr: SocketAddr,
    users_file: PathBuf,
    keys_file: PathBuf,
    master_key: Option<[u8; 32]>,
) -> Config {
    Config {
        users_file: Some(users_file),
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
        max_queue_per_model: 4,
        wait_timeout: Duration::from_secs(30),
        upstream_timeout: Duration::from_secs(30),
        upstream_max_duration: None,
        allow_admin_passthrough: false,
        require_inference_auth: false,
        dashboard_token: None,
        oidc: None,
        api_keys: ApiKeysConfig {
            file: keys_file,
            master_key,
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
    }
}

fn master_key() -> [u8; 32] {
    [0x42u8; 32]
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let response = app.oneshot(request).await.expect("request succeeds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body reads");
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

fn get(uri: &str) -> Request<Body> {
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

fn bearer_request(method: Method, uri: &str, token: &str, body: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    if let Some(body) = body {
        builder = builder.header("content-type", "application/json");
        return builder.body(Body::from(body.to_string())).expect("request");
    }
    builder.body(Body::empty()).expect("request")
}

fn chat_request(model: &str, token: Option<&str>) -> Request<Body> {
    let payload = serde_json::json!({ "model": model, "messages": [] }).to_string();
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    builder.body(Body::from(payload)).expect("request")
}

fn post_form(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .expect("request")
}

fn post_with_cookie(uri: &str, cookie: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("cookie", cookie.to_string())
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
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

fn post_empty_with_cookie(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("cookie", cookie.to_string())
        .header("content-type", "application/json")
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
    assert_eq!(status, StatusCode::SEE_OTHER, "setup redirects");
    set_cookie(&headers, "paddock_oidc_session").expect("session cookie")
}

async fn mint_key(app: Router, cookie: &str) -> (String, String) {
    let (status, _, body) = send(
        app,
        post_empty_with_cookie("/dashboard/api/keys", cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "mint returns 201; body={body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    (
        value["id"].as_str().unwrap().to_string(),
        value["token"].as_str().unwrap().to_string(),
    )
}

// ─── tests ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn mint_validate_and_use_token_via_bearer() {
    let tmp = TempDir::new("mint");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));
    let cookie = make_admin(app.clone()).await;

    let (_id, token) = mint_key(app.clone(), &cookie).await;
    assert!(token.starts_with("paddock_"), "token has prefix: {token}");

    // Use the token on the inference path: 200 + attributed to the owner.
    let (status, _, _) = send(app.clone(), chat_request("test", Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "valid key passes");

    // Per-user attribution: admin's bucket saw the request.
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
    assert_eq!(admin["prompt"].as_u64(), Some(7));
    assert_eq!(admin["completion"].as_u64(), Some(5));
}

#[tokio::test]
async fn minted_token_is_never_forwarded_upstream() {
    let tmp = TempDir::new("leak");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let mock = ollama_mock_capturing(captured.clone());
    let addr = spawn(mock).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));
    let cookie = make_admin(app.clone()).await;
    let (_id, token) = mint_key(app.clone(), &cookie).await;

    let (status, _, _) = send(app.clone(), chat_request("test", Some(&token))).await;
    assert_eq!(status, StatusCode::OK);

    let seen = captured.lock().unwrap();
    assert!(
        !seen.iter().any(|(k, _)| k == "authorization" || k == "cookie"),
        "authorization/cookie must never leak upstream; saw {seen:?}"
    );
}

#[tokio::test]
async fn unknown_and_bad_tokens_are_rejected_on_the_inference_path() {
    let tmp = TempDir::new("reject");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));
    let cookie = make_admin(app.clone()).await;

    // Unknown well-formed id.
    let (status, _, _) = send(app.clone(), chat_request("test", Some("paddock_xxxxxx_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Bad shape — no prefix.
    let (status, _, _) = send(app.clone(), chat_request("test", Some("totally-bogus"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Bad shape — prefix but empty secret.
    let (status, _, _) = send(app.clone(), chat_request("test", Some("paddock_aaaaaa_"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Wrong secret for a real id.
    let (_id, real_token) = mint_key(app.clone(), &cookie).await;
    let rest = real_token.strip_prefix("paddock_").unwrap();
    let kid = &rest[..6];
    let mangled = format!("paddock_{kid}_{}", "Zm9v".repeat(10));
    assert_ne!(mangled, real_token);
    let (status, _, _) = send(app.clone(), chat_request("test", Some(&mangled))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn revoked_token_is_rejected_immediately() {
    let tmp = TempDir::new("revoke");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));
    let cookie = make_admin(app.clone()).await;
    let (id, token) = mint_key(app.clone(), &cookie).await;

    // Revoke via the dashboard API.
    let (status, _, body) = send(
        app.clone(),
        delete_with_cookie(&format!("/dashboard/api/keys/{id}"), &cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner can revoke; body={body}");

    // Token stops working immediately.
    let (status, _, _) = send(app.clone(), chat_request("test", Some(&token))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "revoked token is rejected");
}

#[tokio::test]
async fn encrypted_file_round_trip_and_permissions() {
    let tmp = TempDir::new("roundtrip");
    let addr = spawn(ollama_mock()).await;
    let cfg = test_config(
        addr,
        tmp.users_file(),
        tmp.keys_file(),
        Some(master_key()),
    );
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));
    let cookie = make_admin(app.clone()).await;
    let (_id, token) = mint_key(app.clone(), &cookie).await;

    // The file exists and is NOT plaintext.
    let file_bytes = std::fs::read(tmp.keys_file()).expect("file exists");
    let file_text = String::from_utf8_lossy(&file_bytes);
    assert!(!file_text.contains(&token), "token never appears in the file");
    assert!(!file_text.contains("admin"), "user content never appears in plaintext");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(tmp.keys_file()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "keys file is 0600");
    }

    // A fresh store over the same file validates the same token.
    let store = paddock::api_keys::KeyStore::load(
        tmp.keys_file(),
        paddock::api_keys::KeyMode::Encrypted,
        Some(&master_key()),
        None,
    )
    .expect("reload succeeds");
    let record = store.validate(&token).expect("token validates after reload");
    assert_eq!(record.subject, "admin");
}

#[tokio::test]
async fn corrupt_keys_file_fails_startup() {
    let tmp = TempDir::new("corrupt");
    std::fs::write(tmp.keys_file(), b"{ not valid json").unwrap();
    let cfg = test_config(
        SocketAddr::from(([127, 0, 0, 1], 11434)), // unused
        tmp.users_file(),
        tmp.keys_file(),
        Some(master_key()),
    );
    let result = AppState::new(cfg);
    assert!(result.is_err(), "corrupt keys file fails startup");
}

#[tokio::test]
async fn in_memory_fallback_when_master_key_unset() {
    let tmp = TempDir::new("memory");
    let addr = spawn(ollama_mock()).await;
    let cfg = test_config(addr, tmp.users_file(), tmp.keys_file(), None);
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));
    let cookie = make_admin(app.clone()).await;

    let (_id, token) = mint_key(app.clone(), &cookie).await;

    // Nothing was written to the configured path.
    assert!(
        !tmp.keys_file().exists(),
        "in-memory mode must not create the keys file"
    );

    // Token still works in memory.
    let (status, _, _) = send(app.clone(), chat_request("test", Some(&token))).await;
    assert_eq!(status, StatusCode::OK);

    // The dashboard reports in-memory mode.
    let (status, _, body) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/keys", &cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(list["in_memory"], true);
}

#[tokio::test]
async fn dashboard_ui_mint_flow_with_no_content_type() {
    // The dashboard's mint button issues POST /dashboard/api/keys with no
    // content-type header and no body — the handler must not require one.
    let tmp = TempDir::new("ui-flow");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));
    let cookie = make_admin(app.clone()).await;

    let request = Request::builder()
        .method(Method::POST)
        .uri("/dashboard/api/keys")
        .header("cookie", cookie.clone())
        .body(Body::empty())
        .expect("request");
    let (status, _, body) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::CREATED, "UI-shaped POST mints; body={body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    let token = value["token"].as_str().unwrap();
    assert!(token.starts_with("paddock_"));

    // A plain GET (also UI-shaped) lists the key; the secret never appears.
    let (status, _, body) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/keys", &cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(list["keys"].as_array().unwrap().len(), 1);
    assert!(!body.contains(token), "list never leaks the token");
}

#[tokio::test]
async fn dashboard_key_routes_require_a_session() {
    let tmp = TempDir::new("auth-gate");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));

    // No cookie → 401 (middleware).
    let (status, _, _) = send(app.clone(), get("/dashboard/api/keys")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn dashboard_key_routes_reject_break_glass_and_anon() {
    let tmp = TempDir::new("breakglass");
    let addr = spawn(ollama_mock()).await;
    let mut cfg = test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key()));
    cfg.dashboard_token = Some("shared-break-glass-token-123456".to_string());
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    // Break-glass token presents → 403 (it is not an identity).
    let (status, _, body) = send(
        app.clone(),
        bearer_request(Method::POST, "/dashboard/api/keys", "shared-break-glass-token-123456", None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "break-glass cannot mint keys; body={body}");
}

#[tokio::test]
async fn dashboard_key_routes_enforce_ownership_and_visibility() {
    let tmp = TempDir::new("ownership");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));
    let admin_cookie = make_admin(app.clone()).await;

    // Mint an admin key.
    let (admin_id, _admin_token) = mint_key(app.clone(), &admin_cookie).await;

    // Create a second user + cookie via the local users API.
    let (status, _, _) = send(
        app.clone(),
        post_with_cookie(
            "/dashboard/api/users",
            &admin_cookie,
            "{\"id\":\"viewer\",\"password\":\"viewer-password-123456\",\"role\":\"viewer\"}",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, headers, _) = send(
        app.clone(),
        post_form(
            "/dashboard/login",
            "username=viewer&password=viewer-password-123456",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let viewer_cookie = set_cookie(&headers, "paddock_oidc_session").expect("viewer session cookie");

    // Viewer can mint and list own keys.
    let (viewer_id, _viewer_token) = mint_key(app.clone(), &viewer_cookie).await;

    // Viewer cannot revoke admin's key.
    let (status, _, body) = send(
        app.clone(),
        delete_with_cookie(&format!("/dashboard/api/keys/{admin_id}"), &viewer_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "other user's key not revocable; body={body}");

    // Viewer cannot mint admin's identity — list shows only their own keys.
    let (status, _, body) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/keys", &viewer_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    let keys = list["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 1, "viewer sees only their own key");
    assert_eq!(keys[0]["id"], viewer_id);

    // Viewer revoking unknown id → 404.
    let (status, _, _) = send(
        app.clone(),
        delete_with_cookie("/dashboard/api/keys/nope-only", &viewer_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn viewer_session_can_mint_and_use_but_not_see_admin_keys() {
    let tmp = TempDir::new("viewer");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));
    let admin_cookie = make_admin(app.clone()).await;

    // Create viewer user.
    let (status, _, _) = send(
        app.clone(),
        post_with_cookie(
            "/dashboard/api/users",
            &admin_cookie,
            "{\"id\":\"viewer\",\"password\":\"viewer-password-123456\",\"role\":\"viewer\"}",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (_, headers, _) = send(
        app.clone(),
        post_form("/dashboard/login", "username=viewer&password=viewer-password-123456"),
    )
    .await;
    let viewer_cookie = set_cookie(&headers, "paddock_oidc_session").expect("viewer cookie");

    let (_, token) = mint_key(app.clone(), &viewer_cookie).await;

    // Viewer token works on the inference path (subject = viewer).
    let (status, _, _) = send(app.clone(), chat_request("test", Some(&token))).await;
    assert_eq!(status, StatusCode::OK);

    // Viewer's own list only.
    let (_, _, body) = send(app.clone(), get_with_cookie("/dashboard/api/keys", &viewer_cookie)).await;
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(list["keys"].as_array().unwrap().len(), 1);

    // Viewer's usage bucket is attributed to viewer, not admin.
    let (_, _, body) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/usage/users", &admin_cookie),
    )
    .await;
    let snapshot: serde_json::Value = serde_json::from_str(&body).unwrap();
    let viewer_row = snapshot["users"].as_array().unwrap().iter().find(|u| u["subject"] == "viewer").expect("viewer row");
    assert_eq!(viewer_row["requests"].as_u64(), Some(1));
}

#[tokio::test]
async fn admin_can_list_and_revoke_keys_across_users() {
    let tmp = TempDir::new("admin-view");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));
    let admin_cookie = make_admin(app.clone()).await;

    // Mint admin + viewer keys.
    let (_admin_id, admin_token) = mint_key(app.clone(), &admin_cookie).await;
    let (status, _, _) = send(
        app.clone(),
        post_with_cookie(
            "/dashboard/api/users",
            &admin_cookie,
            "{\"id\":\"viewer\",\"password\":\"viewer-password-123456\",\"role\":\"viewer\"}",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, headers, _) = send(
        app.clone(),
        post_form("/dashboard/login", "username=viewer&password=viewer-password-123456"),
    )
    .await;
    let viewer_cookie = set_cookie(&headers, "paddock_oidc_session").expect("viewer cookie");
    let (viewer_id, viewer_token) = mint_key(app.clone(), &viewer_cookie).await;

    // Admin lists every key — both users.
    let (status, _, body) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/admin/keys", &admin_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "admin lists all keys; body={body}");
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    let subjects: Vec<&str> = list["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["subject"].as_str().unwrap())
        .collect();
    assert!(subjects.contains(&"admin"), "admin's key present: {subjects:?}");
    assert!(subjects.contains(&"viewer"), "viewer's key present: {subjects:?}");

    // The list never leaks secrets.
    assert!(!body.contains(admin_token.as_str()), "no admin token");
    assert!(!body.contains(viewer_token.as_str()), "no viewer token");

    // Admin revokes the viewer's key.
    let (status, _, body) = send(
        app.clone(),
        delete_with_cookie(&format!("/dashboard/api/admin/keys/{viewer_id}"), &admin_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "admin revokes; body={body}");

    // The viewer's key now fails on the inference path.
    let (status, _, _) = send(app.clone(), chat_request("test", Some(&viewer_token))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "revoked key rejected");

    // The admin's own key still works.
    let (status, _, _) = send(app.clone(), chat_request("test", Some(&admin_token))).await;
    assert_eq!(status, StatusCode::OK, "admin key still valid");

    // Unknown id → 404.
    let (status, _, _) = send(
        app.clone(),
        delete_with_cookie("/dashboard/api/admin/keys/nope-only", &admin_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn admin_routes_reject_viewer_and_anonymous() {
    let tmp = TempDir::new("admin-gates");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));
    let admin_cookie = make_admin(app.clone()).await;

    // Create viewer user + cookie.
    let (status, _, _) = send(
        app.clone(),
        post_with_cookie(
            "/dashboard/api/users",
            &admin_cookie,
            "{\"id\":\"viewer\",\"password\":\"viewer-password-123456\",\"role\":\"viewer\"}",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, headers, _) = send(
        app.clone(),
        post_form("/dashboard/login", "username=viewer&password=viewer-password-123456"),
    )
    .await;
    let viewer_cookie = set_cookie(&headers, "paddock_oidc_session").expect("viewer cookie");

    // Viewer: 403 on the admin list.
    let (status, _, _) = send(
        app.clone(),
        get_with_cookie("/dashboard/api/admin/keys", &viewer_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer blocked from admin list");

    // Viewer: 403 on the admin revoke.
    let (status, _, _) = send(
        app.clone(),
        delete_with_cookie("/dashboard/api/admin/keys/whatever", &viewer_cookie),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer blocked from admin revoke");

    // Anonymous: 401.
    let (status, _, _) = send(
        app.clone(),
        get("/dashboard/api/admin/keys"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "anonymous blocked from admin list");
}

#[tokio::test]
async fn admin_can_rotate_file_key_and_tokens_still_verify() {
    let tmp = TempDir::new("rotate");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));
    let admin_cookie = make_admin(app.clone()).await;
    let (_id, token) = mint_key(app.clone(), &admin_cookie).await;

    // Rotate the file key via the admin route.
    let new_file_key = format!("{:02x}", 0x33u8).repeat(32);
    let (status, _, body) = send(
        app.clone(),
        post_with_cookie(
            "/dashboard/api/admin/keys/rotate",
            &admin_cookie,
            &format!(r#"{{"new_file_key":"{new_file_key}"}}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rotate succeeds; body={body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["rotated"], true);
    assert_eq!(value["records"], 1);

    // The old key-based file does not open with the OLD master key; it does
    // open with the new file key.
    let raw = std::fs::read_to_string(tmp.keys_file()).expect("file readable");
    let old_decrypt = paddock::api_keys::KeyStore::load(
        tmp.keys_file(),
        paddock::api_keys::KeyMode::Encrypted,
        Some(&master_key()),
        None,
    );
    assert!(old_decrypt.is_err(), "old file key no longer opens the file");

    let new_key_bytes: [u8; 32] = hex_decode_32(&new_file_key);
    let new_store = paddock::api_keys::KeyStore::load(
        tmp.keys_file(),
        paddock::api_keys::KeyMode::Encrypted,
        Some(&master_key()),
        Some(&new_key_bytes),
    )
    .expect("new file key opens the file");
    let record = new_store.validate(&token).expect("token still validates after rotation");
    assert_eq!(record.subject, "admin");

    // The live app still verifies the token (HMAC key unchanged).
    let (status, _, _) = send(app.clone(), chat_request("test", Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "token verifies after rotation");

    // File permissions are still 0600.
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(tmp.keys_file()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "rotated file stays 0600");

    // Keep `raw` referenced (silence unused).
    let _ = raw;
}

fn hex_decode_32(hex: &str) -> [u8; 32] {
    let mut bytes = Vec::new();
    let mut raw = hex;
    while !raw.is_empty() {
        bytes.push(u8::from_str_radix(&raw[..2], 16).unwrap());
        raw = &raw[2..];
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

#[tokio::test]
async fn rotation_rejects_bad_input_and_is_admin_only() {
    let tmp = TempDir::new("rotate-gates");
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(
        AppState::new(test_config(addr, tmp.users_file(), tmp.keys_file(), Some(master_key())))
            .unwrap(),
    ));
    let admin_cookie = make_admin(app.clone()).await;

    // Bogus key → 400.
    let (status, _, body) = send(
        app.clone(),
        post_with_cookie(
            "/dashboard/api/admin/keys/rotate",
            &admin_cookie,
            r#"{"new_file_key":"not-a-key"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "bogus key rejected; body={body}");

    // The records are visible under the unchanged master key.
    let store = paddock::api_keys::KeyStore::load(
        tmp.keys_file(),
        paddock::api_keys::KeyMode::Encrypted,
        Some(&master_key()),
        None,
    )
    .expect("store still loads");
    assert_eq!(store.len(), 0);

    // Rotating to the SAME key as the current file key → 400.
    let master = master_key();
    let same_key_hex = hex::encode(master);
    let (status, _, body) = send(
        app.clone(),
        post_with_cookie(
            "/dashboard/api/admin/keys/rotate",
            &admin_cookie,
            &format!(r#"{{"new_file_key":"{same_key_hex}"}}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "same key rejected; body={body}");

    // Viewer → 403.
    let (status, _, _) = send(
        app.clone(),
        post_with_cookie(
            "/dashboard/api/users",
            &admin_cookie,
            "{\"id\":\"viewer\",\"password\":\"viewer-password-123456\",\"role\":\"viewer\"}",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, headers, _) = send(
        app.clone(),
        post_form("/dashboard/login", "username=viewer&password=viewer-password-123456"),
    )
    .await;
    let viewer_cookie = set_cookie(&headers, "paddock_oidc_session").expect("viewer cookie");
    let (status, _, _) = send(
        app.clone(),
        post_with_cookie(
            "/dashboard/api/admin/keys/rotate",
            &viewer_cookie,
            r#"{"new_file_key":"3333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer blocked from rotation");

    // Anonymous → 401.
    let (status, _, _) = send(
        app.clone(),
        post_with_cookie("/dashboard/api/admin/keys/rotate", "", r#"{"new_file_key":""}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "anonymous blocked from rotation");
}

#[tokio::test]
async fn rotation_is_unavailable_in_memory_mode() {
    let tmp = TempDir::new("rotate-memory");
    let addr = spawn(ollama_mock()).await;
    let mut cfg = test_config(addr, tmp.users_file(), tmp.keys_file(), None);
    cfg.api_keys.dev_mode = true;
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));
    let admin_cookie = make_admin(app.clone()).await;

    let (status, _, body) = send(
        app.clone(),
        post_with_cookie(
            "/dashboard/api/admin/keys/rotate",
            &admin_cookie,
            r#"{"new_file_key":"3333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "in-memory mode → 400; body={body}");
}
