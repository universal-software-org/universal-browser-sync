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
    pub invites: InviteThrottle,
    max_pending_push: usize,
    /// Push connections per address that haven't authenticated yet.
    pending_push: Mutex<HashMap<IpAddr, usize>>,
}

impl RateLimits {
    pub fn new(
        auth_per_minute: u32,
        general_per_minute: u32,
        login_failures_per_minute: u32,
        invite_failures_per_minute: u32,
        max_unauthenticated_push_per_address: usize,
    ) -> Arc<Self> {
        let quota = |n: u32| Quota::per_minute(NonZeroU32::new(n.max(1)).expect("nonzero"));
        Arc::new(RateLimits {
            auth: RateLimiter::keyed(quota(auth_per_minute)),
            general: RateLimiter::keyed(quota(general_per_minute)),
            logins: LoginThrottle::new(login_failures_per_minute),
            invites: InviteThrottle::new(invite_failures_per_minute),
            max_pending_push: max_unauthenticated_push_per_address.max(1),
            pending_push: Mutex::default(),
        })
    }

    /// Takes a slot for an unauthenticated push connection from `ip`, unless
    /// that address already has its share.
    fn start_push(self: &Arc<Self>, ip: IpAddr) -> Option<PendingPush> {
        let mut pending = self.pending_push.lock().expect("pending push lock");
        let n = pending.entry(ip).or_default();
        if *n >= self.max_pending_push {
            return None;
        }
        *n += 1;
        Some(PendingPush {
            limits: self.clone(),
            ip,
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

/// Limits password attempts per login, whatever addresses they come from.
/// The per-IP limits above can't stop guessing spread over many addresses.
///
/// Attempts that succeed are not held against the login, and a key is tracked whether or not the login exists,
/// so the throttle reveals nothing about which accounts do. The cost is that
/// someone can keep a victim's login throttled by failing on purpose; a minute
/// per ten attempts is the price of capping guessing.
pub struct LoginThrottle {
    max_failures: u32,
    failures: Mutex<HashMap<String, (u32, Instant)>>,
}

impl LoginThrottle {
    pub fn new(max_failures_per_minute: u32) -> Self {
        LoginThrottle {
            max_failures: max_failures_per_minute.max(1),
            failures: Mutex::default(),
        }
    }

    /// Reserves an attempt for `key`, refusing once the window's attempts are used
    /// up. Counting here, before the slow hash check, is what stops parallel
    /// guesses from all passing a check that only looks at earlier failures.
    /// A success gives the reservation back through `succeeded`.
    pub fn check(&self, key: &str) -> Result<(), ApiError> {
        let mut map = self.failures.lock().expect("throttle lock");
        if map.len() >= THROTTLE_MAX_KEYS && !map.contains_key(key) {
            map.retain(|_, (_, since)| since.elapsed() < THROTTLE_WINDOW);
            if map.len() >= THROTTLE_MAX_KEYS {
                return Err(ApiError::RateLimited);
            }
        }
        let entry = map.entry(key.to_owned()).or_insert((0, Instant::now()));
        if entry.1.elapsed() >= THROTTLE_WINDOW {
            *entry = (0, Instant::now());
        }
        if entry.0 >= self.max_failures {
            return Err(ApiError::RateLimited);
        }
        entry.0 += 1;
        Ok(())
    }

    pub fn succeeded(&self, key: &str) {
        self.failures.lock().expect("throttle lock").remove(key);
    }

    fn prune(&self) {
        self.failures
            .lock()
            .expect("throttle lock")
            .retain(|_, (_, since)| since.elapsed() < THROTTLE_WINDOW);
    }
}

/// A push connection's slot while it authenticates; the slot is given back
/// when this drops. Shared through the request's extensions, hence `Arc`.
#[derive(Clone)]
pub struct PendingPushSlot(pub Arc<PendingPush>);

pub struct PendingPush {
    limits: Arc<RateLimits>,
    ip: IpAddr,
}

impl Drop for PendingPush {
    fn drop(&mut self) {
        let mut pending = self.limits.pending_push.lock().expect("pending push lock");
        if let Some(n) = pending.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                pending.remove(&self.ip);
            }
        }
    }
}

/// Caps wrong invite codes across the whole server, whatever addresses they
/// come from: the per-address limits can't stop guessing spread over a botnet,
/// and invite codes are short. Someone failing on purpose can hold up sign-ups
/// for the rest of the minute; existing accounts are unaffected.
pub struct InviteThrottle {
    max_failures: u32,
    window: Mutex<(Instant, u32)>,
}

impl InviteThrottle {
    pub fn new(max_failures_per_minute: u32) -> Self {
        InviteThrottle {
            max_failures: max_failures_per_minute.max(1),
            window: Mutex::new((Instant::now(), 0)),
        }
    }

    /// Reserves an attempt, refusing once this minute's are used up. Counting
    /// before the code is checked stops parallel guesses from all getting in.
    pub fn check(&self) -> Result<(), ApiError> {
        let mut w = self.window.lock().expect("invite throttle lock");
        if w.0.elapsed() >= THROTTLE_WINDOW {
            *w = (Instant::now(), 0);
        }
        if w.1 >= self.max_failures {
            return Err(ApiError::RateLimited);
        }
        w.1 += 1;
        Ok(())
    }

    /// Gives back the attempt of a code that was valid.
    pub fn succeeded(&self) {
        let mut w = self.window.lock().expect("invite throttle lock");
        w.1 = w.1.saturating_sub(1);
    }
}

const PUSH_PATH: &str = "/v1/ws";

/// Endpoints that hash a secret or create unauthenticated state.
fn is_sensitive(method: &Method, path: &str) -> bool {
    method == Method::POST
        && (matches!(
            path,
            "/v1/accounts"
                | "/v1/auth/prelogin"
                | "/v1/auth/login"
                | "/v1/auth/recover/start"
                | "/v1/auth/recover/finish"
                | "/v1/pairing"
        ) || path
            .strip_prefix("/v1/pairing/")
            .is_some_and(|rest| rest.ends_with("/join") || rest.ends_with("/complete")))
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

/// Strict-tier clients are limited per /48, the smallest block a site is normally
/// given: one /48 holds 65,536 /64s, which would otherwise be 65,536 allowances.
fn coarse_bucket(ip: IpAddr) -> IpAddr {
    match bucket(ip) {
        IpAddr::V6(v6) => {
            let mut octets = v6.octets();
            octets[6..].fill(0);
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

pub async fn rate_limit(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let ip = client_ip(&req, state.settings.trust_proxy);
    // Opening a push channel holds a connection for up to 10 s before its
    // token is checked, so each address gets only so many at once.
    if req.uri().path() == PUSH_PATH {
        match state.limits.start_push(bucket(ip)) {
            Some(slot) => {
                req.extensions_mut().insert(PendingPushSlot(Arc::new(slot)));
            }
            None => {
                let mut resp = ApiError::RateLimited.into_response();
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
                return resp;
            }
        }
    }
    let (limiter, ip) = if is_sensitive(req.method(), req.uri().path()) {
        (&state.limits.auth, coarse_bucket(ip))
    } else {
        (&state.limits.general, bucket(ip))
    };
    if let Err(wait) = limiter.check_key(&ip) {
        let secs = wait
            .wait_time_from(governor::clock::DefaultClock::default().now())
            .as_secs()
            .max(1);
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
        assert_eq!(
            bucket(ip("2001:db8:1:2:aaaa::1")),
            bucket(ip("2001:db8:1:2:bbbb::ffff"))
        );
        assert_ne!(bucket(ip("2001:db8:1:2::1")), bucket(ip("2001:db8:1:3::1")));
        assert_eq!(
            coarse_bucket(ip("2001:db8:1:2::1")),
            coarse_bucket(ip("2001:db8:1:ffff::1"))
        );
        assert_ne!(
            coarse_bucket(ip("2001:db8:1::1")),
            coarse_bucket(ip("2001:db8:2::1"))
        );
        assert_eq!(bucket(ip("203.0.113.7")), ip("203.0.113.7"));
        assert_eq!(
            bucket(ip("::ffff:203.0.113.7")),
            ip("203.0.113.7"),
            "mapped IPv4 is limited as IPv4"
        );
    }

    #[test]
    fn login_throttle_counts_failures_per_key() {
        let t = LoginThrottle::new(3);
        for _ in 0..3 {
            assert!(t.check("a").is_ok());
        }
        assert!(t.check("a").is_err());
        assert!(t.check("b").is_ok(), "other logins are unaffected");
        t.succeeded("a");
        assert!(t.check("a").is_ok());
    }

    #[test]
    fn invite_throttle_counts_only_wrong_codes() {
        let t = InviteThrottle::new(2);
        for _ in 0..5 {
            t.check().unwrap();
            t.succeeded(); // a valid code costs nothing
        }
        t.check().unwrap();
        t.check().unwrap();
        assert!(matches!(t.check(), Err(ApiError::RateLimited)));
        // A new window starts after a minute.
        let mut w = t.window.lock().unwrap();
        w.0 =
            w.0.checked_sub(THROTTLE_WINDOW)
                .expect("uptime over a minute");
        drop(w);
        assert!(t.check().is_ok());
    }

    #[test]
    fn login_throttle_bounds_tracked_keys() {
        let t = LoginThrottle::new(3);
        for i in 0..THROTTLE_MAX_KEYS {
            t.check(&i.to_string()).unwrap();
        }
        // A flood of made-up logins can't grow the map; known keys still work.
        assert!(matches!(t.check("new"), Err(ApiError::RateLimited)));
        assert!(t.check("0").is_ok());
        // Once the window has passed, pruning frees the space again.
        for (_, since) in t.failures.lock().unwrap().values_mut() {
            *since = since
                .checked_sub(THROTTLE_WINDOW)
                .expect("uptime over a minute");
        }
        t.prune();
        assert!(t.failures.lock().unwrap().is_empty());
        assert!(t.check("new").is_ok());
    }
}
