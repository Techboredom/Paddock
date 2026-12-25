//! End-to-end tests for the dashboard and its JSON API.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::routing::post;
use axum::Json;
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use paddock::build_router;
use paddock::config::Config;
use paddock::state::AppState;

/// Mock Ollama-style upstream: returns a small JSON body with eval counts.
fn ollama_mock() -> Router {
    Router::new().route(
        "/api/chat",
        post(|_headers: HeaderMap, _body: Bytes| async {
            Json(json!({
                "model": "test",
                "eval_count": 5,
                "prompt_eval_count": 7,
                "done": true
            }))
        }),
    )
}

/// Mock OpenAI-compatible upstream: returns a usage block.
fn openai_mock() -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(|_headers: HeaderMap, _body: Bytes| async {
            Json(json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 1,
                "model": "test",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 6, "total_tokens": 16}
            }))
        }),
    )
}

/// Mock that holds each request for `delay` so tests can observe waiting jobs.
fn slow_mock(delay: Duration) -> Router {
    Router::new().route(
        "/api/chat",
        post(move |_headers: HeaderMap, _body: Bytes| {
            let delay = delay;
            async move {
                tokio::time::sleep(delay).await;
                Json(json!({
                    "eval_count": 1,
                    "prompt_eval_count": 1,
                    "done": true
                }))
            }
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

fn test_config(addr: SocketAddr) -> Config {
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
        max_queue_per_model: 16,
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

async fn send(app: Router, request: Request<Body>) -> (StatusCode, String) {
    let response = app.oneshot(request).await.expect("request succeeds");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (
        status,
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

fn chat_request(model: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "model": model, "messages": [] }).to_string(),
        ))
        .expect("valid request")
}

fn post_request(uri: &str, body: String) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .expect("valid request")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cards_carry_plain_language_hints() {
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr)).unwrap()));

    let (status, body) = send(app, get_request("/dashboard")).await;

    assert_eq!(status, StatusCode::OK);
    for snippet in [
        "id=\"card-waiting\"",
        "id=\"card-active\"",
        "id=\"card-avg-wait\"",
        "id=\"card-prompt\"",
        "id=\"card-completion\"",
        "requests queued for a free slot",
        "requests flowing to a backend",
        "mean time spent in queue since startup",
        "tokens sent to the model",
        "tokens the model generated",
        ".card .hint",
    ] {
        assert!(body.contains(snippet), "dashboard cards must contain {snippet}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keys_section_present_in_dashboard_html() {
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr)).unwrap()));

    let (status, body) = send(app, get_request("/dashboard")).await;

    assert_eq!(status, StatusCode::OK);
    for snippet in [
        "id=\"keys-section\"",
        "id=\"keys-create-form\"",
        "id=\"keys-body\"",
        "id=\"keys-status\"",
        "id=\"key-secret\"",
        "refreshKeys()",
        "button.key-add",
        "button.key-revoke",
    ] {
        assert!(body.contains(snippet), "dashboard must contain {snippet}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashboard_page_serves_html() {
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr)).unwrap()));

    let (status, body) = send(app, get_request("/dashboard")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<title>Paddock dashboard</title>"),
        "HTML page: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queues_endpoint_reports_stats_and_served_waits() {
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr)).unwrap()));

    let (status, _) = send(app.clone(), chat_request("test")).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = send(app, get_request("/dashboard/api/queues")).await;

    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_str(&body).expect("JSON body");
    let queues = value["queues"].as_array().expect("queues array");
    let test_queue = queues
        .iter()
        .find(|q| q["model"] == "test")
        .expect("queue for model test");
    assert_eq!(test_queue["served"].as_u64(), Some(1));
    assert_eq!(test_queue["active"].as_u64(), Some(0));

    let totals = &value["totals"];
    assert_eq!(totals["served"].as_u64(), Some(1));
    assert!(totals["avg_wait_ms"].is_number());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jobs_endpoint_lists_and_delete_cancels_a_waiting_job() {
    let addr = spawn(slow_mock(Duration::from_millis(400))).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr)).unwrap()));

    // First request occupies the single global slot.
    let first = tokio::spawn(send(app.clone(), chat_request("test")));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Second request waits in the queue.
    let second = tokio::spawn(send(app.clone(), chat_request("test")));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (status, body) = send(app.clone(), get_request("/dashboard/api/jobs")).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_str(&body).expect("JSON body");
    let jobs = value["jobs"].as_array().expect("jobs array");
    assert_eq!(jobs.len(), 1, "one waiting job: {body}");
    let job_id = jobs[0]["id"].as_u64().expect("job id");
    assert_eq!(jobs[0]["model"], "test");

    // Cancel it.
    let request = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/dashboard/api/jobs/{job_id}"))
        .body(Body::empty())
        .expect("valid request");
    let (status, body) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("cancelled"), "cancellation response: {body}");

    // The waiting job is gone.
    let (_, body) = send(app.clone(), get_request("/dashboard/api/jobs")).await;
    let value: Value = serde_json::from_str(&body).expect("JSON body");
    assert_eq!(value["total"].as_u64(), Some(0), "no waiting jobs: {body}");

    // The waiting client's response is 410 gone.
    let (status, body) = second.await.expect("second task joins");
    assert_eq!(status, StatusCode::GONE, "cancelled by admin: {body}");
    assert!(
        body.contains("cancelled"),
        "clear client-facing error: {body}"
    );

    // The queue records the cancellation.
    let (_, body) = send(app.clone(), get_request("/dashboard/api/queues")).await;
    let value: Value = serde_json::from_str(&body).expect("JSON body");
    let queue = value["queues"]
        .as_array()
        .expect("queues array")
        .iter()
        .find(|q| q["model"] == "test")
        .expect("queue for model test");
    assert_eq!(queue["cancelled"].as_u64(), Some(1));

    let (_, _) = first.await.expect("first task joins");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_unknown_job_returns_404() {
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr)).unwrap()));

    let request = Request::builder()
        .method(Method::DELETE)
        .uri("/dashboard/api/jobs/424242")
        .body(Body::empty())
        .expect("valid request");
    let (status, body) = send(app, request).await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("no waiting job"), "clear error: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_endpoint_counts_ollama_native_tokens() {
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr)).unwrap()));

    let (status, _) = send(app.clone(), chat_request("test")).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = send(app, get_request("/dashboard/api/usage")).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_str(&body).expect("JSON body");

    assert_eq!(value["totals"]["prompt"].as_u64(), Some(7));
    assert_eq!(value["totals"]["completion"].as_u64(), Some(5));
    assert_eq!(value["totals"]["total"].as_u64(), Some(12));

    let per_model = value["per_model"].as_array().expect("per_model array");
    let test_entry = per_model
        .iter()
        .find(|entry| entry["model"] == "test")
        .expect("entry for model test");
    assert_eq!(test_entry["prompt"].as_u64(), Some(7));
    assert_eq!(test_entry["completion"].as_u64(), Some(5));
    assert_eq!(test_entry["requests"].as_u64(), Some(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_endpoint_counts_openai_usage_block() {
    let addr = spawn(openai_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr)).unwrap()));

    let request = post_request(
        "/v1/chat/completions",
        json!({ "model": "test", "messages": [] }).to_string(),
    );
    let (status, _) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = send(app, get_request("/dashboard/api/usage")).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_str(&body).expect("JSON body");

    assert_eq!(value["totals"]["prompt"].as_u64(), Some(10));
    assert_eq!(value["totals"]["completion"].as_u64(), Some(6));
    assert_eq!(value["totals"]["total"].as_u64(), Some(16));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_job_waiting_in_deque() {
    let addr = spawn(slow_mock(Duration::from_millis(400))).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr)).unwrap()));

    // Job 1 occupies the single global slot.
    let first = tokio::spawn(send(app.clone(), chat_request("test")));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Job 2 is popped by the dispatcher and waits for the slot.
    let second = tokio::spawn(send(app.clone(), chat_request("test")));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Job 3 waits in the FIFO deque.
    let third = tokio::spawn(send(app.clone(), chat_request("test")));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (status, body) = send(app.clone(), get_request("/dashboard/api/jobs")).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_str(&body).expect("JSON body");
    let jobs = value["jobs"].as_array().expect("jobs array");
    assert_eq!(jobs.len(), 2, "job 2 (dispatcher) and job 3 (deque): {body}");

    // The job still in the FIFO deque (no other queue-slot holder) is the
    // second one in the list.
    let deque_job_id = jobs[1]["id"].as_u64().expect("job id");

    let request = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/dashboard/api/jobs/{deque_job_id}"))
        .body(Body::empty())
        .expect("valid request");
    let (status, _) = send(app.clone(), request).await;
    assert_eq!(status, StatusCode::OK);

    // The cancelled client sees 410.
    let (status, _) = third.await.expect("third task joins");
    assert_eq!(status, StatusCode::GONE);

    let (_, _) = second.await.expect("second task joins");
    let (_, _) = first.await.expect("first task joins");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_forwarded_job_returns_404() {
    let addr = spawn(slow_mock(Duration::from_millis(400))).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr)).unwrap()));

    // Job 1 occupies the single global slot and is forwarded to the mock.
    // Job 2 waits in the dispatcher.
    let first = tokio::spawn(send(app.clone(), chat_request("test")));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let second = tokio::spawn(send(app.clone(), chat_request("test")));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Fresh app: job 1 was assigned id 1.
    let request = Request::builder()
        .method(Method::DELETE)
        .uri("/dashboard/api/jobs/1")
        .body(Body::empty())
        .expect("valid request");
    let (status, body) = send(app.clone(), request).await;

    // The in-flight job cannot be cancelled.
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("no waiting job"), "clear error: {body}");

    let (_, _) = second.await.expect("second task joins");
    let (_, _) = first.await.expect("first task joins");
}

#[tokio::test]
async fn per_user_section_carries_eviction_hint_element() {
    let addr = spawn(ollama_mock()).await;
    let app = build_router(Arc::new(AppState::new(test_config(addr)).unwrap()));

    let (status, body) = send(app, get_request("/dashboard")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("id=\"per-user-hint\""), "eviction hint element present; body={body}");
}
