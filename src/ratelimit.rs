//! In-process rate limiting for the login/setup endpoints and the async-job
//! submit endpoint.
//!
//! Two policies, both keyed per client IP (falling back to `"unknown"` when
//! the connection's address is unavailable, e.g. tests):
//!
//! - **Failure lockout** (login/setup): after [`FAILURE_LIMIT`] consecutive
//!   failures within [`FAILURE_WINDOW`], the key is locked for [`LOCKOUT`].
//!   Success resets the counter.
//! - **Request cap** (`POST /v1/jobs`, `/dashboard/auth/login`): at most
//!   [`REQUEST_RATE`] requests per [`REQUEST_WINDOW`] per IP.
//!
//! This is a **speed bump, not a WAF**: it slows brute force and retry
//! storms, it does not replace provider-side limits or network-level
//! controls. It is in-process (per replica) and best-effort: the internal
//! map is bounded ([`MAX_KEYS`]) and fail-open when flooded with distinct
//! client keys — availability wins over completeness here.

use std::collections::HashMap;
use std::net::SocketAddr;
use axum::http::request::Parts;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const FAILURE_LIMIT: u32 = 5;
pub const FAILURE_WINDOW: Duration = Duration::from_secs(60);
pub const LOCKOUT: Duration = Duration::from_secs(60);
pub const REQUEST_RATE: u32 = 30;
pub const REQUEST_WINDOW: Duration = Duration::from_secs(60);
const MAX_KEYS: usize = 10_000;

#[derive(Debug, Default)]
struct WindowState {
    count: u32,
    window_start: Option<Instant>,
    locked_until: Option<Instant>,
}

pub struct RateLimiter {
    inner: Mutex<HashMap<String, WindowState>>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Current retry-after (seconds) if the key is currently locked out.
    pub fn check_lockout(&self, key: &str, now: Instant) -> Option<u64> {
        let map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let state = map.get(key)?;
        let locked_until = state.locked_until?;
        if locked_until > now {
            Some(locked_until.duration_since(now).as_secs().max(1))
        } else {
            None
        }
    }

    /// Records one failed attempt. Returns `Some(retry_after)` if the key is
    /// NOW locked out (past the failure threshold).
    pub fn record_failure(&self, key: &str, now: Instant) -> Option<u64> {
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !map.contains_key(key) && map.len() >= MAX_KEYS {
            map.retain(|_, state| {
                state
                    .window_start
                    .map(|t| now.duration_since(t) < FAILURE_WINDOW.max(REQUEST_WINDOW))
                    .unwrap_or(false)
                    || state.locked_until.map(|t| t > now).unwrap_or(false)
            });
            if map.len() >= MAX_KEYS {
                return None;
            }
        }
        let state = map.entry(key.to_string()).or_default();
        // Start a fresh window when the previous one expired.
        if state
            .window_start
            .map(|t| now.duration_since(t) >= FAILURE_WINDOW)
            .unwrap_or(true)
        {
            state.count = 0;
            state.window_start = Some(now);
        }
        state.count += 1;
        if state.count >= FAILURE_LIMIT {
            state.locked_until = Some(now + LOCKOUT);
            return Some(LOCKOUT.as_secs());
        }
        None
    }

    /// Clears the counter (on success — a successful login is not counted).
    pub fn reset(&self, key: &str) {
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        map.remove(key);
    }

    /// Records one request for a request-cap policy. Returns
    /// `Some(retry_after)` when the key is over the cap.
    pub fn acquire_request(&self, key: &str, now: Instant) -> Option<u64> {
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !map.contains_key(key) && map.len() >= MAX_KEYS {
            // Bounded fail-open: drop entries whose window expired; if the
            // map is still full, refuse to track but allow the request.
            map.retain(|_, state| {
                state.window_start.map(|t| now.duration_since(t) < REQUEST_WINDOW).unwrap_or(false)
                    || state.locked_until.map(|t| t > now).unwrap_or(false)
            });
            if map.len() >= MAX_KEYS {
                return None;
            }
        }
        let state = map.entry(key.to_string()).or_default();
        if state
            .window_start
            .map(|t| now.duration_since(t) >= REQUEST_WINDOW)
            .unwrap_or(true)
        {
            state.count = 0;
            state.window_start = Some(now);
        }
        state.count = state.count.saturating_add(1);
        let retry_after = state
            .window_start
            .map(|t| {
                let elapsed = now.duration_since(t);
                let remaining = REQUEST_WINDOW.saturating_sub(elapsed);
                remaining.as_secs().max(1)
            })
            .unwrap_or(0);
        if state.count > REQUEST_RATE {
            Some(retry_after)
        } else {
            None
        }
    }
}

/// Optional client address extractor: returns `None` when the connection
/// address is unavailable (e.g. tests built over `oneshot`). Never rejects.
#[derive(Debug, Clone, Copy)]
pub struct ClientAddr(pub Option<SocketAddr>);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ClientAddr {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let addr = parts
            .extensions
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .map(|c| c.0);
        Ok(ClientAddr(addr))
    }
}

/// Keys for the per-endpoint limiter buckets.
pub fn login_key(addr: Option<SocketAddr>) -> String {
    format!("login:{}", addr.map(|a| a.ip().to_string()).unwrap_or_else(|| "unknown".into()))
}

pub fn setup_key(addr: Option<SocketAddr>) -> String {
    format!("setup:{}", addr.map(|a| a.ip().to_string()).unwrap_or_else(|| "unknown".into()))
}

pub fn jobs_key(addr: Option<SocketAddr>) -> String {
    format!("jobs:{}", addr.map(|a| a.ip().to_string()).unwrap_or_else(|| "unknown".into()))
}

pub fn oidc_key(addr: Option<SocketAddr>) -> String {
    format!("oidc:{}", addr.map(|a| a.ip().to_string()).unwrap_or_else(|| "unknown".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockout_after_threshold_and_reset() {
        let limiter = RateLimiter::new();
        let now = Instant::now();
        for i in 1..FAILURE_LIMIT {
            assert_eq!(limiter.record_failure("k", now), None, "failure {i} not yet limited");
        }
        // The threshold failure locks the key.
        assert_eq!(limiter.record_failure("k", now), Some(LOCKOUT.as_secs()));
        // Checking is locked_until -> Some(remaining).
        assert!(limiter.check_lockout("k", now + Duration::from_secs(1)).is_some());
        // Success resets the counter.
        limiter.reset("k");
        assert_eq!(limiter.check_lockout("k", now + Duration::from_secs(61)), None);
        assert_eq!(limiter.record_failure("k", now + Duration::from_secs(62)), None);
    }

    #[test]
    fn window_expiry_resets_failure_count() {
        let limiter = RateLimiter::new();
        let now = Instant::now();
        for _ in 0..FAILURE_LIMIT - 1 {
            limiter.record_failure("k", now);
        }
        // After the window expires, the counter starts fresh.
        let later = now + FAILURE_WINDOW + Duration::from_secs(1);
        assert_eq!(limiter.record_failure("k", later), None);
        assert_eq!(limiter.check_lockout("k", later), None);
    }

    #[test]
    fn request_cap_blocks_over_the_cap() {
        let limiter = RateLimiter::new();
        let now = Instant::now();
        for _ in 0..REQUEST_RATE {
            assert_eq!(limiter.acquire_request("k", now), None);
        }
        // One more is over the cap.
        assert!(limiter.acquire_request("k", now).is_some());
        // After the window expires, the key is fresh again.
        let later = now + REQUEST_WINDOW + Duration::from_secs(1);
        assert_eq!(limiter.acquire_request("k", later), None);
    }

    #[test]
    fn distinct_keys_do_not_share_failures() {
        let limiter = RateLimiter::new();
        let now = Instant::now();
        for _ in 0..FAILURE_LIMIT {
            limiter.record_failure("a", now);
        }
        assert!(limiter.check_lockout("a", now).is_some());
        assert_eq!(limiter.check_lockout("b", now), None, "other key unaffected");
    }
}
