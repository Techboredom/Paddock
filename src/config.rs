use std::collections::{HashMap, HashSet};
use std::env;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Result};
use base64::engine::general_purpose::STANDARD as B64_STD;
use base64::Engine;

/// Runtime configuration, read from environment variables.
#[derive(Clone, Debug)]
pub struct Config {
    /// Address the proxy binds to (`host:port`).
    pub listen: String,
    /// Base URL of the default (Ollama) backend (trailing slash stripped).
    /// `None` means no Ollama backend is configured.
    pub upstream_url: Option<String>,
    /// Optional vLLM base URL (trailing slash stripped).
    pub vllm_url: Option<String>,
    /// Models served by vLLM (exact match).
    pub vllm_models: Vec<String>,
    /// Optional llama.cpp base URL (trailing slash stripped).
    pub cpp_url: Option<String>,
    /// Models served by llama.cpp (exact match).
    pub cpp_models: Vec<String>,
    /// Maximum number of requests in flight to all backends combined.
    pub global_concurrency: usize,
    /// Maximum number of concurrent requests per model (default across backends); extras wait in a FIFO queue.
    pub model_concurrency: usize,
    /// Optional per-backend concurrency overrides (fall back to `model_concurrency`).
    pub ollama_concurrency: Option<usize>,
    pub vllm_concurrency: Option<usize>,
    pub cpp_concurrency: Option<usize>,
    /// Optional per-model concurrency overrides keyed by exact model name
    /// (`PADDOCK_MODEL_CONCURRENCY_OVERRIDES`, e.g. `llama3:8b=4,qwen2.5:72b=1`).
    /// Takes precedence over per-backend overrides and `model_concurrency`.
    pub model_concurrency_overrides: HashMap<String, usize>,
    /// Optional JSON file path (`PADDOCK_CONCURRENCY_FILE`) for persisting
    /// runtime per-model concurrency overrides across restarts. `None` =
    /// in-memory only. Recommended production path: `/var/lib/paddock/concurrency.json`.
    pub concurrency_file: Option<PathBuf>,
    /// Maximum number of waiting requests per (backend, model) before new ones are rejected (503).
    pub max_queue_per_model: usize,
    /// Maximum time a request may wait in the queue before being rejected (504).
    pub wait_timeout: Duration,
    /// Idle/read timeout for upstream responses (applies to TTFT and between streaming chunks).
    pub upstream_timeout: Duration,
    /// Optional hard total duration ceiling for a single upstream request (`None` = unlimited
    /// as long as chunks keep arriving within `upstream_timeout`).
    pub upstream_max_duration: Option<Duration>,
    /// When true, mutating Ollama management passthrough endpoints (`/api/pull`, `/api/delete`, …)
    /// are allowed without dashboard operator/admin authentication.
    pub allow_admin_passthrough: bool,
    /// When true, inference endpoints (`/api/chat`, `/v1/*`, `/v1/jobs`) reject unauthenticated
    /// requests with 401 instead of attributing them to `anonymous`.
    pub require_inference_auth: bool,
    /// Optional token required to reach the dashboard (`/dashboard`,
    /// `/dashboard/api/*`). `None` means the dashboard is unauthenticated.
    pub dashboard_token: Option<String>,
    /// Optional OIDC (Keycloak) authentication for the dashboard.
    /// `None` means OIDC is disabled and the dashboard uses the shared token
    /// only.
    pub oidc: Option<OidcConfig>,
    /// Local users file path (`PADDOCK_USERS_FILE`). `None` means local mode
    /// is disabled — there is no silent default. When set, this is the only
    /// local-mode identity source. OIDC mode ignores it entirely (loudly).
    /// Recommended production path: `/var/lib/paddock/users.json`.
    pub users_file: Option<PathBuf>,
    /// API keys configuration. In-memory dev mode when the master key is
    /// unset; encrypted-at-rest persistence when set.
    pub api_keys: ApiKeysConfig,
    /// Async job registry (`PADDOCK_ASYNC_JOBS_TTL_SECS`, `PADDOCK_ASYNC_JOBS_MAX`,
    /// `PADDOCK_ASYNC_JOBS_MAX_BODY_BYTES`).
    pub async_jobs_ttl: Duration,
    /// Maximum stored jobs before the oldest are evicted.
    pub async_jobs_max: usize,
    /// Maximum buffered body size per async job.
    pub async_jobs_max_body_bytes: usize,
    /// Maximum aggregate buffered bytes across all stored async jobs.
    pub async_jobs_max_total_bytes: usize,
    /// Local-mode session lifetime in seconds (`PADDOCK_LOCAL_SESSION_TTL_SECS`,
    /// default 8 hours). Only used in local mode.
    pub local_session_ttl_secs: u64,
    /// Opt-in audit log file (`PADDOCK_AUDIT_FILE`). `None` → no file sink
    /// (stdout only, unchanged behavior).
    pub audit_file: Option<PathBuf>,
    /// Per-file byte cap before rotation (`PADDOCK_AUDIT_MAX_BYTES`,
    /// default 5 MiB). At the cap the file is rotated to `<file>.1` (one
    /// backup) and starts fresh.
    pub audit_file_max_bytes: u64,
}

// Recommended path for production local mode: /var/lib/paddock/users.json

/// API keys configuration (`PADDOCK_KEYS_FILE`, `PADDOCK_KEYS_MASTER_KEY`,
/// `PADDOCK_KEYS_DEV_MODE`).
#[derive(Clone, Debug)]
pub struct ApiKeysConfig {
    /// Path of the encrypted keys file.
    pub file: PathBuf,
    /// Decoded 32-byte master key (HMAC verifier key). `None` → in-memory
    /// dev mode.
    pub master_key: Option<[u8; 32]>,
    /// Optional separate 32-byte AES file-encryption key (`PADDOCK_KEYS_FILE_KEY`).
    /// Defaults to `master_key` when unset — the file is then encrypted under
    /// the master key (backwards compatible). Rotating this key re-encrypts
    /// the file without affecting token verification (HMAC stays on the
    /// master key).
    pub file_key: Option<[u8; 32]>,
    /// When true, forces in-memory dev mode even if the master key is set.
    pub dev_mode: bool,
}

// Recommended path for production encrypted mode:
// /var/lib/paddock/api_keys.json
pub const RECOMMENDED_KEYS_FILE: &str = "/var/lib/paddock/api_keys.json";

/// Optional OIDC configuration (Keycloak or any OIDC-compliant provider).
#[derive(Clone, Debug)]
pub struct OidcConfig {
    /// Base URL of the OIDC issuer, e.g. `http://keycloak.example.com/realms/paddock`.
    pub issuer_url: String,
    /// Client identifier registered in the provider.
    pub client_id: String,
    /// Client secret for a confidential client. `None` for a public client
    /// (PKCE is still used).
    pub client_secret: Option<String>,
    /// Absolute callback URL that the provider may redirect to. Must match
    /// the provider's "Valid redirect URIs" exactly.
    pub redirect_uri: String,
    /// Keycloak group that grants the `admin` role (default `paddock-admin`).
    pub admin_group: String,
    /// Keycloak group that grants the `operator` role (default `paddock-operator`).
    pub operator_group: String,
    /// Scopes to request, e.g. `["openid", "profile", "email"]`.
    pub scopes: Vec<String>,
    /// Session lifetime in seconds (default 8 hours).
    pub session_ttl_secs: u64,
}

/// A model server Paddock can queue jobs against.
#[derive(Clone, Debug)]
pub struct Backend {
    /// Short name used in routing, logs, and metrics (e.g. "ollama", "vllm").
    pub name: String,
    /// Base URL of the server (trailing slash stripped).
    pub base_url: String,
    /// Models served by this backend (exact match). Empty for the default
    /// (catch-all) backend, which serves everything not explicitly routed
    /// elsewhere.
    pub models: Vec<String>,
    /// Whether this backend catches models not explicitly listed for named
    /// backends (the default Ollama backend).
    pub catch_all: bool,
    /// Whether the server supports Ollama's native paths (`/api/chat`,
    /// `/api/generate`). vLLM and llama.cpp only expose the
    /// OpenAI-compatible API.
    pub native_paths: bool,
    /// Path probed for readiness.
    pub probe_path: &'static str,
    /// Maximum concurrent requests per model on this backend.
    pub model_concurrency: usize,
}

impl Config {
    /// Reads the configuration from the environment, falling back to defaults.
    ///
    /// Canonical variable names use the `PADDOCK_*` prefix; the legacy
    /// `PADDOK_*` spellings are still honored (with a warning) for
    /// backwards compatibility. Configuration problems are reported as errors
    /// rather than silently misrouting requests.
    pub fn from_env() -> Result<Self> {
        let cfg = Self {
            listen: env_str("PADDOCK_LISTEN", Some("PADDOK_LISTEN"), "0.0.0.0:8080"),
            upstream_url: env_opt_str("OLLAMA_URL", None)
                .map(|url| url.trim_end_matches('/').to_string()),
            vllm_url: env_opt_str("PADDOCK_VLLM_URL", Some("PADDOK_VLLM_URL"))
                .map(|url| url.trim_end_matches('/').to_string()),
            vllm_models: env_models("PADDOCK_VLLM_MODELS", Some("PADDOK_VLLM_MODELS")),
            cpp_url: env_opt_str("PADDOCK_CPP_URL", Some("PADDOK_CPP_URL"))
                .map(|url| url.trim_end_matches('/').to_string()),
            cpp_models: env_models("PADDOCK_CPP_MODELS", Some("PADDOK_CPP_MODELS")),
            global_concurrency: env_usize(
                "PADDOCK_GLOBAL_CONCURRENCY",
                Some("PADDOK_GLOBAL_CONCURRENCY"),
                4,
            ),
            model_concurrency: env_usize(
                "PADDOCK_MODEL_CONCURRENCY",
                Some("PADDOK_MODEL_CONCURRENCY"),
                1,
            ),
            ollama_concurrency: env_opt_usize("PADDOCK_OLLAMA_CONCURRENCY"),
            vllm_concurrency: env_opt_usize("PADDOCK_VLLM_CONCURRENCY"),
            cpp_concurrency: env_opt_usize("PADDOCK_CPP_CONCURRENCY"),
            model_concurrency_overrides: read_model_concurrency_overrides()?,
            concurrency_file: env_opt_str("PADDOCK_CONCURRENCY_FILE", None).map(PathBuf::from),
            max_queue_per_model: env_usize(
                "PADDOCK_MAX_QUEUE_PER_MODEL",
                Some("PADDOK_MAX_QUEUE_PER_MODEL"),
                32,
            ),
            wait_timeout: env_secs(
                "PADDOCK_QUEUE_WAIT_TIMEOUT_SECS",
                Some("PADDOK_QUEUE_WAIT_TIMEOUT_SECS"),
                120,
            ),
            upstream_timeout: env_secs(
                "PADDOCK_UPSTREAM_TIMEOUT_SECS",
                Some("PADDOK_UPSTREAM_TIMEOUT_SECS"),
                600,
            ),
            upstream_max_duration: env_opt_secs("PADDOCK_UPSTREAM_MAX_DURATION_SECS"),
            allow_admin_passthrough: env_bool("PADDOCK_ALLOW_ADMIN_PASSTHROUGH"),
            require_inference_auth: env_bool("PADDOCK_REQUIRE_INFERENCE_AUTH"),
            dashboard_token: env_opt_str("PADDOCK_DASHBOARD_TOKEN", None)
                .map(|token| token.trim().to_string()),
            oidc: read_oidc_config()?,
            users_file: env_opt_str("PADDOCK_USERS_FILE", None)
                .map(PathBuf::from),
            api_keys: read_api_keys_config()?,
            async_jobs_ttl: env_secs("PADDOCK_ASYNC_JOBS_TTL_SECS", Some("PADDOK_ASYNC_JOBS_TTL_SECS"), 600),
            async_jobs_max: env_usize("PADDOCK_ASYNC_JOBS_MAX", Some("PADDOK_ASYNC_JOBS_MAX"), 512),
            async_jobs_max_body_bytes: env_usize("PADDOCK_ASYNC_JOBS_MAX_BODY_BYTES", Some("PADDOK_ASYNC_JOBS_MAX_BODY_BYTES"), 16 * 1024 * 1024),
            async_jobs_max_total_bytes: env_usize("PADDOCK_ASYNC_JOBS_MAX_TOTAL_BYTES", None, 128 * 1024 * 1024),
            local_session_ttl_secs: env_usize("PADDOCK_LOCAL_SESSION_TTL_SECS", None, 8 * 60 * 60) as u64,
            audit_file: env_opt_str("PADDOCK_AUDIT_FILE", None).map(PathBuf::from),
            audit_file_max_bytes: env_usize("PADDOCK_AUDIT_MAX_BYTES", None, 5 * 1024 * 1024) as u64,
        };
        validate_backend_config(&cfg)?;
        validate_dashboard_token(&cfg)?;
        validate_oidc(&cfg)?;
        Ok(cfg)
    }
}

/// Reads the optional OIDC configuration. Returns `None` when the issuer
/// URL is unset; otherwise requires `client_id` and `redirect_uri`.
fn read_oidc_config() -> Result<Option<OidcConfig>> {
    let Some(issuer_url) = env_opt_str("PADDOCK_OIDC_ISSUER_URL", None) else {
        return Ok(None);
    };
    let client_id = read_non_empty("PADDOCK_OIDC_CLIENT_ID").ok_or_else(|| {
        anyhow::anyhow!("PADDOCK_OIDC_CLIENT_ID is required when OIDC is enabled")
    })?;
    let redirect_uri = read_non_empty("PADDOCK_OIDC_REDIRECT_URI").ok_or_else(|| {
        anyhow::anyhow!("PADDOCK_OIDC_REDIRECT_URI is required when OIDC is enabled")
    })?;
    let scopes: Vec<String> = read_non_empty("PADDOCK_OIDC_SCOPES")
        .map(|s| {
            s.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| {
            vec![
                "openid".to_string(),
                "profile".to_string(),
                "email".to_string(),
            ]
        });
    let oidc = OidcConfig {
        issuer_url: issuer_url.trim_end_matches('/').to_string(),
        client_id: client_id.trim().to_string(),
        client_secret: env_opt_str("PADDOCK_OIDC_CLIENT_SECRET", None),
        redirect_uri: redirect_uri.trim().to_string(),
        admin_group: env_str("PADDOCK_OIDC_ADMIN_GROUP", None, "paddock-admin"),
        operator_group: env_str("PADDOCK_OIDC_OPERATOR_GROUP", None, "paddock-operator"),
        scopes,
        session_ttl_secs: env_usize("PADDOCK_OIDC_SESSION_TTL_SECS", None, 8 * 60 * 60) as u64,
    };
    Ok(Some(oidc))
}

fn validate_oidc(cfg: &Config) -> Result<()> {
    if let Some(oidc) = &cfg.oidc {
        if !is_http_url(&oidc.issuer_url) {
            bail!("PADDOCK_OIDC_ISSUER_URL must be an http:// or https:// URL");
        }
        if !is_http_url(&oidc.redirect_uri) {
            bail!("PADDOCK_OIDC_REDIRECT_URI must be an absolute http:// or https:// URL");
        }
        if oidc.session_ttl_secs == 0 {
            bail!("PADDOCK_OIDC_SESSION_TTL_SECS must be at least 1");
        }
    }
    Ok(())
}

fn read_non_empty(key: &str) -> Option<String> {
    match env::var(key) {
        Ok(value) if !value.trim().is_empty() => Some(value),
        _ => None,
    }
}

/// Reads an optional string env var, preferring the canonical name over the
/// legacy one. Returns `None` when neither is set (or both are empty).
fn env_opt_str(key: &str, legacy: Option<&str>) -> Option<String> {
    if let Some(value) = read_non_empty(key) {
        return Some(value);
    }
    if let Some(legacy_key) = legacy {
        if let Some(value) = read_non_empty(legacy_key) {
            tracing::warn!(
                key = legacy_key,
                "using deprecated `PADDOK_*` environment variable; rename to `{}`",
                key
            );
            return Some(value);
        }
    }
    None
}

/// Reads a string env var, preferring the canonical name over the legacy one.
/// An absent or empty value falls back to the default.
fn env_str(key: &str, legacy: Option<&str>, default: &str) -> String {
    env_opt_str(key, legacy).unwrap_or_else(|| default.to_string())
}

/// Reads a comma-separated list env var (e.g. backend model names), trimming
/// entries and dropping duplicates and blanks.
fn env_models(key: &str, legacy: Option<&str>) -> Vec<String> {
    let mut seen = HashSet::new();
    env_opt_str(key, legacy)
        .map(|raw| {
            raw.split(',')
                .map(|entry| entry.trim().to_string())
                .filter(|entry| !entry.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| seen.insert(entry.clone()))
        .collect()
}

/// Reads a usize env var; absent/unparseable values fall back to the default,
/// and values below 1 are clamped to 1.
fn env_usize(key: &str, legacy: Option<&str>, default: usize) -> usize {
    env_str(key, legacy, "")
        .parse::<usize>()
        .ok()
        .map(|value| value.max(1))
        .unwrap_or(default)
}

/// Reads an optional usize env var; returns `None` if unset/unparseable,
/// clamping present values below 1 to 1.
fn env_opt_usize(key: &str) -> Option<usize> {
    env_opt_str(key, None)
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map(|value| value.max(1))
}

/// Parses `PADDOCK_MODEL_CONCURRENCY_OVERRIDES` (`model=N,model2=M`).
///
/// Splits on the last `=` in each comma-separated entry so model names with
/// colons (e.g. `llama3:8b`) or slashes (e.g. `Qwen/Qwen2.5-32B`) work cleanly.
/// Empty entries are skipped; malformed, duplicate, or non-positive entries
/// fail fast at startup.
pub(crate) fn parse_model_concurrency_overrides(raw: &str) -> Result<HashMap<String, usize>> {
    let mut overrides = HashMap::new();
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let Some((model, limit_str)) = entry.rsplit_once('=') else {
            bail!(
                "invalid PADDOCK_MODEL_CONCURRENCY_OVERRIDES entry {entry:?}: expected 'model=N'"
            );
        };
        let model = model.trim();
        if model.is_empty() {
            bail!(
                "invalid PADDOCK_MODEL_CONCURRENCY_OVERRIDES entry {entry:?}: model name must not be empty"
            );
        }
        let limit: usize = limit_str.trim().parse().map_err(|_| {
            anyhow::anyhow!(
                "invalid PADDOCK_MODEL_CONCURRENCY_OVERRIDES entry {entry:?}: concurrency must be a positive integer"
            )
        })?;
        if limit == 0 {
            bail!(
                "invalid PADDOCK_MODEL_CONCURRENCY_OVERRIDES entry {entry:?}: concurrency must be at least 1"
            );
        }
        if overrides.insert(model.to_string(), limit).is_some() {
            bail!("duplicate model '{model}' in PADDOCK_MODEL_CONCURRENCY_OVERRIDES");
        }
    }
    Ok(overrides)
}

fn read_model_concurrency_overrides() -> Result<HashMap<String, usize>> {
    match env_opt_str("PADDOCK_MODEL_CONCURRENCY_OVERRIDES", None) {
        Some(raw) => parse_model_concurrency_overrides(&raw),
        None => Ok(HashMap::new()),
    }
}

/// Reads an optional seconds env var; `None` if unset, unparseable, or `0`.
fn env_opt_secs(key: &str) -> Option<Duration> {
    env_opt_str(key, None)
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&value| value > 0)
        .map(Duration::from_secs)
}

/// Reads an opt-in boolean env var (`1`, `true`, `yes` → true; everything else → false).
fn env_bool(key: &str) -> bool {
    env_opt_str(key, None)
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Reads a seconds env var; absent/unparseable values fall back to the default,
/// and values below 1 are clamped to 1.
fn env_secs(key: &str, legacy: Option<&str>, default: u64) -> Duration {
    env_str(key, legacy, "")
        .parse::<u64>()
        .ok()
        .map(|value| value.max(1))
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(default))
}

/// Validates the optional named backends in `cfg`.
///
/// Named backends are explicit routing targets, so a half-configured backend
/// (URL without models, models without URL, or a model claimed by two
/// backends) is a startup error instead of a silent misroute.
pub(crate) fn validate_backend_config(cfg: &Config) -> Result<()> {
    if let Some(url) = &cfg.upstream_url {
        if !is_http_url(url) {
            bail!("OLLAMA_URL must be an http(s) URL, got {url:?}");
        }
    }

    let mut claimed_by: HashMap<String, &str> = HashMap::new();
    let mut has_backend = cfg.upstream_url.is_some();
    for (url, models, name, flag_prefix) in [
        (&cfg.vllm_url, &cfg.vllm_models, "vllm", "PADDOCK_VLLM"),
        (&cfg.cpp_url, &cfg.cpp_models, "llama.cpp", "PADDOCK_CPP"),
    ] {
        match url {
            Some(url) => {
                has_backend = true;
                if models.is_empty() {
                    bail!("{flag_prefix}_MODELS is required when {flag_prefix}_URL is set");
                }
                if !is_http_url(url) {
                    bail!("{flag_prefix}_URL must be an http(s) URL, got {url:?}");
                }
            }
            None => {
                if !models.is_empty() {
                    bail!("{flag_prefix}_URL is required when {flag_prefix}_MODELS is set");
                }
            }
        }
        for model in models {
            if let Some(other) = claimed_by.insert(model.clone(), name) {
                bail!("model '{model}' is listed for both '{other}' and '{name}'");
            }
        }
    }

    if !has_backend {
        bail!(
            "no backends configured: set OLLAMA_URL (default Ollama catch-all) and/or PADDOCK_VLLM_URL/PADDOCK_CPP_URL (with matching *_MODELS)"
        );
    }

    Ok(())
}

/// Validates the optional dashboard-auth token.
///
/// When set, the token must be at least 16 characters long — it is the only
/// credential guarding the dashboard and its mutation endpoints, so a weak
/// or accidentally-short value should fail fast at startup rather than
/// silently protect an ops surface with nothing.
/// Reads the API keys configuration.
///
/// The master key is 32 bytes, hex (64 chars) or base64 (44 chars) encoded —
/// either way the env var is never logged or accepted in an unparseable form.
/// Dev mode (in-memory, no persistence) when the master key is absent or
/// `PADDOCK_KEYS_DEV_MODE` is set.
fn read_api_keys_config() -> Result<ApiKeysConfig> {
    let file = env_opt_str("PADDOCK_KEYS_FILE", None)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(RECOMMENDED_KEYS_FILE));
    let master_key = read_master_key()?;
    let file_key = read_file_key()?;
    let dev_mode = env_opt_str("PADDOCK_KEYS_DEV_MODE", None)
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off" | ""))
        .unwrap_or(false);
    Ok(ApiKeysConfig { file, master_key, file_key, dev_mode })
}

fn read_file_key() -> Result<Option<[u8; 32]>> {
    let Some(raw) = env_opt_str("PADDOCK_KEYS_FILE_KEY", None) else {
        return Ok(None);
    };
    let decoded = decode_32_bytes(&raw)
        .ok_or_else(|| {
            anyhow::anyhow!("PADDOCK_KEYS_FILE_KEY must be 32 bytes, hex (64 chars) or base64 (44 chars) encoded")
        })?;
    Ok(Some(decoded))
}

fn read_master_key() -> Result<Option<[u8; 32]>> {
    let Some(raw) = env_opt_str("PADDOCK_KEYS_MASTER_KEY", None) else {
        return Ok(None);
    };
    let decoded = decode_32_bytes(&raw)
        .ok_or_else(|| {
            anyhow::anyhow!("PADDOCK_KEYS_MASTER_KEY must be 32 bytes, hex (64 chars) or base64 (44 chars) encoded")
        })?;
    Ok(Some(decoded))
}

/// Decodes a 32-byte value from hex (64 chars) or base64 (44 chars).
pub(crate) fn decode_32_bytes(raw: &str) -> Option<[u8; 32]> {
    let raw = raw.trim();
    if raw.len() == 64 {
        if let Ok(bytes) = hex::decode(raw) {
            if bytes.len() == 32 {
                let mut out = [0u8; 32];
                out.copy_from_slice(&bytes);
                return Some(out);
            }
        }
    }
    if raw.len() == 44 {
        if let Ok(bytes) = B64_STD.decode(raw) {
            if bytes.len() == 32 {
                let mut out = [0u8; 32];
                out.copy_from_slice(&bytes);
                return Some(out);
            }
        }
    }
    None
}

fn validate_dashboard_token(cfg: &Config) -> Result<()> {
    if let Some(token) = &cfg.dashboard_token {
        if token.len() < 16 {
            bail!("PADDOCK_DASHBOARD_TOKEN must be at least 16 characters");
        }
        if !token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("PADDOCK_DASHBOARD_TOKEN may only contain letters, digits, '-' and '_'");
        }
    }
    Ok(())
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_config() -> Config {
        Config {
            users_file: None,
            audit_file: None,
            audit_file_max_bytes: 5 * 1024 * 1024,
            listen: "127.0.0.1:0".into(),
            upstream_url: Some("http://127.0.0.1:11434".into()),
            vllm_url: None,
            vllm_models: Vec::new(),
            cpp_url: None,
            cpp_models: Vec::new(),
            global_concurrency: 4,
            model_concurrency: 1,
            ollama_concurrency: None,
            vllm_concurrency: None,
            cpp_concurrency: None,
            model_concurrency_overrides: HashMap::new(),
            concurrency_file: None,
            max_queue_per_model: 32,
            wait_timeout: Duration::from_secs(120),
            upstream_timeout: Duration::from_secs(600),
            upstream_max_duration: None,
            allow_admin_passthrough: false,
            require_inference_auth: false,
            dashboard_token: None,
            oidc: None,
            api_keys: ApiKeysConfig {
                file: PathBuf::from(RECOMMENDED_KEYS_FILE),
                master_key: None,
                file_key: None,
                dev_mode: false,
            },
            async_jobs_ttl: Duration::from_secs(600),
            async_jobs_max: 512,
            async_jobs_max_body_bytes: 16 * 1024 * 1024,
            async_jobs_max_total_bytes: 128 * 1024 * 1024,
            local_session_ttl_secs: 8 * 60 * 60,
        }
    }

    #[test]
    fn env_helpers_parse_and_clamp() {
        std::env::remove_var("PADDOCK_UNIT_TEST_USIZE");
        assert_eq!(env_usize("PADDOCK_UNIT_TEST_USIZE", None, 7), 7);

        std::env::set_var("PADDOCK_UNIT_TEST_USIZE", "0");
        assert_eq!(env_usize("PADDOCK_UNIT_TEST_USIZE", None, 7), 1);

        std::env::set_var("PADDOCK_UNIT_TEST_USIZE", "not-a-number");
        assert_eq!(env_usize("PADDOCK_UNIT_TEST_USIZE", None, 7), 7);

        std::env::remove_var("PADDOCK_UNIT_TEST_SECS");
        assert_eq!(
            env_secs("PADDOCK_UNIT_TEST_SECS", None, 30),
            Duration::from_secs(30)
        );

        std::env::set_var("PADDOCK_UNIT_TEST_SECS", "10");
        assert_eq!(
            env_secs("PADDOCK_UNIT_TEST_SECS", None, 30),
            Duration::from_secs(10)
        );

        std::env::remove_var("PADDOCK_UNIT_TEST_STR");
        assert_eq!(env_str("PADDOCK_UNIT_TEST_STR", None, "d"), "d");
        std::env::set_var("PADDOCK_UNIT_TEST_STR", "x");
        assert_eq!(env_str("PADDOCK_UNIT_TEST_STR", None, "d"), "x");
        std::env::remove_var("PADDOCK_UNIT_TEST_STR");
    }

    #[test]
    fn empty_env_value_is_treated_as_unset() {
        std::env::set_var("PADDOCK_UNIT_TEST_EMPTY", "");
        assert_eq!(env_str("PADDOCK_UNIT_TEST_EMPTY", None, "d"), "d");
        std::env::remove_var("PADDOCK_UNIT_TEST_EMPTY");
    }

    #[test]
    fn legacy_env_var_is_still_honored() {
        std::env::remove_var("PADDOCK_UNIT_TEST_LEGACY");
        std::env::remove_var("PADDOK_UNIT_TEST_LEGACY");
        std::env::set_var("PADDOK_UNIT_TEST_LEGACY", "legacy-value");
        assert_eq!(
            env_str(
                "PADDOCK_UNIT_TEST_LEGACY",
                Some("PADDOK_UNIT_TEST_LEGACY"),
                "default"
            ),
            "legacy-value"
        );
        // The canonical name wins when both are set.
        std::env::set_var("PADDOCK_UNIT_TEST_LEGACY", "canonical-value");
        assert_eq!(
            env_str(
                "PADDOCK_UNIT_TEST_LEGACY",
                Some("PADDOK_UNIT_TEST_LEGACY"),
                "default"
            ),
            "canonical-value"
        );
        std::env::remove_var("PADDOCK_UNIT_TEST_LEGACY");
        std::env::remove_var("PADDOK_UNIT_TEST_LEGACY");
    }

    #[test]
    fn models_env_var_parses_and_dedupes() {
        std::env::remove_var("PADDOCK_UNIT_TEST_MODELS");
        assert_eq!(
            env_models("PADDOCK_UNIT_TEST_MODELS", None),
            Vec::<String>::new()
        );

        std::env::set_var("PADDOCK_UNIT_TEST_MODELS", " a , b,a,, c ");
        assert_eq!(
            env_models("PADDOCK_UNIT_TEST_MODELS", None),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        std::env::remove_var("PADDOCK_UNIT_TEST_MODELS");
    }

    #[test]
    fn validation_accepts_default_only() {
        assert!(validate_backend_config(&base_config()).is_ok());
    }

    #[test]
    fn validation_accepts_named_backend() {
        let mut cfg = base_config();
        cfg.vllm_url = Some("http://127.0.0.1:8000".into());
        cfg.vllm_models = vec!["qwen-32b".into()];
        assert!(validate_backend_config(&cfg).is_ok());
    }

    #[test]
    fn validation_rejects_url_without_models() {
        let mut cfg = base_config();
        cfg.vllm_url = Some("http://127.0.0.1:8000".into());
        assert!(validate_backend_config(&cfg).is_err());
    }

    #[test]
    fn validation_rejects_models_without_url() {
        let mut cfg = base_config();
        cfg.cpp_models = vec!["llama3".into()];
        assert!(validate_backend_config(&cfg).is_err());
    }

    #[test]
    fn validation_rejects_overlapping_models() {
        let mut cfg = base_config();
        cfg.vllm_url = Some("http://127.0.0.1:8000".into());
        cfg.vllm_models = vec!["qwen-32b".into()];
        cfg.cpp_url = Some("http://127.0.0.1:8080".into());
        cfg.cpp_models = vec!["qwen-32b".into()];
        assert!(validate_backend_config(&cfg).is_err());
    }

    #[test]
    fn validation_rejects_non_http_urls() {
        let mut cfg = base_config();
        cfg.upstream_url = Some("127.0.0.1:11434".into());
        assert!(validate_backend_config(&cfg).is_err());

        let mut cfg = base_config();
        cfg.vllm_url = Some("vllm:8000".into());
        cfg.vllm_models = vec!["qwen-32b".into()];
        assert!(validate_backend_config(&cfg).is_err());
    }

    #[test]
    fn validation_rejects_no_backends_at_all() {
        let mut cfg = base_config();
        cfg.upstream_url = None;
        assert!(validate_backend_config(&cfg).is_err());
    }

    #[test]
    fn validation_accepts_ollama_only_deployment_without_named_backends() {
        let mut cfg = base_config();
        cfg.upstream_url = None;
        cfg.vllm_url = Some("http://127.0.0.1:8000".into());
        cfg.vllm_models = vec!["qwen-32b".into()];
        assert!(validate_backend_config(&cfg).is_ok());
    }

    #[test]
    fn dashboard_token_validation_rejects_untrimmed_or_short_tokens() {
        let mut cfg = base_config();
        cfg.dashboard_token = Some("short-token".into());
        assert!(validate_dashboard_token(&cfg).is_err());

        cfg.dashboard_token = Some("valid-token-123456\n".into());
        assert!(validate_dashboard_token(&cfg).is_err());

        cfg.dashboard_token = Some("valid-token-123456".into());
        assert!(validate_dashboard_token(&cfg).is_ok());
    }

    #[test]
    fn model_concurrency_overrides_parses_valid_entries() {
        assert!(parse_model_concurrency_overrides("").unwrap().is_empty());
        assert!(parse_model_concurrency_overrides(" , , ").unwrap().is_empty());

        let parsed = parse_model_concurrency_overrides(
            " llama3:8b = 4 , Qwen/Qwen2.5-32B-Instruct=2,,deepseek-r1:14b=1, ",
        )
        .unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed.get("llama3:8b"), Some(&4));
        assert_eq!(parsed.get("Qwen/Qwen2.5-32B-Instruct"), Some(&2));
        assert_eq!(parsed.get("deepseek-r1:14b"), Some(&1));
    }

    #[test]
    fn model_concurrency_overrides_rejects_invalid_entries() {
        assert!(parse_model_concurrency_overrides("llama3:8b").is_err());
        assert!(parse_model_concurrency_overrides("=2").is_err());
        assert!(parse_model_concurrency_overrides(" = 2").is_err());
        assert!(parse_model_concurrency_overrides("llama3:8b=0").is_err());
        assert!(parse_model_concurrency_overrides("llama3:8b=-1").is_err());
        assert!(parse_model_concurrency_overrides("llama3:8b=two").is_err());
        assert!(parse_model_concurrency_overrides("llama3:8b=2,llama3:8b=4").is_err());
    }
}
