//! Dashboard authentication and role-based access control.
//!
//! The dashboard and its JSON API are ops surfaces. There are two ways in:
//!
//! - **OIDC (Keycloak)** when `PADDOCK_OIDC_ISSUER_URL` is set — the
//!   browser goes through an authorization-code + PKCE flow and later
//!   presents an in-memory session cookie. API clients use
//!   `Authorization: Bearer <token>`, where `<token>` is the shared token.
//! - **Shared token** (`PADDOCK_DASHBOARD_TOKEN`) — a break-glass admin
//!   fallback that always works, even when the OIDC provider is unreachable.
//!
//! When neither is configured, the dashboard is unauthenticated (the default).
//!
//! The login page, the OIDC login/callback/logout endpoints are public;
//! everything else under `/dashboard` requires authentication. Mutating API
//! endpoints (`DELETE /dashboard/api/jobs/{id}`) additionally require at least
//! the `operator` role (`operator` or `admin`).

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use std::time::Instant;

use crate::ratelimit::{self, ClientAddr};
use crate::state::AppState;

/// Name of the cookie that carries the dashboard token for browsers.
pub(crate) const COOKIE_NAME: &str = "paddock_dashboard_token";
/// Cookie lifetime for the break-glass dashboard token cookie (8 hours).
const TOKEN_COOKIE_MAX_AGE: u64 = 8 * 60 * 60;
/// The public token login page.
pub(crate) const LOGIN_PATH: &str = "/dashboard/login";
/// The public one-time setup page (local mode only, bootstrap).
pub(crate) const SETUP_PATH: &str = "/dashboard/setup";
/// Public signed-out confirmation page (prevents OIDC auto-relogin loop).
pub(crate) const LOGGED_OUT_PATH: &str = "/dashboard/logged-out";

/// The cookie used for server-minted sessions. Shared between OIDC and local password logins.
use crate::oidc::SESSION_COOKIE;
/// Public paths: the login page, the setup page, signed-out page, and OIDC flow paths.
/// These are what the auth middleware lets through unauthenticated.
pub(crate) const PUBLIC_PATHS: [&str; 6] = [
    LOGIN_PATH,
    SETUP_PATH,
    LOGGED_OUT_PATH,
    "/dashboard/auth/login",
    "/dashboard/auth/callback",
    "/dashboard/auth/logout",
];

/// Mints a session for a local-mode user and returns its opaque id.
/// The caller sets the cookie.
pub(crate) fn mint_session(
    state: &AppState,
    subject: &str,
    email: Option<&str>,
    role: &str,
) -> String {
    let session = crate::oidc::Session {
        subject: subject.to_string(),
        email: email.map(|s| s.to_string()),
        name: None,
        role: role.to_string(),
        expires_at: std::time::Instant::now() + std::time::Duration::from_secs(state.local_session_ttl_secs),
        via: crate::oidc::SessionVia::LocalPassword,
    };
    state.sessions.mint(session)
}

/// A small 404 response.
fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

/// Dashboard authorization role. Ordering is privilege: Viewer < Operator < Admin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Role {
    Viewer,
    Operator,
    Admin,
}

impl Role {
    pub(crate) fn from_str(role: &str) -> Self {
        match role {
            "admin" => Self::Admin,
            "operator" => Self::Operator,
            _ => Self::Viewer,
        }
    }

    pub(crate) fn can_mutate(self) -> bool {
        matches!(self, Self::Operator | Self::Admin)
    }

    fn name(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Operator => "operator",
            Role::Admin => "admin",
        }
    }
}

/// The role a dashboard route requires, by path and method. Anything not
/// listed here is Admin (default-deny); an unmatched route is not a 404
/// bug, it is an unresolvable capability.
///
/// Public paths (login, setup, OIDC callback) never reach this table — the
/// middleware lets them through first. The users/keys rows are enforced
/// here as well as in the handlers (belt and suspenders).
fn required_role(path: &str, method: &Method) -> Role {
    // HTML shell — any authenticated user.
    if path == "/dashboard" {
        return Role::Viewer;
    }
    // Read-only scalars, session introspection, self password change, and backend health — viewer+.
    if path == "/dashboard/api/queues"
        || path == "/dashboard/api/jobs"
        || path == "/dashboard/api/usage"
        || path == "/dashboard/api/me"
        || path == "/dashboard/api/me/password"
        || path == "/dashboard/api/backends"
        || path == "/dashboard/api/concurrency"
    {
        return Role::Viewer;
    }
    // Per-model concurrency overrides — operator+ to mutate, viewer+ to inspect.
    if path == "/dashboard/api/concurrency/overrides" {
        return if matches!(*method, Method::PUT | Method::DELETE) {
            Role::Operator
        } else {
            Role::Viewer
        };
    }
    // Admin-only read.
    if path == "/dashboard/api/usage/users" {
        return Role::Admin;
    }
    // Users API — admin-only in every mode (local management; OIDC read-only sessions).
    if path == "/dashboard/api/users" || path.starts_with("/dashboard/api/users/") {
        return Role::Admin;
    }
    if path.starts_with("/dashboard/api/admin/") {
        return Role::Admin;
    }
    // API keys — any authenticated session; ownership enforced in the handler.
    if path == "/dashboard/api/keys" || path.starts_with("/dashboard/api/keys/") {
        return Role::Viewer;
    }
    // Job cancellation — operator+.
    if path.starts_with("/dashboard/api/jobs/") {
        return if matches!(*method, Method::DELETE) {
            Role::Operator
        } else {
            Role::Viewer
        };
    }
    Role::Admin
}

/// Constant-time string comparison that does not short-circuit on length
/// differences, preventing timing side-channel leaks of secret tokens.
pub(crate) fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut diff = (left.len() ^ right.len()) as u8;
    let max_len = left.len().max(right.len());
    for i in 0..max_len {
        let a = left.get(i).copied().unwrap_or(0);
        let b = right.get(i).copied().unwrap_or(0);
        diff |= a ^ b;
    }
    diff == 0 && left.len() == right.len()
}

/// True when cookies should carry the `Secure` attribute (HTTPS redirect URI
/// configured or request arrived over HTTPS via `X-Forwarded-Proto`).
pub(crate) fn should_use_secure_cookie(state: &AppState, headers: &HeaderMap) -> bool {
    let via_forwarded_proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"));
    let via_oidc_redirect = state
        .oidc_runtime
        .as_ref()
        .is_some_and(|rt| rt.config.redirect_uri.starts_with("https://"));
    via_forwarded_proto || via_oidc_redirect
}

pub(crate) fn token_cookie_clear(secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    format!("{COOKIE_NAME}=; Path=/dashboard; HttpOnly; SameSite=Lax; Max-Age=0{secure_attr}")
}

fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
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

pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let rest = value.trim().strip_prefix("Bearer ")?;
    let rest = rest.trim();
    if rest.is_empty() {
        None
    } else {
        Some(rest.to_string())
    }
}

/// Resolves the caller's authenticated [`Role`], if any:
/// - Shared token (break-glass): grants [`Role::Admin`].
/// - Valid session (OIDC or local password): grants the session's mapped
///   [`Role`].
/// - Neither configured (no OIDC, no local store, no token): grants
///   [`Role::Admin`] (unauthenticated mode).
/// - Local mode with no valid session: `None` (the dashboard is locked
///   down; the setup page is the bootstrap).
pub(crate) fn authenticated_role(state: &AppState, headers: &HeaderMap) -> Option<Role> {
    if let Some(expected) = state.dashboard_token.as_ref() {
        let via_cookie = read_cookie(headers, COOKIE_NAME)
            .as_deref()
            .is_some_and(|cookie| constant_time_eq(cookie, expected));
        let via_header = bearer_token(headers)
            .as_deref()
            .is_some_and(|token| constant_time_eq(token, expected));
        if via_cookie || via_header {
            return Some(Role::Admin);
        }
    }
    if let Some((_, session)) = crate::oidc::session_for_request(state, headers) {
        return Some(Role::from_str(&session.role));
    }
    // Local mode (a users store is configured): empty store or valid
    // session? Anything else is rejected — the setup page is the bootstrap.
    if state.users.is_some() {
        return None;
    }
    if state.dashboard_token.is_none() && state.oidc_runtime.is_none() {
        return Some(Role::Admin);
    }
    None
}

/// True when the request bears the break-glass shared token (cookie or
/// bearer). A shared credential is not an identity — callers use this only
/// to label the request, never to attribute it to a person.
pub(crate) fn break_glass_presented(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(expected) = state.dashboard_token.as_ref() else {
        return false;
    };
    let via_cookie = read_cookie(headers, COOKIE_NAME)
        .as_deref()
        .is_some_and(|cookie| constant_time_eq(cookie, expected));
    let via_header = bearer_token(headers)
        .as_deref()
        .is_some_and(|token| constant_time_eq(token, expected));
    via_cookie || via_header
}

/// True when OIDC is configured (and therefore local mode is disabled).
pub(crate) fn oidc_mode(state: &AppState) -> bool {
    state.oidc_runtime.is_some()
}

/// True when the local users file is active (local mode).
pub(crate) fn local_mode(state: &AppState) -> bool {
    state.users.is_some() && !oidc_mode(state)
}

/// A 429 response for rate-limited form posts (login/setup): the HTML page
/// carries the message so the dashboard surfaces the lockout, and the
/// Retry-After header tells clients how long to wait.
fn rate_limited_html(retry_after: u64) -> Response {
    Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header(header::RETRY_AFTER, retry_after.to_string())
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(login_html(Some("Too many attempts. Please wait before trying again."))))
        .expect("rate-limited response")
}

/// Attaches clickjacking, MIME-sniffing, referrer, and CSP headers to all
/// `/dashboard*` responses.
fn apply_dashboard_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::HeaderName::from_static("content-security-policy"),
        header::HeaderValue::from_static(
            "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
    );
    headers.insert(
        header::HeaderName::from_static("x-frame-options"),
        header::HeaderValue::from_static("DENY"),
    );
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::HeaderName::from_static("referrer-policy"),
        header::HeaderValue::from_static("no-referrer"),
    );
    response
}

/// Rejects cross-site or sibling-subdomain (`same-site`) state-changing browser
/// requests against cookie-authenticated `/dashboard/api/*` endpoints.
/// Non-browser / bearer-token clients without `Sec-Fetch-Site` or `Origin` are
/// allowed through.
fn is_csrf_rejected(method: &Method, headers: &HeaderMap) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    // Requests authenticated via Authorization: Bearer are not susceptible to
    // ambient browser cookie CSRF.
    if bearer_token(headers).is_some() {
        return false;
    }
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if !site.eq_ignore_ascii_case("same-origin") && !site.eq_ignore_ascii_case("none") {
            return true;
        }
    }
    if let (Some(origin), Some(host)) = (
        headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()),
        headers.get(header::HOST).and_then(|v| v.to_str().ok()),
    ) {
        let origin_host = origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://"))
            .map(|s| s.trim_end_matches('/'));
        match origin_host {
            Some(oh) if oh.eq_ignore_ascii_case(host.trim()) => {}
            _ => return true,
        }
    }
    false
}

/// Middleware guarding `/dashboard/*` (except the public login/auth paths).
pub async fn require_dashboard_auth(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    // Only dashboard paths are gated by the RBAC table — inference and
    // read-only endpoints pass through untouched.
    if !path.starts_with("/dashboard") {
        return next.run(request).await;
    }
    if PUBLIC_PATHS.contains(&path.as_str()) {
        return apply_dashboard_security_headers(next.run(request).await);
    }
    if let Some(role) = authenticated_role(&state, request.headers()) {
        if path.starts_with("/dashboard/api/") && is_csrf_rejected(request.method(), request.headers()) {
            tracing::warn!(path = %path, method = %request.method(), "rejected cross-origin dashboard mutation");
            return apply_dashboard_security_headers(
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "cross-origin state-changing request rejected" })),
                )
                    .into_response(),
            );
        }
        let required = required_role(&path, request.method());
        if role < required {
            tracing::warn!(
                path = %path,
                required = required.name(),
                actual = role.name(),
                "dashboard role rejected"
            );
            return apply_dashboard_security_headers(
                (
                    StatusCode::FORBIDDEN,
                    Json(
                        json!({ "error": format!("insufficient permissions: {} role required", required.name()) }),
                    ),
                )
                    .into_response(),
            );
        }
        return apply_dashboard_security_headers(next.run(request).await);
    }
    if path.starts_with("/dashboard/api/") {
        return apply_dashboard_security_headers(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "dashboard authentication required" })),
            )
                .into_response(),
        );
    }
    // Browser traffic: send the user to the right page.
    let location = if state.oidc_runtime.is_some() {
        "/dashboard/auth/login"
    } else if local_mode(&state) && state.users.as_ref().is_some_and(|u| u.is_empty()) {
        // Local mode, fresh file: bootstrap via the one-time setup page.
        SETUP_PATH
    } else {
        LOGIN_PATH
    };
    apply_dashboard_security_headers(
        Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(header::LOCATION, location)
            .body(Body::empty())
            .expect("login redirect response"),
    )
}

fn redirect(location: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, location)
        .body(Body::empty())
        .expect("redirect response")
}

/// The login form accepts either the legacy shared token (break-glass) or a
/// local-password login. Mode decides which is honored.
#[derive(Deserialize)]
pub struct LoginForm {
    pub token: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// The login page: a small form. Public by design (the check happens on
/// submit). In local mode it renders the password form; in OIDC mode the
/// caller is redirected to the OIDC flow; otherwise — if a break-glass
/// token is configured — it renders the token form.
pub async fn login_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if authenticated_role(&state, &headers).is_some() {
        // Already signed in — straight to the dashboard.
        return redirect("/dashboard");
    }
    if state.oidc_runtime.is_some() {
        return redirect("/dashboard/auth/login");
    }
    if local_mode(&state) {
        if let Some(users) = state.users.as_ref() {
            if users.is_empty() {
                // Bootstrap: no users yet — the setup page owns this moment.
                return redirect(SETUP_PATH);
            }
        }
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(Body::from(local_login_html(None, state.dashboard_token.is_some())))
            .expect("login page response");
    }
    if state.dashboard_token.is_none() {
        // Nothing to log in to (unauthenticated deployment).
        return redirect("/dashboard");
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(login_html(None)))
        .expect("login page response")
}

/// Public signed-out confirmation page (used by OIDC logout to avoid an
/// automatic re-login loop against an active IdP session).
pub async fn logged_out_page(State(state): State<Arc<AppState>>) -> Response {
    let login_href = if state.oidc_runtime.is_some() {
        "/dashboard/auth/login"
    } else {
        LOGIN_PATH
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(logged_out_html(login_href)))
        .expect("logged out page response")
}

/// The one-time setup page: creates the first admin user from a fresh local
/// store. Public, idempotent-as-a-404: once any user exists, the page is
/// disabled. In OIDC mode or on a non-empty file it returns 404.
pub async fn setup_page(State(state): State<Arc<AppState>>) -> Response {
    if !local_mode(&state) {
        return not_found();
    }
    let Some(users) = state.users.as_ref() else {
        return not_found();
    };
    if !users.is_empty() {
        return not_found();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(setup_html(None)))
        .expect("setup page response")
}

/// Creates the first admin user. Public (bootstrap) exactly like the token
/// login page; the check happens on submit, in `create`.
pub async fn setup_submit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    client: ClientAddr,
    axum::Form(form): axum::Form<LoginForm>,
) -> Response {
    if !local_mode(&state) {
        return not_found();
    }
    let Some(users) = state.users.as_ref() else {
        return not_found();
    };
    if !users.is_empty() {
        return not_found();
    }
    // Failure lockout (local mode): repeated failed setup attempts get a 429.
    let key = ratelimit::setup_key(client.0);
    if let Some(retry_after) = state.ratelimit.check_lockout(&key, Instant::now()) {
        return rate_limited_html(retry_after);
    }
    let id = form.username.unwrap_or_default().trim().to_string();
    let password = form.password.unwrap_or_default();
    let users_cloned = Arc::clone(users);
    let result = tokio::task::spawn_blocking(move || users_cloned.create_first_admin(&id, &password))
        .await
        .map_err(|e| anyhow::anyhow!("setup worker panicked: {e}"))
        .and_then(|r| r);
    match result {
        Ok(record) => {
            state.ratelimit.reset(&key);
            tracing::info!(user_id = %record.id, role = %record.role, "first admin created via setup page");
            state
                .audit_async("setup_admin_created", &[("user_id", &record.id), ("role", &record.role)])
                .await;
            let secure_attr = if should_use_secure_cookie(&state, &headers) {
                "; Secure"
            } else {
                ""
            };
            let session_id = mint_session(&state, &record.id, None, &record.role);
            let cookie = format!(
                "{SESSION_COOKIE}={session_id}; Path=/; HttpOnly; SameSite=Lax; Max-Age={ttl}{secure_attr}",
                ttl = state.local_session_ttl_secs
            );
            Response::builder()
                .status(StatusCode::SEE_OTHER)
                .header(header::LOCATION, "/dashboard")
                .header(header::SET_COOKIE, cookie)
                .body(Body::empty())
                .expect("setup success redirect")
        }
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("setup already completed") {
                return not_found();
            }
            tracing::warn!(error = %msg, "setup page failed");
            if let Some(retry_after) = state.ratelimit.record_failure(&key, Instant::now()) {
                return rate_limited_html(retry_after);
            }
            Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                .body(Body::from(setup_html(Some(&msg))))
                .expect("setup failure response")
        }
    }
}

/// Validates the submitted credential and sets the cookie on success.
pub async fn login_submit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    client: ClientAddr,
    axum::Form(form): axum::Form<LoginForm>,
) -> Response {
    // Allow browser break-glass token login even when local mode is enabled,
    // whenever the caller submits `token` (and no username).
    let break_glass_attempt = state.dashboard_token.is_some()
        && form.token.as_deref().is_some_and(|t| !t.is_empty())
        && form.username.as_deref().unwrap_or("").trim().is_empty();

    // Local-password login (local mode).
    if local_mode(&state) && !break_glass_attempt {
        let Some(users) = state.users.as_ref() else {
            return redirect("/dashboard");
        };
        let key = ratelimit::login_key(client.0);
        if let Some(retry_after) = state.ratelimit.check_lockout(&key, Instant::now()) {
            return rate_limited_html(retry_after);
        }
        let username = form.username.unwrap_or_default();
        let password = form.password.unwrap_or_default();
        if !username.trim().is_empty() && !password.is_empty() {
            let users_cloned = Arc::clone(users);
            let u = username.clone();
            let p = password.clone();
            let verified = tokio::task::spawn_blocking(move || users_cloned.verify_and_get(&u, &p))
                .await
                .ok()
                .flatten();
            if let Some(record) = verified {
                state.ratelimit.reset(&key);
                tracing::info!(user_id = %record.id, role = %record.role, "local login");
                state
                    .audit_async("local_login", &[("user_id", &record.id), ("role", &record.role)])
                    .await;
                let secure_attr = if should_use_secure_cookie(&state, &headers) {
                    "; Secure"
                } else {
                    ""
                };
                let session_id = mint_session(&state, &record.id, None, &record.role);
                let cookie = format!(
                    "{SESSION_COOKIE}={session_id}; Path=/; HttpOnly; SameSite=Lax; Max-Age={ttl}{secure_attr}",
                    ttl = state.local_session_ttl_secs
                );
                return Response::builder()
                    .status(StatusCode::SEE_OTHER)
                    .header(header::LOCATION, "/dashboard")
                    .header(header::SET_COOKIE, cookie)
                    .body(Body::empty())
                    .expect("login success response");
            }
        }
        state
            .audit_async("local_login_failed", &[("username", &username)])
            .await;
        if let Some(retry_after) = state.ratelimit.record_failure(&key, Instant::now()) {
            return rate_limited_html(retry_after);
        }
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(Body::from(local_login_html(
                Some("Incorrect username or password."),
                state.dashboard_token.is_some(),
            )))
            .expect("login failure response");
    }
    // Legacy shared-token path (break-glass).
    let Some(expected) = state.dashboard_token.as_ref() else {
        // No token configured — nothing to check; straight to the dashboard.
        return redirect("/dashboard");
    };
    let Some(token) = form.token else {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(Body::from(login_html(Some(
                "That token is not recognised.",
            ))))
            .expect("login failure response");
    };
    if !constant_time_eq(&token, expected) {
        state.audit_async("token_login_failed", &[]).await;
    }
    if constant_time_eq(&token, expected) {
        let secure_attr = if should_use_secure_cookie(&state, &headers) {
            "; Secure"
        } else {
            ""
        };
        let cookie = format!(
            "{COOKIE_NAME}={expected}; Path=/dashboard; HttpOnly; SameSite=Lax; Max-Age={TOKEN_COOKIE_MAX_AGE}{secure_attr}"
        );
        Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(header::LOCATION, "/dashboard")
            .header(header::SET_COOKIE, cookie)
            .body(Body::empty())
            .expect("login success response")
    } else {
        Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(Body::from(login_html(Some(
                "That token is not recognised.",
            ))))
            .expect("login failure response")
    }
}

fn login_html(error: Option<&'static str>) -> String {
    let error_html = match error {
        Some(message) => format!(
            r#"<div class="error-banner">{}</div>"#,
            escape_html(message)
        ),
        None => String::new(),
    };
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Paddock login</title>
<style>
  :root {{ color-scheme: dark; }}
  * {{ box-sizing: border-box; }}
  body {{ margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background: #0d1117; color: #e6edf3; display: flex; min-height: 100vh; align-items: center; justify-content: center; padding: 24px; }}
  main {{ width: 100%; max-width: 420px; background: #161b22; border: 1px solid #21262d; border-radius: 16px; padding: 32px; }}
  h1 {{ font-size: 22px; margin: 0 0 4px; }}
  p {{ color: #8b949e; margin: 0 0 24px; font-size: 14px; }}
  label {{ display: block; font-size: 12px; text-transform: uppercase; letter-spacing: .04em; color: #8b949e; margin-bottom: 6px; }}
  input[type=password], input[type=text] {{ width: 100%; background: #0d1117; border: 1px solid #30363d; border-radius: 8px; color: #e6edf3; padding: 12px; font-size: 15px; font-family: inherit; outline: none; margin-bottom: 16px; }}
  input:focus {{ border-color: #1f6feb; }}
  button {{ width: 100%; background: #238636; color: #fff; border: none; border-radius: 8px; padding: 12px; font-size: 15px; font-weight: 600; cursor: pointer; }}
  button:hover {{ background: #2ea043; }}
  .error-banner {{ background: #2d1c1c; border: 1px solid #da3633; color: #ffa198; border-radius: 8px; padding: 10px 14px; margin-bottom: 16px; font-size: 13px; }}
</style>
</head>
<body>
<main>
  <h1>Paddock</h1>
  <p>Enter the dashboard token to continue.</p>
  {error_html}
  <form method="post" action="/dashboard/login">
    <label for="token">Token</label>
    <input id="token" name="token" type="password" autocomplete="current-password" required autofocus>
    <button type="submit">Sign in</button>
  </form>
</main>
</body>
</html>"##
    )
}

/// Local-password login page (local mode), with an optional break-glass token
/// fallback when `PADDOCK_DASHBOARD_TOKEN` is also configured.
fn local_login_html(error: Option<&str>, has_break_glass: bool) -> String {
    let error_html = match error {
        Some(message) => format!(
            r#"<div class="error-banner">{}</div>"#,
            escape_html(message)
        ),
        None => String::new(),
    };
    let break_glass_html = if has_break_glass {
        r##"<details style="margin-top:20px;border-top:1px solid #21262d;padding-top:14px">
    <summary style="cursor:pointer;color:#8b949e;font-size:13px">Break-glass token sign in</summary>
    <form method="post" action="/dashboard/login" style="margin-top:12px">
      <label for="token">Dashboard token</label>
      <input id="token" name="token" type="password" autocomplete="off" required>
      <button type="submit" style="background:#30363d">Sign in with token</button>
    </form>
  </details>"##
    } else {
        ""
    };
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Paddock sign in</title>
<style>
  :root {{ color-scheme: dark; }}
  * {{ box-sizing: border-box; }}
  body {{ margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background: #0d1117; color: #e6edf3; display: flex; min-height: 100vh; align-items: center; justify-content: center; padding: 24px; }}
  main {{ width: 100%; max-width: 420px; background: #161b22; border: 1px solid #21262d; border-radius: 16px; padding: 32px; }}
  h1 {{ font-size: 22px; margin: 0 0 4px; }}
  p {{ color: #8b949e; margin: 0 0 24px; font-size: 14px; }}
  label {{ display: block; font-size: 12px; text-transform: uppercase; letter-spacing: .04em; color: #8b949e; margin-bottom: 6px; }}
  input[type=password], input[type=text] {{ width: 100%; background: #0d1117; border: 1px solid #30363d; border-radius: 8px; color: #e6edf3; padding: 12px; font-size: 15px; font-family: inherit; outline: none; margin-bottom: 16px; }}
  input:focus {{ border-color: #1f6feb; }}
  button {{ width: 100%; background: #238636; color: #fff; border: none; border-radius: 8px; padding: 12px; font-size: 15px; font-weight: 600; cursor: pointer; }}
  button:hover {{ background: #2ea043; }}
  .error-banner {{ background: #2d1c1c; border: 1px solid #da3633; color: #ffa198; border-radius: 8px; padding: 10px 14px; margin-bottom: 16px; font-size: 13px; }}
</style>
</head>
<body>
<main>
  <h1>Paddock</h1>
  <p>Sign in with your username and password.</p>
  {error_html}
  <form method="post" action="/dashboard/login">
    <label for="username">Username</label>
    <input id="username" name="username" type="text" autocomplete="username" required autofocus>
    <label for="password">Password</label>
    <input id="password" name="password" type="password" autocomplete="current-password" required>
    <button type="submit">Sign in</button>
  </form>
  {break_glass_html}
</main>
</body>
</html>"##
    )
}

fn logged_out_html(login_href: &str) -> String {
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Paddock signed out</title>
<style>
  :root {{ color-scheme: dark; }}
  * {{ box-sizing: border-box; }}
  body {{ margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background: #0d1117; color: #e6edf3; display: flex; min-height: 100vh; align-items: center; justify-content: center; padding: 24px; }}
  main {{ width: 100%; max-width: 420px; background: #161b22; border: 1px solid #21262d; border-radius: 16px; padding: 32px; text-align: center; }}
  h1 {{ font-size: 22px; margin: 0 0 8px; }}
  p {{ color: #8b949e; margin: 0 0 24px; font-size: 14px; }}
  a {{ display: inline-block; background: #1f6feb; color: #fff; text-decoration: none; border-radius: 8px; padding: 10px 18px; font-size: 14px; font-weight: 600; }}
  a:hover {{ background: #388bfd; }}
</style>
</head>
<body>
<main>
  <h1>Signed out</h1>
  <p>Your Paddock session has been cleared.</p>
  <a href="{login_href}">Sign in again</a>
</main>
</body>
</html>"##
    )
}

/// The one-time setup page (local mode, first admin).
fn setup_html(error: Option<&str>) -> String {
    let error_html = match error {
        Some(message) => format!(
            r#"<div class="error-banner">{}</div>"#,
            escape_html(message)
        ),
        None => String::new(),
    };
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Paddock setup</title>
<style>
  :root {{ color-scheme: dark; }}
  * {{ box-sizing: border-box; }}
  body {{ margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background: #0d1117; color: #e6edf3; display: flex; min-height: 100vh; align-items: center; justify-content: center; padding: 24px; }}
  main {{ width: 100%; max-width: 420px; background: #161b22; border: 1px solid #21262d; border-radius: 16px; padding: 32px; }}
  h1 {{ font-size: 22px; margin: 0 0 4px; }}
  p {{ color: #8b949e; margin: 0 0 24px; font-size: 14px; }}
  label {{ display: block; font-size: 12px; text-transform: uppercase; letter-spacing: .04em; color: #8b949e; margin-bottom: 6px; }}
  input[type=password], input[type=text] {{ width: 100%; background: #0d1117; border: 1px solid #30363d; border-radius: 8px; color: #e6edf3; padding: 12px; font-size: 15px; font-family: inherit; outline: none; margin-bottom: 16px; }}
  input:focus {{ border-color: #1f6feb; }}
  button {{ width: 100%; background: #238636; color: #fff; border: none; border-radius: 8px; padding: 12px; font-size: 15px; font-weight: 600; cursor: pointer; }}
  button:hover {{ background: #2ea043; }}
  .error-banner {{ background: #2d1c1c; border: 1px solid #da3633; color: #ffa198; border-radius: 8px; padding: 10px 14px; margin-bottom: 16px; font-size: 13px; }}
</style>
</head>
<body>
<main>
  <h1>Paddock setup</h1>
  <p>Create the first admin user. This page is disabled once a user exists.</p>
  {error_html}
  <form method="post" action="/dashboard/setup">
    <label for="username">Admin username</label>
    <input id="username" name="username" type="text" required autofocus>
    <label for="password">Password (at least 12 characters)</label>
    <input id="password" name="password" type="password" required autocomplete="new-password">
    <button type="submit">Create admin</button>
  </form>
</main>
</body>
</html>"##
    )
}

/// Minimal HTML escaping for the error banner (the only dynamic string we
/// render into the login page).
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_matches_only_identical_strings() {
        assert!(constant_time_eq("secret-token-1234", "secret-token-1234"));
        assert!(!constant_time_eq("secret-token-1234", "secret-token-1235"));
        assert!(!constant_time_eq("secret-token-1234", "secret-token-123"));
        assert!(!constant_time_eq("secret-token-1234", ""));
        assert!(constant_time_eq("", ""));
    }
}
