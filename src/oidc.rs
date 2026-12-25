//! OIDC (Keycloak) authentication for the dashboard.
//!
//! Enabled by setting `PADDOCK_OIDC_ISSUER_URL` (plus `_CLIENT_ID` and
//! `_REDIRECT_URI`). The dashboard then uses authorization-code flow with
//! PKCE: unauthenticated browsers are redirected through the provider's
//! authorize endpoint (`/dashboard/auth/login`), the callback
//! (`/dashboard/auth/callback`) exchanges the code for tokens, verifies the
//! ID token, and mints an in-memory session cookie.
//!
//! The shared dashboard token (`PADDOCK_DASHBOARD_TOKEN`) remains as a
//! break-glass admin fallback: it always works, even while the provider is
//! unreachable. Roles come from Keycloak groups (admin/operator; everyone
//! else is a viewer), read from the userinfo response.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use openidconnect::core::{CoreClient, CoreGenderClaim, CoreProviderMetadata, CoreResponseType};
use openidconnect::{
    AdditionalClaims, AuthenticationFlow, AuthorizationCode, ClientId, ClientSecret, CsrfToken,
    EndpointMaybeSet, EndpointNotSet, EndpointSet, IssuerUrl, Nonce, OAuth2TokenResponse,
    PkceCodeChallenge, RedirectUrl, Scope, TokenResponse,
};

use crate::auth::{constant_time_eq, should_use_secure_cookie, token_cookie_clear};
use crate::config::OidcConfig;
use crate::state::AppState;

/// Cookie holding the OIDC session id (random, opaque, in-memory).
pub(crate) const SESSION_COOKIE: &str = "paddock_oidc_session";
/// Short-lived, short-TTL cookie carrying the CSRF state, nonce and PKCE
/// verifier between the login redirect and the callback.
pub(crate) const PENDING_COOKIE: &str = "paddock_oidc_pending";

/// Cookie lifetime for the pending cookie (state + nonce + PKCE verifier):
/// a few minutes is plenty to move through the provider's authorize page.
const PENDING_COOKIE_MAX_AGE: u64 = 10 * 60;

/// Maximum number of concurrent in-memory OIDC sessions before the oldest
/// expiring session is evicted.
const MAX_SESSIONS: usize = 1024;

/// How long the discovery document is cached before we re-fetch it (JWKS
/// rotation, issuer configuration changes).
const DISCOVERY_TTL: Duration = Duration::from_secs(5 * 60);

/// `CoreClient<...>` with the endpoints discovered from the provider's
/// discovery document (the auth endpoint is always set; token and userinfo
/// may be absent at runtime).
type OidcClient = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

/// Additional claims read from the userinfo response (Keycloak groups).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct PaddockClaims {
    #[serde(default)]
    groups: Option<Vec<String>>,
}
impl AdditionalClaims for PaddockClaims {}

/// How the session was minted. Both paths share one in-memory store; the
/// flag exists for audit logging (who/by-whom), not for gating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionVia {
    /// OIDC authorization-code flow.
    Oidc,
    /// Local password login (local mode).
    LocalPassword,
}

impl SessionVia {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionVia::Oidc => "oidc",
            SessionVia::LocalPassword => "local_password",
        }
    }
}

/// A single in-memory session (browser cookie).
#[derive(Clone, Debug)]
pub(crate) struct Session {
    pub subject: String,
    #[allow(dead_code)] // exposed for audit logging once per-user tracking lands
    pub email: Option<String>,
    #[allow(dead_code)] // not surfaced yet
    pub name: Option<String>,
    /// `admin`, `operator` or `viewer`.
    pub role: String,
    pub expires_at: Instant,
    pub via: SessionVia,
}

/// In-memory session store. Sessions die on restart; this is a deliberate
/// choice for a single-node ops tool. Bounded to [`MAX_SESSIONS`].
#[derive(Default)]
pub(crate) struct SessionStore {
    map: Mutex<HashMap<String, Session>>,
}

impl SessionStore {
    pub(crate) fn mint(&self, session: Session) -> String {
        let id = random_token();
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        map.retain(|_, existing| existing.expires_at > now);
        while map.len() >= MAX_SESSIONS {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, s)| s.expires_at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            } else {
                break;
            }
        }
        map.insert(id.clone(), session);
        id
    }

    pub(crate) fn get(&self, id: &str) -> Option<Session> {
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let session = map.get(id)?;
        if session.expires_at <= Instant::now() {
            map.remove(id);
            return None;
        }
        Some(session.clone())
    }

    pub(crate) fn delete(&self, id: &str) {
        self.map
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(id);
    }

    /// Removes expired sessions (called opportunistically, e.g. at login).
    pub(crate) fn prune(&self) {
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, session| session.expires_at > Instant::now());
    }

    /// Removes every session minted by `subject` (e.g. after the user is
    /// removed from the local users file). Returns the number removed.
    pub(crate) fn delete_by_subject(&self, subject: &str) -> usize {
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = map.len();
        map.retain(|_, session| session.subject != subject);
        before - map.len()
    }

    /// Updates the role on every active session minted for `subject` so role
    /// changes (especially downgrades) take effect immediately rather than
    /// waiting for session TTL expiry. Returns the number updated.
    pub(crate) fn update_role_by_subject(&self, subject: &str, new_role: &str) -> usize {
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut count = 0;
        for session in map.values_mut() {
            if session.subject == subject {
                session.role = new_role.to_string();
                count += 1;
            }
        }
        count
    }

    /// Live count of sessions minted by `subject`.
    pub(crate) fn active_count_for(&self, subject: &str) -> usize {
        let map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        map.values()
            .filter(|s| s.subject == subject && s.expires_at > now)
            .count()
    }

    /// Every unexpired session, oldest-expiring first. Used by the OIDC-mode
    /// read-only sessions view in the users API.
    pub(crate) fn list_active(&self) -> Vec<Session> {
        let map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let mut sessions: Vec<Session> = map
            .values()
            .filter(|s| s.expires_at > now)
            .cloned()
            .collect();
        sessions.sort_by(|a, b| a.subject.cmp(&b.subject));
        sessions
    }
}

/// The OIDC runtime: the configured client, a reusable timeout-bounded HTTP
/// client, and a short-TTL cache of the discovery document (JWKS fetch is two
/// round-trips).
pub(crate) struct OidcRuntime {
    pub config: OidcConfig,
    http_client: reqwest::Client,
    cache: Mutex<Option<(CoreProviderMetadata, Instant)>>,
}

impl OidcRuntime {
    pub(crate) fn new(config: OidcConfig) -> Self {
        let http_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("OIDC HTTP client builds with valid static config");
        Self {
            config,
            http_client,
            cache: Mutex::new(None),
        }
    }

    pub(crate) fn http_client(&self) -> &reqwest::Client {
        &self.http_client
    }

    /// Fetches (or returns the cached) discovery document.
    async fn metadata(&self) -> Result<CoreProviderMetadata> {
        // Take a short-lived look at the cache, then release the lock (a
        // std MutexGuard is !Send, so it must not cross the await below).
        let cached = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            cache
                .as_ref()
                .filter(|(_, at)| at.elapsed() < DISCOVERY_TTL)
                .map(|(meta, _)| meta.clone())
        };
        if let Some(meta) = cached {
            return Ok(meta);
        }
        let issuer_url = IssuerUrl::new(self.config.issuer_url.clone())
            .map_err(|e| anyhow::anyhow!("invalid PADDOCK_OIDC_ISSUER_URL: {e}"))?;
        let metadata = CoreProviderMetadata::discover_async(issuer_url, &self.http_client)
            .await
            .map_err(|e| anyhow::anyhow!("OIDC discovery failed: {e}"))?;
        {
            let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            *cache = Some((metadata.clone(), Instant::now()));
        }
        Ok(metadata)
    }

    /// Builds the OIDC client (from a cached discovery document).
    pub(crate) async fn client(&self) -> Result<OidcClient> {
        let metadata = self.metadata().await?;
        let client_id = ClientId::new(self.config.client_id.clone());
        let client_secret = self
            .config
            .client_secret
            .as_ref()
            .map(|s| ClientSecret::new(s.clone()));
        let redirect_uri = RedirectUrl::new(self.config.redirect_uri.clone())
            .map_err(|e| anyhow::anyhow!("invalid PADDOCK_OIDC_REDIRECT_URI: {e}"))?;
        Ok(
            CoreClient::from_provider_metadata(metadata, client_id, client_secret)
                .set_redirect_uri(redirect_uri),
        )
    }
}

pub(crate) fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    for pair in cookie.split(';') {
        if let Some((key, value)) = pair.trim().split_once('=') {
            if key == name {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn random_token() -> String {
    CsrfToken::new_random().secret().to_string()
}

/// Picks the role for a user by group membership. Highest privilege wins.
pub(crate) fn role_for_groups(groups: &[String], config: &OidcConfig) -> &'static str {
    if groups.iter().any(|g| g == &config.admin_group) {
        return "admin";
    }
    if groups.iter().any(|g| g == &config.operator_group) {
        return "operator";
    }
    "viewer"
}

/// Short-lived cookie carrying the state, nonce and PKCE verifier.
fn pending_cookie_value(state: &str, nonce: &str, pkce_verifier: &str) -> String {
    // All three components are base64url (no ';' / space / '='), so ':' is a
    // safe separator — and ';' must never appear inside a cookie value.
    format!("{state}:{nonce}:{pkce_verifier}")
}

fn pending_cookie_header(value: &str, secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "{PENDING_COOKIE}={value}; Max-Age={PENDING_COOKIE_MAX_AGE}; HttpOnly; Path=/dashboard; SameSite=Lax{secure_attr}"
    )
}

fn parse_pending_cookie(value: &str) -> Option<(String, String, String)> {
    let mut parts = value.splitn(3, ':');
    let state = parts.next()?.to_string();
    let nonce = parts.next()?.to_string();
    let pkce_verifier = parts.next()?.to_string();
    if state.is_empty() || nonce.is_empty() || pkce_verifier.is_empty() {
        return None;
    }
    Some((state, nonce, pkce_verifier))
}

/// `GET /dashboard/auth/login` — redirects the browser to the provider's
/// authorize endpoint.
pub(crate) async fn oidc_login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    client: crate::ratelimit::ClientAddr,
) -> Response {
    let Some(runtime) = &state.oidc_runtime else {
        return not_found();
    };
    // Request cap (storm protection for the OIDC entry point).
    let key = crate::ratelimit::oidc_key(client.0);
    if let Some(retry_after) = state.ratelimit.acquire_request(&key, std::time::Instant::now()) {
        return Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header(header::RETRY_AFTER, retry_after.to_string())
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(Body::from("Too many requests. Please retry later."))
            .expect("rate-limited response");
    }
    let client = match runtime.client().await {
        Ok(client) => client,
        Err(err) => {
            tracing::error!(%err, "OIDC provider unavailable");
            return service_unavailable_response();
        }
    };

    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

    let mut builder = client.authorize_url(
        AuthenticationFlow::<CoreResponseType>::AuthorizationCode,
        CsrfToken::new_random,
        Nonce::new_random,
    );
    for scope in &runtime.config.scopes {
        if scope != "openid" {
            builder = builder.add_scope(Scope::new(scope.clone()));
        }
    }
    let (authorize_url, csrf_state, nonce) = builder.set_pkce_challenge(pkce_challenge).url();

    let secure = should_use_secure_cookie(&state, &headers);
    let cookie = pending_cookie_header(
        &pending_cookie_value(csrf_state.secret(), nonce.secret(), pkce_verifier.secret()),
        secure,
    );

    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, authorize_url.to_string())
        .header(header::SET_COOKIE, cookie)
        .body(Body::empty())
        .expect("login redirect response")
}

/// `GET /dashboard/auth/callback` — verifies the state/nonce, exchanges the
/// code, validates the ID token and mints a session.
pub(crate) async fn oidc_callback(
    State(state): State<Arc<AppState>>,
    Query(query): Query<CallbackQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(runtime) = &state.oidc_runtime else {
        return not_found();
    };

    // Verify the pending cookie (state + nonce) before anything else.
    let pending = read_cookie(&headers, PENDING_COOKIE);
    let Some(pending) = pending else {
        return login_error_response("Missing or expired OIDC pending cookie.");
    };
    let Some((pending_state, pending_nonce, pkce_verifier)) = parse_pending_cookie(&pending) else {
        return login_error_response("Malformed OIDC pending cookie.");
    };

    // The provider may also report an error on the callback (e.g. access
    // denied by the user).
    if let Some(query_state) = query.state {
        if !constant_time_eq(&query_state, &pending_state) {
            return login_error_response("State mismatch; login aborted.");
        }
    } else {
        return login_error_response("Missing state in callback request.");
    }

    if let Some(error) = query.error {
        tracing::warn!(error = %error, "OIDC provider returned an error");
        return login_error_response("OIDC provider returned an error.");
    }

    let Some(code) = query.code else {
        return login_error_response("Missing code in callback request.");
    };

    let client = match runtime.client().await {
        Ok(client) => client,
        Err(err) => {
            tracing::error!(%err, "OIDC provider unavailable");
            return service_unavailable_response();
        }
    };

    let http_client = runtime.http_client();

    let token_response = match client.exchange_code(AuthorizationCode::new(code)) {
        Ok(builder) => {
            let verifier = openidconnect::PkceCodeVerifier::new(pkce_verifier);
            match builder
                .set_pkce_verifier(verifier)
                .request_async(http_client)
                .await
            {
                Ok(response) => response,
                Err(err) => {
                    tracing::error!(%err, "OIDC token exchange failed");
                    return login_error_response("OIDC token exchange failed.");
                }
            }
        }
        Err(err) => {
            tracing::error!(%err, "OIDC client not configured");
            return login_error_response("OIDC client not configured.");
        }
    };

    let id_token = match token_response.id_token() {
        Some(id_token) => id_token,
        None => return login_error_response("OIDC provider did not return an ID token."),
    };
    let id_token_verifier = client.id_token_verifier();
    let nonce = Nonce::new(pending_nonce);
    let claims = match id_token.claims(&id_token_verifier, &nonce) {
        Ok(claims) => claims,
        Err(err) => {
            tracing::error!(%err, "OIDC ID token verification failed");
            return login_error_response("OIDC ID token failed verification.");
        }
    };

    let subject = claims.subject().as_str().to_string();
    let email = claims.email().map(|email| email.as_str().to_string());
    let name = claims
        .name()
        .and_then(|name| name.get(None))
        .map(|name| name.as_str().to_string());

    // Role mapping: groups from the userinfo endpoint (Keycloak emits them
    // via a Group Membership protocol mapper). Anything missing defaults to
    // viewer — the safest role.
    let groups = match client.user_info(token_response.access_token().to_owned(), None) {
        Ok(builder) => match builder
            .request_async::<PaddockClaims, _, CoreGenderClaim>(http_client)
            .await
        {
            Ok(userinfo) => userinfo
                .additional_claims()
                .groups
                .clone()
                .unwrap_or_default(),
            Err(err) => {
                tracing::warn!(%err, "OIDC userinfo request failed; defaulting to viewer");
                Vec::new()
            }
        },
        Err(err) => {
            tracing::warn!(%err, "OIDC userinfo unavailable; defaulting to viewer");
            Vec::new()
        }
    };
    let role = role_for_groups(&groups, &runtime.config).to_string();

    // Session cookie.
    state.sessions.prune();
    let session = Session {
        subject: subject.clone(),
        email: email.clone(),
        name: name.clone(),
        role: role.clone(),
        expires_at: Instant::now() + Duration::from_secs(runtime.config.session_ttl_secs),
        via: SessionVia::Oidc,
    };
    let session_id = state.sessions.mint(session);

    tracing::info!(
        subject = %subject,
        email = ?email,
        role = %role,
        "OIDC login succeeded"
    );
    state.audit_async("oidc_login", &[("subject", &subject), ("role", &role)]).await;

    let secure = should_use_secure_cookie(&state, &headers);
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, "/dashboard")
        .header(
            header::SET_COOKIE,
            session_cookie(&session_id, runtime.config.session_ttl_secs, secure),
        )
        .header(header::SET_COOKIE, pending_cookie_clear(secure))
        .body(Body::empty())
        .expect("login success response")
}

/// `GET` / `POST /dashboard/auth/logout` — drops the session and clears all
/// dashboard authentication cookies.
pub(crate) async fn oidc_logout(
    State(state): State<Arc<AppState>>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    // Reject cross-site GET navigation (Logout CSRF protection).
    if method == Method::GET {
        let is_cross_site = headers
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|site| site.eq_ignore_ascii_case("cross-site"));
        if is_cross_site {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({
                    "error": "cross-site GET logout rejected; use POST or same-origin navigation",
                })),
            )
                .into_response();
        }
    }

    if let Some(id) = read_cookie(&headers, SESSION_COOKIE) {
        state.sessions.delete(&id);
    }
    let secure = should_use_secure_cookie(&state, &headers);
    // In OIDC mode, redirecting straight to `/dashboard/auth/login` would
    // silently re-authenticate an active IdP session; land on a signed-out
    // confirmation page instead.
    let login_location = if state.oidc_runtime.is_some() {
        crate::auth::LOGGED_OUT_PATH
    } else {
        crate::auth::LOGIN_PATH
    };
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, login_location)
        .header(header::SET_COOKIE, session_cookie_clear(secure))
        .header(header::SET_COOKIE, pending_cookie_clear(secure))
        .header(header::SET_COOKIE, token_cookie_clear(secure))
        .body(Body::empty())
        .expect("logout response")
}

/// Extracts the current OIDC session from a request, if valid.
pub(crate) fn session_for_request(
    state: &AppState,
    headers: &HeaderMap,
) -> Option<(String, Session)> {
    let id = read_cookie(headers, SESSION_COOKIE)?;
    let session = state.sessions.get(&id)?;
    Some((id, session))
}

fn session_cookie(session_id: &str, max_age: u64, secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE}={session_id}; HttpOnly; Path=/; SameSite=Lax; Max-Age={max_age}{secure_attr}"
    )
}

fn session_cookie_clear(secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    format!("{SESSION_COOKIE}=; HttpOnly; Path=/; SameSite=Lax; Max-Age=0{secure_attr}")
}

fn pending_cookie_clear(secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    format!("{PENDING_COOKIE}=; HttpOnly; Path=/dashboard; SameSite=Lax; Max-Age=0{secure_attr}")
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

fn service_unavailable_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(serde_json::json!({
            "error": "OIDC provider is unavailable; use the break-glass dashboard token",
        })),
    )
        .into_response()
}

fn login_error_response(message: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({ "error": message })),
    )
        .into_response()
}

#[derive(Deserialize)]
pub(crate) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

impl std::fmt::Debug for OidcRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcRuntime")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}
