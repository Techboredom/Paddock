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

use crate::state::AppState;

/// Name of the cookie that carries the dashboard token for browsers.
pub(crate) const COOKIE_NAME: &str = "paddock_dashboard_token";
/// Cookie lifetime for the break-glass dashboard token cookie (8 hours).
const TOKEN_COOKIE_MAX_AGE: u64 = 8 * 60 * 60;
/// The public token login page.
pub(crate) const LOGIN_PATH: &str = "/dashboard/login";
/// The public OIDC flow paths.
const OIDC_PATHS: [&str; 3] = [
    "/dashboard/auth/login",
    "/dashboard/auth/callback",
    "/dashboard/auth/logout",
];

/// Dashboard authorization role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// Resolves the caller's authenticated [`Role`], if any:
/// - Shared token (break-glass): grants [`Role::Admin`].
/// - Valid OIDC session: grants the session's mapped [`Role`].
/// - Neither configured: grants [`Role::Admin`] (unauthenticated mode).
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
    if state.oidc_runtime.is_some() {
        if let Some((_, session)) = crate::oidc::session_for_request(state, headers) {
            return Some(Role::from_str(&session.role));
        }
    }
    if state.dashboard_token.is_none() && state.oidc_runtime.is_none() {
        return Some(Role::Admin);
    }
    None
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
    if let Some(role) = authenticated_role(&state, request.headers()) {
        let is_mutating = !matches!(*request.method(), Method::GET | Method::HEAD);
        if is_mutating && !role.can_mutate() {
            return (
                StatusCode::FORBIDDEN,
                Json(
                    json!({ "error": "insufficient permissions: operator or admin role required" }),
                ),
            )
                .into_response();
        }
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
    if state.dashboard_token.is_none() || authenticated_role(&state, &headers).is_some() {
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
    headers: HeaderMap,
    axum::Form(form): axum::Form<LoginForm>,
) -> Response {
    let Some(expected) = state.dashboard_token.as_ref() else {
        // No token configured — nothing to check; straight to the dashboard.
        return redirect("/dashboard");
    };
    if constant_time_eq(&form.token, expected) {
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
