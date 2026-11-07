//! Per-client-IP rate limiting.
//!
//! Unauthenticated endpoints that cost the server an Argon2 hash or create
//! state (sign-up, login, recovery, joining a pairing) get a strict limit;
//! everything else a generous one, which mostly stops runaway clients.
//!
//! Uploads of file chunks are paced per account instead (see
//! [`RateLimits::pace_file_chunk`]).
//!
//! These limits protect this server, so each server keeps its own. The caps on
//! guessing (failed logins per login, wrong invite codes overall) must hold
//! however many servers share the store, so they live in the store: see
//! [`take_attempt`].

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use governor::clock::Clock as _;
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
use uuid::Uuid;

use crate::AppState;
use crate::config::Limits;
use crate::error::ApiError;
use crate::store::{Store, ThrottleStore};

pub struct RateLimits {
    auth: DefaultKeyedRateLimiter<IpAddr>,
    general: DefaultKeyedRateLimiter<IpAddr>,
    /// File chunks, apart from `general`: a file is a request a MiB, far more
    /// than syncing makes, and must not use up an address's allowance for that.
    chunks: DefaultKeyedRateLimiter<IpAddr>,
    /// None when uploads aren't paced (`file_mib_per_sec` 0).
    file_chunks: Option<DefaultKeyedRateLimiter<Uuid>>,
    max_pending_push: usize,
    /// Push connections per address that haven't authenticated yet.
    pending_push: Mutex<HashMap<IpAddr, usize>>,
}

impl RateLimits {
    pub fn new(limits: &Limits) -> Arc<Self> {
        let nonzero = |n: u32| NonZeroU32::new(n.max(1)).expect("nonzero");
        let quota = |n: u32| Quota::per_minute(nonzero(n));
        let file_chunks = NonZeroU32::new(limits.file_mib_per_sec).map(|rate| {
            RateLimiter::keyed(Quota::per_second(rate).allow_burst(nonzero(FILE_CHUNK_BURST)))
        });
        Arc::new(RateLimits {
            auth: RateLimiter::keyed(quota(limits.auth_requests_per_minute)),
            general: RateLimiter::keyed(quota(limits.requests_per_minute)),
            chunks: RateLimiter::keyed(quota(limits.file_chunk_requests_per_minute)),
            file_chunks,
            max_pending_push: limits.max_unauthenticated_push_per_address.max(1),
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

    /// Waits for `account`'s turn to upload a file chunk. Each account gets a
    /// burst of a whole default-size file, then a steady rate, so one account
    /// can't take the disk from everyone. Clients send one chunk after another,
    /// so a chunk waits rather than being refused, unless its account is
    /// uploading in parallel far past its rate; a refused chunk is tried again
    /// a few times before its file fails. Without a
    /// rate, every chunk goes at once.
    pub async fn pace_file_chunk(&self, account: Uuid) -> Result<(), ApiError> {
        let Some(file_chunks) = &self.file_chunks else {
            return Ok(());
        };
        tokio::time::timeout(MAX_FILE_CHUNK_WAIT, file_chunks.until_key_ready(&account))
            .await
            .map_err(|_| ApiError::RateLimited)
    }

    /// Drops state for idle clients; called periodically.
    pub fn prune(&self) {
        self.auth.retain_recent();
        self.general.retain_recent();
        self.chunks.retain_recent();
        if let Some(file_chunks) = &self.file_chunks {
            file_chunks.retain_recent();
        }
    }
}

/// File chunks an account may upload at once, when uploads are paced.
const FILE_CHUNK_BURST: u32 = 32;
/// The longest a chunk waits for its turn before it is refused.
const MAX_FILE_CHUNK_WAIT: Duration = Duration::from_secs(10);

/// What a throttled attempt was guessing, for its limit and its metric.
#[derive(Clone, Copy)]
pub enum Guess {
    /// A passphrase, signing in.
    Login,
    /// The current passphrase, by a signed-in device (changing it, deleting the account).
    Passphrase,
    /// A recovery key.
    Recovery,
    /// An invite code.
    Invite,
}

impl Guess {
    pub const ALL: [Guess; 4] = [
        Guess::Login,
        Guess::Passphrase,
        Guess::Recovery,
        Guess::Invite,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Guess::Login => "login",
            Guess::Passphrase => "passphrase",
            Guess::Recovery => "recovery",
            Guess::Invite => "invite",
        }
    }

    fn max(self, limits: &Limits) -> u32 {
        match self {
            Guess::Invite => limits.invite_failures_per_minute,
            _ => limits.login_failures_per_minute,
        }
    }
}

/// Reserves an attempt under `key` in the store's throttle, shared by every
/// server on the store, refusing once this minute's are used up.
pub async fn take_attempt(state: &AppState, guess: Guess, key: &str) -> Result<(), ApiError> {
    if state
        .store
        .throttle_take(key, guess.max(&state.settings.limits))
        .await?
    {
        Ok(())
    } else {
        state.metrics.throttled(guess);
        Err(ApiError::TooManyAttempts)
    }
}

/// Settles an attempt [`take_attempt`] reserved, once its check has run. Only
/// a wrong guess keeps it. A success gives it back, and so does an error that
/// judged nothing (the server busy, the store unreachable), so a client that
/// retries a busy server isn't throttled for it. Best effort: failing to give
/// one back costs an attempt of this minute's, not the request.
pub async fn settle_attempt(store: &Store, key: &str, wrong_guess: bool) {
    if wrong_guess {
        return;
    }
    if let Err(e) = store.throttle_give_back(key).await {
        tracing::warn!(error = %e, "could not give back a throttle attempt");
    }
}

/// Runs a credential check under the throttle: reserves an attempt under `key`, runs `check`, and settles the attempt (only a result for
/// which `is_wrong_guess` is true keeps it).
pub async fn guarded<T, Fut>(
    state: &AppState,
    guess: Guess,
    key: &str,
    check: Fut,
    is_wrong_guess: impl FnOnce(&T) -> bool,
) -> Result<T, ApiError>
where
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    take_attempt(state, guess, key).await?;
    let checked = check.await;
    let wrong = matches!(&checked, Ok(value) if is_wrong_guess(value));
    settle_attempt(&state.store, key, wrong).await;
    checked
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
        ) || path
            .strip_prefix("/v1/pairing/")
            .is_some_and(|rest| rest.ends_with("/join")))
}

/// Uploading or downloading one chunk of a file: `/v1/blobs/{id}/chunks/{n}`.
fn is_file_chunk(method: &Method, path: &str) -> bool {
    (method == Method::PUT || method == Method::GET)
        && path.strip_prefix("/v1/blobs/").is_some_and(|rest| {
            rest.split_once("/chunks/")
                .is_some_and(|(id, n)| !id.contains('/') && !n.is_empty() && !n.contains('/'))
        })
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
    } else if is_file_chunk(req.method(), req.uri().path()) {
        (&state.limits.chunks, bucket(ip))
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

    #[tokio::test]
    async fn file_chunks_wait_their_turn_per_account() {
        let limits = RateLimits::new(&Limits {
            file_mib_per_sec: 50,
            ..Limits::default()
        });
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let start = std::time::Instant::now();
        for _ in 0..FILE_CHUNK_BURST {
            limits.pace_file_chunk(a).await.unwrap();
        }
        assert!(
            start.elapsed() < Duration::from_millis(10),
            "a whole file at once"
        );
        let start = std::time::Instant::now();
        limits.pace_file_chunk(a).await.unwrap();
        assert!(
            start.elapsed() >= Duration::from_millis(10),
            "then 50 a second"
        );
        let start = std::time::Instant::now();
        limits.pace_file_chunk(b).await.unwrap();
        assert!(
            start.elapsed() < Duration::from_millis(10),
            "each account on its own"
        );
    }

    #[test]
    fn file_chunks_are_told_apart() {
        let chunk = "/v1/blobs/0b0c/chunks/3";
        assert!(is_file_chunk(&Method::PUT, chunk));
        assert!(is_file_chunk(&Method::GET, chunk));
        assert!(!is_file_chunk(&Method::DELETE, chunk));
        for path in [
            "/v1/blobs/0b0c",
            "/v1/blobs/0b0c/chunks/",
            "/v1/blobs/0b0c/chunks/3/more",
            "/v1/blobs/a/b/chunks/3",
            "/v1/devices/x/blobs",
        ] {
            assert!(!is_file_chunk(&Method::PUT, path), "{path}");
        }
    }

    #[tokio::test]
    async fn file_chunks_go_at_once_without_a_rate() {
        let limits = RateLimits::new(&Limits {
            file_mib_per_sec: 0,
            ..Limits::default()
        });
        let a = Uuid::new_v4();
        let start = std::time::Instant::now();
        for _ in 0..FILE_CHUNK_BURST * 4 {
            limits.pace_file_chunk(a).await.unwrap();
        }
        assert!(start.elapsed() < Duration::from_millis(10));
    }
}
