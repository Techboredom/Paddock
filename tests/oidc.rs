//! Integration tests for the OIDC (Keycloak) dashboard authentication flow.
//!
//! Exercises the full flow against a mock in-process OIDC provider:
//! discovery + JWKS fetch, the login redirect, the authorize redirect, the
//! callback (state check, code exchange, ID token verification, session
//! minting), the dashboard guard and logout.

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

use paddock::build_router;
use paddock::config::{Config, OidcConfig};
use paddock::state::AppState;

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
struct MockIssuer {
    issuer: String,
}

/// Spawns the mock provider on a free loopback port. The provider serves:
/// - `GET /.well-known/openid-configuration` — discovery document
/// - `GET /.well-known/jwks.json` — the JWKS (RS256)
/// - `GET /authorize` — captures the nonce, redirects to the redirect_uri
///   with `code` + `state`
/// - `POST /token` — signs and returns an id_token with the captured nonce
/// - `GET /userinfo` — returns the mock user's groups
async fn start_mock_issuer(groups: Vec<String>) -> anyhow::Result<MockIssuer> {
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

fn test_config(issuer: &str, token: Option<&str>) -> Config {
    Config {
        listen: "127.0.0.1:0".into(),
        upstream_url: Some("http://127.0.0.1:1".into()),
        vllm_url: None,
        vllm_models: vec![],
        cpp_url: None,
        cpp_models: vec![],
        global_concurrency: 1,
        model_concurrency: 1,
        max_queue_per_model: 4,
        wait_timeout: Duration::from_secs(10),
        upstream_timeout: Duration::from_secs(10),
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
    }
}

async fn send_request(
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

fn string_get(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers.get(name)?.to_str().ok().map(|s| s.to_string())
}

fn set_cookie(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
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

fn query_param(url: &str, key: &str) -> Option<String> {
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
async fn browser_authorize(authorize_url: &str) -> anyhow::Result<(String, String)> {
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

// ─── Tests ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn oidc_login_redirects_to_provider_with_pending_cookie() {
    let mock = start_mock_issuer(vec![]).await.expect("start mock");
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)));
    let router = build_router(state);

    let (status, _, headers) = send_request(router, "GET", "/dashboard/auth/login", vec![]).await;

    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = string_get(&headers, "location").expect("has Location");
    assert!(
        location.starts_with(&format!("{}/authorize", mock.issuer)),
        "location {location} is not the mock authorize endpoint"
    );
    assert_eq!(
        query_param(&location, "client_id").as_deref(),
        Some("paddock-test")
    );
    assert_eq!(
        query_param(&location, "state").map(|s| s.len() > 10),
        Some(true)
    );
    assert!(query_param(&location, "code_challenge").is_some());
    assert_eq!(
        query_param(&location, "code_challenge_method").as_deref(),
        Some("S256")
    );
    assert_eq!(
        query_param(&location, "response_type").as_deref(),
        Some("code")
    );
    // scopes include openid + profile (auto-added) and email (configured)
    let scope = query_param(&location, "scope").unwrap_or_default();
    assert!(
        scope.contains("openid") && scope.contains("email"),
        "scope = {scope}"
    );

    // The pending cookie must be set (state + nonce + PKCE verifier), HttpOnly, and scoped to /dashboard.
    let pending = set_cookie(&headers, "paddock_oidc_pending").expect("pending cookie set");
    assert_eq!(
        pending.split(':').count(),
        3,
        "pending cookie should carry state:nonce:verifier"
    );
    let set_cookie_strs = headers
        .get_all(header::SET_COOKIE)
        .into_iter()
        .collect::<Vec<_>>();
    let pending_set = set_cookie_strs
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("paddock_oidc_pending="))
        .expect("pending cookie set");
    assert!(
        pending_set.contains("HttpOnly"),
        "pending cookie should be HttpOnly"
    );
    assert!(
        pending_set.contains("Path=/dashboard"),
        "pending cookie should be scoped to Path=/dashboard: {pending_set}"
    );
}

#[tokio::test]
async fn oidc_callback_rejects_state_mismatch() {
    let mock = start_mock_issuer(vec![]).await.expect("start mock");
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)));
    let router = build_router(state);

    // Get the pending cookie + state via the login flow.
    let (_, _, headers) =
        send_request(router.clone(), "GET", "/dashboard/auth/login", vec![]).await;
    let pending = set_cookie(&headers, "paddock_oidc_pending").expect("pending cookie set");

    // Attempt the callback with a *different* state.
    let (status, _, _) = send_request(
        router,
        "GET",
        "/dashboard/auth/callback?code=mock-authorization-code&state=definitely-wrong",
        vec![("cookie", format!("paddock_oidc_pending={pending}"))],
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn oidc_full_flow_mints_session_and_grants_dashboard_access() {
    let mock = start_mock_issuer(vec!["paddock-admin".to_string()])
        .await
        .expect("start mock");
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)));
    let router = build_router(state.clone());

    // 1. Login redirect.
    let (status, _, headers) =
        send_request(router.clone(), "GET", "/dashboard/auth/login", vec![]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let authorize_url = string_get(&headers, "location").expect("has Location");
    let pending = set_cookie(&headers, "paddock_oidc_pending").expect("pending cookie set");

    // 2. Emulate the browser at the mock's authorize endpoint.
    let (code, provider_state) = browser_authorize(&authorize_url)
        .await
        .expect("browser authorize");

    // 3. Callback — code + state from the provider, with the pending cookie.
    let (status, _, headers) = send_request(
        router.clone(),
        "GET",
        &format!("/dashboard/auth/callback?code={code}&state={provider_state}"),
        vec![("cookie", format!("paddock_oidc_pending={pending}"))],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = string_get(&headers, "location").expect("has Location");
    assert_eq!(location, "/dashboard");
    let session = set_cookie(&headers, "paddock_oidc_session").expect("session cookie set");

    // 4. The dashboard is accessible with the session cookie.
    let (status, _, _) = send_request(
        router.clone(),
        "GET",
        "/dashboard",
        vec![("cookie", format!("paddock_oidc_session={session}"))],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // The dashboard API is also accessible, and admin role can call DELETE.
    let (status, _, _) = send_request(
        router.clone(),
        "GET",
        "/dashboard/api/queues",
        vec![("cookie", format!("paddock_oidc_session={session}"))],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = send_request(
        router.clone(),
        "DELETE",
        "/dashboard/api/jobs/999",
        vec![("cookie", format!("paddock_oidc_session={session}"))],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Cross-site GET logout (Logout CSRF) is rejected.
    let (status, _, _) = send_request(
        router.clone(),
        "GET",
        "/dashboard/auth/logout",
        vec![
            ("cookie", format!("paddock_oidc_session={session}")),
            ("sec-fetch-site", "cross-site".to_string()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 5. Logout clears the session and the dashboard becomes inaccessible.
    let (status, _, headers) = send_request(
        router.clone(),
        "GET",
        "/dashboard/auth/logout",
        vec![("cookie", format!("paddock_oidc_session={session}"))],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cleared = set_cookie(&headers, "paddock_oidc_session");
    assert!(cleared.is_none() || cleared.unwrap().is_empty());

    let (status, _, _) = send_request(
        router.clone(),
        "GET",
        "/dashboard",
        vec![("cookie", format!("paddock_oidc_session={session}"))],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn oidc_viewer_role_cannot_cancel_jobs() {
    // User with no admin/operator group maps to `viewer`.
    let mock = start_mock_issuer(vec![]).await.expect("start mock");
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)));
    let router = build_router(state.clone());

    let (_, _, headers) =
        send_request(router.clone(), "GET", "/dashboard/auth/login", vec![]).await;
    let authorize_url = string_get(&headers, "location").expect("has Location");
    let pending = set_cookie(&headers, "paddock_oidc_pending").expect("pending cookie set");
    let (code, provider_state) = browser_authorize(&authorize_url)
        .await
        .expect("browser authorize");
    let (_, _, headers) = send_request(
        router.clone(),
        "GET",
        &format!("/dashboard/auth/callback?code={code}&state={provider_state}"),
        vec![("cookie", format!("paddock_oidc_pending={pending}"))],
    )
    .await;
    let session = set_cookie(&headers, "paddock_oidc_session").expect("session cookie set");

    // Viewer can read queues.
    let (status, _, _) = send_request(
        router.clone(),
        "GET",
        "/dashboard/api/queues",
        vec![("cookie", format!("paddock_oidc_session={session}"))],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Viewer is forbidden from cancelling jobs.
    let (status, body, _) = send_request(
        router,
        "DELETE",
        "/dashboard/api/jobs/1",
        vec![("cookie", format!("paddock_oidc_session={session}"))],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer must be 403: {body}");
}

#[tokio::test]
async fn oidc_callback_rejects_provider_error() {
    let mock = start_mock_issuer(vec![]).await.expect("start mock");
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)));
    let router = build_router(state);

    let (_, _, headers) =
        send_request(router.clone(), "GET", "/dashboard/auth/login", vec![]).await;
    let pending = set_cookie(&headers, "paddock_oidc_pending").expect("pending cookie set");

    // The provider redirects back with an error instead of a code.
    let (status, _, _) = send_request(
        router,
        "GET",
        "/dashboard/auth/callback?error=access_denied&state=whatever",
        vec![("cookie", format!("paddock_oidc_pending={pending}"))],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn shared_token_still_grants_access_as_break_glass() {
    // OIDC enabled but the user has only the shared token — the break-glass path.
    let mock = start_mock_issuer(vec![]).await.expect("start mock");
    let state = Arc::new(AppState::new(test_config(
        &mock.issuer,
        Some("break-glass-token"),
    )));
    let router = build_router(state);

    let (status, _, _) = send_request(
        router,
        "GET",
        "/dashboard",
        vec![("authorization", "Bearer break-glass-token".to_string())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn dashboard_rejects_request_with_no_credentials_when_oidc_enabled() {
    let mock = start_mock_issuer(vec![]).await.expect("start mock");
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)));
    let router = build_router(state);

    // API requests get a 401; browsers get a redirect to the OIDC login.
    let (status, _, _) = send_request(router.clone(), "GET", "/dashboard/api/queues", vec![]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, headers) = send_request(router, "GET", "/dashboard", vec![]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = string_get(&headers, "location").expect("has Location");
    assert_eq!(location, "/dashboard/auth/login");
}
