use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Client;
use tokio::sync::Semaphore;

use crate::config::{Backend, Config};
use crate::queue::{spawn_dispatcher, ModelQueue};

/// Process-wide counters powering the `/metrics` endpoint.
#[derive(Debug)]
pub struct Metrics {
    pub requests_total: AtomicU64,
    pub queued_total: AtomicU64,
    pub rejected_total: AtomicU64,
    pub queue_timeouts_total: AtomicU64,
    pub upstream_errors_total: AtomicU64,
    pub active: AtomicUsize,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            requests_total: AtomicU64::new(0),
            queued_total: AtomicU64::new(0),
            rejected_total: AtomicU64::new(0),
            queue_timeouts_total: AtomicU64::new(0),
            upstream_errors_total: AtomicU64::new(0),
            active: AtomicUsize::new(0),
        }
    }
}

/// Shared application state: backends, concurrency limits, per-(backend,
/// model) queues, and metrics.
pub struct AppState {
    pub upstream: Client,
    /// The default (Ollama) backend, acting as a catch-all for models not
    /// explicitly listed for a named backend. `None` when `OLLAMA_URL` is
    /// unset — Ollama is optional.
    pub default_backend: Option<Arc<Backend>>,
    named_backends: Vec<Arc<Backend>>,
    pub global_sem: Arc<Semaphore>,
    pub model_concurrency: usize,
    pub max_queue_per_model: usize,
    pub wait_timeout: Duration,
    pub metrics: Arc<Metrics>,
    models: Mutex<HashMap<String, Arc<ModelQueue>>>,
}

impl AppState {
    pub fn new(cfg: Config) -> Self {
        let upstream = Client::builder()
            .timeout(cfg.upstream_timeout)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("http client builds with valid config");

        let default_backend = cfg.upstream_url.as_ref().map(|url| {
            Arc::new(Backend {
                name: "ollama".to_string(),
                base_url: url.clone(),
                models: Vec::new(),
                catch_all: true,
                native_paths: true,
                probe_path: "/api/version",
            })
        });
        let mut named_backends = Vec::new();
        if let Some(url) = &cfg.vllm_url {
            named_backends.push(Arc::new(Backend {
                name: "vllm".to_string(),
                base_url: url.clone(),
                models: cfg.vllm_models.clone(),
                catch_all: false,
                native_paths: false,
                probe_path: "/v1/models",
            }));
        }
        if let Some(url) = &cfg.cpp_url {
            named_backends.push(Arc::new(Backend {
                name: "llama.cpp".to_string(),
                base_url: url.clone(),
                models: cfg.cpp_models.clone(),
                catch_all: false,
                native_paths: false,
                probe_path: "/v1/models",
            }));
        }

        Self {
            upstream,
            default_backend,
            named_backends,
            global_sem: Arc::new(Semaphore::new(cfg.global_concurrency.max(1))),
            model_concurrency: cfg.model_concurrency.max(1),
            max_queue_per_model: cfg.max_queue_per_model.max(1),
            wait_timeout: cfg.wait_timeout,
            metrics: Arc::new(Metrics::default()),
            models: Mutex::new(HashMap::new()),
        }
    }

    /// Resolves the backend that should serve `model`.
    ///
    /// Named backends are tried in configuration order first; models not
    /// listed for any named backend fall back to the default (Ollama)
    /// backend. Returns `None` when nothing serves the model (e.g. Ollama is
    /// not configured and the model is unlisted).
    pub fn select_backend(&self, model: &str) -> Option<Arc<Backend>> {
        for backend in &self.named_backends {
            if backend.models.iter().any(|listed| listed == model) {
                return Some(Arc::clone(backend));
            }
        }
        self.default_backend.as_ref().map(Arc::clone)
    }

    /// Every configured backend, default (Ollama) first.
    pub fn all_backends(&self) -> Vec<Arc<Backend>> {
        let mut backends = Vec::new();
        if let Some(default) = &self.default_backend {
            backends.push(Arc::clone(default));
        }
        backends.extend(self.named_backends.iter().cloned());
        backends
    }

    /// Returns the FIFO queue for `(backend, model)`, creating it (and its
    /// dispatcher task) on first use.
    pub fn queue_for(self: &Arc<Self>, backend: &Backend, model: &str) -> Arc<ModelQueue> {
        let key = format!("{}:{}", backend.name, model);
        let mut models = self
            .models
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(queue) = models.get(&key) {
            return Arc::clone(queue);
        }
        let queue = Arc::new(ModelQueue::new(
            model.to_string(),
            backend.name.clone(),
            self.model_concurrency,
        ));
        spawn_dispatcher(Arc::clone(self), Arc::clone(&queue));
        models.insert(key, Arc::clone(&queue));
        queue
    }

    /// Snapshot of `(backend, model, waiting, active)` for every queue seen
    /// so far.
    pub fn model_stats(&self) -> Vec<(String, String, usize, usize)> {
        let models = self
            .models
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        models
            .values()
            .map(|queue| {
                (
                    queue.backend.clone(),
                    queue.name.clone(),
                    queue.depth(),
                    queue.active(),
                )
            })
            .collect()
    }
}
