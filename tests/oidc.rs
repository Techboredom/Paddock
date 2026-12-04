//! Integration tests for the OIDC (Keycloak) dashboard authentication flow.
//!
//! Exercises the full flow against a mock in-process OIDC provider:
//! discovery + JWKS fetch, the login redirect, the authorize redirect, the
//! callback (state check, code exchange, ID token verification, session
//! minting), the dashboard guard and logout.

mod common;

use std::sync::Arc;
use axum::http::{header, StatusCode};

use paddock::build_router;
use paddock::state::AppState;
use common::{
    browser_authorize, send_request, set_cookie, start_mock_issuer, string_get, test_config,
    query_param,
};

#[tokio::test]
async fn oidc_login_redirects_to_provider_with_pending_cookie() {
    let mock = start_mock_issuer(vec![]).await.expect("start mock");
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)).unwrap());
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
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)).unwrap());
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
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)).unwrap());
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
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)).unwrap());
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
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)).unwrap());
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
    let state = Arc::new(
        AppState::new(test_config(&mock.issuer, Some("break-glass-token"))).unwrap(),
    );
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
    let state = Arc::new(AppState::new(test_config(&mock.issuer, None)).unwrap());
    let router = build_router(state);

    // API requests get a 401; browsers get a redirect to the OIDC login.
    let (status, _, _) = send_request(router.clone(), "GET", "/dashboard/api/queues", vec![]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, headers) = send_request(router, "GET", "/dashboard", vec![]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = string_get(&headers, "location").expect("has Location");
    assert_eq!(location, "/dashboard/auth/login");
}
