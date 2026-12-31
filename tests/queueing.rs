//! End-to-end queueing tests: a mock Ollama counts its in-flight requests
//! while bursts of traffic go through a real Paddock router.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::routing::post;
use axum::Json;
use axum::Router;
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

use paddock::build_router;
use paddock::config::Config;
use paddock::state::AppState;

/// A mock Ollama that counts concurrent in-flight requests to `/api/chat`.
fn mock_ollama(inflight: Arc<AtomicIsize>, peak: Arc<AtomicIsize>, delay: Duration) -> Router {
    Router::new().route(
        "/api/chat",
        post(move |_body: axum::body::Bytes| {
            let inflight = inflight.clone();
            let peak = peak.clone();
            async move {
                let now = inflight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(delay).await;
                inflight.fetch_sub(1, Ordering::SeqCst);
                Json(json!({ "model": "test", "done": true }))
            }
        }),
    )
}

async fn spawn_mock(
    inflight: Arc<AtomicIsize>,
    peak: Arc<AtomicIsize>,
    delay: Duration,
) -> SocketAddr {
    let mock = mock_ollama(inflight, peak, delay);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock listener address");
    tokio::spawn(async move {
        axum::serve(listener, mock).await.expect("mock serves");
    });
    addr
}

fn test_config(addr: SocketAddr, global: usize, model: usize, max_queue: usize) -> Config {
    Config {
        listen: "127.0.0.1:0".into(),
        upstream_url: Some(format!("http://{addr}")),
        vllm_url: None,
        vllm_models: Vec::new(),
        cpp_url: None,
        cpp_models: Vec::new(),
        global_concurrency: global,
        model_concurrency: model,
        ollama_concurrency: None,
        vllm_concurrency: None,
        cpp_concurrency: None,
        model_concurrency_overrides: std::collections::HashMap::new(),
        concurrency_file: None,
        max_queue_per_model: max_queue,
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

/// Sends one request through the paddock router and fully reads the
/// response body. Reading the body to the end is important: paddock keeps
/// a concurrency slot held until the response stream is delivered, so a test
/// that parks unconsumed responses would deadlock the queue.
async fn send_request(app: Router, payload: String) -> (StatusCode, String) {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .body(Body::from(payload))
        .expect("valid request");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_requests_for_one_model_are_serialized() {
    let inflight = Arc::new(AtomicIsize::new(0));
    let peak = Arc::new(AtomicIsize::new(0));
    let addr = spawn_mock(inflight.clone(), peak.clone(), Duration::from_millis(80)).await;

    let state = Arc::new(AppState::new(test_config(addr, 2, 1, 16)).unwrap());
    let app = build_router(state);
    let payload = json!({ "model": "test", "messages": [], "stream": false }).to_string();

    let (first, second, third) = tokio::join!(
        tokio::spawn(send_request(app.clone(), payload.clone())),
        tokio::spawn(send_request(app.clone(), payload.clone())),
        tokio::spawn(send_request(app.clone(), payload)),
    );
    for result in [first, second, third] {
        let (status, body) = result.expect("task joins");
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("\"done\":true"));
    }
    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "only one request per model may run at a time"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_full_rejects_with_503() {
    let inflight = Arc::new(AtomicIsize::new(0));
    let peak = Arc::new(AtomicIsize::new(0));
    let addr = spawn_mock(inflight.clone(), peak.clone(), Duration::from_millis(300)).await;

    // One global slot, one model slot, a queue that fits exactly one
    // waiting request.
    let state = Arc::new(AppState::new(test_config(addr, 1, 1, 1)).unwrap());
    let app = build_router(state);
    let payload = json!({ "model": "test", "messages": [], "stream": false }).to_string();

    // First request takes the only slot (in flight at the mock for 300ms).
    let first = tokio::spawn(send_request(app.clone(), payload.clone()));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Second request is popped by the dispatcher immediately and waits for
    // the global slot — it is no longer in the queue.
    let second = tokio::spawn(send_request(app.clone(), payload.clone()));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Third request sits in the queue (depth 1 = max).
    let third = tokio::spawn(send_request(app.clone(), payload.clone()));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Fourth request must be rejected: the queue is full.
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/chat")
        .header("content-type", "application/json")
        .body(Body::from(payload.clone()))
        .expect("valid request");
    let response = app.oneshot(request).await.expect("request succeeds");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().get("retry-after").is_some());
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    let body = String::from_utf8(bytes.to_vec()).expect("utf-8 body");
    assert!(body.contains("full"));

    // The earlier requests are all served, in order.
    assert_eq!(first.await.unwrap().0, StatusCode::OK);
    assert_eq!(second.await.unwrap().0, StatusCode::OK);
    assert_eq!(third.await.unwrap().0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_request_exceeding_wait_deadline_is_rejected() {
    let inflight = Arc::new(AtomicIsize::new(0));
    let peak = Arc::new(AtomicIsize::new(0));
    let addr = spawn_mock(inflight.clone(), peak.clone(), Duration::from_millis(500)).await;

    let mut config = test_config(addr, 1, 1, 4);
    config.wait_timeout = Duration::from_millis(100);
    let state = Arc::new(AppState::new(config).unwrap());
    let app = build_router(state);
    let payload = json!({ "model": "test", "messages": [], "stream": false }).to_string();

    // Hold the single slot for 500ms.
    let first = tokio::spawn(send_request(app.clone(), payload.clone()));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // This request's 100ms deadline expires while it waits for the slot.
    let (status, body) = send_request(app, payload).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert!(body.contains("timed out"));

    assert_eq!(first.await.unwrap().0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_disconnect_while_waiting_in_queue_does_not_forward_upstream() {
    let inflight = Arc::new(AtomicIsize::new(0));
    let peak = Arc::new(AtomicIsize::new(0));
    let addr = spawn_mock(inflight.clone(), peak.clone(), Duration::from_millis(300)).await;

    let state = Arc::new(AppState::new(test_config(addr, 1, 1, 4)).unwrap());
    let app = build_router(state.clone());
    let payload = json!({ "model": "test", "messages": [], "stream": false }).to_string();

    // Hold the single slot for 300ms.
    let first = tokio::spawn(send_request(app.clone(), payload.clone()));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Second client connects and enters the queue, then disconnects after 40ms.
    let _ = tokio::time::timeout(
        Duration::from_millis(40),
        send_request(app.clone(), payload),
    )
    .await;

    // Wait for the first request to complete and give the dispatcher a brief window.
    assert_eq!(first.await.unwrap().0, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Only the first request should have been served upstream.
    let queues = state.all_queues();
    assert_eq!(queues.len(), 1);
    assert_eq!(
        queues[0].stats().served,
        1,
        "disconnected client's job must not be forwarded upstream"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_model_concurrency_override_allows_different_limits_on_same_backend() {
    use std::collections::HashMap;
    use std::sync::Mutex;

    let per_model_inflight: Arc<Mutex<HashMap<String, isize>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let per_model_peak: Arc<Mutex<HashMap<String, isize>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let inflight_map = per_model_inflight.clone();
    let peak_map = per_model_peak.clone();
    let mock = Router::new().route(
        "/api/chat",
        post(move |body: axum::body::Bytes| {
            let inflight_map = inflight_map.clone();
            let peak_map = peak_map.clone();
            async move {
                let parsed: serde_json::Value =
                    serde_json::from_slice(&body).expect("json body");
                let model = parsed["model"].as_str().unwrap_or("unknown").to_string();
                {
                    let mut inflight = inflight_map.lock().unwrap();
                    let now = *inflight.entry(model.clone()).and_modify(|v| *v += 1).or_insert(1);
                    let mut peaks = peak_map.lock().unwrap();
                    peaks
                        .entry(model.clone())
                        .and_modify(|p| *p = (*p).max(now))
                        .or_insert(now);
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
                {
                    let mut inflight = inflight_map.lock().unwrap();
                    if let Some(v) = inflight.get_mut(&model) {
                        *v -= 1;
                    }
                }
                Json(json!({ "model": model, "done": true }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock listener address");
    tokio::spawn(async move {
        axum::serve(listener, mock).await.expect("mock serves");
    });

    // Global cap 6, backend override 1, per-model override raises `fast:8b` to 3
    // while leaving `heavy:70b` at 1.
    let mut cfg = test_config(addr, 6, 1, 16);
    cfg.ollama_concurrency = Some(1);
    cfg.model_concurrency_overrides.insert("fast:8b".into(), 3);

    let state = Arc::new(AppState::new(cfg).unwrap());
    let app = build_router(state);

    let fast_payload = json!({ "model": "fast:8b", "messages": [], "stream": false }).to_string();
    let heavy_payload = json!({ "model": "heavy:70b", "messages": [], "stream": false }).to_string();

    let mut handles = Vec::new();
    for _ in 0..4 {
        handles.push(tokio::spawn(send_request(app.clone(), fast_payload.clone())));
    }
    for _ in 0..3 {
        handles.push(tokio::spawn(send_request(app.clone(), heavy_payload.clone())));
    }
    for handle in handles {
        let (status, _) = handle.await.unwrap();
        assert_eq!(status, StatusCode::OK);
    }

    let peaks = per_model_peak.lock().unwrap();
    let fast_peak = *peaks.get("fast:8b").unwrap_or(&0);
    let heavy_peak = *peaks.get("heavy:70b").unwrap_or(&0);
    assert!(
        (2..=3).contains(&fast_peak),
        "fast:8b override should run concurrently up to 3, got peak {fast_peak}"
    );
    assert_eq!(
        heavy_peak, 1,
        "heavy:70b without override must remain serialized at 1, got peak {heavy_peak}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_model_concurrency_override_beats_backend_override_when_stricter() {
    let inflight = Arc::new(AtomicIsize::new(0));
    let peak = Arc::new(AtomicIsize::new(0));
    let addr = spawn_mock(inflight.clone(), peak.clone(), Duration::from_millis(80)).await;

    // Backend allows 4 concurrent requests per model, but `heavy:70b` is overridden to 1.
    let mut cfg = test_config(addr, 4, 2, 16);
    cfg.ollama_concurrency = Some(4);
    cfg.model_concurrency_overrides
        .insert("heavy:70b".into(), 1);

    let state = Arc::new(AppState::new(cfg).unwrap());
    let app = build_router(state);
    let payload = json!({ "model": "heavy:70b", "messages": [], "stream": false }).to_string();

    let handles: Vec<_> = (0..3)
        .map(|_| tokio::spawn(send_request(app.clone(), payload.clone())))
        .collect();
    for handle in handles {
        let (status, _) = handle.await.unwrap();
        assert_eq!(status, StatusCode::OK);
    }

    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "per-model override of 1 must beat backend concurrency of 4"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_model_concurrency_override_still_respects_global_cap() {
    let inflight = Arc::new(AtomicIsize::new(0));
    let peak = Arc::new(AtomicIsize::new(0));
    let addr = spawn_mock(inflight.clone(), peak.clone(), Duration::from_millis(80)).await;

    // Model override is 5, but global cap is 2.
    let mut cfg = test_config(addr, 2, 1, 16);
    cfg.model_concurrency_overrides.insert("fast:8b".into(), 5);

    let state = Arc::new(AppState::new(cfg).unwrap());
    let app = build_router(state);
    let payload = json!({ "model": "fast:8b", "messages": [], "stream": false }).to_string();

    let handles: Vec<_> = (0..4)
        .map(|_| tokio::spawn(send_request(app.clone(), payload.clone())))
        .collect();
    for handle in handles {
        let (status, _) = handle.await.unwrap();
        assert_eq!(status, StatusCode::OK);
    }

    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "global concurrency cap of 2 must still hold, got peak {}",
        peak.load(Ordering::SeqCst)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_concurrency_override_updates_existing_queue_immediately() {
    let inflight = Arc::new(AtomicIsize::new(0));
    let peak = Arc::new(AtomicIsize::new(0));
    let addr = spawn_mock(inflight.clone(), peak.clone(), Duration::from_millis(120)).await;

    // Start at model_concurrency = 1, global = 4.
    let state = Arc::new(AppState::new(test_config(addr, 4, 1, 16)).unwrap());
    let app = build_router(Arc::clone(&state));
    let payload = json!({ "model": "live:8b", "messages": [], "stream": false }).to_string();

    // First wave: 2 concurrent requests are serialized (peak == 1).
    let a = tokio::spawn(send_request(app.clone(), payload.clone()));
    let b = tokio::spawn(send_request(app.clone(), payload.clone()));
    assert_eq!(a.await.unwrap().0, StatusCode::OK);
    assert_eq!(b.await.unwrap().0, StatusCode::OK);
    assert_eq!(peak.load(Ordering::SeqCst), 1);

    // Raise override at runtime to 3 while queue already exists.
    state.set_model_concurrency_override("live:8b", 3).unwrap();
    peak.store(0, Ordering::SeqCst);

    let handles: Vec<_> = (0..3)
        .map(|_| tokio::spawn(send_request(app.clone(), payload.clone())))
        .collect();
    for h in handles {
        assert_eq!(h.await.unwrap().0, StatusCode::OK);
    }
    let raised_peak = peak.load(Ordering::SeqCst);
    assert!(
        (2..=3).contains(&raised_peak),
        "raising runtime override must take effect on existing queue, got peak {raised_peak}"
    );

    // Remove override: reverts back to 1.
    assert_eq!(state.remove_model_concurrency_override("live:8b").unwrap(), Some(1));
    peak.store(0, Ordering::SeqCst);

    let c = tokio::spawn(send_request(app.clone(), payload.clone()));
    let d = tokio::spawn(send_request(app.clone(), payload));
    assert_eq!(c.await.unwrap().0, StatusCode::OK);
    assert_eq!(d.await.unwrap().0, StatusCode::OK);
    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "removing runtime override must revert existing queue back to default 1"
    );
}
