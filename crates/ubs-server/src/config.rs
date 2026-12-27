use clap::ValueEnum;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Registration {
    /// Anyone can sign up.
    Open,
    /// Sign-up needs a single-use invite code (`ubs-server admin create-invite`).
    Invite,
    /// No new accounts; existing ones keep working.
    Closed,
}

/// Limits on open push (WebSocket) connections.
#[derive(Debug, Clone)]
pub struct PushConfig {
    pub max_push_connections_per_account: usize,
    /// How often the server pings an open push connection. Every tenth ping
    /// also re-checks that the device still exists, in case its revocation
    /// notification was missed.
    pub push_ping_interval: std::time::Duration,
    /// Push connections from one address (per IPv6 /64) that haven't
    /// authenticated yet. Each may wait 10 s for its token.
    pub max_unauthenticated_push_per_address: usize,
}

impl Default for PushConfig {
    fn default() -> Self {
        PushConfig {
            max_push_connections_per_account: 20,
            push_ping_interval: std::time::Duration::from_secs(30),
            max_unauthenticated_push_per_address: 32,
        }
    }
}

/// The per-minute numbers behind the IP rate limits, file pacing and the store-backed guessing caps.
#[derive(Debug, Clone)]
pub struct RateConfig {
    /// Requests per minute per client IP to sign-up, login, recovery and pairing creation.
    pub auth_requests_per_minute: u32,
    /// Requests per minute per client IP to everything else...
    pub requests_per_minute: u32,
    /// ...but file chunks, which have their own allowance: a request a MiB.
    pub file_chunk_requests_per_minute: u32,
    /// File chunks (1 MiB each) per second one account may upload, after a
    /// burst of 32. Faster uploads are slowed down; 0 doesn't pace them.
    pub file_mib_per_sec: u32,
    /// Failed logins, recoveries and password checks per login (or account) per
    /// minute, across every server sharing the store, before further attempts
    /// are refused until the minute is up.
    pub login_failures_per_minute: u32,
    /// Wrong invite codes per minute across every server sharing the store.
    pub invite_failures_per_minute: u32,
}

impl Default for RateConfig {
    fn default() -> Self {
        RateConfig {
            auth_requests_per_minute: 30,
            requests_per_minute: 1200,
            file_chunk_requests_per_minute: 12_000,
            file_mib_per_sec: 0,
            login_failures_per_minute: 10,
            invite_failures_per_minute: 60,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Limits {
    /// Push connections.
    pub push: PushConfig,
    /// Rate limits and guessing caps.
    pub rates: RateConfig,
    pub max_request_bytes: usize,
    pub max_records_per_batch: usize,
    pub max_record_bytes: usize,
    pub default_page_size: u32,
    pub max_page_size: u32,
    /// Approximate byte budget for one page of records (always at least one record).
    pub max_page_bytes: usize,
    pub max_command_bytes: usize,
    /// Time a client gets to send a request's headers. hyper also counts the
    /// idle wait between requests on a kept-alive connection against it, so it
    /// must outlast the proxy's idle keep-alive (Caddy 2 min, Cloudflare Tunnel
    /// 90 s): then the proxy closes idle connections first and never reuses one
    /// the server is closing. A short value would also make clients reconnect
    /// for nearly every request. It stops a slow client holding a connection
    /// forever; the proxy in front is what stops many of them.
    pub request_header_timeout: std::time::Duration,
    /// Longest a request body may go without sending anything. Bodies also
    /// have a total deadline of 4× this duration so a slow-drip body cannot
    /// stay open indefinitely.
    pub request_body_idle_timeout: std::time::Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            rates: RateConfig::default(),
            push: PushConfig::default(),
            max_request_bytes: 8 * 1024 * 1024,
            max_records_per_batch: 1000,
            max_record_bytes: 256 * 1024,
            default_page_size: 1000,
            max_page_size: 5000,
            max_page_bytes: 16 * 1024 * 1024,
            max_command_bytes: 16 * 1024,
            request_header_timeout: std::time::Duration::from_secs(300),
            request_body_idle_timeout: std::time::Duration::from_secs(30),
        }
    }
}

/// Runtime settings shared by all handlers.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The cell this server is (see `ubs_proto::cell`), named in every token it makes.
    pub cell: String,
    /// Keys the fake prelogin salts handed out for unknown logins.
    pub server_secret: Vec<u8>,
    pub registration: Registration,
    pub limits: Limits,
    /// Take the client IP from `X-Forwarded-For` (only behind a trusted reverse proxy).
    pub trust_proxy: bool,
    /// Time and count requests for `/metrics` (`UBS_METRICS`).
    pub metrics: bool,
    /// Hashes of reusable invite codes (`UBS_INVITE_CODES`), accepted besides
    /// the single-use ones in the database. Only used with `Registration::Invite`.
    pub invite_codes: Vec<[u8; 32]>,
}
