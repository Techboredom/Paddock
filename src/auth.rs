//! Dashboard authentication.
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
//! everything else under `/dashboard` requires authentication.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::state::AppState;

/// Name of the cookie that carries the dashboard token for browsers.
const COOKIE_NAME: &str = "paddock_dashboard_token";
/// The public token login page.
pub(crate) const LOGIN_PATH: &str = "/dashboard/login";
/// The public OIDC flow paths.
const OIDC_PATHS: [&str; 3] = [
    "/dashboard/auth/login",
    "/dashboard/auth/callback",
    "/dashboard/auth/logout",
];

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

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let rest = value.trim().strip_prefix("Bearer ")?;
    let rest = rest.trim();
    if rest.is_empty() {
        None
    } else {
        Some(rest.to_string())
    }
}

/// True when the request is authenticated: either via the shared token (the
/// break-glass admin path) or via a valid OIDC session. When neither is
/// configured the dashboard is unauthenticated.
fn is_authorized(state: &AppState, headers: &HeaderMap) -> bool {
    // Shared token (break-glass): always valid when configured.
    if let Some(expected) = state.dashboard_token.as_ref() {
        let via_cookie = read_cookie(headers, COOKIE_NAME).as_deref() == Some(expected.as_str());
        let via_header = bearer_token(headers).as_deref() == Some(expected.as_str());
        if via_cookie || via_header {
            return true;
        }
    }
    // OIDC session.
    if state.oidc_runtime.is_some() && crate::oidc::session_for_request(state, headers).is_some() {
        return true;
    }
    // Neither configured → open.
    state.dashboard_token.is_none() && state.oidc_runtime.is_none()
}

/// Middleware guarding `/dashboard/*` (except the public login/auth paths).
pub async fn require_dashboard_auth(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    if path == LOGIN_PATH || OIDC_PATHS.contains(&path.as_str()) {
        return next.run(request).await;
    }
    if is_authorized(&state, request.headers()) {
        return next.run(request).await;
    }
    if path.starts_with("/dashboard/api/") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "dashboard authentication required" })),
        )
            .into_response();
    }
    // Browser traffic: send the user to the login page.
    let location = if state.oidc_runtime.is_some() {
        "/dashboard/auth/login"
    } else {
        LOGIN_PATH
    };
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, location)
        .body(Body::empty())
        .expect("login redirect response")
}

fn redirect(location: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, location)
        .body(Body::empty())
        .expect("redirect response")
}

#[derive(Deserialize)]
pub struct LoginForm {
    token: String,
}

/// The login page: a small form for the shared dashboard token. Public by
/// design (the token check happens on submit).
pub async fn login_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if state.dashboard_token.is_none() || is_authorized(&state, &headers) {
        // Nothing to log in to (or already signed in) — straight to the dashboard.
        return redirect("/dashboard");
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(login_html(None)))
        .expect("login page response")
}

/// Validates the submitted token and sets the cookie on success.
pub async fn login_submit(
    State(state): State<Arc<AppState>>,
    axum::Form(form): axum::Form<LoginForm>,
) -> Response {
    let Some(expected) = state.dashboard_token.as_ref() else {
        // No token configured — nothing to check; straight to the dashboard.
        return redirect("/dashboard");
    };
    if form.token == *expected {
        let cookie = format!("{COOKIE_NAME}={expected}; Path=/; HttpOnly; SameSite=Lax");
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

/// Minimal HTML escaping for the error banner (the only dynamic string we
/// render into the login page).
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
