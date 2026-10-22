//! Per-client-IP rate limiting.
//!
//! Unauthenticated endpoints that cost the server an Argon2 hash or create
//! state (sign-up, login, recovery, opening a pairing) get a strict limit;
//! everything else a generous one, which mostly stops runaway clients.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use governor::clock::Clock as _;
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};

use crate::AppState;
use crate::error::ApiError;

pub struct RateLimits {
    auth: DefaultKeyedRateLimiter<IpAddr>,
    general: DefaultKeyedRateLimiter<IpAddr>,
}

impl RateLimits {
    pub fn new(auth_per_minute: u32, general_per_minute: u32) -> Arc<Self> {
        let quota = |n: u32| Quota::per_minute(NonZeroU32::new(n.max(1)).expect("nonzero"));
        Arc::new(RateLimits {
            auth: RateLimiter::keyed(quota(auth_per_minute)),
            general: RateLimiter::keyed(quota(general_per_minute)),
        })
    }

    /// Drops state for idle clients; called periodically.
    pub fn prune(&self) {
        self.auth.retain_recent();
        self.general.retain_recent();
    }
}

/// Endpoints that hash a secret or create unauthenticated state.
fn is_sensitive(method: &Method, path: &str) -> bool {
    method == Method::POST
        && matches!(
            path,
            "/v1/accounts" | "/v1/auth/prelogin" | "/v1/auth/login" | "/v1/auth/recover/start" | "/v1/auth/recover/finish"
                | "/v1/pairing"
        )
}

fn client_ip(req: &Request, trust_proxy: bool) -> IpAddr {
    if trust_proxy {
        // The proxy appends the address it saw; the last entry is the one it vouches for.
        let forwarded = req
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .and_then(|ip| ip.trim().parse().ok());
        if let Some(ip) = forwarded {
            return ip;
        }
    }
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

pub async fn rate_limit(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let ip = client_ip(&req, state.settings.trust_proxy);
    let limiter = if is_sensitive(req.method(), req.uri().path()) { &state.limits.auth } else { &state.limits.general };
    if let Err(wait) = limiter.check_key(&ip) {
        let secs = wait.wait_time_from(governor::clock::DefaultClock::default().now()).as_secs().max(1);
        let mut resp = ApiError::RateLimited.into_response();
        if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }
    next.run(req).await
}
