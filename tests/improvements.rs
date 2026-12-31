//! Integration tests covering concurrency fixes, API additions (`/v1/models`,
//! `/v1/responses`), streaming `read_timeout`, per-backend concurrency,
//! security hardening (passthrough auth strip, CSRF, headers, role-downgrade
//! session sync, user-delete key revocation, `PADDOCK_REQUIRE_INFERENCE_AUTH`),
//! password management, and `/dashboard/api/me` + `/dashboard/api/backends`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tower::ServiceExt;

use paddock::api_keys::{KeyMode, KeyStore};
use paddock::async_jobs::{AsyncJob, CompletedJobs, JobToken, StoredResponse};
use paddock::build_router;
use paddock::config::{ApiKeysConfig, Config};
use paddock::state::AppState;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "paddock-improvements-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn base_config(ollama: Option<SocketAddr>) -> Config {
    Config {
        listen: "127.0.0.1:0".into(),
        upstream_url: ollama.map(|a| format!("http://{a}")),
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
        max_queue_per_model: 16,
        wait_timeout: Duration::from_secs(30),
        upstream_timeout: Duration::from_secs(30),
        upstream_max_duration: None,
        allow_admin_passthrough: false,
        require_inference_auth: false,
        dashboard_token: None,
        oidc: None,
        users_file: None,
        api_keys: ApiKeysConfig {
            file: PathBuf::from("/tmp/paddock-unused-keys.json"),
            master_key: None,
            file_key: None,
            dev_mode: true,
        },
        async_jobs_ttl: Duration::from_secs(60),
        async_jobs_max: 512,
        async_jobs_max_body_bytes: 16 * 1024 * 1024,
        async_jobs_max_total_bytes: 128 * 1024 * 1024,
        local_session_ttl_secs: 3600,
        audit_file: None,
        audit_file_max_bytes: 5 * 1024 * 1024,
    }
}

async fn spawn(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serves");
    });
    addr
}

async fn send(app: Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let res = app.oneshot(req).await.expect("oneshot");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), 16 * 1024 * 1024)
        .await
        .expect("body");
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_model_does_not_starve_other_models_global_slot() {
    // Regression test for global_sem-before-model_sem starvation:
    // global_concurrency = 2, model_concurrency = 1.
    // Model A gets 1 slow active request + 2 waiting requests.
    // Model B must immediately acquire the 2nd global slot without waiting on Model A.
    let mock = Router::new().route(
        "/v1/chat/completions",
        post(|body: Bytes| async move {
            let v: Value = serde_json::from_slice(&body).unwrap();
            if v["model"] == "slow-model" {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            Json(json!({ "ok": true }))
        }),
    );
    let addr = spawn(mock).await;
    let mut cfg = base_config(Some(addr));
    cfg.global_concurrency = 2;
    cfg.model_concurrency = 1;
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let mut slow_tasks = Vec::new();
    for _ in 0..3 {
        let app_c = app.clone();
        slow_tasks.push(tokio::spawn(async move {
            let req = Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(json!({"model": "slow-model"}).to_string()))
                .unwrap();
            send(app_c, req).await
        }));
    }
    // Let slow-model's 1st request start and 2nd request enter the dispatcher.
    tokio::time::sleep(Duration::from_millis(80)).await;

    let start = Instant::now();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(json!({"model": "fast-model"}).to_string()))
        .unwrap();
    let (status, _, _) = send(app.clone(), req).await;
    let elapsed = start.elapsed();

    assert_eq!(status, StatusCode::OK);
    assert!(
        elapsed < Duration::from_millis(300),
        "fast-model was starved by slow-model's queued dispatcher (elapsed={elapsed:?})"
    );

    for t in slow_tasks {
        let (st, _, _) = t.await.unwrap();
        assert_eq!(st, StatusCode::OK);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v1_models_aggregates_and_filters_across_backends_without_ollama() {
    let vllm_mock = Router::new().route(
        "/v1/models",
        get(|| async {
            Json(json!({
                "object": "list",
                "data": [
                    {"id": "qwen-32b", "object": "model", "owned_by": "vllm", "max_model_len": 131072},
                    {"id": "unlisted-on-vllm", "object": "model", "owned_by": "vllm"}
                ]
            }))
        }),
    );
    let vllm_addr = spawn(vllm_mock).await;

    let mut cfg = base_config(None);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into(), "deepseek-r1".into()];
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/models")
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(app.clone(), req).await;
    assert_eq!(status, StatusCode::OK, "v1/models works without Ollama: {body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["object"], "list");
    let data = v["data"].as_array().unwrap();
    let ids: Vec<&str> = data.iter().filter_map(|m| m["id"].as_str()).collect();
    // Only models that are BOTH routable AND currently reported as available
    // by the upstream backend are advertised (unavailable/scaled-down models
    // like `deepseek-r1` and unroutable models like `unlisted-on-vllm` are omitted).
    assert_eq!(ids, vec!["qwen-32b"]);
    let qwen = data.iter().find(|m| m["id"] == "qwen-32b").unwrap();
    assert_eq!(qwen["max_model_len"], 131072, "upstream metadata preserved");

    // Single-model lookup works for served model and 404s for unavailable or unroutable models.
    let (status, _, body) = send(
        app.clone(),
        Request::builder().uri("/v1/models/qwen-32b").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "single model lookup: {body}");
    let single: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(single["max_model_len"], 131072);

    let (status, _, _) = send(
        app.clone(),
        Request::builder().uri("/v1/models/deepseek-r1").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unavailable configured model must 404");

    let (status, _, _) = send(
        app,
        Request::builder().uri("/v1/models/unlisted-on-vllm").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v1_responses_routes_and_counts_input_output_tokens_in_metrics() {
    let mock = Router::new().route(
        "/v1/responses",
        post(|body: Bytes| async move {
            let v: Value = serde_json::from_slice(&body).unwrap();
            if v.get("stream").and_then(|s| s.as_bool()) == Some(true) {
                let sse = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":100,\"output_tokens\":40}}}\n\n";
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from(sse))
                    .unwrap();
            }
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "id": "resp_1",
                        "model": "qwen-32b",
                        "usage": {"input_tokens": 25, "output_tokens": 15}
                    })
                    .to_string(),
                ))
                .unwrap()
        }),
    );
    let vllm_addr = spawn(mock).await;
    let mut cfg = base_config(None);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    // Non-streaming /v1/responses
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/v1/responses")
            .header("content-type", "application/json")
            .body(Body::from(json!({"model": "qwen-32b", "input": "hi"}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Streaming /v1/responses
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/v1/responses")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"model": "qwen-32b", "input": "hi", "stream": true}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Verify usage in /metrics (25+100=125 prompt, 15+40=55 completion).
    let (status, _, metrics) = send(
        app,
        Request::builder().uri("/metrics").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(metrics.contains("paddock_prompt_tokens_total 125"), "metrics:\n{metrics}");
    assert!(metrics.contains("paddock_completion_tokens_total 55"), "metrics:\n{metrics}");
    assert!(metrics.contains("paddock_model_served_total{backend=\"vllm\",model=\"qwen-32b\"} 2"));
    assert!(metrics.contains("paddock_async_jobs_stored 0"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_read_timeout_survives_longer_than_idle_timeout_while_chunks_arrive() {
    // Emit 5 chunks spaced 120ms apart (~600ms total), with upstream_timeout
    // (idle read_timeout) set to 350ms. Under the old total-duration timeout
    // this failed at 350ms; with read_timeout it completes cleanly.
    let mock = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let stream = async_stream();
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap()
        }),
    );
    let addr = spawn(mock).await;
    let mut cfg = base_config(Some(addr));
    cfg.upstream_timeout = Duration::from_millis(350);
    cfg.upstream_max_duration = None;
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let (status, _, body) = send(
        app,
        Request::builder()
            .method(Method::POST)
            .uri("/v1/chat/completions")
            .header("content-type", "application/json")
            .body(Body::from(json!({"model": "test", "stream": true}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("chunk-4"), "all chunks streamed cleanly: {body}");
}

fn async_stream() -> impl futures_core::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::unfold(0usize, |i| async move {
        if i >= 5 {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        Some((Ok(Bytes::from(format!("data: chunk-{i}\n\n"))), i + 1))
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_backend_concurrency_override_allows_vllm_parallelism() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let active_c = Arc::clone(&active);
    let peak_c = Arc::clone(&peak);
    let mock = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let active = Arc::clone(&active_c);
            let peak = Arc::clone(&peak_c);
            async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(200)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                Json(json!({"ok": true}))
            }
        }),
    );
    let vllm_addr = spawn(mock).await;
    let mut cfg = base_config(None);
    cfg.vllm_url = Some(format!("http://{vllm_addr}"));
    cfg.vllm_models = vec!["qwen-32b".into()];
    cfg.global_concurrency = 4;
    cfg.model_concurrency = 1;
    cfg.vllm_concurrency = Some(2);
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    let mut tasks = Vec::new();
    for _ in 0..2 {
        let app_c = app.clone();
        tasks.push(tokio::spawn(async move {
            send(
                app_c,
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"model": "qwen-32b"}).to_string()))
                    .unwrap(),
            )
            .await
        }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap().0, StatusCode::OK);
    }
    assert_eq!(peak.load(Ordering::SeqCst), 2, "vLLM ran 2 concurrent requests");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_strips_authorization_and_supports_local_admin() {
    let mock = Router::new()
        .route(
            "/api/tags",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                Json(json!({ "seen_auth": auth }))
            }),
        )
        .route(
            "/api/pull",
            post(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                Json(json!({ "pulled": true, "seen_auth": auth }))
            }),
        );
    let addr = spawn(mock).await;
    let tmp = TempDir::new("passthrough-auth");
    let mut cfg = base_config(Some(addr));
    cfg.users_file = Some(tmp.path("users.json"));
    cfg.dashboard_token = Some("break-glass-secret-token-1234".into());
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    // Passthrough GET /api/tags must NOT forward Authorization upstream.
    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::GET)
            .uri("/api/tags")
            .header("authorization", "Bearer break-glass-secret-token-1234")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["seen_auth"], "", "Authorization must never leak upstream");

    // Mutating /api/pull authorized with break-glass token succeeds AND does not leak the token upstream.
    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/api/pull")
            .header("authorization", "Bearer break-glass-secret-token-1234")
            .body(Body::from(r#"{"name":"llama3"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["seen_auth"], "", "break-glass token must not leak upstream");

    // Bootstrap local admin and confirm local-mode admin session can also authorize /api/pull.
    let (status, headers, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/dashboard/setup")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("username=admin&password=a-very-long-password-123"))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie = set_cookie(&headers, "paddock_oidc_session").unwrap();

    let (status, _, _) = send(
        app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/pull")
            .header("cookie", cookie)
            .body(Body::from(r#"{"name":"llama3"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "local-mode admin allowed on /api/pull");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn require_inference_auth_blocks_anonymous_and_allows_api_key() {
    let mock = Router::new()
        .route("/v1/chat/completions", post(|| async { Json(json!({"ok": true})) }))
        .route(
            "/v1/models",
            get(|| async { Json(json!({"object": "list", "data": []})) }),
        );
    let addr = spawn(mock).await;
    let tmp = TempDir::new("req-auth");
    let mut cfg = base_config(Some(addr));
    cfg.users_file = Some(tmp.path("users.json"));
    cfg.require_inference_auth = true;
    let state = Arc::new(AppState::new(cfg).unwrap());
    let app = build_router(state.clone());

    // Anonymous requests rejected with 401.
    for (method, uri, body) in [
        (Method::POST, "/v1/chat/completions", r#"{"model":"test"}"#),
        (Method::GET, "/v1/models", ""),
        (Method::POST, "/v1/jobs", r#"{"model":"test"}"#),
    ] {
        let (status, _, _) = send(
            app.clone(),
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} requires auth");
    }

    // Valid API key succeeds.
    let minted = state.api_keys.mint("alice", None, "viewer", "alice").unwrap();
    let (status, _, _) = send(
        app,
        Request::builder()
            .method(Method::POST)
            .uri("/v1/chat/completions")
            .header("authorization", format!("Bearer {}", minted.token))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"model":"test"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn role_downgrade_updates_sessions_and_user_delete_revokes_api_keys() {
    let mock = Router::new().route(
        "/v1/chat/completions",
        post(|| async { Json(json!({"ok": true})) }),
    );
    let addr = spawn(mock).await;
    let tmp = TempDir::new("role-and-delete");
    let mut cfg = base_config(Some(addr));
    cfg.users_file = Some(tmp.path("users.json"));
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    // Setup admin.
    let (_, headers, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/dashboard/setup")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("username=admin&password=a-very-long-password-123"))
            .unwrap(),
    )
    .await;
    let admin_cookie = set_cookie(&headers, "paddock_oidc_session").unwrap();

    // Create second admin `bob`.
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/dashboard/api/users")
            .header("cookie", &admin_cookie)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"id": "bob", "role": "admin", "password": "bob-very-long-password-123"})
                    .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Bob logs in and mints an API key.
    let (_, headers, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/dashboard/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("username=bob&password=bob-very-long-password-123"))
            .unwrap(),
    )
    .await;
    let bob_cookie = set_cookie(&headers, "paddock_oidc_session").unwrap();

    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/dashboard/api/keys")
            .header("cookie", &bob_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let bob_token = serde_json::from_str::<Value>(&body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    // Bob can access admin endpoint right now.
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .uri("/dashboard/api/users")
            .header("cookie", &bob_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Admin demotes bob → viewer.
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::PATCH)
            .uri("/dashboard/api/users/bob")
            .header("cookie", &admin_cookie)
            .header("content-type", "application/json")
            .body(Body::from(json!({"role": "viewer"}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Bob's existing session is IMMEDIATELY forbidden on admin endpoints.
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .uri("/dashboard/api/users")
            .header("cookie", &bob_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "demoted session immediately loses admin access");

    // Admin deletes bob → bob's API key is immediately revoked.
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::DELETE)
            .uri("/dashboard/api/users/bob")
            .header("cookie", &admin_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _, _) = send(
        app,
        Request::builder()
            .method(Method::POST)
            .uri("/v1/chat/completions")
            .header("authorization", format!("Bearer {bob_token}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"model":"test"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "deleted user's API key must be revoked");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashboard_security_headers_csrf_me_passwords_and_local_break_glass() {
    let mock = Router::new().route("/api/version", get(|| async { Json(json!({"version": "1"})) }));
    let addr = spawn(mock).await;
    let tmp = TempDir::new("dash-sec");
    let mut cfg = base_config(Some(addr));
    cfg.users_file = Some(tmp.path("users.json"));
    cfg.dashboard_token = Some("break-glass-secret-token-1234".into());
    let app = build_router(Arc::new(AppState::new(cfg).unwrap()));

    // Setup admin.
    let (_, headers, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/dashboard/setup")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("username=admin&password=a-very-long-password-123"))
            .unwrap(),
    )
    .await;
    let cookie = set_cookie(&headers, "paddock_oidc_session").unwrap();

    // Dashboard carries security headers.
    let (status, headers, _) = send(
        app.clone(),
        Request::builder()
            .uri("/dashboard")
            .header("cookie", &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get("x-frame-options").unwrap(), "DENY");
    assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
    assert!(headers.get("content-security-policy").is_some());

    // CSRF rejection for cross-site and sibling-subdomain (`same-site`) mutations.
    for site in ["cross-site", "same-site"] {
        let (status, _, _) = send(
            app.clone(),
            Request::builder()
                .method(Method::POST)
                .uri("/dashboard/api/keys")
                .header("cookie", &cookie)
                .header("sec-fetch-site", site)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "sec-fetch-site={site} must be rejected");
    }

    // /dashboard/api/me & /dashboard/api/backends
    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .uri("/dashboard/api/me")
            .header("cookie", &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let me: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(me["subject"], "admin");
    assert_eq!(me["role"], "admin");
    assert_eq!(me["auth_mode"], "local");

    let (status, _, body) = send(
        app.clone(),
        Request::builder()
            .uri("/dashboard/api/backends")
            .header("cookie", &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let backends: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(backends["ready"], true);

    // Self password change.
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/dashboard/api/me/password")
            .header("cookie", &cookie)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "current_password": "a-very-long-password-123",
                    "new_password": "a-brand-new-password-456"
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Login works with new password.
    let (status, _, _) = send(
        app.clone(),
        Request::builder()
            .method(Method::POST)
            .uri("/dashboard/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("username=admin&password=a-brand-new-password-456"))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    // Break-glass browser login also works while in local mode.
    let (status, headers, _) = send(
        app,
        Request::builder()
            .method(Method::POST)
            .uri("/dashboard/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("token=break-glass-secret-token-1234"))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(set_cookie(&headers, "paddock_dashboard_token").is_some());
}

#[test]
fn malformed_nonce_and_utf8_api_key_do_not_panic() {
    let tmp = TempDir::new("no-panic");
    let keys_path = tmp.path("bad_nonce.json");
    // 4-byte nonce instead of 12-byte GCM nonce must return Err, not panic.
    std::fs::write(
        &keys_path,
        r#"{"version":1,"nonce":"AAAA","ciphertext":"AAAA"}"#,
    )
    .unwrap();
    let res = KeyStore::load(keys_path, KeyMode::Encrypted, Some(&[1u8; 32]), None);
    assert!(res.is_err(), "short nonce must return Err, not panic");

    // Non-ASCII and missing-underscore tokens must return None, not panic.
    let store = KeyStore::load(tmp.path("mem.json"), KeyMode::InMemory, None, None).unwrap();
    assert!(store.validate("paddock_€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€").is_none());
    assert!(store.validate("paddock_abcdefXaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_none());
}

#[test]
fn async_jobs_total_bytes_cap_evicts_oldest_terminal_without_evicting_active() {
    let store = CompletedJobs::new(10, Duration::from_secs(60), 100);
    let t1 = JobToken::generate();
    let t2 = JobToken::generate();
    let active = JobToken::generate();

    store.insert(AsyncJob::new(active.clone(), 1, None));
    assert!(store.mark_running_by_internal_id(1));

    store.insert(AsyncJob::new(t1.clone(), 2, None));
    store.store_response(
        t1.as_str(),
        StoredResponse {
            status_code: 200,
            content_type: "application/json".into(),
            body: vec![b'a'; 70],
        },
    );

    store.insert(AsyncJob::new(t2.clone(), 3, None));
    store.store_response(
        t2.as_str(),
        StoredResponse {
            status_code: 200,
            content_type: "application/json".into(),
            body: vec![b'b'; 70],
        },
    );

    // 70 + 70 > 100 → t1 evicted, t2 and active job retained.
    assert!(store.get(t1.as_str()).is_none(), "oldest terminal job evicted");
    assert!(store.get(t2.as_str()).is_some(), "newest job retained");
    assert!(store.get(active.as_str()).is_some(), "running job never evicted");
    assert_eq!(store.total_bytes(), 70);
    assert_eq!(store.evicted_total(), 1);
}
