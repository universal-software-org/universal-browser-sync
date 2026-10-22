//! Per-client-IP rate limiting.
//!
//! Unauthenticated endpoints that cost the server an Argon2 hash or create
//! state (sign-up, login, recovery, opening a pairing) get a strict limit;
//! everything else a generous one, which mostly stops runaway clients.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
    pub logins: LoginThrottle,
}

impl RateLimits {
    pub fn new(auth_per_minute: u32, general_per_minute: u32, login_failures_per_minute: u32) -> Arc<Self> {
        let quota = |n: u32| Quota::per_minute(NonZeroU32::new(n.max(1)).expect("nonzero"));
        Arc::new(RateLimits {
            auth: RateLimiter::keyed(quota(auth_per_minute)),
            general: RateLimiter::keyed(quota(general_per_minute)),
            logins: LoginThrottle::new(login_failures_per_minute),
        })
    }

    /// Drops state for idle clients; called periodically.
    pub fn prune(&self) {
        self.auth.retain_recent();
        self.general.retain_recent();
        self.logins.prune();
    }
}

const THROTTLE_WINDOW: Duration = Duration::from_secs(60);
/// Bound on tracked keys, so a flood of made-up logins can't grow the map without limit.
const THROTTLE_MAX_KEYS: usize = 100_000;

/// Limits failed password checks per login, whatever addresses they come from.
/// The per-IP limits above can't stop guessing spread over many addresses.
///
/// Only failures count, and a key is tracked whether or not the login exists,
/// so the throttle reveals nothing about which accounts do. The cost is that
/// someone can keep a victim's login throttled by failing on purpose; a minute
/// per ten attempts is the price of capping guessing.
pub struct LoginThrottle {
    max_failures: u32,
    failures: Mutex<HashMap<String, (u32, Instant)>>,
}

impl LoginThrottle {
    pub fn new(max_failures_per_minute: u32) -> Self {
        LoginThrottle { max_failures: max_failures_per_minute.max(1), failures: Mutex::default() }
    }

    /// Refuses further attempts for `key` once it has used up its failures.
    pub fn check(&self, key: &str) -> Result<(), ApiError> {
        let map = self.failures.lock().expect("throttle lock");
        match map.get(key) {
            Some(&(count, since)) if count >= self.max_failures && since.elapsed() < THROTTLE_WINDOW => {
                Err(ApiError::RateLimited)
            }
            _ => Ok(()),
        }
    }

    pub fn failed(&self, key: &str) {
        let mut map = self.failures.lock().expect("throttle lock");
        if map.len() >= THROTTLE_MAX_KEYS {
            map.retain(|_, (_, since)| since.elapsed() < THROTTLE_WINDOW);
        }
        let entry = map.entry(key.to_owned()).or_insert((0, Instant::now()));
        if entry.1.elapsed() >= THROTTLE_WINDOW {
            *entry = (0, Instant::now());
        }
        entry.0 += 1;
    }

    pub fn succeeded(&self, key: &str) {
        self.failures.lock().expect("throttle lock").remove(key);
    }

    fn prune(&self) {
        self.failures.lock().expect("throttle lock").retain(|_, (_, since)| since.elapsed() < THROTTLE_WINDOW);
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

/// The address a client is limited as. An IPv6 user typically controls a whole
/// /64, so limiting single addresses would let them rotate past any limit.
fn bucket(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let mut octets = v6.octets();
            octets[8..].fill(0);
            IpAddr::V6(octets.into())
        }
        v4 => v4,
    }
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
    let ip = bucket(client_ip(&req, state.settings.trust_proxy));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_clients_share_a_limit_per_64() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(bucket(ip("2001:db8:1:2:aaaa::1")), bucket(ip("2001:db8:1:2:bbbb::ffff")));
        assert_ne!(bucket(ip("2001:db8:1:2::1")), bucket(ip("2001:db8:1:3::1")));
        assert_eq!(bucket(ip("203.0.113.7")), ip("203.0.113.7"));
        assert_eq!(bucket(ip("::ffff:203.0.113.7")), ip("203.0.113.7"), "mapped IPv4 is limited as IPv4");
    }

    #[test]
    fn login_throttle_counts_failures_per_key() {
        let t = LoginThrottle::new(3);
        for _ in 0..3 {
            assert!(t.check("a").is_ok());
            t.failed("a");
        }
        assert!(t.check("a").is_err());
        assert!(t.check("b").is_ok(), "other logins are unaffected");
        t.succeeded("a");
        assert!(t.check("a").is_ok());
    }
}
