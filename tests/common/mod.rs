//! Shared OIDC mock provider + helpers for integration tests.
//! Extracted from tests/oidc.rs so the RBAC suite can reuse it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use axum::Router;

use paddock::config::{Config, OidcConfig};

use openidconnect::core::{
    CoreGenderClaim, CoreIdToken, CoreJwsSigningAlgorithm, CoreRsaPrivateSigningKey,
};
use openidconnect::{
    Audience, EmptyAdditionalClaims, EndUserEmail, IssuerUrl, Nonce, StandardClaims,
    SubjectIdentifier,
};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{Duration as ChronoDuration, Utc};
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::pkcs8::LineEnding;
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use tower::util::ServiceExt;

// ─── Mock OIDC provider ────────────────────────────────────────────────

/// Shared state of the mock provider (across handlers and the test).
struct MockState {
    issuer: String,
    client_id: String,
    private_key_pem: String,
    jwks_json: String,
    /// Roles configured for the mock user (returned by the userinfo endpoint).
    groups: Vec<String>,
    /// The nonce captured when the mock's authorize endpoint is called.
    authorize_nonce: Mutex<Option<String>>,
}

/// A throwaway OIDC provider backed by a real RSA key pair.
pub struct MockIssuer {
    pub issuer: String,
}

/// Spawns the mock provider on a free loopback port. The provider serves:
/// - `GET /.well-known/openid-configuration` — discovery document
/// - `GET /.well-known/jwks.json` — the JWKS (RS256)
/// - `GET /authorize` — captures the nonce, redirects to the redirect_uri
///   with `code` + `state`
/// - `POST /token` — signs and returns an id_token with the captured nonce
/// - `GET /userinfo` — returns the mock user's groups
pub async fn start_mock_issuer(groups: Vec<String>) -> anyhow::Result<MockIssuer> {
    let mut rng = rand::thread_rng();
    let private_key = RsaPrivateKey::new(&mut rng, 2048).context("RSA key generation")?;
    let public_key = RsaPublicKey::from(&private_key);

    let private_key_pem = private_key
        .to_pkcs1_pem(LineEnding::LF)
        .map_err(|e| anyhow::anyhow!("failed to encode RSA private key: {e}"))?
        .to_string();

    // n/e as base64url — the shape the JWKS endpoint serves.
    let n = URL_SAFE_NO_PAD.encode(private_key.n().to_bytes_be());
    let e = URL_SAFE_NO_PAD.encode(public_key.e().to_bytes_be());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let issuer = format!("http://{}", listener.local_addr()?);

    let jwks_json = serde_json::json!({
        "keys": [{
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "kid": "test-key",
            "n": n,
            "e": e,
        }]
    })
    .to_string();

    let state = Arc::new(MockState {
        issuer: issuer.clone(),
        client_id: "paddock-test".to_string(),
        private_key_pem,
        jwks_json,
        groups: groups.clone(),
        authorize_nonce: Mutex::new(None),
    });

    let app = Router::new()
        .route("/.well-known/openid-configuration", get(mock_discovery))
        .route("/.well-known/jwks.json", get(mock_jwks))
        .route("/authorize", get(mock_authorize))
        .route("/token", post(mock_token))
        .route("/userinfo", get(mock_userinfo))
        .with_state(state.clone());

    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("mock provider serves");
    });

    Ok(MockIssuer { issuer })
}

async fn mock_discovery(State(state): State<Arc<MockState>>) -> Response {
    let body = serde_json::json!({
        "issuer": state.issuer,
        "authorization_endpoint": format!("{}/authorize", state.issuer),
        "token_endpoint": format!("{}/token", state.issuer),
        "jwks_uri": format!("{}/.well-known/jwks.json", state.issuer),
        "userinfo_endpoint": format!("{}/userinfo", state.issuer),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
        "scopes_supported": ["openid", "profile", "email"],
        "token_endpoint_auth_methods_supported": ["none"],
    });
    Json(body).into_response()
}

async fn mock_jwks(State(state): State<Arc<MockState>>) -> Response {
    let body: serde_json::Value = serde_json::from_str(&state.jwks_json).expect("valid JWKS JSON");
    Json(body).into_response()
}

#[derive(serde::Deserialize)]
struct AuthorizeQuery {
    redirect_uri: String,
    state: String,
    nonce: Option<String>,
}

async fn mock_authorize(
    State(state): State<Arc<MockState>>,
    axum::extract::Query(query): axum::extract::Query<AuthorizeQuery>,
) -> Response {
    // Capture the nonce for the token handler.
    *state.authorize_nonce.lock().unwrap() = query.nonce.clone();
    // Redirect back to the client with a code + the state (like a real provider).
    let location = format!(
        "{}?code=mock-authorization-code&state={}",
        query.redirect_uri, query.state
    );
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header("location", location)
        .body(Body::empty())
        .expect("redirect response")
}

async fn mock_token(State(state): State<Arc<MockState>>, body: String) -> Response {
    // The request body is form-urlencoded; we don't need to parse it.
    let _ = body;

    let nonce = state.authorize_nonce.lock().unwrap().clone();

    // Sign a real RS256 id_token with the captured nonce.
    let now = Utc::now();
    let standard_claims = StandardClaims::new(SubjectIdentifier::new("mock-user-123".to_string()))
        .set_email(Some(EndUserEmail::new("mock@example.com".to_string())));
    let claims = openidconnect::IdTokenClaims::<EmptyAdditionalClaims, CoreGenderClaim>::new(
        IssuerUrl::new(state.issuer.clone()).expect("valid issuer"),
        vec![Audience::new(state.client_id.clone())],
        now + ChronoDuration::hours(1),
        now,
        standard_claims,
        EmptyAdditionalClaims {},
    )
    .set_nonce(nonce.as_ref().map(|n| Nonce::new(n.clone())));

    let signing_key = CoreRsaPrivateSigningKey::from_pem(&state.private_key_pem, None)
        .expect("parse RSA private key");
    let id_token = CoreIdToken::new(
        claims,
        &signing_key,
        CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
        None,
        None,
    )
    .expect("sign id_token");

    let body = serde_json::json!({
        "access_token": "mock-access-token",
        "token_type": "Bearer",
        "id_token": id_token.to_string(),
        "expires_in": 3600,
    });
    Json(body).into_response()
}

async fn mock_userinfo(State(state): State<Arc<MockState>>) -> Response {
    let body = serde_json::json!({
        "sub": "mock-user-123",
        "email": "mock@example.com",
        "name": "Mock User",
        "preferred_username": "mock-user",
        "groups": state.groups,
    });
    Json(body).into_response()
}

// ─── The dashboard under test ──────────────────────────────────────────

pub fn test_config(issuer: &str, token: Option<&str>) -> Config {
    Config {
        listen: "127.0.0.1:0".into(),
        upstream_url: Some("http://127.0.0.1:1".into()),
        vllm_url: None,
        vllm_models: vec![],
        cpp_url: None,
        cpp_models: vec![],
        global_concurrency: 1,
        model_concurrency: 1,
        ollama_concurrency: None,
        vllm_concurrency: None,
        cpp_concurrency: None,
        model_concurrency_overrides: std::collections::HashMap::new(),
        concurrency_file: None,
        max_queue_per_model: 4,
        wait_timeout: Duration::from_secs(10),
        upstream_timeout: Duration::from_secs(10),
        upstream_max_duration: None,
        allow_admin_passthrough: false,
        require_inference_auth: false,
        dashboard_token: token.map(|t| t.to_string()),
        oidc: Some(OidcConfig {
            issuer_url: issuer.to_string(),
            client_id: "paddock-test".to_string(),
            client_secret: None,
            redirect_uri: "http://127.0.0.1:3000/dashboard/auth/callback".to_string(),
            admin_group: "paddock-admin".to_string(),
            operator_group: "paddock-operator".to_string(),
            scopes: vec![
                "openid".to_string(),
                "profile".to_string(),
                "email".to_string(),
            ],
            session_ttl_secs: 3600,
        }),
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

pub async fn send_request(
    app: Router,
    method: &str,
    path: &str,
    headers: Vec<(&str, String)>,
) -> (StatusCode, String, axum::http::HeaderMap) {
    let mut builder = Request::builder().method(method).uri(path);
    for (key, value) in headers {
        builder = builder.header(key, value);
    }
    let request = builder.body(Body::default()).expect("valid request");
    let response = app.oneshot(request).await.expect("request succeeds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body reads");
    (status, String::from_utf8_lossy(&bytes).to_string(), headers)
}

pub fn string_get(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers.get(name)?.to_str().ok().map(|s| s.to_string())
}

pub fn set_cookie(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    let headers = headers
        .get_all(header::SET_COOKIE)
        .into_iter()
        .collect::<Vec<_>>();
    for value in headers {
        let value = value.to_str().ok()?;
        if let Some(rest) = value
            .strip_prefix(&format!("{name}="))
            .or(value.split_once(&format!("{name}=")).map(|(_, r)| r))
        {
            // strip the cookie attributes (everything after the first ';')
            return Some(rest.split(';').next().unwrap_or("").to_string());
        }
    }
    None
}

pub fn query_param(url: &str, key: &str) -> Option<String> {
    let parsed = url::Url::parse(url).expect("valid URL");
    for (k, v) in parsed.query_pairs() {
        if k == key {
            return Some(v.into_owned());
        }
    }
    None
}

/// Emulates the browser navigation to the mock's authorize endpoint, then
/// returns the callback location (code + state) the provider would redirect to.
pub async fn browser_authorize(authorize_url: &str) -> anyhow::Result<(String, String)> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let response = client.get(authorize_url).send().await?;
    let location = response
        .headers()
        .get("location")
        .context("mock authorize response has no Location")?
        .to_str()
        .context("Location header is not valid UTF-8")?
        .to_string();
    let code = query_param(&location, "code").context("callback location has no code")?;
    let state = query_param(&location, "state").context("callback location has no state")?;
    Ok((code, state))
}
