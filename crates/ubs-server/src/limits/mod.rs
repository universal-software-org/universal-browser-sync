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
//! [`take_attempt`] in `attempts.rs`. The slot an unauthenticated push
//! connection holds is in `pending_push.rs`.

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

mod attempts;
mod pending_push;

pub use attempts::{Guess, guarded, settle_attempt, take_attempt};
pub use pending_push::{PendingPush, PendingPushSlot};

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
    /// Per-account semaphore bounding buffered record-page response bytes (in KiB).
    page_reads: Mutex<HashMap<Uuid, Arc<tokio::sync::Semaphore>>>,
}

/// RAII permit held inside `Bytes::from_owner` until a record page response buffer is flushed and dropped.
pub type PageReadPermit = tokio::sync::OwnedSemaphorePermit;

/// Per-account buffered record-page budget (64 MiB, tracked in KiB units).
const PAGE_READ_BUDGET_KIB: u32 = 64 * 1024;
/// How long a page read waits for buffered bytes to drain before returning 429.
const MAX_PAGE_READ_WAIT: Duration = Duration::from_secs(2);

fn page_read_kib(bytes: usize) -> u32 {
    (bytes.div_ceil(1024) as u32).clamp(1, PAGE_READ_BUDGET_KIB)
}

impl RateLimits {
    pub fn new(limits: &Limits) -> Arc<Self> {
        let nonzero = |n: u32| NonZeroU32::new(n.max(1)).expect("nonzero");
        let quota = |n: u32| Quota::per_minute(nonzero(n));
        let file_chunks = NonZeroU32::new(limits.rates.file_mib_per_sec).map(|rate| {
            RateLimiter::keyed(Quota::per_second(rate).allow_burst(nonzero(FILE_CHUNK_BURST)))
        });
        Arc::new(RateLimits {
            auth: RateLimiter::keyed(quota(limits.rates.auth_requests_per_minute)),
            general: RateLimiter::keyed(quota(limits.rates.requests_per_minute)),
            chunks: RateLimiter::keyed(quota(limits.rates.file_chunk_requests_per_minute)),
            file_chunks,
            max_pending_push: limits.push.max_unauthenticated_push_per_address.max(1),
            pending_push: Mutex::default(),
            page_reads: Mutex::default(),
        })
    }

    /// Reserves `bytes` against `account`'s buffered record-page budget (64 MiB),
    /// waiting briefly if the budget is currently full. Callers reserve the worst-case
    /// page size *before* reading from the store, then shrink the permit with
    /// [`Self::shrink_page_read`] to the actual encoded size so waiters never hold page memory.
    pub async fn acquire_page_read(
        &self,
        account: Uuid,
        bytes: usize,
    ) -> Result<PageReadPermit, ApiError> {
        let kib = page_read_kib(bytes);
        let sem = {
            let mut map = self.page_reads.lock().expect("page reads lock");
            map.entry(account)
                .or_insert_with(|| {
                    Arc::new(tokio::sync::Semaphore::new(PAGE_READ_BUDGET_KIB as usize))
                })
                .clone()
        };
        tokio::time::timeout(MAX_PAGE_READ_WAIT, sem.acquire_many_owned(kib))
            .await
            .map_err(|_| ApiError::RateLimited)?
            .map_err(|_| ApiError::RateLimited)
    }

    /// Releases any excess KiB reserved beyond `actual_bytes`, waking waiters immediately.
    pub fn shrink_page_read(mut permit: PageReadPermit, actual_bytes: usize) -> PageReadPermit {
        let needed = page_read_kib(actual_bytes) as usize;
        permit.split(needed).unwrap_or(permit)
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
        self.page_reads
            .lock()
            .expect("page reads lock")
            .retain(|_, sem| Arc::strong_count(sem) > 1);
    }
}

/// File chunks an account may upload at once, when uploads are paced.
const FILE_CHUNK_BURST: u32 = 32;
/// The longest a chunk waits for its turn before it is refused.
const MAX_FILE_CHUNK_WAIT: Duration = Duration::from_secs(10);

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
        // The proxy appends the address it saw; the last entry of the last header line is the one it vouches for.
        let forwarded = req
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .next_back()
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

/// The address a push request came from, which the requests it carries count for too.
#[derive(Clone, Copy)]
pub struct ClientIp(pub IpAddr);

pub async fn rate_limit(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let ip = client_ip(&req, state.settings.trust_proxy);
    // Opening a push channel holds a connection for up to 10 s before its
    // token is checked, so each address gets only so many at once.
    if req.uri().path() == PUSH_PATH {
        match state.limits.start_push(bucket(ip)) {
            Some(slot) => {
                req.extensions_mut().insert(PendingPushSlot(Arc::new(slot)));
                req.extensions_mut().insert(ClientIp(ip));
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
    use crate::config::RateConfig;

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
    fn multi_line_x_forwarded_for_uses_last_header() {
        let req = Request::builder()
            .header("x-forwarded-for", "198.51.100.1")
            .header("x-forwarded-for", "192.0.2.9, 203.0.113.7")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            client_ip(&req, true),
            "203.0.113.7".parse::<IpAddr>().unwrap()
        );
    }

    #[tokio::test]
    async fn file_chunks_wait_their_turn_per_account() {
        let limits = RateLimits::new(&Limits {
            rates: RateConfig {
                file_mib_per_sec: 50,
                ..Limits::default().rates
            },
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
            rates: RateConfig {
                file_mib_per_sec: 0,
                ..Limits::default().rates
            },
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
