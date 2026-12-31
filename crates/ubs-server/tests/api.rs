//! End-to-end API tests: a real database, the real server on an ephemeral
//! port, and the real client (`ubs_client`) doing real encryption.
//!
//! Every scenario gets a fresh SQLite database in a temporary directory, which
//! is removed when the run ends. With `UBS_TEST_STORE=remote`, the server
//! reaches it through `store-serve` instead, as a stateless server would.

use std::path::PathBuf;

use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use ubs_client::{Client, ClientError, JoinedPairing, PlainRecord, Session};
use ubs_crypto::pairing::{PairingCode, Role};
use ubs_proto::{
    Browser, ChangePassphraseRequest, ClientMessage, CollectionUpload, DeleteAccountRequest,
    DeviceMeta, KdfParams, LoginRequest, NewPassphrase, PairingJoin, PairingOffer, PushMessage,
    RecordOrder, RecordQuery, RecordUpload, RecoverStartRequest, SignupRequest, TunnelMessage,
    TunnelRequest,
};
use ubs_server::config::{Limits, PushConfig, RateConfig, Registration};
use ubs_server::store::{DefaultLimits, LimitChange, LimitsChange};
use ubs_server::{AppState, Settings, Store};

const PASS: &str = "correct horse battery staple";
/// The test servers' UBS_SERVER_SECRET; invite codes are keyed with it.
const SECRET: &[u8] = b"test-secret-test-secret-test-secret";

/// Where the scenarios' databases live.
struct Databases {
    dir: PathBuf,
}

impl Databases {
    fn new() -> Databases {
        let dir = std::env::temp_dir().join(format!("ubs-api-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("create test database directory");
        Databases { dir }
    }

    fn fresh_path(&self) -> PathBuf {
        self.dir
            .join(format!("{}.db", uuid::Uuid::new_v4().simple()))
    }

    async fn fresh_db(&self) -> Store {
        Store::connect(self.fresh_path(), 4)
            .await
            .expect("open and migrate")
    }
}

impl Drop for Databases {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The current time as the server stores it, in unix milliseconds.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// A second ago, for making things expire.
fn past() -> i64 {
    now_ms() - 1000
}

/// `store-serve`'s token in tests.
const STORE_TOKEN: &str = "store-token-store-token-store-token";

/// `store` itself, or with `UBS_TEST_STORE=remote` a remote store serving it.
async fn served(store: &Store) -> Store {
    if std::env::var("UBS_TEST_STORE").as_deref() != Ok("remote") {
        return store.clone();
    }
    remote(&store_serve(store).await)
}

/// Serves `store` as `ubs-server store-serve` does; returns its URL.
async fn store_serve(store: &Store) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = ubs_server::store_serve::store_app(store.clone(), STORE_TOKEN);
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

/// A new server's store, at `store-serve`'s `url`.
fn remote(url: &str) -> Store {
    Store::Remote(ubs_server::store::RemoteStore::new(url, STORE_TOKEN))
}

/// The admin API's token in tests.
const ADMIN_TOKEN: &str = "admin-token-admin-token-admin-token";

struct TestServer {
    url: String,
    /// The admin API (`UBS_ADMIN_BIND`), with `ADMIN_TOKEN`.
    admin_url: String,
    /// This server's `/metrics` (`UBS_METRICS_BIND`).
    metrics_url: String,
    store: Store,
    /// The database's writer connection, for reaching around the API.
    db: SqlitePool,
}

impl TestServer {
    async fn start(dbs: &Databases, registration: Registration, limits: Limits) -> TestServer {
        Self::serve(dbs.fresh_db().await, registration, limits).await
    }

    async fn serve(store: Store, registration: Registration, limits: Limits) -> TestServer {
        let settings = Settings {
            registration,
            ..test_settings(limits)
        };
        Self::serve_with(store, settings).await
    }

    async fn serve_with(store: Store, settings: Settings) -> TestServer {
        Self::serve_on(served(&store).await, store, settings).await
    }

    /// Serves from `backend`, which keeps its data in `store`.
    async fn serve_on(backend: Store, store: Store, settings: Settings) -> TestServer {
        let header_timeout = settings.limits.request_header_timeout;
        let state = AppState::new(backend, settings);
        let admin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let admin_url = format!("http://{}", admin.local_addr().unwrap());
        let admin_app = ubs_server::admin_api::admin_app(state.clone(), ADMIN_TOKEN);
        tokio::spawn(async move { axum::serve(admin, admin_app).await });
        let metrics = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let metrics_url = format!("http://{}/metrics", metrics.local_addr().unwrap());
        let metrics_app = ubs_server::metrics_app(state.clone());
        tokio::spawn(async move { axum::serve(metrics, metrics_app).await });
        let (router, _) = ubs_server::app(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(ubs_server::serve(
            listener,
            router,
            header_timeout,
            std::future::pending(),
        ));
        let db = store
            .sqlite()
            .expect("tests start on SQLite")
            .pool()
            .clone();
        TestServer {
            url,
            admin_url,
            metrics_url,
            store,
            db,
        }
    }

    async fn new(dbs: &Databases) -> TestServer {
        Self::start(dbs, Registration::Open, test_limits()).await
    }

    fn store(&self) -> Store {
        self.store.clone()
    }

    async fn metrics(&self) -> String {
        reqwest::get(&self.metrics_url)
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    }

    fn client(&self) -> Client {
        Client::new(&self.url)
    }

    async fn signup(&self, login: &str) -> Session {
        Session::signup(self.client(), login, PASS, device("first"))
            .await
            .expect("signup")
            .0
    }

    async fn login(&self, login: &str) -> Session {
        Session::login(self.client(), login, PASS, device("second"))
            .await
            .expect("login")
    }
}

/// Not the default `c1`, so nothing passes by assuming it.
const CELL: &str = "c7";

fn test_settings(limits: Limits) -> Settings {
    Settings {
        cell: CELL.into(),
        server_secret: SECRET.to_vec(),
        registration: Registration::Open,
        limits,
        trust_proxy: false,
        metrics: true,
        invite_codes: vec![],
    }
}

/// Defaults, minus rate limits: tests make many requests from one address.
fn test_limits() -> Limits {
    Limits {
        rates: RateConfig {
            auth_requests_per_minute: 100_000,
            requests_per_minute: 1_000_000,
            ..Limits::default().rates
        },
        ..Limits::default()
    }
}

/// A server whose store gives accounts without limits of their own `defaults`.
async fn start_with_defaults(dbs: &Databases, defaults: DefaultLimits) -> TestServer {
    let Store::Sqlite(mut sqlite) = dbs.fresh_db().await else {
        unreachable!()
    };
    sqlite.set_default_limits(defaults);
    TestServer::serve(Store::Sqlite(sqlite), Registration::Open, test_limits()).await
}

fn device(name: &str) -> DeviceMeta {
    DeviceMeta {
        name: name.into(),
        browser: Browser::Firefox,
        files: false,
    }
}

fn rec(id: &str, data: &str) -> (String, Option<Vec<u8>>) {
    (id.to_owned(), Some(data.as_bytes().to_vec()))
}

fn ids(records: &[PlainRecord]) -> Vec<&str> {
    records.iter().map(|r| r.id.as_str()).collect()
}

/// Runs each scenario as its own test, on a fresh set of databases. The
/// timeout only catches hangs: with more test threads than CPUs, scenarios
/// queue for the server's passphrase-hashing slots and can take minutes.
macro_rules! scenarios {
    ($($name:ident),* $(,)?) => {
        mod scenarios {
            $(
                #[tokio::test(flavor = "multi_thread")]
                async fn $name() {
                    let dbs = super::Databases::new();
                    tokio::time::timeout(std::time::Duration::from_secs(600), super::$name(&dbs))
                        .await
                        .expect("timed out");
                }
            )*
        }
    };
}

scenarios!(
    signup_login_and_unlock,
    hostile_bodies,
    usage_matches_what_is_stored,
    command_queues_match_a_model,
    records_match_a_model,
    blobs_match_a_model,
    devices_match_a_model,
    passphrases_match_a_model,
    pushes_match_a_model,
    pairing_channels_match_a_model,
    tokens_name_the_cell,
    accounts_move,
    a_moved_account_keeps_everything,
    servers_share_a_remote_store,
    servers_share_throttles,
    prelogin_hides_account_existence,
    signup_validation,
    closed_registration,
    records_are_end_to_end_encrypted,
    optimistic_concurrency,
    restores_start_an_epoch,
    backup_and_restore,
    timestamps_are_monotonic,
    concurrent_writes_serialize,
    keyset_paging_survives_updates,
    expired_records_are_hidden,
    newest_first_paging,
    tombstones_and_collection_delete,
    upload_validation,
    page_byte_budget,
    accounts_are_isolated,
    devices_and_revocation,
    device_details_are_end_to_end_encrypted,
    account_deletion,
    commands,
    command_validation,
    files,
    file_limits,
    slow_uploads_keep_going,
    push_requires_auth,
    push_targets_devices,
    push_channel_carries_requests,
    push_channel_requests_obey_the_rules,
    small_changes_come_with_their_records,
    several_collections_in_one_upload,
    push_revocation,
    recovery,
    change_passphrase,
    pairing,
    pairing_access,
    quota,
    account_limits,
    tombstones_are_charged,
    login_throttle,
    invites,
    invites_dont_reveal_logins,
    device_cap,
    command_bytes_cap,
    revoked_sender_commands_dropped,
    revoked_device_tabs_deleted,
    send_while_revoking,
    version_handshake,
    rate_limits,
    file_chunks_have_their_own_rate_limit,
    push_connection_cap,
    purge,
    purge_many,
    health_metrics_admin,
    metrics_off,
    disk_full,
    push_rechecks_revocation,
    last_seen_refreshes,
    state_leaves_out_a_known_identity,
    state_endpoint_returns_combined_snapshot,
    server_keepalive_sends_one_byte_frame,
    keepalives_come_only_when_quiet,
    pairing_token_reuse,
    repairing_a_browser,
    pairing_device_cap,
    length_checks,
    trusted_proxy,
    background_maintenance,
    health_without_db,
    permanent_invites,
    slow_clients,
    unauthenticated_push_cap,
    ws_oversized_frame_rejected_immediately,
    collections_per_account_are_capped,
    revoked_device_cannot_finish_inflight_upload,
    stalled_page_reads_hit_per_account_cap,
);

/// A disk without `UBS_MIN_FREE_MIB` left takes no more data, whatever the
/// quotas allow, but reads and deletes go on.
async fn disk_full(dbs: &Databases) {
    let Store::Sqlite(mut sqlite) = dbs.fresh_db().await else {
        unreachable!()
    };
    sqlite.keep_free(0);
    let disk = sqlite.disk().unwrap().clone();
    let srv = TestServer::serve(Store::Sqlite(sqlite), Registration::Open, test_limits()).await;
    let login = "full@example.com";
    let a = srv.signup(login).await;
    let b = srv.login(login).await;
    let raw = |id: &str, n: usize, deleted: bool| RecordUpload {
        id: id.into(),
        schema: 1,
        deleted,
        payload: vec![7; n],
        ttl_secs: None,
    };
    a.client
        .upload_records("history", &[raw("a", 100, false)], None)
        .await
        .unwrap();

    // More than any disk has.
    disk.set_reserve(u64::MAX / 2);
    let full = |r: ubs_client::Result<()>| r.err().and_then(|e| e.code().map(str::to_owned));
    assert_eq!(
        full(
            a.client
                .upload_records("history", &[raw("b", 100, false)], None)
                .await
                .map(drop)
        ),
        Some("server_full".into())
    );
    assert_eq!(
        full(
            a.client
                .send_command(&b.device_id, b"open-tab".to_vec())
                .await
                .map(drop)
        ),
        Some("server_full".into())
    );
    let sent = a
        .send_file(
            &b.device_id,
            "f.bin",
            "application/octet-stream",
            10,
            &[1u8; 10][..],
            "laptop",
        )
        .await;
    assert!(sent.is_err(), "a file can't start on a full disk");
    // Reading and deleting still work.
    a.client
        .upload_records("history", &[raw("a", 0, true)], None)
        .await
        .unwrap();
    a.client.delete_collection("history").await.unwrap();
    a.client.usage().await.unwrap();

    disk.set_reserve(0);
    a.client
        .upload_records("history", &[raw("b", 100, false)], None)
        .await
        .unwrap();
    if std::env::var("UBS_TEST_STORE").as_deref() != Ok("remote") {
        let metrics = srv.metrics().await;
        assert!(metrics.contains("ubs_disk_free_bytes "), "{metrics}");
        assert!(metrics.contains("ubs_disk_reserve_bytes 0\n"), "{metrics}");
    }
}

/// With `UBS_METRICS` off nothing times or counts requests.
async fn metrics_off(dbs: &Databases) {
    let settings = Settings {
        metrics: false,
        ..test_settings(test_limits())
    };
    let srv = TestServer::serve_with(dbs.fresh_db().await, settings).await;
    srv.signup("quiet@example.com").await;
    let metrics = srv.metrics().await;
    assert!(
        metrics.contains("ubs_http_responses_total{class=\"2xx\"} 0\n"),
        "{metrics}"
    );
    assert!(!metrics.contains("ubs_http_request_duration_seconds_count"));
}

async fn used_bytes(db: &SqlitePool, login: &str) -> i64 {
    sqlx::query_scalar("SELECT used_bytes FROM accounts WHERE login = $1")
        .bind(login)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn quota(dbs: &Databases) {
    // Every record costs its payload plus a fixed overhead.
    const OV: i64 = ubs_server::RECORD_OVERHEAD_BYTES;
    let srv = start_with_defaults(
        dbs,
        DefaultLimits {
            quota_bytes: 3_000,
            ..ubs_server::store::default_account_limits()
        },
    )
    .await;
    let a = srv.signup("quota@example.com").await;
    let raw = |id: &str, n: usize| RecordUpload {
        id: id.into(),
        schema: 1,
        deleted: false,
        payload: vec![7; n],
        ttl_secs: None,
    };
    let tombstone = |id: &str| RecordUpload {
        deleted: true,
        payload: vec![],
        ..raw(id, 0)
    };

    a.client
        .upload_records("history", &[raw("a", 800), raw("b", 800)], None)
        .await
        .unwrap();
    assert_eq!(
        used_bytes(&srv.db, "quota@example.com").await,
        1_600 + 2 * OV
    );
    let over = a
        .client
        .upload_records("history", &[raw("c", 1_200)], None)
        .await;
    assert_eq!(over.err().unwrap().code(), Some("quota_exceeded"));
    // Replacing a record counts only the difference; shrinking always works.
    a.client
        .upload_records("history", &[raw("a", 1_100)], None)
        .await
        .unwrap();
    assert_eq!(
        used_bytes(&srv.db, "quota@example.com").await,
        1_900 + 2 * OV
    );
    a.client
        .upload_records("history", &[tombstone("b")], None)
        .await
        .unwrap();
    assert_eq!(
        used_bytes(&srv.db, "quota@example.com").await,
        1_100 + 2 * OV,
        "a tombstone still costs the overhead"
    );
    let usage = a.client.usage().await.unwrap();
    assert_eq!(
        (usage.used_bytes, usage.quota_bytes),
        (1_100 + 2 * OV, 3_000)
    );
    // Deleting a collection frees its bytes; a per-account override wins.
    a.client.delete_collection("history").await.unwrap();
    assert_eq!(used_bytes(&srv.db, "quota@example.com").await, 0);
    let change = LimitsChange {
        quota_bytes: LimitChange::Set(10_000),
        ..Default::default()
    };
    ubs_server::admin::set_limits(&srv.store(), "quota@example.com", &change)
        .await
        .unwrap();
    a.client
        .upload_records("tabs", &[raw("big", 5_000)], None)
        .await
        .unwrap();
}

/// The server's default limits apply until the admin API gives an account its own.
async fn account_limits(dbs: &Databases) {
    let srv = start_with_defaults(
        dbs,
        DefaultLimits {
            quota_bytes: 10_000,
            denied_collections: vec!["history".into()],
            retention_days: 90,
            max_file_bytes: 1000,
        },
    )
    .await;
    let login = "limits@example.com";
    let a = srv.signup(login).await;
    let raw = |id: &str, ttl_secs: Option<u32>| RecordUpload {
        id: id.into(),
        schema: 1,
        deleted: false,
        payload: vec![7; 100],
        ttl_secs,
    };
    let usage = a.client.usage().await.unwrap();
    assert_eq!(
        (
            usage.quota_bytes,
            usage.denied_collections.clone(),
            usage.retention_days
        ),
        (10_000, vec!["history".to_owned()], 90)
    );
    let denied = a
        .client
        .upload_records("history", &[raw("h", None)], None)
        .await;
    let err = denied.err().unwrap();
    assert_eq!(
        (err.status().map(|s| s.as_u16()), err.code()),
        (Some(403), Some("collection_denied"))
    );
    a.client
        .upload_records("bookmarks", &[raw("b", None)], None)
        .await
        .unwrap();

    // The admin API needs its token, and knows only existing accounts.
    let body = serde_json::json!({
        "quota_bytes": 50_000,
        "denied_collections": [],
        "retention_days": 365,
    });
    let path = format!("/accounts/{login}/limits");
    let anonymous = reqwest::Client::new()
        .put(format!("{}/admin/v1{path}", srv.admin_url))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    let unknown = admin(
        &srv,
        reqwest::Method::PUT,
        "/accounts/nobody@example.com/limits",
    )
    .json(&body)
    .send()
    .await
    .unwrap();
    assert_eq!(unknown.status(), 404);
    // Only the synced collections can be denied: a typo would deny nothing, and devices and
    // commands are how devices reach each other.
    for names in [["Not A Name"], ["bookmark"], ["devices"]] {
        let bad = admin(&srv, reqwest::Method::PUT, &path)
            .json(&serde_json::json!({ "denied_collections": names }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), 400, "{names:?}");
    }
    let set = admin(&srv, reqwest::Method::PUT, &path)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(set.status(), 204);
    let usage = a.client.usage().await.unwrap();
    assert_eq!(
        (
            usage.quota_bytes,
            usage.denied_collections.len(),
            usage.retention_days
        ),
        (50_000, 0, 365)
    );
    a.client
        .upload_records("history", &[raw("h", Some(400 * 86_400))], None)
        .await
        .unwrap();
    let kept: i64 = sqlx::query_scalar(
        "SELECT ttl_expires - modified FROM records WHERE collection = 'history' AND id = 'h'",
    )
    .fetch_one(&srv.db)
    .await
    .unwrap();
    assert!(
        kept <= 365 * 86_400_000 && kept > 364 * 86_400_000,
        "a 400-day TTL under 365-day retention is kept {kept} ms"
    );

    // `null` goes back to the default; fields left out stay as they are.
    let reset = admin(&srv, reqwest::Method::PUT, &path)
        .json(&serde_json::json!({ "denied_collections": null }))
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), 204);
    let usage = a.client.usage().await.unwrap();
    assert_eq!(
        (
            usage.quota_bytes,
            usage.denied_collections,
            usage.retention_days
        ),
        (50_000, vec!["history".to_owned()], 365)
    );
    // History may no longer grow, but what it holds can still be deleted.
    let tombstone = RecordUpload {
        deleted: true,
        payload: vec![],
        ..raw("h", None)
    };
    a.client
        .upload_records("history", &[tombstone], None)
        .await
        .unwrap();
}

/// Empty tombstones are not free, so they can't be used to fill the database.
async fn tombstones_are_charged(dbs: &Databases) {
    let srv = start_with_defaults(
        dbs,
        DefaultLimits {
            quota_bytes: 10 * ubs_server::RECORD_OVERHEAD_BYTES,
            ..ubs_server::store::default_account_limits()
        },
    )
    .await;
    let a = srv.signup("flood@example.com").await;
    let tombstones = |range: std::ops::Range<u32>| -> Vec<RecordUpload> {
        range
            .map(|i| RecordUpload {
                id: format!("t{i}"),
                schema: 1,
                deleted: true,
                payload: vec![],
                ttl_secs: None,
            })
            .collect()
    };
    a.client
        .upload_records("history", &tombstones(0..6), None)
        .await
        .unwrap();
    let flood = a
        .client
        .upload_records("history", &tombstones(6..12), None)
        .await;
    assert_eq!(flood.err().unwrap().code(), Some("quota_exceeded"));
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM records")
        .fetch_one(&srv.db)
        .await
        .unwrap();
    assert_eq!(rows, 6, "the rejected batch stored nothing");
}

async fn invites(dbs: &Databases) {
    let srv = TestServer::start(dbs, Registration::Invite, test_limits()).await;
    let signup = |invite: Option<String>| {
        let client = srv.client();
        async move {
            let req = ubs_proto::SignupRequest {
                login: format!("inv-{}@example.com", uuid::Uuid::new_v4().simple()),
                salt: vec![0; 16],
                kdf: KdfParams {
                    alg: "argon2id".into(),
                    m_cost: 64 * 1024,
                    t_cost: 3,
                    p_cost: 1,
                },
                auth_key: vec![1; 32],
                wrapped_ak: vec![2; 73],
                wrapped_ak_recovery: vec![3; 73],
                recovery_auth_key: vec![4; 32],
                invite,
            };
            client
                .signup(&req)
                .await
                .map(drop)
                .map_err(|e| e.code().map(str::to_owned))
        }
    };
    assert_eq!(signup(None).await, Err(Some("invalid_invite".into())));
    assert_eq!(
        signup(Some("made-up".into())).await,
        Err(Some("invalid_invite".into()))
    );
    let codes = ubs_server::admin::create_invites(&srv.store(), SECRET, 2, 7)
        .await
        .unwrap();
    signup(Some(codes[0].clone())).await.unwrap();
    assert_eq!(
        signup(Some(codes[0].clone())).await,
        Err(Some("invalid_invite".into())),
        "single use"
    );
    // Deleting the account that used a code must not hand the code back.
    sqlx::query("DELETE FROM accounts")
        .execute(&srv.db)
        .await
        .unwrap();
    assert_eq!(
        signup(Some(codes[0].clone())).await,
        Err(Some("invalid_invite".into())),
        "a used code stays used after its account is deleted"
    );
    sqlx::query("UPDATE invites SET expires_at = $1 WHERE used_by IS NULL")
        .bind(past())
        .execute(&srv.db)
        .await
        .unwrap();
    assert_eq!(
        signup(Some(codes[1].clone())).await,
        Err(Some("invalid_invite".into())),
        "expired"
    );
}

async fn invites_dont_reveal_logins(dbs: &Databases) {
    let srv = TestServer::start(dbs, Registration::Invite, test_limits()).await;
    let codes = ubs_server::admin::create_invites(&srv.store(), SECRET, 1, 7)
        .await
        .unwrap();
    let signup = |login: &str, invite: &str| {
        let client = srv.client();
        let req = ubs_proto::SignupRequest {
            login: login.to_owned(),
            salt: vec![0; 16],
            kdf: KdfParams {
                alg: "argon2id".into(),
                m_cost: 64 * 1024,
                t_cost: 3,
                p_cost: 1,
            },
            auth_key: vec![1; 32],
            wrapped_ak: vec![2; 73],
            wrapped_ak_recovery: vec![3; 73],
            recovery_auth_key: vec![4; 32],
            invite: Some(invite.to_owned()),
        };
        async move {
            client
                .signup(&req)
                .await
                .map(drop)
                .map_err(|e| e.code().map(str::to_owned))
        }
    };
    signup("taken@example.com", &codes[0]).await.unwrap();
    // A bad invite gets the same answer whether or not the login exists.
    assert_eq!(
        signup("taken@example.com", "made-up").await,
        Err(Some("invalid_invite".into()))
    );
    assert_eq!(
        signup("free@example.com", "made-up").await,
        Err(Some("invalid_invite".into()))
    );
}

async fn device_cap(dbs: &Databases) {
    let Store::Sqlite(mut sqlite) = dbs.fresh_db().await else {
        unreachable!()
    };
    sqlite.set_max_devices(2);
    let srv = TestServer::serve(Store::Sqlite(sqlite), Registration::Open, test_limits()).await;
    let a = srv.signup("cap@example.com").await;
    let b = srv.login("cap@example.com").await;
    let err = Session::login(srv.client(), "cap@example.com", PASS, device("third"))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Some("too_many_devices"));
    a.client.revoke_device(&b.device_id).await.unwrap();
    srv.login("cap@example.com").await;
}

async fn command_bytes_cap(dbs: &Databases) {
    let Store::Sqlite(mut sqlite) = dbs.fresh_db().await else {
        unreachable!()
    };
    sqlite.set_command_limits(ubs_server::store::CommandLimits {
        max_pending_command_bytes: 100,
        ..ubs_server::store::DEFAULT_COMMAND_LIMITS
    });
    let srv = TestServer::serve(Store::Sqlite(sqlite), Registration::Open, test_limits()).await;
    let a = srv.signup("cmdbytes@example.com").await;
    let b = srv.login("cmdbytes@example.com").await;
    a.client
        .send_command(&b.device_id, vec![0; 60])
        .await
        .unwrap();
    let err = a
        .client
        .send_command(&a.device_id, vec![0; 60])
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Some("too_many_commands"));
}

async fn revoked_sender_commands_dropped(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("sender@example.com").await;
    let b = srv.login("sender@example.com").await;
    let thief = srv.login("sender@example.com").await;
    thief
        .client
        .send_command(&b.device_id, b"open evil".to_vec())
        .await
        .unwrap();
    a.client
        .send_command(&b.device_id, b"open fine".to_vec())
        .await
        .unwrap();
    a.client.revoke_device(&thief.device_id).await.unwrap();
    let inbox = b.client.commands().await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].payload, b"open fine");
}

async fn revoked_device_tabs_deleted(dbs: &Databases) {
    const OV: i64 = ubs_server::RECORD_OVERHEAD_BYTES;
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("tabs-revoke@example.com").await;
    let b = srv.login("tabs-revoke@example.com").await;
    let change_of_b = format!("{}.12", b.device_id);
    let tabs = |device: &str, n: usize| RecordUpload {
        id: device.into(),
        schema: 1,
        deleted: false,
        payload: vec![7; n],
        ttl_secs: Some(3600),
    };
    a.client
        .upload_records("tabs", &[tabs(&a.device_id, 300)], None)
        .await
        .unwrap();
    b.client
        .upload_records(
            "tabs",
            &[tabs(&b.device_id, 500), tabs(&change_of_b, 100)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        used_bytes(&srv.db, "tabs-revoke@example.com").await,
        900 + 3 * OV
    );

    a.client.revoke_device(&b.device_id).await.unwrap();
    let left = a
        .client
        .get_records("tabs", &RecordQuery::default())
        .await
        .unwrap();
    let ids: Vec<_> = left.records.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, [a.device_id.as_str()]);
    assert_eq!(
        used_bytes(&srv.db, "tabs-revoke@example.com").await,
        300 + OV
    );
}

async fn version_handshake(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let http = reqwest::Client::new();

    // The server describes itself without any credentials.
    let info: serde_json::Value = http
        .get(format!("{}/v1/info", srv.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["api"], 1);
    assert_eq!(info["server"], env!("CARGO_PKG_VERSION"));
    assert_eq!(info["min_client"], ubs_server::version::MIN_CLIENT_VERSION);

    let get = |client: Option<&'static str>| {
        let mut req = http.get(format!("{}/v1/info", srv.url));
        if let Some(c) = client {
            req = req.header("X-UBS-Client", c);
        }
        async move { req.send().await.unwrap() }
    };
    // Old clients are told to update; current, newer and header-less clients are not.
    // 0.2 can't read compressed records, and would skip them for good.
    let old = get(Some("extension/0.2.0")).await;
    assert_eq!(old.status(), 426);
    let body: serde_json::Value = old.json().await.unwrap();
    assert_eq!(body["error"], "client_too_old");
    assert_eq!(
        get(Some(concat!("extension/", env!("CARGO_PKG_VERSION"))))
            .await
            .status(),
        200
    );
    assert_eq!(get(Some("extension/99.0.0")).await.status(), 200);
    assert_eq!(get(Some("something-else")).await.status(), 200);
    assert_eq!(get(None).await.status(), 200);
}

async fn rate_limits(dbs: &Databases) {
    let limits = Limits {
        rates: RateConfig {
            auth_requests_per_minute: 3,
            requests_per_minute: 1_000,
            ..test_limits().rates
        },
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    for _ in 0..3 {
        srv.client().prelogin("someone@example.com").await.unwrap();
    }
    let limited = srv
        .client()
        .prelogin("someone@example.com")
        .await
        .err()
        .unwrap();
    assert_eq!(
        (limited.status().map(|s| s.as_u16()), limited.code()),
        (Some(429), Some("rate_limited"))
    );
    // Everything else has its own, separate budget.
    let pre = reqwest::get(format!("{}/healthz", srv.url)).await.unwrap();
    assert_eq!(pre.status().as_u16(), 200);
    // Without UBS_TRUST_PROXY a spoofed X-Forwarded-For does not buy a fresh budget.
    let spoofed = reqwest::Client::new()
        .post(format!("{}/v1/auth/prelogin", srv.url))
        .header("x-forwarded-for", "203.0.113.9")
        .json(&serde_json::json!({ "login": "someone@example.com" }))
        .send()
        .await
        .unwrap();
    assert_eq!(spoofed.status().as_u16(), 429);
}

/// A file is a request a MiB: its chunks count against their own per-address
/// allowance, so sending one leaves syncing's alone, and the other way round.
async fn file_chunks_have_their_own_rate_limit(dbs: &Databases) {
    let limits = Limits {
        rates: RateConfig {
            requests_per_minute: 25,
            file_chunk_requests_per_minute: 70,
            ..test_limits().rates
        },
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    let login = "chunk-rate@example.com";
    let a = srv.signup(login).await;
    let b = srv.login(login).await;
    // 30 chunks up and 30 down: more than the general allowance on their own.
    let data = vec![7u8; 30 * ubs_proto::FILE_CHUNK_LEN as usize];
    a.send_file(
        &b.device_id,
        "big.bin",
        "",
        data.len() as u64,
        &data[..],
        "laptop",
    )
    .await
    .unwrap();
    let file = match &b.receive_commands().await.unwrap()[..] {
        [(_, Ok(ubs_client::DeviceCommand::File(file)))] => file.clone(),
        other => panic!("expected one file command, got {other:?}"),
    };
    let mut received = Vec::new();
    b.receive_file(&file, &mut received).await.unwrap();
    assert!(received == data);

    // Past the chunks' allowance, chunks are refused, and nothing else is.
    let chunk = format!("{}/v1/blobs/{}/chunks/0", srv.url, uuid::Uuid::new_v4());
    let mut refused = false;
    for _ in 0..200 {
        let resp = reqwest::Client::new()
            .get(&chunk)
            .bearer_auth(b.device_token())
            .send()
            .await
            .unwrap();
        if resp.status().as_u16() == 429 {
            refused = true;
            break;
        }
    }
    assert!(refused, "chunks past their allowance weren't refused");
    a.client.usage().await.unwrap();
}

async fn push_connection_cap(dbs: &Databases) {
    let limits = Limits {
        push: PushConfig {
            max_push_connections_per_account: 2,
            ..test_limits().push
        },
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    let a = srv.signup("ws-cap@example.com").await;
    let _one = push_channel(&a).await;
    let _two = push_channel(&a).await;
    let mut third = ws_raw(&a).await;
    send_json(
        &mut third,
        &ClientMessage::Auth {
            token: a.device_token().to_owned(),
            options: Default::default(),
        },
    )
    .await;
    assert_eq!(
        next_push(&mut third).await,
        None,
        "third connection is refused"
    );
    drop(_one);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let _again = push_channel(&a).await; // a slot freed up
}

async fn purge(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("purge@example.com").await;
    let b = srv.login("purge@example.com").await;
    let raw = |id: &str| RecordUpload {
        id: id.into(),
        schema: 1,
        deleted: false,
        payload: vec![1; 100],
        ttl_secs: Some(60),
    };
    a.client
        .upload_records("history", &[raw("old"), raw("fresh")], None)
        .await
        .unwrap();
    a.push("bookmarks", &[("gone".to_owned(), None)], None)
        .await
        .unwrap();
    a.client
        .send_command(&b.device_id, b"x".to_vec())
        .await
        .unwrap();
    a.offer_pairing(device("p")).await.unwrap();
    sqlx::query("UPDATE records SET ttl_expires = $1 WHERE id = 'old'")
        .bind(past())
        .execute(&srv.db)
        .await
        .unwrap();
    sqlx::query("UPDATE records SET modified = modified - 400 * 86400000 WHERE id = 'gone'")
        .execute(&srv.db)
        .await
        .unwrap();
    let gone_modified: i64 = sqlx::query_scalar("SELECT modified FROM records WHERE id = 'gone'")
        .fetch_one(&srv.db)
        .await
        .unwrap();
    sqlx::query("UPDATE commands SET expires_at = $1")
        .bind(past())
        .execute(&srv.db)
        .await
        .unwrap();
    sqlx::query("UPDATE pairing_channels SET expires_at = $1")
        .bind(past())
        .execute(&srv.db)
        .await
        .unwrap();

    let report = ubs_server::maintenance::purge(&srv.store()).await.unwrap();
    assert_eq!(
        report,
        ubs_server::maintenance::PurgeReport {
            records: 2,
            commands: 1,
            pairing_channels: 1,
            blobs: 0,
        },
        "the expired record and the old tombstone"
    );
    assert_eq!(
        used_bytes(&srv.db, "purge@example.com").await,
        100 + ubs_server::RECORD_OVERHEAD_BYTES,
        "only 'fresh' remains counted"
    );
    assert_eq!(
        ubs_server::maintenance::purge(&srv.store()).await.unwrap(),
        Default::default()
    );

    // Pages say how far tombstones have been purged, so devices that were away
    // longer know to re-read everything. Expired live records don't count.
    let purged = |collection: &'static str| {
        let client = &a.client;
        async move {
            client
                .get_records(collection, &RecordQuery::default())
                .await
                .unwrap()
                .tombstones_purged_until
        }
    };
    assert_eq!(purged("bookmarks").await, gone_modified);
    assert_eq!(purged("history").await, 0);
}

/// One purge over several accounts and collections: each gets back what its own records took, and
/// each collection remembers the newest of its own purged tombstones.
async fn purge_many(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let mut accounts = vec![];
    for login in ["many-a@example.com", "many-b@example.com"] {
        let a = srv.signup(login).await;
        for collection in ["bookmarks", "history"] {
            let batch: Vec<RecordUpload> = (0..6)
                .map(|i| RecordUpload {
                    id: format!("r{i}"),
                    schema: 1,
                    deleted: i < 3,
                    payload: if i < 3 { vec![] } else { vec![1; 50] },
                    ttl_secs: (i == 3 || i == 4).then_some(60),
                })
                .collect();
            a.client
                .upload_records(collection, &batch, None)
                .await
                .unwrap();
        }
        accounts.push((login, a));
    }
    // Two of the three tombstones are old (r2 is not), and r3 has expired (r4 has not). In the second
    // account's history, nothing is due.
    let due = "AND NOT (collection = 'history'
                        AND account_id = (SELECT id FROM accounts WHERE login = 'many-b@example.com'))";
    for sql in [
        format!(
            "UPDATE records SET modified = modified - 400 * 86400000 WHERE id IN ('r0', 'r1') {due}"
        ),
        format!("UPDATE records SET ttl_expires = 1 WHERE id = 'r3' {due}"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&srv.db)
            .await
            .unwrap();
    }
    let newest_old: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT a.login, r.collection, max(r.modified) FROM records r JOIN accounts a ON a.id = r.account_id
         WHERE r.id = 'r1' AND r.modified < a.created_at GROUP BY 1, 2",
    )
    .fetch_all(&srv.db)
    .await
    .unwrap();
    assert_eq!(newest_old.len(), 3);

    let report = ubs_server::maintenance::purge(&srv.store()).await.unwrap();
    assert_eq!(report.records, 9);
    for (login, a) in &accounts {
        let mut left = 0;
        for collection in ["bookmarks", "history"] {
            let page = a
                .client
                .get_records(collection, &RecordQuery::default())
                .await
                .unwrap();
            let marker = newest_old
                .iter()
                .find(|(l, c, _)| l == login && c == collection)
                .map_or(0, |n| n.2);
            assert_eq!(page.tombstones_purged_until, marker, "{login} {collection}");
            let mut ids: Vec<_> = page.records.iter().map(|r| r.id.as_str()).collect();
            ids.sort_unstable();
            let kept: &[&str] = if marker == 0 {
                &["r0", "r1", "r2", "r3", "r4", "r5"]
            } else {
                &["r2", "r4", "r5"]
            };
            // An expired record isn't listed, purged or not; here none is left unpurged.
            assert_eq!(ids, kept, "{login} {collection}");
            left += page
                .records
                .iter()
                .map(|r| r.payload.len() as i64 + ubs_server::RECORD_OVERHEAD_BYTES)
                .sum::<i64>();
        }
        assert_eq!(used_bytes(&srv.db, login).await, left, "{login}");
    }
}

async fn restores_start_an_epoch(dbs: &Databases) {
    use ubs_server::store::OpsStore;
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("epoch@example.com").await;
    let page = |collection: &'static str| {
        let client = &a.client;
        async move {
            client
                .get_records(collection, &RecordQuery::default())
                .await
                .unwrap()
        }
    };
    let pushed = a.push("bookmarks", &[rec("x", "1")], None).await.unwrap();
    let before = page("bookmarks").await;
    assert!(!before.epoch.is_empty());
    assert_eq!(before.restored_until, 0);

    // A server starting on a database that has an epoch keeps it.
    assert!(!srv.store().start_sync_epoch(false).await.unwrap());
    assert_eq!(page("bookmarks").await.epoch, before.epoch);

    // A backup restored without the marker (or `admin restored`) starts a new
    // one, and records where each collection stood.
    sqlx::query("DELETE FROM restore_marker")
        .execute(&srv.db)
        .await
        .unwrap();
    assert!(srv.store().start_sync_epoch(false).await.unwrap());
    let after = page("bookmarks").await;
    assert_ne!(after.epoch, before.epoch);
    assert_eq!(after.restored_until, pushed.modified);
    assert!(srv.store().start_sync_epoch(true).await.unwrap());
    assert_ne!(page("bookmarks").await.epoch, after.epoch);
    // Collections that don't exist yet have nothing to restore.
    assert_eq!(page("history").await.restored_until, 0);

    // Restoring one account leaves the others' epochs alone.
    let b = srv.signup("epoch-b@example.com").await;
    b.push("bookmarks", &[rec("y", "1")], None).await.unwrap();
    let b_page = || async {
        b.client
            .get_records("bookmarks", &RecordQuery::default())
            .await
            .unwrap()
    };
    let (a_before, b_before) = (page("bookmarks").await, b_page().await);
    assert_ne!(a_before.epoch, b_before.epoch, "each account has its own");
    let more = a.push("bookmarks", &[rec("x", "2")], None).await.unwrap();
    assert!(
        srv.store()
            .start_account_epoch("epoch@example.com")
            .await
            .unwrap()
    );
    let a_after = page("bookmarks").await;
    assert_ne!(a_after.epoch, a_before.epoch);
    assert_eq!(a_after.restored_until, more.modified);
    let b_after = b_page().await;
    assert_eq!(b_after.epoch, b_before.epoch);
    assert_eq!(b_after.restored_until, b_before.restored_until);
    assert!(
        !srv.store()
            .start_account_epoch("nobody@example.com")
            .await
            .unwrap()
    );
}

/// The server's own backups: a complete copy marked as a backup, so a server
/// started on one tells devices to upload what it lacks.
async fn backup_and_restore(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("backup@example.com").await;
    let pushed = a
        .push("bookmarks", &[rec("x", "1"), rec("y", "2")], None)
        .await
        .unwrap();
    let epoch: String = sqlx::query_scalar("SELECT sync_epoch FROM accounts")
        .fetch_one(&srv.db)
        .await
        .unwrap();

    let dir = dbs.fresh_path().with_extension("backups");
    let path = ubs_server::store::backup::run(&srv.store(), &dir, 3)
        .await
        .unwrap();
    let name = path.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("ubs-") && name.ends_with("Z.db"), "{name}");
    assert!(!dir.join(format!("{name}.tmp")).exists());
    // Writes after the backup are what a restore loses.
    a.push("bookmarks", &[rec("z", "3")], None).await.unwrap();

    let restored = Store::connect(&path, 2).await.unwrap();
    let (records, restored_epoch, restored_until): (i64, String, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM records), (SELECT sync_epoch FROM accounts),
                (SELECT restored_until FROM collections WHERE name = 'bookmarks')",
    )
    .fetch_one(restored.sqlite().unwrap().pool())
    .await
    .unwrap();
    assert_eq!(
        records, 2,
        "the copy holds what was there when it was taken"
    );
    assert_ne!(
        restored_epoch, epoch,
        "a restored backup starts a new epoch"
    );
    assert_eq!(restored_until, pushed.modified);
    restored.close().await;
}

async fn health_metrics_admin(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    assert_eq!(
        reqwest::get(format!("{}/healthz", srv.url))
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );
    let a = srv.signup("admin@example.com").await;
    a.push("secret-collection", &[rec("t", "x")], None)
        .await
        .unwrap();

    let metrics = srv.metrics().await;
    assert!(metrics.contains("ubs_accounts 1"), "{metrics}");
    assert!(metrics.contains("# TYPE ubs_http_responses_total counter"));
    assert!(metrics.contains(&format!(
        "ubs_build_info{{version=\"{}\"}} 1\n",
        env!("CARGO_PKG_VERSION")
    )));
    // Labelled by route template, never by the path a client sent.
    let upload = "method=\"POST\",route=\"/v1/collections/{name}\"";
    assert!(
        metrics.contains(&format!(
            "ubs_http_request_duration_seconds_count{{{upload}}} 1\n"
        )),
        "{metrics}"
    );
    assert!(metrics.contains(&format!(
        "ubs_http_request_duration_seconds_bucket{{{upload},le=\"+Inf\"}} 1\n"
    )));
    for secret in ["admin@example.com", "secret-collection"] {
        assert!(!metrics.contains(secret), "no user data in metrics");
    }

    // What `ubs-server admin metrics` shows of it.
    let client = reqwest::Client::new();
    let first = ubs_server::metrics_view::fetch(&client, &srv.metrics_url)
        .await
        .unwrap();
    a.push("secret-collection", &[rec("u", "y")], None)
        .await
        .unwrap();
    let second = ubs_server::metrics_view::fetch(&client, &srv.metrics_url)
        .await
        .unwrap();
    let screen = ubs_server::metrics_view::render(
        &second,
        Some((&first, std::time::Duration::from_secs(1))),
        std::time::SystemTime::now(),
        &srv.metrics_url,
    );
    for part in [
        "Server",
        "Traffic",
        "Latency, last 1s",
        "Sync",
        "Housekeeping",
    ] {
        assert!(screen.contains(part), "{part} in\n{screen}");
    }
    let route = screen
        .lines()
        .find(|l| l.trim_start().starts_with("POST /v1/collections/{name}"))
        .unwrap_or_else(|| panic!("upload latency in\n{screen}"));
    assert_eq!(route.split_whitespace().nth(2), Some("1"), "{screen}");
    let records = screen
        .lines()
        .find(|l| l.trim_start().starts_with("records uploaded"))
        .unwrap();
    assert_eq!(
        records.split_whitespace().collect::<Vec<_>>(),
        ["records", "uploaded", "1.0", "2"]
    );

    let accounts = ubs_server::admin::list_accounts(&srv.store())
        .await
        .unwrap();
    assert_eq!(
        (accounts[0].login.as_str(), accounts[0].devices),
        ("admin@example.com", 1)
    );
    ubs_server::admin::delete_account(&srv.store(), "ADMIN@example.com")
        .await
        .unwrap();
    assert!(
        ubs_server::admin::list_accounts(&srv.store())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        ubs_server::admin::delete_account(&srv.store(), "admin@example.com")
            .await
            .is_err()
    );
}

async fn recovery(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let (first, recovery_key) = Session::signup(srv.client(), "rec@example.com", PASS, device("a"))
        .await
        .unwrap();
    first.push("tabs", &[rec("t", "kept")], None).await.unwrap();

    let wrong = ubs_crypto::RecoveryKey::generate().to_display();
    let bad = Session::recover(
        srv.client(),
        "rec@example.com",
        &wrong,
        "new passphrase!",
        device("x"),
    )
    .await;
    assert_eq!(bad.err().unwrap().code(), Some("invalid_credentials"));
    let unknown = Session::recover(
        srv.client(),
        "nobody@example.com",
        &recovery_key,
        "x",
        device("x"),
    )
    .await;
    assert_eq!(unknown.err().unwrap().code(), Some("invalid_credentials"));

    let recovered = Session::recover(
        srv.client(),
        "rec@example.com",
        &recovery_key.to_lowercase(),
        "new passphrase!",
        device("r"),
    )
    .await
    .unwrap();
    assert_eq!(
        recovered.account_key.as_bytes(),
        first.account_key.as_bytes(),
        "same account key, data still readable"
    );
    assert_eq!(
        recovered.pull("tabs", 0, None).await.unwrap().records[0].data,
        b"kept"
    );
    assert_eq!(
        first.client.collections().await.err().unwrap().code(),
        Some("unauthorized"),
        "recovery signs out other devices"
    );

    let old = Session::login(srv.client(), "rec@example.com", PASS, device("x")).await;
    assert_eq!(old.err().unwrap().code(), Some("invalid_credentials"));
    Session::login(
        srv.client(),
        "rec@example.com",
        "new passphrase!",
        device("x"),
    )
    .await
    .unwrap();
    // The recovery key keeps working after a recovery.
    Session::recover(
        srv.client(),
        "rec@example.com",
        &recovery_key,
        "third passphrase",
        device("y"),
    )
    .await
    .unwrap();
}

async fn change_passphrase(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("chg@example.com").await;
    let before = a.client.me().await.unwrap();
    // A wrong passphrase is caught before anything is sent.
    let wrong = a
        .change_passphrase("not the passphrase", "new one", false)
        .await;
    assert!(matches!(wrong, Err(ClientError::WrongPassphrase)));

    // So is a server handing out a salt of its choosing, or weakened
    // parameters, to get an auth key that is cheaper to crack.
    let tampered = |sql: &'static str| {
        let db = srv.db.clone();
        async move { sqlx::query(sql).execute(&db).await.unwrap() }
    };
    tampered("UPDATE accounts SET kdf_salt = zeroblob(16)").await;
    let swapped = a.change_passphrase(PASS, "new one", false).await;
    assert!(matches!(swapped, Err(ClientError::WrongPassphrase)));
    sqlx::query("UPDATE accounts SET kdf_salt = $1")
        .bind(&before.salt)
        .execute(&srv.db)
        .await
        .unwrap();
    tampered("UPDATE accounts SET kdf_m_cost = 19456, kdf_t_cost = 2").await;
    let weakened = a.change_passphrase(PASS, "new one", false).await;
    assert!(matches!(
        weakened,
        Err(ClientError::Crypto(ubs_crypto::Error::WeakKdfParams))
    ));
    tampered("UPDATE accounts SET kdf_m_cost = 65536, kdf_t_cost = 3").await;
    tampered("UPDATE accounts SET kdf_alg = 'scrypt'").await;
    let unknown = a.change_passphrase(PASS, "new one", false).await;
    assert!(matches!(
        unknown,
        Err(ClientError::Crypto(ubs_crypto::Error::UnsupportedKdf))
    ));
    tampered("UPDATE accounts SET kdf_alg = 'argon2id'").await;

    a.change_passphrase(PASS, "a brand new passphrase", false)
        .await
        .unwrap();
    let after = a.client.me().await.unwrap();
    assert_ne!(after.salt, before.salt);
    assert_ne!(after.wrapped_ak, before.wrapped_ak);
    let b = Session::login(
        srv.client(),
        "chg@example.com",
        "a brand new passphrase",
        device("b"),
    )
    .await
    .unwrap();
    assert_eq!(b.account_key.as_bytes(), a.account_key.as_bytes());
    assert!(
        Session::login(srv.client(), "chg@example.com", PASS, device("c"))
            .await
            .is_err()
    );
    assert!(
        a.client.collections().await.is_ok() && b.client.collections().await.is_ok(),
        "other devices stay by default"
    );

    // Optionally every other device is signed out.
    a.change_passphrase("a brand new passphrase", "and another one", true)
        .await
        .unwrap();
    assert!(a.client.collections().await.is_ok());
    assert_eq!(
        b.client.collections().await.err().unwrap().code(),
        Some("unauthorized")
    );
}

async fn login_throttle(dbs: &Databases) {
    let limits = Limits {
        rates: RateConfig {
            login_failures_per_minute: 3,
            ..test_limits().rates
        },
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    let a = srv.signup("throttle@example.com").await;
    srv.signup("bystander@example.com").await;
    for _ in 0..3 {
        let bad = Session::login(
            srv.client(),
            "throttle@example.com",
            "wrong passphrase",
            device("x"),
        )
        .await;
        assert_eq!(bad.err().unwrap().code(), Some("invalid_credentials"));
    }
    // Even the right passphrase is refused until the minute is up...
    let locked = Session::login(srv.client(), "throttle@example.com", PASS, device("x")).await;
    assert_eq!(locked.err().unwrap().code(), Some("too_many_attempts"));
    // ...other logins are unaffected, and a throttled device token can't be used to guess either.
    Session::login(srv.client(), "bystander@example.com", PASS, device("x"))
        .await
        .unwrap();
    for _ in 0..3 {
        // Straight to the server, as a stolen token would be used.
        let bad = a
            .client
            .delete_account(&DeleteAccountRequest {
                auth_key: vec![0; 32],
            })
            .await;
        assert_eq!(bad.err().unwrap().code(), Some("invalid_credentials"));
    }
    assert_eq!(
        a.delete_account(PASS).await.err().unwrap().code(),
        Some("too_many_attempts")
    );
    // Unknown logins are throttled identically, so this reveals nothing about which exist.
    for _ in 0..3 {
        let bad = Session::login(srv.client(), "nobody@example.com", PASS, device("x")).await;
        assert_eq!(bad.err().unwrap().code(), Some("invalid_credentials"));
    }
    let locked = Session::login(srv.client(), "nobody@example.com", PASS, device("x")).await;
    assert_eq!(locked.err().unwrap().code(), Some("too_many_attempts"));

    // Each refusal is counted by what was guessed, without saying whose login.
    let metrics = srv.metrics().await;
    for line in [
        "ubs_guesses_throttled_total{kind=\"login\"} 2",
        "ubs_guesses_throttled_total{kind=\"passphrase\"} 1",
        "ubs_guesses_throttled_total{kind=\"recovery\"} 0",
    ] {
        assert!(metrics.contains(line), "{line} in\n{metrics}");
    }
    assert!(!metrics.contains("example.com"), "no logins in metrics");
}

async fn pairing(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let existing = srv.signup("pair@example.com").await;
    let mut offer = existing.offer_pairing(device("Desktop")).await.unwrap();
    assert!(!offer.poll().await.unwrap(), "nobody has joined yet");
    assert_eq!(offer.link(), format!("{}/pair#{}", srv.url, offer.code));
    // The link opens a help page for phones that scan it with the camera app.
    let help = reqwest::get(format!("{}/pair", srv.url)).await.unwrap();
    assert_eq!(help.status(), 200);
    assert!(
        help.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    assert_eq!(help.headers()["cache-control"], "no-store");
    assert_eq!(help.headers()["x-content-type-options"], "nosniff");
    assert!(help.text().await.unwrap().contains("Pair with a device"));

    // Codes are typed in any case.
    let mut joined = JoinedPairing::join(
        srv.client(),
        &offer.code.to_string().to_lowercase(),
        device("Paired laptop"),
    )
    .await
    .unwrap();
    assert_eq!(joined.offer.login, "pair@example.com");
    // The channel ID says which cell opened it, so a router can send the new device there.
    assert_eq!(
        ubs_proto::cell::channel_cell(offer.code.channel_id()).as_deref(),
        Some(CELL)
    );
    assert_eq!(joined.offer.device.name, "Desktop");
    assert!(joined.sas().is_none(), "no keys exchanged yet");
    assert!(joined.poll().await.unwrap().is_none(), "no answer yet");

    // The server holds both names only sealed, and only hashes of the join and device tokens.
    let (existing_meta, new_meta, join_hash, token_hash): (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) =
        sqlx::query_as(
            "SELECT existing_meta, new_meta, join_hash, token_hash FROM pairing_channels",
        )
        .fetch_one(&srv.db)
        .await
        .unwrap();
    for (blob, text) in [(&existing_meta, b"pair@"), (&new_meta, b"Paire")] {
        assert!(
            !blob.windows(5).any(|w| w == text),
            "pairing details stored in plaintext"
        );
    }
    assert_ne!(join_hash, offer.code.join_token().as_bytes());
    assert_eq!(token_hash.len(), 32);

    // The offering device answers the commitment; only then does the joiner reveal its key.
    assert!(
        !offer.poll().await.unwrap(),
        "answered, joiner not revealed"
    );
    assert!(
        joined.poll().await.unwrap().is_none(),
        "revealed, not approved"
    );
    assert!(offer.poll().await.unwrap());
    assert_eq!(
        offer.new_device.as_ref().map(|d| d.name.as_str()),
        Some("Paired laptop")
    );
    // A retry after a lost response must not end the pairing; a different key is still refused.
    let (offered_key, revealed_key): (Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT existing_public_key, new_public_key FROM pairing_channels")
            .fetch_one(&srv.db)
            .await
            .unwrap();
    let channel_id = offer.code.channel_id().to_owned();
    existing
        .client
        .pairing_respond(&channel_id, offered_key)
        .await
        .unwrap();
    let other_key = existing
        .client
        .pairing_respond(&channel_id, vec![9; ubs_crypto::pairing::PUBLIC_KEY_LEN])
        .await;
    assert_eq!(rejection(other_key).1, "not_found");
    srv.client()
        .pairing_reveal(&channel_id, joined.token(), revealed_key)
        .await
        .unwrap();
    let sas = joined.sas().unwrap().to_owned();
    assert!(offer.check_sas(&format!("{} {}", &sas[..3], &sas[3..])));
    let wrong = format!("{:06}", (sas.parse::<u32>().unwrap() + 1) % 1_000_000);
    assert!(!offer.check_sas(&wrong));

    offer.approve(None).await.unwrap();
    let (paired, keys) = joined.poll().await.unwrap().expect("approved");
    assert_eq!(
        paired.account_key.as_bytes(),
        existing.account_key.as_bytes()
    );
    assert_eq!(paired.login, "pair@example.com");
    assert_eq!(keys.login, "pair@example.com");
    let names: Vec<_> = existing
        .devices()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|d| d.meta)
        .map(|m| m.name)
        .collect();
    assert!(names.contains(&"Paired laptop".to_owned()));
    // The new device signs in with the token it made itself, in the offer's
    // cell; the server only had the hash of its secret.
    assert!(paired.device_token().starts_with("c7."));
    assert_eq!(paired.client.devices().await.unwrap().len(), 2);
    let stored: Vec<Vec<u8>> = sqlx::query_scalar("SELECT token_hash FROM devices WHERE id = $1")
        .bind(uuid::Uuid::parse_str(&paired.device_id).unwrap())
        .fetch_all(&srv.db)
        .await
        .unwrap();
    assert_eq!(stored, vec![token_hash]);
    paired
        .push("tabs", &[rec("t", "from paired")], None)
        .await
        .unwrap();
    assert_eq!(
        existing.pull("tabs", 0, None).await.unwrap().records.len(),
        1
    );

    // The channel (and the token it held) is gone once collected.
    assert_eq!(joined.poll().await.err().unwrap().code(), Some("not_found"));
    let leftover: i64 = sqlx::query_scalar("SELECT count(*) FROM pairing_channels")
        .fetch_one(&srv.db)
        .await
        .unwrap();
    assert_eq!(leftover, 0);
}

/// A join request for `code`'s channel, as a new device would send it.
/// Runs the key exchange: the offering device answers the commitment, the joiner reveals its key.
async fn exchange(offer: &mut ubs_client::OfferedPairing<'_>, joined: &mut JoinedPairing) {
    assert!(!offer.poll().await.unwrap());
    assert!(joined.poll().await.unwrap().is_none());
    assert!(offer.poll().await.unwrap());
}

fn join_request(code: &PairingCode, token_hash: Vec<u8>) -> PairingJoin {
    PairingJoin {
        public_key_hash: vec![2; 32],
        token_hash,
        meta: code.seal_device_info(Role::NewDevice, b"{}"),
    }
}

async fn pairing_access(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let owner = srv.signup("pair-acl@example.com").await;
    let other_device = srv.login("pair-acl@example.com").await;
    let stranger = srv.signup("pair-stranger@example.com").await;
    let fresh = srv.client();

    // Offering needs a signed-in device.
    let anonymous = fresh
        .pairing_offer(&PairingOffer {
            meta: vec![2; 64],
            join_hash: vec![3; 32],
        })
        .await;
    assert_eq!(rejection(anonymous).0, Some(401));

    let offer = owner.offer_pairing(device("owner")).await.unwrap();
    let channel = offer.code.channel_id().to_owned();
    let request = join_request(&offer.code, vec![7; 32]);

    // Joining needs the code's join token, not just the channel ID; a missing
    // token looks the same as a wrong one.
    let guess = fresh.pairing_join(&channel, "guess", &request).await;
    assert_eq!(rejection(guess), (Some(404), "not_found".into()));
    let no_header = reqwest::Client::new()
        .post(format!("{}/v1/pairing/{channel}/join", srv.url))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(no_header.status(), 404);
    // Junk or unpadded (version 1) details are refused, from either side.
    for version in [9, 1] {
        let joining = PairingJoin {
            meta: vec![version; 100],
            ..join_request(&offer.code, vec![7; 32])
        };
        let joining = fresh
            .pairing_join(&channel, &offer.code.join_token(), &joining)
            .await;
        assert_eq!(rejection(joining), bad_request());
        let offering = PairingOffer {
            meta: vec![version; 100],
            join_hash: vec![3; 32],
        };
        let offering = owner.client.pairing_offer(&offering).await;
        assert_eq!(rejection(offering), bad_request());
    }

    // Only the device that offered sees who joined or can withdraw the offer.
    for other in [&other_device, &stranger] {
        let status = other.client.pairing_status(&channel).await;
        assert_eq!(rejection(status).1, "not_found");
        let cancel = other.client.pairing_cancel(&channel).await;
        assert_eq!(rejection(cancel).1, "not_found");
    }

    let mut joined = JoinedPairing::join(srv.client(), &offer.code.to_string(), device("new"))
        .await
        .unwrap();
    // Only one device can join; only someone holding the code learns that.
    let again = fresh
        .pairing_join(&channel, &offer.code.join_token(), &request)
        .await;
    assert_eq!(rejection(again), (Some(409), "already_joined".into()));
    let again_guess = fresh.pairing_join(&channel, "guess", &request).await;
    assert_eq!(rejection(again_guess).1, "not_found");

    // Nobody else can complete it, even from the same account.
    let hijack = other_device
        .client
        .pairing_complete(&channel, vec![0; ubs_crypto::pairing::MLKEM768_CT_LEN + 73], None)
        .await;
    assert_eq!(rejection(hijack).1, "not_found");
    // The result needs the new device's own token.
    let wrong_token = fresh.pairing_result(&channel, "guess").await;
    assert_eq!(rejection(wrong_token).1, "not_found");

    // A key other than the one committed to is refused, so a relay can't swap it after the fact.
    let token = joined.token().to_owned();
    owner
        .client
        .pairing_respond(&channel, vec![5; ubs_crypto::pairing::PUBLIC_KEY_LEN])
        .await
        .unwrap();
    let swapped = fresh
        .pairing_reveal(&channel, &token, vec![6; ubs_crypto::pairing::PUBLIC_KEY_LEN])
        .await;
    assert_eq!(rejection(swapped).1, "not_found");

    // Withdrawing (after a mistyped number) ends it for the new device too.
    offer.cancel().await.unwrap();
    assert_eq!(joined.poll().await.err().unwrap().code(), Some("not_found"));
    let status = owner.client.pairing_status(&channel).await;
    assert_eq!(rejection(status).1, "not_found");

    // Once approved, the offer can't be withdrawn: the device is registered.
    let mut offer = owner.offer_pairing(device("owner")).await.unwrap();
    let mut joined = JoinedPairing::join(srv.client(), &offer.code.to_string(), device("new"))
        .await
        .unwrap();
    exchange(&mut offer, &mut joined).await;
    let channel = offer.code.channel_id().to_owned();
    offer.approve(None).await.unwrap();
    let late = owner.client.pairing_cancel(&channel).await;
    assert_eq!(rejection(late).1, "not_found");

    // A device removed while its offer is open can't approve it.
    let doomed = srv.login("pair-acl@example.com").await;
    let mut offer = doomed.offer_pairing(device("doomed")).await.unwrap();
    let mut joined = JoinedPairing::join(srv.client(), &offer.code.to_string(), device("new"))
        .await
        .unwrap();
    exchange(&mut offer, &mut joined).await;
    owner.client.revoke_device(&doomed.device_id).await.unwrap();
    assert_eq!(rejection(offer.approve(None).await).0, Some(401));

    // Expired offers are gone.
    let offer = owner.offer_pairing(device("owner")).await.unwrap();
    sqlx::query("UPDATE pairing_channels SET expires_at = $1")
        .bind(past())
        .execute(&srv.db)
        .await
        .unwrap();
    let joined = JoinedPairing::join(srv.client(), &offer.code.to_string(), device("late")).await;
    assert_eq!(joined.err().unwrap().code(), Some("not_found"));
    let status = owner.client.pairing_status(offer.code.channel_id()).await;
    assert_eq!(rejection(status).1, "not_found");

    // Unknown channel with a real device's token hash must answer 404, not 409 token_in_use.
    let (_, secret) = ubs_proto::cell::split_token(owner.device_token()).unwrap();
    let owner_token_hash = sha2::Sha256::digest(secret.as_bytes()).to_vec();
    let probe = srv
        .client()
        .pairing_join(
            "ABAAAAAAAAAAAAAAAA",
            "wrong-join-token",
            &ubs_proto::PairingJoin {
                public_key_hash: vec![1; 32],
                token_hash: owner_token_hash,
                meta: vec![ubs_crypto::ENVELOPE_V2; 64],
            },
        )
        .await;
    assert_eq!(rejection(probe).1, "not_found");
}

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn ws_raw(session: &Session) -> Ws {
    tokio_tungstenite::connect_async(session.client.push_url())
        .await
        .expect("ws connect")
        .0
}

async fn send_json(ws: &mut Ws, msg: &ClientMessage) {
    ws.send(Message::text(serde_json::to_string(msg).unwrap()))
        .await
        .unwrap();
}

/// Connects and authenticates a device's push channel.
async fn push_channel(session: &Session) -> Ws {
    let mut ws = ws_raw(session).await;
    send_json(
        &mut ws,
        &ClientMessage::Auth {
            token: session.device_token().to_owned(),
            options: Default::default(),
        },
    )
    .await;
    assert_eq!(next_push(&mut ws).await, Some(PushMessage::Ready));
    ws
}

/// The next push message, or `None` if the server closed the connection.
async fn next_push(ws: &mut Ws) -> Option<PushMessage> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match ws.next().await? {
                Ok(Message::Text(t)) => return Some(serde_json::from_str(&t).expect("push JSON")),
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => continue,
            }
        }
    })
    .await
    .expect("timed out waiting for a push message")
}

async fn assert_silent(ws: &mut Ws) {
    let quiet = tokio::time::timeout(std::time::Duration::from_millis(300), ws.next()).await;
    assert!(quiet.is_err(), "unexpected push message: {quiet:?}");
}

/// Writes take turns on the one writer connection: none is refused as busy,
/// none reuses a timestamp, and the storage total matches what is stored.
async fn concurrent_writes_serialize(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("parallel@example.com").await;
    let b = srv.login("parallel@example.com").await;
    let uploads = (0..24).map(|i| {
        let a = &a;
        async move {
            let id = format!("r{i}");
            a.push("history", &[rec(&id, "x".repeat(i).as_str())], None)
                .await
                .unwrap()
                .modified
        }
    });
    let sends = (0..8).map(|_| async {
        a.client
            .send_command(&b.device_id, b"tab".to_vec())
            .await
            .unwrap();
    });
    let (mut times, _) = futures_util::future::join(
        futures_util::future::join_all(uploads),
        futures_util::future::join_all(sends),
    )
    .await;
    times.sort();
    times.dedup();
    assert_eq!(times.len(), 24, "every write got its own timestamp");
    assert_eq!(b.client.commands().await.unwrap().len(), 8);
    let stored: i64 = sqlx::query_scalar("SELECT sum(length(payload) + $1) FROM records")
        .bind(ubs_server::RECORD_OVERHEAD_BYTES)
        .fetch_one(&srv.db)
        .await
        .unwrap();
    assert_eq!(used_bytes(&srv.db, "parallel@example.com").await, stored);
}

/// Sending to a device while it is being revoked: either outcome is fine; an
/// internal error or a retry-later answer is not.
async fn send_while_revoking(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("race@example.com").await;
    for _ in 0..12 {
        let target = srv.login("race@example.com").await;
        let sends = (0..8).map(|_| {
            let client = a.client.clone();
            let id = target.device_id.clone();
            async move { client.send_command(&id, b"x".to_vec()).await }
        });
        let revoke = a.client.revoke_device(&target.device_id);
        let (results, revoked) = tokio::join!(futures_util::future::join_all(sends), revoke);
        revoked.unwrap();
        for result in results {
            if let Err(e) = result {
                assert!(
                    !matches!(e.code(), Some("internal" | "busy")),
                    "send raced a revoke and failed: {e:?}"
                );
            }
        }
    }
}

async fn commands(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("cmd@example.com").await;
    let b = srv.login("cmd@example.com").await;
    let (mut channel, _) = tunnel(&b, None).await;

    let sent = a
        .client
        .send_command(&b.device_id, b"encrypted open-tab".to_vec())
        .await
        .unwrap();
    assert!(
        a.client.commands().await.unwrap().is_empty(),
        "sender's own queue is untouched"
    );
    let inbox = b.client.commands().await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(
        (inbox[0].id.as_str(), inbox[0].sender_device.as_str()),
        (sent.id.as_str(), a.device_id.as_str())
    );
    assert_eq!(inbox[0].payload, b"encrypted open-tab");
    // A channel that carries requests brings the command itself.
    assert_eq!(
        next_tunnelled(&mut channel).await,
        Some(TunnelMessage::Command(Box::new(inbox[0].clone())))
    );

    // The state a full sync asks for carries them too, with the account's usage and limits.
    let state = b.client.state(None).await.unwrap();
    assert_eq!(state.commands, inbox);
    assert!(a.client.state(None).await.unwrap().commands.is_empty());
    let usage = b.client.usage().await.unwrap();
    assert!(usage.quota_bytes > 0);
    assert_eq!(state.usage, usage);

    // Only the target can acknowledge.
    assert_eq!(
        a.client.ack_command(&sent.id).await.err().unwrap().code(),
        Some("not_found")
    );
    b.client.ack_command(&sent.id).await.unwrap();
    assert!(b.client.commands().await.unwrap().is_empty());

    // Commands stay strictly FIFO even within the same millisecond or across a clock step back.
    let first = a
        .client
        .send_command(&b.device_id, b"first".to_vec())
        .await
        .unwrap();
    sqlx::query("UPDATE commands SET created_at = created_at + 60000 WHERE id = $1")
        .bind(uuid::Uuid::parse_str(&first.id).unwrap())
        .execute(&srv.db)
        .await
        .unwrap();
    let second = a
        .client
        .send_command(&b.device_id, b"second".to_vec())
        .await
        .unwrap();
    let ordered = b.client.commands().await.unwrap();
    assert_eq!(
        ordered.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        vec![first.id.as_str(), second.id.as_str()]
    );
    assert!(ordered[1].created > ordered[0].created);
    b.client.ack_command(&first.id).await.unwrap();
    b.client.ack_command(&second.id).await.unwrap();

    // Expired commands are hidden; revoking the target drops its queue.
    a.client
        .send_command(&b.device_id, b"old".to_vec())
        .await
        .unwrap();
    sqlx::query("UPDATE commands SET expires_at = $1")
        .bind(past())
        .execute(&srv.db)
        .await
        .unwrap();
    assert!(b.client.commands().await.unwrap().is_empty());
    a.client
        .send_command(&b.device_id, b"pending".to_vec())
        .await
        .unwrap();
    a.client.revoke_device(&b.device_id).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM commands")
        .fetch_one(&srv.db)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// A file goes up in sealed chunks, only its target can read it, and the target
/// deleting it gives the storage back.
async fn files(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let login = "files@example.com";
    let a = srv.signup(login).await;
    let b = srv.login(login).await;
    let before = used_bytes(&srv.db, login).await;

    // Two full chunks and a bit, so the last chunk is short.
    let data: Vec<u8> = (0..2 * ubs_proto::FILE_CHUNK_LEN as usize + 123)
        .map(|i| (i % 251) as u8)
        .collect();
    a.send_file(
        &b.device_id,
        "photo.jpg",
        "image/jpeg",
        data.len() as u64,
        &data[..],
        "laptop",
    )
    .await
    .unwrap();
    assert!(
        used_bytes(&srv.db, login).await > before + data.len() as i64,
        "the waiting file counts against the quota"
    );
    // Chunks are files beside the database, not rows in it.
    let files = files_dir(&srv.db).await;
    let blob_dirs = || {
        std::fs::read_dir(&files)
            .map(|d| d.map(|e| e.unwrap().path()).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let [blob_dir] = &blob_dirs()[..] else {
        panic!("expected one file's chunks, got {:?}", blob_dirs());
    };
    let stored = std::fs::read(blob_dir.join("0")).unwrap();
    assert_eq!(
        stored.len() as u64,
        ubs_proto::sealed_chunk_len(data.len() as u64, 0).unwrap()
    );
    assert!(
        !stored.windows(64).any(|w| w == &data[..64]),
        "the server stores ciphertext"
    );

    let inbox = b.receive_commands().await.unwrap();
    let file = match &inbox[..] {
        [(_, Ok(ubs_client::DeviceCommand::File(file)))] => file.clone(),
        other => panic!("expected one file command, got {other:?}"),
    };
    assert_eq!(
        (file.name.as_str(), file.mime.as_str(), file.size),
        ("photo.jpg", "image/jpeg", data.len() as u64)
    );
    // Only the target can read it, not even the sender.
    assert_eq!(
        a.client
            .get_blob_chunk(&file.blob_id, 0)
            .await
            .err()
            .unwrap()
            .code(),
        Some("not_found")
    );
    let mut received = Vec::new();
    b.receive_file(&file, &mut received).await.unwrap();
    assert_eq!(received, data);
    let metrics = srv.metrics().await;
    let sealed: u64 = (0..ubs_proto::file_chunk_count(data.len() as u64))
        .map(|n| ubs_proto::sealed_chunk_len(data.len() as u64, n).unwrap())
        .sum();
    for line in [
        "ubs_files_created_total 1".to_owned(),
        format!("ubs_file_bytes_uploaded_total {sealed}"),
        format!("ubs_file_bytes_downloaded_total {sealed}"),
    ] {
        assert!(
            metrics.contains(&format!("{line}\n")),
            "{line} in\n{metrics}"
        );
    }
    assert_eq!(
        used_bytes(&srv.db, login).await,
        before,
        "receiving deleted the file and gave its storage back"
    );
    assert!(blob_dirs().is_empty(), "and its chunks with it");
    assert_eq!(
        b.client
            .get_blob_chunk(&file.blob_id, 0)
            .await
            .err()
            .unwrap()
            .code(),
        Some("not_found")
    );

    // An empty file is one empty chunk.
    a.send_file(
        &b.device_id,
        "empty.txt",
        "text/plain",
        0,
        &[][..],
        "laptop",
    )
    .await
    .unwrap();
    let inbox = b.receive_commands().await.unwrap();
    let Some((_, Ok(ubs_client::DeviceCommand::File(empty)))) = inbox.last() else {
        panic!("no empty file arrived");
    };
    let mut received = Vec::new();
    b.receive_file(empty, &mut received).await.unwrap();
    assert!(received.is_empty());

    // A file that turns out shorter than its size fails, and its upload is deleted.
    let before = used_bytes(&srv.db, login).await;
    let short = vec![1u8; ubs_proto::FILE_CHUNK_LEN as usize + 10];
    let size = 2 * ubs_proto::FILE_CHUNK_LEN;
    let sent = a
        .send_file(&b.device_id, "short.bin", "", size, &short[..], "laptop")
        .await;
    assert!(matches!(sent, Err(ubs_client::ClientError::Io(_))));
    assert_eq!(used_bytes(&srv.db, login).await, before);
    assert!(blob_dirs().is_empty());

    // Unfinished uploads expire within the hour, and purging gives their storage back.
    let half = a.client.create_blob(&b.device_id, 2_000_000).await.unwrap();
    let first = vec![0u8; ubs_proto::sealed_chunk_len(2_000_000, 0).unwrap() as usize];
    assert!(!a.client.put_blob_chunk(&half.id, 0, first).await.unwrap());
    assert_eq!(blob_dirs().len(), 1);
    assert_eq!(
        b.client
            .get_blob_chunk(&half.id, 0)
            .await
            .err()
            .unwrap()
            .code(),
        Some("not_found"),
        "an unfinished file can't be read"
    );
    sqlx::query("UPDATE blobs SET expires_at = $1")
        .bind(past())
        .execute(&srv.db)
        .await
        .unwrap();
    let report = ubs_server::maintenance::purge(&srv.store()).await.unwrap();
    assert_eq!(report.blobs, 1);
    assert_eq!(used_bytes(&srv.db, login).await, before);
    assert!(blob_dirs().is_empty(), "purging removed its chunks");

    // Revoking the target deletes what was waiting for it.
    let waiting = a.client.create_blob(&b.device_id, 10).await.unwrap();
    assert!(
        a.client
            .put_blob_chunk(&waiting.id, 0, vec![0; 51])
            .await
            .unwrap()
    );
    assert_eq!(blob_dirs().len(), 1);
    a.client.revoke_device(&b.device_id).await.unwrap();
    assert_eq!(used_bytes(&srv.db, login).await, before);
    assert!(blob_dirs().is_empty(), "revoking removed its chunks");

    // Chunks no blob names, as a crash can leave, are swept once idle.
    let stray = files.join(uuid::Uuid::new_v4().simple().to_string());
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(stray.join("0"), b"left behind").unwrap();
    ubs_server::maintenance::purge(&srv.store()).await.unwrap();
    assert!(stray.exists(), "a fresh one may still be on its way");
    let an_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
    std::fs::File::open(&stray)
        .unwrap()
        .set_modified(an_hour_ago)
        .unwrap();
    ubs_server::maintenance::purge(&srv.store()).await.unwrap();
    assert!(!stray.exists());
}

/// Where the database behind `db` keeps file chunks.
async fn files_dir(db: &SqlitePool) -> PathBuf {
    let path: String =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
            .fetch_one(db)
            .await
            .unwrap();
    ubs_server::store::files_dir(std::path::Path::new(&path))
}

/// The largest file is a per-account limit, like the quota; 0 turns files off.
/// An unfinished upload gets another hour from each chunk, up to a day from
/// its start.
async fn slow_uploads_keep_going(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let login = "slow-upload@example.com";
    let a = srv.signup(login).await;
    let b = srv.login(login).await;
    let size = 4 * ubs_proto::FILE_CHUNK_LEN;
    let blob = a.client.create_blob(&b.device_id, size).await.unwrap();
    let chunk = |n: u32| vec![0u8; ubs_proto::sealed_chunk_len(size, n.into()).unwrap() as usize];
    let hour = 3_600_000;
    let set = |created_ago: i64, expires_in: i64| {
        let now = now_ms();
        sqlx::query("UPDATE blobs SET created_at = $1, expires_at = $2")
            .bind(now - created_ago)
            .bind(now + expires_in)
            .execute(&srv.db)
    };
    let expires_in = || async {
        let at: i64 = sqlx::query_scalar("SELECT expires_at FROM blobs")
            .fetch_one(&srv.db)
            .await
            .unwrap();
        at - now_ms()
    };

    // Started 50 minutes ago, due in 10: a chunk makes it an hour from now.
    set(50 * 60_000, 10 * 60_000).await.unwrap();
    a.client
        .put_blob_chunk(&blob.id, 0, chunk(0))
        .await
        .unwrap();
    assert!((hour - 5000..=hour).contains(&expires_in().await));

    // Nearly a day in: no further than a day from the start.
    set(23 * hour + 30 * 60_000, 10 * 60_000).await.unwrap();
    a.client
        .put_blob_chunk(&blob.id, 1, chunk(1))
        .await
        .unwrap();
    let left = expires_in().await;
    assert!((30 * 60_000 - 5000..=30 * 60_000).contains(&left), "{left}");

    // Past it, the upload is gone.
    set(24 * hour + 1000, -1000).await.unwrap();
    let gone = a.client.put_blob_chunk(&blob.id, 2, chunk(2)).await;
    assert_eq!(
        gone.unwrap_err().status(),
        Some(reqwest::StatusCode::NOT_FOUND)
    );
}

async fn file_limits(dbs: &Databases) {
    let srv = start_with_defaults(
        dbs,
        DefaultLimits {
            max_file_bytes: 1000,
            ..ubs_server::store::default_account_limits()
        },
    )
    .await;
    let login = "file-limits@example.com";
    let a = srv.signup(login).await;
    let b = srv.login(login).await;
    assert_eq!(a.client.usage().await.unwrap().max_file_bytes, 1000);
    let code =
        |r: ubs_client::Result<ubs_proto::BlobCreated>| r.err().unwrap().code().map(str::to_owned);
    assert_eq!(
        code(a.client.create_blob(&b.device_id, 1001).await).as_deref(),
        Some("file_too_large")
    );
    a.client.create_blob(&b.device_id, 1000).await.unwrap();
    let other = srv.signup("file-limits-other@example.com").await;
    assert_eq!(
        code(a.client.create_blob(&other.device_id, 10).await).as_deref(),
        Some("not_found"),
        "another account's device"
    );

    // An account's own limit wins over the default, and null goes back to it.
    let set = |body: serde_json::Value| {
        admin(
            &srv,
            reqwest::Method::PUT,
            &format!("/accounts/{login}/limits"),
        )
        .json(&body)
    };
    let status = set(serde_json::json!({ "max_file_bytes": 5000 }))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 204);
    assert_eq!(a.client.usage().await.unwrap().max_file_bytes, 5000);
    a.client.create_blob(&b.device_id, 5000).await.unwrap();
    set(serde_json::json!({ "max_file_bytes": 0 }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        code(a.client.create_blob(&b.device_id, 1).await).as_deref(),
        Some("file_too_large"),
        "0 turns files off"
    );
    let too_big = set(serde_json::json!({ "max_file_bytes": 3_i64 << 30 }))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(too_big, 400, "past the 2 GiB ceiling");
    set(serde_json::json!({ "max_file_bytes": null }))
        .send()
        .await
        .unwrap();
    assert_eq!(a.client.usage().await.unwrap().max_file_bytes, 1000);

    // Waiting files share the quota with records.
    set(serde_json::json!({ "quota_bytes": used_bytes(&srv.db, login).await + 500 }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        code(a.client.create_blob(&b.device_id, 1000).await).as_deref(),
        Some("quota_exceeded")
    );
    set(serde_json::json!({ "quota_bytes": null }))
        .send()
        .await
        .unwrap();

    // Chunks must be the length the size implies, and only the sender uploads them.
    let blob = a.client.create_blob(&b.device_id, 10).await.unwrap();
    let wrong = a.client.put_blob_chunk(&blob.id, 0, vec![0; 50]).await;
    assert_eq!(wrong.err().unwrap().code(), Some("bad_request"));
    let sealed_len = ubs_proto::sealed_chunk_len(10, 0).unwrap() as usize;
    let theirs = b
        .client
        .put_blob_chunk(&blob.id, 0, vec![0; sealed_len])
        .await;
    assert_eq!(theirs.err().unwrap().code(), Some("not_found"));
    assert!(
        a.client
            .put_blob_chunk(&blob.id, 0, vec![0; sealed_len])
            .await
            .unwrap(),
        "the only chunk completes the file"
    );
    let again = a
        .client
        .put_blob_chunk(&blob.id, 0, vec![0; sealed_len])
        .await;
    assert_eq!(again.err().unwrap().code(), Some("blob_complete"));
}

async fn command_validation(dbs: &Databases) {
    let limits = Limits {
        max_command_bytes: 100,
        ..test_limits()
    };
    let Store::Sqlite(mut sqlite) = dbs.fresh_db().await else {
        unreachable!()
    };
    sqlite.set_command_limits(ubs_server::store::CommandLimits {
        max_pending_commands: 3,
        ..ubs_server::store::DEFAULT_COMMAND_LIMITS
    });
    let srv = TestServer::serve(Store::Sqlite(sqlite), Registration::Open, limits).await;
    let a = srv.signup("cmdv@example.com").await;
    let b = srv.login("cmdv@example.com").await;
    let other = srv.signup("cmdv-other@example.com").await;

    let code = |r: ubs_client::Result<ubs_proto::CommandCreated>| {
        r.err().unwrap().code().map(str::to_owned)
    };
    assert_eq!(
        code(a.client.send_command(&other.device_id, b"x".to_vec()).await).as_deref(),
        Some("not_found")
    );
    assert_eq!(
        code(a.client.send_command(&b.device_id, vec![0; 101]).await).as_deref(),
        Some("too_large")
    );
    assert_eq!(
        code(a.client.send_command(&b.device_id, vec![]).await).as_deref(),
        Some("bad_request")
    );
    for _ in 0..3 {
        a.client
            .send_command(&b.device_id, b"x".to_vec())
            .await
            .unwrap();
    }
    assert_eq!(
        code(a.client.send_command(&b.device_id, b"x".to_vec()).await).as_deref(),
        Some("too_many_commands")
    );
}

async fn push_requires_auth(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("ws-auth@example.com").await;
    let mut ws = ws_raw(&a).await;
    send_json(
        &mut ws,
        &ClientMessage::Auth {
            token: "not-a-token".into(),
            options: Default::default(),
        },
    )
    .await;
    assert_eq!(
        next_push(&mut ws).await,
        None,
        "bad token closes the socket"
    );

    let mut ws = ws_raw(&a).await;
    send_json(&mut ws, &ClientMessage::Ping).await;
    assert_eq!(
        next_push(&mut ws).await,
        None,
        "anything but auth first closes the socket"
    );

    let mut ws = push_channel(&a).await;
    send_json(&mut ws, &ClientMessage::Ping).await;
    assert_eq!(next_push(&mut ws).await, Some(PushMessage::Pong));
}

async fn push_targets_devices(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("ws-fan@example.com").await;
    let b = srv.login("ws-fan@example.com").await;
    let c = srv.login("ws-fan@example.com").await;
    let stranger = srv.signup("ws-stranger@example.com").await;
    let (mut wa, mut wb, mut wc, mut ws) = (
        push_channel(&a).await,
        push_channel(&b).await,
        push_channel(&c).await,
        push_channel(&stranger).await,
    );

    a.push("tabs", &[rec("r", "x")], None).await.unwrap();
    let changed = Some(PushMessage::Changed {
        collections: vec!["tabs".into()],
    });
    assert_eq!(next_push(&mut wb).await, changed);
    assert_eq!(next_push(&mut wc).await, changed);
    assert_silent(&mut wa).await; // the writer already knows
    assert_silent(&mut ws).await; // other accounts hear nothing

    a.client
        .send_command(&c.device_id, b"open".to_vec())
        .await
        .unwrap();
    assert_eq!(next_push(&mut wc).await, Some(PushMessage::Command));
    assert_silent(&mut wb).await;

    // A failed (412) write must not notify anyone.
    let stale = a.push("tabs", &[rec("r", "y")], Some(0)).await;
    assert!(stale.is_err());
    assert_silent(&mut wb).await;
}

/// A channel that carries requests, and the state its `ready` brought.
async fn tunnel(session: &Session, client: Option<&str>) -> (Ws, ubs_proto::StateResponse) {
    let options = ubs_proto::PushOptions {
        client: client.map(Into::into),
        ..Default::default()
    };
    tunnel_with(session, options).await
}

async fn tunnel_with(
    session: &Session,
    options: ubs_proto::PushOptions,
) -> (Ws, ubs_proto::StateResponse) {
    let mut ws = ws_raw(session).await;
    let auth = ClientMessage::Auth {
        token: session.device_token().to_owned(),
        options: ubs_proto::PushOptions {
            requests: true,
            ..options
        },
    };
    send_json(&mut ws, &auth).await;
    let Some(TunnelMessage::Ready { state: Some(state) }) = next_tunnelled(&mut ws).await else {
        panic!("expected a ready with the state");
    };
    (ws, *state)
}

/// The next binary message; text ones are passed over.
async fn next_tunnelled(ws: &mut Ws) -> Option<TunnelMessage> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match ws.next().await? {
                Ok(Message::Binary(b)) => {
                    return Some(ciborium::from_reader(&*b).expect("CBOR"));
                }
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => continue,
            }
        }
    })
    .await
    .expect("timed out waiting for a binary message")
}

fn tunnel_request(id: u32, method: &str, path: &str) -> TunnelRequest {
    TunnelRequest {
        id,
        method: method.into(),
        path: path.into(),
        since: None,
        json: false,
        body: vec![],
    }
}

/// Sends `request` over the channel and waits for its status and body.
async fn ask(ws: &mut Ws, request: TunnelRequest) -> (u16, Vec<u8>) {
    let mut frame = Vec::new();
    ciborium::into_writer(&request, &mut frame).unwrap();
    ws.send(Message::binary(frame)).await.unwrap();
    match next_tunnelled(ws).await {
        Some(TunnelMessage::Reply { id, status, body }) if id == request.id => (status, body),
        other => panic!("expected the answer to {}, got {other:?}", request.id),
    }
}

async fn push_channel_carries_requests(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("tunnel@example.com").await;
    let b = srv.login("tunnel@example.com").await;
    b.client
        .send_command(&a.device_id, b"open-tab".to_vec())
        .await
        .unwrap();
    let (mut wa, state) = tunnel(&a, None).await;
    let mut wb = push_channel(&b).await;
    assert_eq!(state.identity.unwrap().devices.len(), 2);
    assert_eq!(state.commands[0].payload, b"open-tab");

    let upload = RecordUpload {
        id: "r".into(),
        schema: 1,
        deleted: false,
        payload: b"sealed".to_vec(),
        ttl_secs: None,
    };
    let post = |id, since| {
        let mut body = Vec::new();
        ciborium::into_writer(&vec![upload.clone()], &mut body).unwrap();
        TunnelRequest {
            since,
            body,
            ..tunnel_request(id, "POST", "/v1/collections/tabs")
        }
    };
    let (status, body) = ask(&mut wa, post(1, Some(0))).await;
    assert_eq!(status, 200);
    let written: ubs_proto::UploadResult = ciborium::from_reader(&body[..]).unwrap();
    // It is the write HTTP would have made: others hear of it, and the precondition holds.
    assert_eq!(
        next_push(&mut wb).await,
        Some(PushMessage::Changed {
            collections: vec!["tabs".into()]
        })
    );
    assert_eq!(ask(&mut wa, post(2, Some(0))).await.0, 412);
    let (status, body) = ask(
        &mut wa,
        tunnel_request(3, "GET", "/v1/collections/tabs?since=0"),
    )
    .await;
    assert_eq!(status, 200);
    let page: ubs_proto::RecordPage = ciborium::from_reader(&body[..]).unwrap();
    assert_eq!(page.last_modified, written.modified);
    assert_eq!(page.records[0].payload, b"sealed");

    // JSON goes through as well.
    let meta = TunnelRequest {
        json: true,
        body: serde_json::to_vec(&serde_json::json!({ "meta": "" })).unwrap(),
        ..tunnel_request(4, "PATCH", &format!("/v1/devices/{}", a.device_id))
    };
    assert_eq!(
        ask(&mut wa, meta).await.0,
        400,
        "read, and refused as too short"
    );
}

async fn push_channel_requests_obey_the_rules(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("tunnel-rules@example.com").await;
    let b = srv.login("tunnel-rules@example.com").await;
    let (mut wa, _) = tunnel(&a, None).await;
    // Not through here: another channel, files, anything outside the API, nonsense.
    for (id, path) in (1..).zip([
        "/v1/ws",
        "/v1/blobs/x/chunks/0",
        "/healthz",
        "http://other.example/v1/info",
        "nonsense",
    ]) {
        assert_eq!(
            ask(&mut wa, tunnel_request(id, "GET", path)).await.0,
            0,
            "{path}"
        );
    }
    // An answer too large for a frame has to be fetched over HTTP.
    let big = |id: &str| RecordUpload {
        id: id.into(),
        schema: 1,
        deleted: false,
        payload: vec![7; 150 * 1024],
        ttl_secs: None,
    };
    a.client
        .upload_records("history", &[big("x"), big("y")], None)
        .await
        .unwrap();
    let all = tunnel_request(9, "GET", "/v1/collections/history?since=0");
    assert_eq!(ask(&mut wa, all).await.0, 0);

    // A client the server has outgrown is told so here too.
    let (mut old, _) = tunnel(&a, Some("extension/0.0.1")).await;
    assert_eq!(
        ask(&mut old, tunnel_request(1, "GET", "/v1/state")).await.0,
        426
    );

    // A channel that asked for no requests gets no answers.
    let mut plain = push_channel(&a).await;
    let mut frame = Vec::new();
    ciborium::into_writer(&tunnel_request(1, "GET", "/v1/state"), &mut frame).unwrap();
    plain.send(Message::binary(frame)).await.unwrap();
    assert_silent(&mut plain).await;

    // Its token is checked for each request, not only when the channel opened.
    sqlx::query("DELETE FROM devices WHERE id = $1")
        .bind(uuid::Uuid::parse_str(&a.device_id).unwrap())
        .execute(&srv.db)
        .await
        .unwrap();
    assert_eq!(
        ask(&mut wa, tunnel_request(10, "GET", "/v1/state")).await.0,
        401
    );
    drop(b);
}

async fn several_collections_in_one_upload(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("several@example.com").await;
    let mut peer = push_channel(&srv.login("several@example.com").await).await;
    let upload = |collection: &str, since, ids: &[&str]| CollectionUpload {
        collection: collection.into(),
        since,
        records: ids
            .iter()
            .map(|id| RecordUpload {
                id: id.to_string(),
                schema: 1,
                deleted: false,
                payload: vec![7; 10],
                ttl_secs: None,
            })
            .collect(),
    };
    let results = a
        .client
        .upload_collections(&[
            upload("tabs", None, &["t"]),
            upload("history", Some(0), &["x", "y"]),
        ])
        .await
        .unwrap();
    let query = RecordQuery::default();
    let read = async |name: &str| a.client.get_records(name, &query).await.unwrap();
    let (tabs, history) = (read("tabs").await, read("history").await);
    assert_eq!(tabs.last_modified, results[0].modified);
    assert_eq!(history.last_modified, results[1].modified);
    assert_eq!((tabs.records.len(), history.records.len()), (1, 2));
    assert!(history.records[0].modified > tabs.records[0].modified);
    assert_eq!(
        used_bytes(&srv.db, "several@example.com").await,
        3 * (10 + ubs_server::RECORD_OVERHEAD_BYTES)
    );
    for name in ["tabs", "history"] {
        assert_eq!(
            next_push(&mut peer).await,
            Some(PushMessage::Changed {
                collections: vec![name.into()]
            })
        );
    }

    // One is refused: none is written, and nobody hears of it.
    let refused = a
        .client
        .upload_collections(&[
            upload("tabs", None, &["t", "u"]),
            upload("history", Some(0), &["z"]),
        ])
        .await;
    assert_eq!(rejection(refused).0, Some(412));
    assert_eq!(read("tabs").await, tabs);
    assert_eq!(read("history").await, history);
    assert_silent(&mut peer).await;

    let twice = [upload("tabs", None, &["t"]), upload("tabs", None, &["u"])];
    for bad in [&twice[..], &[]] {
        assert_eq!(
            rejection(a.client.upload_collections(bad).await).0,
            Some(400)
        );
    }
}

async fn small_changes_come_with_their_records(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("inline@example.com").await;
    let b = srv.login("inline@example.com").await;
    let (mut wb, _) = tunnel(&b, None).await;
    let mut plain = push_channel(&srv.login("inline@example.com").await).await;
    let watch = |collections: &[&str]| ClientMessage::Watch {
        collections: collections.iter().map(|c| c.to_string()).collect(),
    };
    send_json(&mut wb, &watch(&["history", "bookmarks"])).await;
    // Answered in order, so the watch has been read.
    ask(&mut wb, tunnel_request(1, "GET", "/v1/info")).await;
    let record = |id: &str, size: usize, deleted| RecordUpload {
        id: id.into(),
        schema: 1,
        deleted,
        payload: vec![7; size],
        ttl_secs: None,
    };

    let mut since = 0;
    for batch in [
        vec![record("x", 10, false), record("y", 20, false)],
        vec![record("x", 0, true)],
    ] {
        let written = a
            .client
            .upload_records("history", &batch, None)
            .await
            .unwrap();
        // Exactly the page a device that had read up to `since` would pull.
        let query = RecordQuery {
            since,
            ..Default::default()
        };
        let pulled = b.client.get_records("history", &query).await.unwrap();
        match next_tunnelled(&mut wb).await {
            Some(TunnelMessage::Records(change)) => {
                assert_eq!(change.collection, "history");
                assert_eq!(change.since, since);
                assert_eq!(change.page, pulled);
            }
            other => panic!("expected the records, got {other:?}"),
        }
        assert!(matches!(
            next_push(&mut plain).await,
            Some(PushMessage::Changed { .. })
        ));
        since = written.modified;
    }

    // Too large to send along: only announced. Tabs aren't watched, so nothing is said.
    a.client
        .upload_records("tabs", &[record("t", 10, false)], None)
        .await
        .unwrap();
    a.client
        .upload_records("history", &[record("z", 17 * 1024, false)], None)
        .await
        .unwrap();
    let told = next_push(&mut wb).await;
    assert_eq!(
        told,
        Some(PushMessage::Changed {
            collections: vec!["history".into()]
        })
    );
    // Watching nothing hears nothing.
    send_json(&mut wb, &watch(&[])).await;
    ask(&mut wb, tunnel_request(2, "GET", "/v1/info")).await;
    a.client
        .upload_records("history", &[record("w", 10, false)], None)
        .await
        .unwrap();
    assert_silent(&mut wb).await;
}

async fn push_revocation(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("ws-revoke@example.com").await;
    let b = srv.login("ws-revoke@example.com").await;
    let mut wb = push_channel(&b).await;

    a.client.revoke_device(&b.device_id).await.unwrap();
    assert_eq!(next_push(&mut wb).await, Some(PushMessage::DeviceRevoked));
    assert_eq!(
        next_push(&mut wb).await,
        None,
        "server closes after revocation"
    );

    // Deleting the account disconnects every device.
    let c = srv.login("ws-revoke@example.com").await;
    let mut wc = push_channel(&c).await;
    a.delete_account(PASS).await.unwrap();
    assert_eq!(next_push(&mut wc).await, Some(PushMessage::DeviceRevoked));
}

async fn signup_login_and_unlock(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let first = srv.signup("Alice@Example.com").await;
    // Logins are case-insensitive; the second device unwraps the same account key.
    let second = srv.login("  alice@example.COM ").await;
    assert_eq!(first.account_key.as_bytes(), second.account_key.as_bytes());
    assert_ne!(first.device_token(), second.device_token());
    // So is the Unicode form: a name typed decomposed signs in typed composed.
    let decomposed = srv.signup("Jose\u{301}@example.com").await;
    let composed = srv.login("JOS\u{c9}@example.com").await;
    assert_eq!(
        decomposed.account_key.as_bytes(),
        composed.account_key.as_bytes()
    );

    let wrong = Session::login(srv.client(), "alice@example.com", "wrong", device("x"))
        .await
        .err()
        .unwrap();
    assert_eq!(wrong.code(), Some("invalid_credentials"));
    let unknown = Session::login(srv.client(), "nobody@example.com", PASS, device("x"))
        .await
        .err()
        .unwrap();
    assert_eq!(
        unknown.code(),
        Some("invalid_credentials"),
        "unknown login looks like a wrong passphrase"
    );

    let dup = Session::signup(srv.client(), "alice@example.com", PASS, device("x"))
        .await
        .err()
        .unwrap();
    assert_eq!(dup.code(), Some("login_taken"));
}

async fn prelogin_hides_account_existence(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    srv.signup("real@example.com").await;
    let c = srv.client();
    let fake1 = c.prelogin("ghost@example.com").await.unwrap();
    let fake2 = c.prelogin("GHOST@example.com").await.unwrap();
    let other = c.prelogin("ghost2@example.com").await.unwrap();
    let real = c.prelogin("real@example.com").await.unwrap();
    assert_eq!(fake1.salt, fake2.salt, "fake salts are stable");
    assert_ne!(fake1.salt, other.salt, "fake salts differ per login");
    assert_eq!(fake1.salt.len(), real.salt.len());
    assert_eq!(fake1.kdf, real.kdf, "fake KDF params match real defaults");
}

async fn signup_validation(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let valid = SignupRequest {
        login: "bob@example.com".into(),
        salt: vec![0; 16],
        kdf: KdfParams {
            alg: "argon2id".into(),
            m_cost: 64 * 1024,
            t_cost: 3,
            p_cost: 1,
        },
        auth_key: vec![1; 32],
        wrapped_ak: vec![2; 73],
        wrapped_ak_recovery: vec![3; 73],
        recovery_auth_key: vec![4; 32],
        invite: None,
    };
    let cases = [
        (
            "weak_kdf",
            SignupRequest {
                kdf: KdfParams {
                    alg: "argon2id".into(),
                    m_cost: 1024,
                    t_cost: 1,
                    p_cost: 1,
                },
                ..valid.clone()
            },
        ),
        (
            "unsupported_kdf",
            SignupRequest {
                kdf: KdfParams {
                    alg: "scrypt".into(),
                    ..valid.kdf.clone()
                },
                ..valid.clone()
            },
        ),
        (
            "bad_request",
            SignupRequest {
                salt: vec![0; 8],
                ..valid.clone()
            },
        ),
        (
            "bad_request",
            SignupRequest {
                wrapped_ak: vec![0; 10],
                ..valid.clone()
            },
        ),
        (
            "bad_request",
            SignupRequest {
                login: "ab".into(),
                ..valid.clone()
            },
        ),
    ];
    for (code, req) in cases {
        assert_eq!(
            srv.client().signup(&req).await.err().unwrap().code(),
            Some(code)
        );
    }
    srv.client()
        .signup(&valid)
        .await
        .expect("valid request succeeds");
    // A raw login with the right auth key works without any crypto on our side.
    let login = LoginRequest {
        login: valid.login.clone(),
        auth_key: vec![1; 32],
    };
    assert_eq!(
        srv.client().login(&login).await.unwrap().wrapped_ak,
        vec![2; 73]
    );
}

async fn closed_registration(dbs: &Databases) {
    let srv = TestServer::start(dbs, Registration::Closed, test_limits()).await;
    let err = Session::signup(srv.client(), "carol@example.com", PASS, device("d"))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Some("registration_closed"));
}

async fn records_are_end_to_end_encrypted(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("e2e@example.com").await;
    let b = srv.login("e2e@example.com").await;

    let url = "https://secret.example.org/very/private/page";
    let keys = a.account_key.collection_keys("history");
    let id = keys.record_id(url);
    a.push(
        "history",
        &[(
            id.clone(),
            Some(format!(r#"{{"url":"{url}"}}"#).into_bytes()),
        )],
        None,
    )
    .await
    .unwrap();

    let pulled = b.pull("history", 0, None).await.unwrap();
    assert_eq!(pulled.records.len(), 1);
    assert_eq!(
        String::from_utf8(pulled.records[0].data.clone()).unwrap(),
        format!(r#"{{"url":"{url}"}}"#)
    );

    // What the server holds: no URL in the ID or anywhere in the payload.
    let (stored_id, payload): (String, Vec<u8>) = sqlx::query_as("SELECT id, payload FROM records")
        .fetch_one(&srv.db)
        .await
        .unwrap();
    assert_eq!(stored_id, id);
    assert!(!stored_id.contains("secret"));
    assert!(
        !payload.windows(6).any(|w| w == b"secret"),
        "plaintext leaked into stored payload"
    );
}

async fn optimistic_concurrency(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("occ@example.com").await;
    let b = srv.login("occ@example.com").await;

    // Both devices start from an empty collection.
    let first = a
        .push("bookmarks", &[rec("x", "from a")], Some(0))
        .await
        .unwrap();
    let err = b
        .push("bookmarks", &[rec("y", "from b")], Some(0))
        .await
        .err()
        .unwrap();
    assert_eq!(err.status().map(|s| s.as_u16()), Some(412));
    assert_eq!(err.code(), Some("modified_since"));

    // B pulls, learns the new baseline and retries.
    let pulled = b.pull("bookmarks", 0, None).await.unwrap();
    assert_eq!(pulled.last_modified, first.modified);
    b.push(
        "bookmarks",
        &[rec("y", "from b")],
        Some(pulled.last_modified),
    )
    .await
    .unwrap();
    // Writes to another collection don't conflict.
    b.push("tabs", &[rec("t", "tabs")], Some(0)).await.unwrap();

    // A baseline the server never reached means it was restored from a backup
    // and lost writes: the device must pull (and re-upload) first.
    let current = b.pull("bookmarks", 0, None).await.unwrap().last_modified;
    for (collection, ahead) in [("bookmarks", current + 1), ("history", 1)] {
        let err = b
            .push(collection, &[rec("z", "stale")], Some(ahead))
            .await
            .err()
            .unwrap();
        assert_eq!(err.status().map(|s| s.as_u16()), Some(412), "{collection}");
    }
}

async fn timestamps_are_monotonic(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("mono@example.com").await;
    let mut last = 0;
    for i in 0..20 {
        let coll = if i % 2 == 0 { "tabs" } else { "history" };
        let m = a.push(coll, &[rec("r", "x")], None).await.unwrap().modified;
        assert!(m > last, "timestamp {m} not after {last}");
        last = m;
    }

    // A batch takes one timestamp per record, ending at the one returned.
    let batch: Vec<_> = (0..5).map(|i| rec(&format!("b{i}"), "x")).collect();
    let m = a.push("tabs", &batch, None).await.unwrap().modified;
    let stored = a.pull("tabs", last, None).await.unwrap();
    let times: Vec<_> = stored.records.iter().map(|r| r.modified).collect();
    assert_eq!(times, (m - 4..=m).collect::<Vec<_>>());
    assert_eq!(ids(&stored.records), ["b0", "b1", "b2", "b3", "b4"]);
    last = m;

    // The clock was an hour fast at the last write (and has since been corrected). Cursors must still
    // advance, or other devices would miss this write.
    let skewed = last + 3_600_000;
    sqlx::query("UPDATE accounts SET last_modified = $1")
        .bind(skewed)
        .execute(&srv.db)
        .await
        .unwrap();
    let m = a
        .push("tabs", &[rec("r", "y")], None)
        .await
        .unwrap()
        .modified;
    assert!(m > skewed, "timestamp {m} went backwards behind {skewed}");
    let changed = a.pull("tabs", skewed, None).await.unwrap();
    assert_eq!(ids(&changed.records), ["r"]);
}

async fn keyset_paging_survives_updates(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("paging@example.com").await;
    // 25 records in one batch, each a millisecond after the one before.
    let batch: Vec<_> = (0..25).map(|i| rec(&format!("r{i:02}"), "v1")).collect();
    a.push("history", &batch, None).await.unwrap();

    let all = a.pull("history", 0, Some(7)).await.unwrap();
    assert_eq!(all.records.len(), 25);
    let mut seen: Vec<_> = ids(&all.records);
    seen.dedup();
    assert_eq!(seen.len(), 25);

    // Page manually, and update a record that sits *before* the cursor in
    // between pages. Offset paging would skip a record here.
    let first = a
        .client
        .get_records(
            "history",
            &RecordQuery {
                since: 0,
                after_id: None,
                limit: Some(10),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(first.records.len(), 10);
    a.push("history", &[rec("r03", "v2")], None).await.unwrap();
    let mut rest = Vec::new();
    let mut cursor = first.next.clone();
    while let Some(c) = cursor {
        let page = a
            .client
            .get_records(
                "history",
                &RecordQuery {
                    since: c.since,
                    after_id: Some(c.after_id),
                    limit: Some(10),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        rest.extend(page.records.iter().map(|r| r.id.clone()));
        cursor = page.next;
    }
    let expected: Vec<String> = (10..25)
        .map(|i| format!("r{i:02}"))
        .chain(["r03".to_owned()])
        .collect();
    assert_eq!(
        rest, expected,
        "every remaining record plus the updated one, nothing skipped"
    );
}

async fn expired_records_are_hidden(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("ttl@example.com").await;
    let keys = a.account_key.collection_keys("history");
    let upload = |id: &str| RecordUpload {
        id: id.into(),
        schema: 1,
        deleted: false,
        payload: keys.encrypt(id, 1, b"x"),
        ttl_secs: Some(3600),
    };
    a.client
        .upload_records("history", &[upload("old")], None)
        .await
        .unwrap();
    let newest = a
        .client
        .upload_records("history", &[upload("new")], None)
        .await
        .unwrap();
    sqlx::query("UPDATE records SET ttl_expires = $1 WHERE id = 'new'")
        .bind(past())
        .execute(&srv.db)
        .await
        .unwrap();

    let pulled = a.pull("history", 0, None).await.unwrap();
    assert_eq!(ids(&pulled.records), ["old"]);
    // The baseline is still the collection's real timestamp, so a conditional
    // write based on it succeeds instead of failing with 412 forever.
    assert_eq!(pulled.last_modified, newest.modified);
    a.push("history", &[rec("next", "x")], Some(pulled.last_modified))
        .await
        .unwrap();
}

async fn newest_first_paging(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("desc@example.com").await;
    // Within a batch, records keep the order they were sent in, not id order.
    a.push("history", &[rec("b", "1"), rec("a", "1")], None)
        .await
        .unwrap();
    a.push("history", &[rec("c", "1")], None).await.unwrap();
    a.push("history", &[rec("e", "1"), rec("d", "1")], None)
        .await
        .unwrap();
    a.push("history", &[rec("expired", "1")], None)
        .await
        .unwrap();
    sqlx::query("UPDATE records SET ttl_expires = $1 WHERE id = 'expired'")
        .bind(past())
        .execute(&srv.db)
        .await
        .unwrap();

    let mut query = RecordQuery {
        limit: Some(2),
        order: Some(RecordOrder::Desc),
        ..Default::default()
    };
    let mut pages = Vec::new();
    loop {
        let page = a.client.get_records("history", &query).await.unwrap();
        pages.push(
            page.records
                .iter()
                .map(|r| r.id.clone())
                .collect::<Vec<_>>(),
        );
        let Some(next) = page.next else { break };
        query.since = next.since;
        query.after_id = Some(next.after_id);
    }
    assert_eq!(pages, [vec!["d", "e"], vec!["c", "a"], vec!["b"]]);

    // Oldest first is still the default.
    let asc = a.pull("history", 0, None).await.unwrap();
    assert_eq!(ids(&asc.records), ["b", "a", "c", "e", "d"]);
}

async fn tombstones_and_collection_delete(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("tomb@example.com").await;
    let b = srv.login("tomb@example.com").await;
    let t1 = a
        .push("bookmarks", &[rec("x", "1"), rec("y", "2")], None)
        .await
        .unwrap()
        .modified;
    a.push("bookmarks", &[("x".to_owned(), None)], None)
        .await
        .unwrap();

    let changes = b.pull("bookmarks", t1, None).await.unwrap();
    assert_eq!(changes.records.len(), 1);
    assert!(changes.records[0].deleted && changes.records[0].id == "x");

    a.client.delete_collection("bookmarks").await.unwrap();
    assert!(
        b.pull("bookmarks", 0, None)
            .await
            .unwrap()
            .records
            .is_empty()
    );
    assert!(
        b.client
            .collections()
            .await
            .unwrap()
            .iter()
            .all(|c| c.name != "bookmarks")
    );
}

async fn upload_validation(dbs: &Databases) {
    let limits = Limits {
        max_record_bytes: 1024,
        max_records_per_batch: 5,
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    let a = srv.signup("valid@example.com").await;
    let incompressible: String = (0..100).map(|_| uuid::Uuid::new_v4().to_string()).collect();

    let code =
        |r: ubs_client::Result<ubs_proto::UploadResult>| r.err().unwrap().code().map(str::to_owned);
    assert_eq!(
        code(
            a.push("history", &[rec("big", &incompressible)], None)
                .await
        )
        .as_deref(),
        Some("too_large")
    );
    let many: Vec<_> = (0..6).map(|i| rec(&format!("r{i}"), "x")).collect();
    assert_eq!(
        code(a.push("history", &many, None).await).as_deref(),
        Some("too_large")
    );
    assert_eq!(
        code(
            a.push("history", &[rec("d", "1"), rec("d", "2")], None)
                .await
        )
        .as_deref(),
        Some("bad_request")
    );
    assert_eq!(
        code(a.push("Bad Name", &[rec("d", "1")], None).await).as_deref(),
        Some("bad_request")
    );
    assert_eq!(
        code(a.push("history", &[rec("bad id!", "1")], None).await).as_deref(),
        Some("bad_request")
    );
    assert_eq!(
        code(a.push("history", &[], None).await).as_deref(),
        Some("bad_request")
    );

    // JSON where CBOR is required.
    let resp = reqwest::Client::new()
        .post(format!("{}/v1/collections/history", srv.url))
        .bearer_auth(a.device_token())
        .json(&serde_json::json!([]))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 415);

    // POST /collections caps both collection count and total records across collections.
    let nine: Vec<CollectionUpload> = (0..9)
        .map(|i| CollectionUpload {
            collection: format!("c{i}"),
            since: None,
            records: vec![RecordUpload {
                id: "r1".into(),
                schema: 1,
                deleted: true,
                payload: vec![],
                ttl_secs: None,
            }],
        })
        .collect();
    assert_eq!(
        a.client
            .upload_collections(&nine)
            .await
            .err()
            .unwrap()
            .status()
            .map(|s| s.as_u16()),
        Some(400)
    );
    let over_total: Vec<CollectionUpload> = ["a", "b"]
        .into_iter()
        .map(|name| CollectionUpload {
            collection: name.into(),
            since: None,
            records: (0..4)
                .map(|i| RecordUpload {
                    id: format!("r{i}"),
                    schema: 1,
                    deleted: true,
                    payload: vec![],
                    ttl_secs: None,
                })
                .collect(),
        })
        .collect();
    assert_eq!(
        a.client
            .upload_collections(&over_total)
            .await
            .err()
            .unwrap()
            .status()
            .map(|s| s.as_u16()),
        Some(413)
    );
}

async fn page_byte_budget(dbs: &Databases) {
    // Each padded record is at least 256 + 41 + 128 = 425 bytes, so 512 bytes fits 1 record per page.
    let limits = Limits {
        max_page_bytes: 512,
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    let s = srv.signup("page-budget@example.com").await;
    let payload = "x".repeat(1200);
    let batch: Vec<_> = (0..4).map(|i| rec(&format!("r{i}"), &payload)).collect();
    s.push("bookmarks", &batch, None).await.unwrap();

    // Asking for 100 records still stops at the byte budget and sets `next`.
    let page = s
        .client
        .get_records(
            "bookmarks",
            &ubs_proto::RecordQuery {
                since: 0,
                after_id: None,
                limit: Some(100),
                order: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(page.records.len(), 1);
    assert!(page.next.is_some());

    // Pulling across pages still retrieves every record.
    let pulled = s.pull("bookmarks", 0, Some(100)).await.unwrap();
    assert_eq!(pulled.records.len(), 4);
}

async fn accounts_are_isolated(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let alice = srv.signup("iso-a@example.com").await;
    let bob = srv.signup("iso-b@example.com").await;
    alice
        .push("tabs", &[rec("same-id", "alice")], None)
        .await
        .unwrap();
    bob.push("tabs", &[rec("same-id", "bob")], None)
        .await
        .unwrap();

    let a = alice.pull("tabs", 0, None).await.unwrap();
    assert_eq!(a.records.len(), 1);
    assert_eq!(a.records[0].data, b"alice");
    // Bob can't revoke Alice's devices.
    let alice_device = alice.client.devices().await.unwrap().remove(0);
    assert_eq!(
        bob.client
            .revoke_device(&alice_device.id)
            .await
            .err()
            .unwrap()
            .code(),
        Some("not_found")
    );
}

async fn devices_and_revocation(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("dev@example.com").await;
    let b = srv.login("dev@example.com").await;

    let devices = a.client.devices().await.unwrap();
    assert_eq!(devices.len(), 2);
    assert_eq!(devices.iter().filter(|d| d.current).count(), 1);
    assert!(devices.iter().find(|d| d.current).unwrap().id == a.device_id);

    // Names and browsers are sealed under the account key; ids are random, not time-ordered.
    a.set_device_meta(&b.device_id, &device("Laptop"))
        .await
        .unwrap();
    let named = a.devices().await.unwrap();
    assert!(
        named
            .iter()
            .any(|d| d.meta.as_ref().is_some_and(|m| m.name == "Laptop"))
    );
    assert!(
        b.devices()
            .await
            .unwrap()
            .iter()
            .any(|d| d.meta.as_ref().is_some_and(|m| m.name == "Laptop"))
    );
    for d in a.client.devices().await.unwrap() {
        assert_eq!(
            uuid::Uuid::parse_str(&d.id).unwrap().get_version_num(),
            4,
            "device id leaks its creation time"
        );
    }
    let account_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM accounts WHERE login = 'dev@example.com'")
            .fetch_one(&srv.db)
            .await
            .unwrap();
    assert_eq!(
        account_id.get_version_num(),
        4,
        "account id leaks its creation time"
    );

    // The server can only judge the shape of the sealed blob: its size, and that it is a
    // padded (version 2) envelope, the only kind a device can open...
    for bad in [
        vec![],
        vec![9; 100],
        vec![1; 100],
        vec![2; 10],
        vec![2; 2000],
    ] {
        let err = a
            .client
            .set_device_meta(&b.device_id, bad)
            .await
            .err()
            .unwrap();
        assert_eq!(err.code(), Some("bad_request"));
    }
    // ...and a device of another account cannot be touched.
    let stranger = srv.signup("dev-stranger@example.com").await;
    let sealed = stranger
        .account_key
        .collection_keys("devices")
        .encrypt(&b.device_id, 1, b"{}");
    assert_eq!(
        stranger
            .client
            .set_device_meta(&b.device_id, sealed)
            .await
            .err()
            .unwrap()
            .code(),
        Some("not_found")
    );
    // A blob moved to another device does not open: it is bound to the device id.
    let (a_meta,): (Vec<u8>,) = sqlx::query_as("SELECT meta FROM devices WHERE id = $1")
        .bind(uuid::Uuid::parse_str(&a.device_id).unwrap())
        .fetch_one(&srv.db)
        .await
        .unwrap();
    sqlx::query("UPDATE devices SET meta = $1 WHERE id = $2")
        .bind(&a_meta)
        .bind(uuid::Uuid::parse_str(&b.device_id).unwrap())
        .execute(&srv.db)
        .await
        .unwrap();
    let swapped = a.devices().await.unwrap();
    assert!(
        swapped
            .iter()
            .find(|d| d.id == b.device_id)
            .unwrap()
            .meta
            .is_none(),
        "swapped blob must not open"
    );
    a.set_device_meta(&b.device_id, &device("Laptop"))
        .await
        .unwrap();

    a.client.revoke_device(&b.device_id).await.unwrap();
    let err = b.client.collections().await.err().unwrap();
    assert_eq!(err.code(), Some("unauthorized"));
    assert_eq!(a.client.devices().await.unwrap().len(), 1);

    let no_token = Client::new(&srv.url).collections().await.err().unwrap();
    assert_eq!(no_token.code(), Some("unauthorized"));
}

async fn device_details_are_end_to_end_encrypted(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = Session::signup(
        srv.client(),
        "named@example.com",
        PASS,
        device("Distinctive Name Laptop"),
    )
    .await
    .unwrap()
    .0;
    let metas: Vec<Vec<u8>> = sqlx::query_scalar("SELECT meta FROM devices")
        .fetch_all(&srv.db)
        .await
        .unwrap();
    assert_eq!(metas.len(), 1);
    assert!(!metas[0].is_empty());
    assert!(
        !metas[0].windows(10).any(|w| w == b"Distinctiv"),
        "device name stored in plaintext"
    );
    assert!(
        !metas[0].windows(7).any(|w| w == b"firefox"),
        "browser stored in plaintext"
    );
    // Sealed blobs are padded, so their size hides the length of the name.
    assert_eq!(metas[0].len(), 1 + 24 + 256 + 16);
    let listed = a.devices().await.unwrap();
    assert_eq!(
        listed[0].meta.as_ref().unwrap().name,
        "Distinctive Name Laptop"
    );

    // A device that never set a name is listed without one.
    let raw = srv
        .client()
        .login(&LoginRequest {
            login: "named@example.com".into(),
            auth_key: ubs_crypto::derive_login_keys(
                PASS,
                &srv.client()
                    .prelogin("named@example.com")
                    .await
                    .unwrap()
                    .salt,
                &ubs_crypto::KdfParams::default(),
            )
            .unwrap()
            .auth_key
            .to_vec(),
        })
        .await
        .unwrap();
    let all = Client::new(&srv.url)
        .with_token(&raw.device_token)
        .devices()
        .await
        .unwrap();
    assert!(
        all.iter()
            .find(|d| d.id == raw.device_id)
            .unwrap()
            .meta
            .is_none()
    );
}

async fn account_deletion(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("gone@example.com").await;
    let b = srv.login("gone@example.com").await;
    a.push("history", &[rec("r", "x")], None).await.unwrap();

    // A device token alone is not enough.
    assert!(matches!(
        a.delete_account("not the passphrase").await,
        Err(ClientError::WrongPassphrase)
    ));
    assert_eq!(
        a.client
            .delete_account(&DeleteAccountRequest {
                auth_key: vec![0; 32]
            })
            .await
            .err()
            .unwrap()
            .code(),
        Some("invalid_credentials")
    );
    assert!(
        b.client.collections().await.is_ok(),
        "the account survives a wrong passphrase"
    );
    a.delete_account(PASS).await.unwrap();
    assert_eq!(
        b.client.collections().await.err().unwrap().code(),
        Some("unauthorized")
    );
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM accounts), (SELECT count(*) FROM devices), (SELECT count(*) FROM records)",
    )
    .fetch_one(&srv.db)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0));
    // The login is free again.
    srv.signup("gone@example.com").await;
}

/// `(status, error code)` of a failed request.
fn rejection<T: std::fmt::Debug>(
    result: Result<T, ubs_client::ClientError>,
) -> (Option<u16>, String) {
    let err = result.expect_err("request should fail");
    (
        err.status().map(|s| s.as_u16()),
        err.code().unwrap_or_default().to_owned(),
    )
}

fn bad_request() -> (Option<u16>, String) {
    (Some(400), "bad_request".into())
}

async fn push_rechecks_revocation(dbs: &Databases) {
    let limits = Limits {
        push: PushConfig {
            push_ping_interval: std::time::Duration::from_millis(20),
            ..test_limits().push
        },
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    let a = srv.signup("ws-recheck@example.com").await;
    let mut wa = push_channel(&a).await;
    // Revoked without a notification, as if it had been lost.
    sqlx::query("DELETE FROM devices WHERE id = $1")
        .bind(uuid::Uuid::parse_str(&a.device_id).unwrap())
        .execute(&srv.db)
        .await
        .unwrap();
    assert_eq!(next_push(&mut wa).await, Some(PushMessage::DeviceRevoked));
    assert_eq!(next_push(&mut wa).await, None, "then the server closes");
}

async fn last_seen_refreshes(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("last-seen@example.com").await;
    let id = uuid::Uuid::parse_str(&a.device_id).unwrap();
    sqlx::query("UPDATE devices SET last_seen = $2 WHERE id = $1")
        .bind(id)
        .bind(now_ms() - 10 * 60 * 1000)
        .execute(&srv.db)
        .await
        .unwrap();
    a.client.devices().await.unwrap();
    let fresh: bool = sqlx::query_scalar("SELECT last_seen > $2 FROM devices WHERE id = $1")
        .bind(id)
        .bind(now_ms() - 60 * 1000)
        .fetch_one(&srv.db)
        .await
        .unwrap();
    assert!(fresh, "a request after five minutes updates last_seen");
}

async fn state_endpoint_returns_combined_snapshot(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("state@example.com").await;
    let b = srv.login("state@example.com").await;
    a.client
        .upload_records(
            "tabs",
            &[RecordUpload {
                id: a.device_id.clone(),
                schema: 1,
                deleted: false,
                payload: b"hello".to_vec(),
                ttl_secs: None,
            }],
            None,
        )
        .await
        .unwrap();
    let st = b.client.state(None).await.unwrap();
    assert_eq!(st.collections.len(), 1);
    assert_eq!(st.collections[0].name, "tabs");
    assert_eq!(st.identity.as_ref().unwrap().devices.len(), 2);
    assert!(!st.epoch.is_empty());
}

/// A device that names the keys and device list it already has isn't sent them again until they change.
async fn state_leaves_out_a_known_identity(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("known@example.com").await;
    let b = srv.login("known@example.com").await;
    let state = async |known: &str| b.client.state(Some(known)).await.unwrap();
    let on_connect = async |known: &str| {
        let options = ubs_proto::PushOptions {
            known: Some(known.into()),
            ..Default::default()
        };
        tunnel_with(&b, options).await.1
    };

    let first = b.client.state(None).await.unwrap();
    assert!(first.identity.is_some());
    let tag = first.identity_tag;
    for again in [state(&tag).await, on_connect(&tag).await] {
        assert_eq!(again.identity, None);
        assert_eq!(again.identity_tag, tag);
        assert_eq!(again.epoch, first.epoch);
    }
    // When a device was last seen changes all the time, and is not worth sending.
    sqlx::query("UPDATE devices SET last_seen = last_seen - 100000")
        .execute(&srv.db)
        .await
        .unwrap();
    assert_eq!(state(&tag).await.identity, None);

    a.client
        .set_device_meta(&a.device_id, vec![2; 64])
        .await
        .unwrap();
    for changed in [state(&tag).await, on_connect(&tag).await] {
        assert_ne!(changed.identity_tag, tag);
        assert_eq!(changed.identity.unwrap().devices.len(), 2);
    }
    let tag = state(&tag).await.identity_tag;
    srv.login("known@example.com").await;
    assert_eq!(state(&tag).await.identity.unwrap().devices.len(), 3);
}

async fn server_keepalive_sends_one_byte_frame(dbs: &Databases) {
    let limits = Limits {
        push: PushConfig {
            push_ping_interval: std::time::Duration::from_millis(30),
            ..test_limits().push
        },
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    let a = srv.signup("ka-server@example.com").await;
    let (mut ws, _) = tokio_tungstenite::connect_async(a.client.push_url())
        .await
        .unwrap();
    let auth = serde_json::to_string(&ClientMessage::Auth {
        token: a.device_token().to_owned(),
        options: ubs_proto::PushOptions {
            keepalive: Some("server".into()),
            ..Default::default()
        },
    })
    .unwrap();
    ws.send(Message::Text(auth.into())).await.unwrap();
    let ready = ws.next().await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<PushMessage>(&ready.into_text().unwrap()).unwrap(),
        PushMessage::Ready
    );
    let ka = tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
        .await
        .expect("keepalive frame should arrive")
        .unwrap()
        .unwrap();
    assert_eq!(ka.into_text().unwrap().as_str(), " ");
}

async fn keepalives_come_only_when_quiet(dbs: &Databases) {
    let limits = Limits {
        push: PushConfig {
            push_ping_interval: std::time::Duration::from_millis(400),
            ..test_limits().push
        },
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    let a = srv.signup("ka-gap@example.com").await;
    let options = ubs_proto::PushOptions {
        keepalive: Some("server".into()),
        ..Default::default()
    };
    let (mut ws, _) = tunnel_with(&a, options).await;
    /// How long until the next keepalive.
    async fn gap(ws: &mut Ws) -> std::time::Duration {
        let start = std::time::Instant::now();
        let next = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next());
        assert_eq!(
            next.await.unwrap().unwrap().unwrap(),
            Message::text(" "),
            "a keepalive"
        );
        start.elapsed()
    }
    let ms = std::time::Duration::from_millis;
    assert!(gap(&mut ws).await > ms(500));

    // An answer puts the next one off.
    tokio::time::sleep(ms(400)).await;
    ask(&mut ws, tunnel_request(1, "GET", "/v1/state")).await;
    assert!(gap(&mut ws).await > ms(500));
}

/// The new device picks its own token, so two pairings can name the same one.
async fn tokens_name_the_cell(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("cell@example.com").await;
    let (cell, secret) = ubs_proto::cell::split_token(a.device_token()).expect("token has a cell");
    assert_eq!(cell, CELL);
    // Only the secret is hashed, so the account can move to another cell's
    // name without its devices signing in again.
    let stored: Vec<u8> = sqlx::query_scalar("SELECT token_hash FROM devices")
        .fetch_one(&srv.db)
        .await
        .unwrap();
    assert_eq!(stored, Sha256::digest(secret.as_bytes()).to_vec());
    let elsewhere = srv
        .client()
        .with_token(ubs_proto::cell::token("c3", secret));
    assert_eq!(elsewhere.devices().await.unwrap().len(), 1);
    for bad in [
        secret.to_owned(),
        format!("c0.{secret}"),
        format!("{CELL}."),
    ] {
        let refused = srv.client().with_token(bad).devices().await;
        assert_eq!(rejection(refused), (Some(401), "unauthorized".into()));
    }
    // Logging in again makes a new token in the same cell.
    let b = srv.login("cell@example.com").await;
    assert!(b.device_token().starts_with("c7."));
    assert_ne!(b.device_token(), a.device_token());
}

/// An admin API request to `srv`, with or without the token.
fn admin(srv: &TestServer, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
    reqwest::Client::new()
        .request(method, format!("{}/admin/v1{path}", srv.admin_url))
        .bearer_auth(ADMIN_TOKEN)
}

/// The close code and reason the server ends a push channel with.
/// Stateless servers in front of one store: what a device writes through one
/// reaches the push channels on every server, once.
async fn servers_share_a_remote_store(dbs: &Databases) {
    let db = dbs.fresh_db().await;
    let url = store_serve(&db).await;
    let one = TestServer::serve_on(remote(&url), db.clone(), test_settings(test_limits())).await;
    let two = TestServer::serve_on(remote(&url), db, test_settings(test_limits())).await;
    let login = "shared@example.com";
    let a = one.signup(login).await;
    let b = Session::login(two.client(), login, PASS, device("on two"))
        .await
        .unwrap();
    let c = Session::login(one.client(), login, PASS, device("on one"))
        .await
        .unwrap();
    let (mut wa, mut wb, mut wc) = (
        push_channel(&a).await,
        push_channel(&b).await,
        push_channel(&c).await,
    );

    a.push("tabs", &[rec("t", "1")], None).await.unwrap();
    let changed = Some(PushMessage::Changed {
        collections: vec!["tabs".into()],
    });
    // The other server hears it from the store's event stream...
    assert_eq!(next_push(&mut wb).await, changed);
    // ...and the writer's own server from the write, not again from the stream.
    assert_eq!(next_push(&mut wc).await, changed);
    assert_silent(&mut wc).await;
    assert_silent(&mut wa).await;

    // Both see the same data, and a revocation through one signs out a device on the other.
    assert_eq!(ids(&b.pull("tabs", 0, None).await.unwrap().records), ["t"]);
    c.client
        .revoke_device(&b.device_id.to_string())
        .await
        .unwrap();
    assert_eq!(next_push(&mut wb).await, Some(PushMessage::DeviceRevoked));
}

async fn servers_share_throttles(dbs: &Databases) {
    // Two servers on one store, with `registration`, allowing three failures a minute.
    let pair = |registration: Registration| async move {
        let db = dbs.fresh_db().await;
        let url = store_serve(&db).await;
        let settings = || Settings {
            registration,
            ..test_settings(Limits {
                rates: RateConfig {
                    login_failures_per_minute: 3,
                    invite_failures_per_minute: 3,
                    ..test_limits().rates
                },
                ..test_limits()
            })
        };
        (
            TestServer::serve_on(remote(&url), db.clone(), settings()).await,
            TestServer::serve_on(remote(&url), db, settings()).await,
        )
    };

    // Failed logins through either server count against the login together.
    let (one, two) = pair(Registration::Open).await;
    let login = "guessed@example.com";
    one.signup(login).await;
    for srv in [&one, &one, &two] {
        let bad = Session::login(srv.client(), login, "wrong passphrase", device("x")).await;
        assert_eq!(bad.err().unwrap().code(), Some("invalid_credentials"));
    }
    for srv in [&one, &two] {
        let locked = Session::login(srv.client(), login, PASS, device("x")).await;
        assert_eq!(locked.err().unwrap().code(), Some("too_many_attempts"));
    }

    // So do wrong invite codes.
    let (one, two) = pair(Registration::Invite).await;
    let signup = |srv: &TestServer, invite: &str| {
        let client = srv.client();
        let req = SignupRequest {
            login: format!("inv-{}@example.com", uuid::Uuid::new_v4().simple()),
            salt: vec![0; 16],
            kdf: KdfParams {
                alg: "argon2id".into(),
                m_cost: 64 * 1024,
                t_cost: 3,
                p_cost: 1,
            },
            auth_key: vec![1; 32],
            wrapped_ak: vec![2; 73],
            wrapped_ak_recovery: vec![3; 73],
            recovery_auth_key: vec![4; 32],
            invite: Some(invite.to_owned()),
        };
        async move {
            client
                .signup(&req)
                .await
                .map(drop)
                .map_err(|e| e.code().map(str::to_owned))
        }
    };
    for srv in [&one, &two, &two] {
        assert_eq!(
            signup(srv, "made-up").await,
            Err(Some("invalid_invite".into()))
        );
    }
    let code = ubs_server::admin::create_invites(&one.store(), SECRET, 1, 7)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        signup(&one, &code).await,
        Err(Some("too_many_attempts".into())),
        "even a valid code waits out the minute"
    );
}

async fn push_close(ws: &mut Ws) -> (u16, String) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(Some(frame)))) => {
                    return (u16::from(frame.code), frame.reason.to_string());
                }
                Some(Ok(_)) => continue,
                other => panic!("push channel ended without a close frame: {other:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for the push channel to close")
}

async fn accounts_move(dbs: &Databases) {
    use reqwest::Method;
    let from = TestServer::new(dbs).await;
    let to = TestServer::serve_with(
        dbs.fresh_db().await,
        Settings {
            cell: "c8".into(),
            ..test_settings(test_limits())
        },
    )
    .await;
    let a = from.signup("mover@example.com").await;
    let b = from.login("mover@example.com").await;
    let pushed = a
        .push("bookmarks", &[rec("x", "1"), rec("y", "2")], None)
        .await
        .unwrap();
    a.send_tab(&b.device_id, "https://example.com/", "Example", "first")
        .await
        .unwrap();
    let epoch = a
        .client
        .get_records("bookmarks", &RecordQuery::default())
        .await
        .unwrap()
        .epoch;

    // The admin API wants its token.
    let anonymous = reqwest::Client::new()
        .get(format!("{}/admin/v1/accounts", from.admin_url))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    // Marking an account moved without freezing it could lose writes.
    let unfrozen = admin(&from, Method::POST, "/accounts/mover@example.com/moved")
        .json(&serde_json::json!({"cell": "c8"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unfrozen.status(), 409);

    // 1. Freeze: writes wait, reads carry on.
    let frozen = admin(&from, Method::PUT, "/accounts/Mover@Example.com/frozen")
        .json(&serde_json::json!({"frozen": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(frozen.status(), 204);
    let write = a
        .push("bookmarks", &[rec("z", "3")], Some(pushed.modified))
        .await;
    assert_eq!(rejection(write), (Some(503), "account_moving".into()));
    let raw = reqwest::Client::new()
        .delete(format!("{}/v1/collections/tabs", from.url))
        .bearer_auth(a.device_token())
        .send()
        .await
        .unwrap();
    assert_eq!(raw.status(), 503);
    assert_eq!(raw.headers()["retry-after"], "5");
    let offer = a.offer_pairing(device("new")).await.err().unwrap();
    assert_eq!(offer.code(), Some("account_moving"));
    let login = Session::login(from.client(), "mover@example.com", PASS, device("x"))
        .await
        .err()
        .unwrap();
    assert_eq!(login.code(), Some("account_moving"));
    assert_eq!(b.pull("bookmarks", 0, None).await.unwrap().records.len(), 2);

    // 2. Copy it to the other cell, where it arrives frozen.
    let export = admin(&from, Method::GET, "/accounts/mover@example.com/export")
        .send()
        .await
        .unwrap();
    assert_eq!(export.status(), 200);
    let export = export.bytes().await.unwrap();
    let import = || {
        admin(&to, Method::POST, "/accounts/import")
            .header("content-type", "application/cbor")
            .body(export.clone())
            .send()
    };
    assert_eq!(import().await.unwrap().status(), 201);
    assert_eq!(import().await.unwrap().status(), 409, "only once");

    // 3. Mark it moved: open push channels and old tokens are sent on.
    let mut wb = push_channel(&b).await;
    let moved = admin(&from, Method::POST, "/accounts/mover@example.com/moved")
        .json(&serde_json::json!({"cell": "c8"}))
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), 204);
    assert_eq!(
        next_push(&mut wb).await,
        Some(PushMessage::AccountMoved { cell: "c8".into() })
    );
    assert_eq!(
        push_close(&mut wb).await,
        (ubs_proto::close_code::MOVED, "c8".into())
    );
    let old = a.client.devices().await.err().unwrap();
    assert_eq!(old.status().map(|s| s.as_u16()), Some(421));
    assert_eq!(old.moved_to(), Some("c8"));
    let body: serde_json::Value = reqwest::Client::new()
        .get(format!("{}/v1/devices", from.url))
        .bearer_auth(a.device_token())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["cell"], "c8");
    // A push channel opened with the old token is sent on too.
    let mut late = ws_raw(&b).await;
    send_json(
        &mut late,
        &ClientMessage::Auth {
            token: b.device_token().to_owned(),
            options: Default::default(),
        },
    )
    .await;
    assert_eq!(
        next_push(&mut late).await,
        Some(PushMessage::AccountMoved { cell: "c8".into() })
    );
    assert_eq!(
        push_close(&mut late).await,
        (ubs_proto::close_code::MOVED, "c8".into())
    );
    let gone: i64 = sqlx::query_scalar("SELECT count(*) FROM accounts")
        .fetch_one(&from.db)
        .await
        .unwrap();
    assert_eq!(gone, 0, "nothing of the account stays behind");

    // 4. Same secret, new cell: no new sign-in, and nothing to upload again.
    let moved_token = |s: &Session| {
        let (_, secret) = ubs_proto::cell::split_token(s.device_token()).unwrap();
        ubs_proto::cell::token("c8", secret)
    };
    let a2 = to.client().with_token(moved_token(&a));
    let page = a2
        .get_records("bookmarks", &RecordQuery::default())
        .await
        .unwrap();
    assert_eq!(page.records.len(), 2);
    assert_eq!(
        page.epoch, epoch,
        "same epoch, so devices upload nothing again"
    );
    assert_eq!(page.restored_until, 0);
    assert_eq!(a2.devices().await.unwrap().len(), 2);
    let b2 = to.client().with_token(moved_token(&b));
    assert!(b2.push_url().ends_with("/v1/ws?cell=c8"));
    assert_eq!(
        b2.commands().await.unwrap().len(),
        1,
        "the sent tab came along"
    );

    // 5. Unfrozen on the new cell, writes resume with later timestamps.
    let unfrozen = admin(&to, Method::PUT, "/accounts/mover@example.com/frozen")
        .json(&serde_json::json!({"frozen": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(unfrozen.status(), 204);
    let mut a_moved = a;
    a_moved.client = a2;
    let next = a_moved
        .push("bookmarks", &[rec("z", "3")], Some(pushed.modified))
        .await
        .unwrap();
    assert!(next.modified > pushed.modified);
    // Logging in on the new cell makes a token for it.
    assert!(
        to.login("mover@example.com")
            .await
            .device_token()
            .starts_with("c8.")
    );
}

/// A browser whose extension was removed (local storage, so its token, gone) and added again
/// pairs as a brand-new device unless the approving device says which one it replaces.
async fn repairing_a_browser(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let desktop = srv.signup("repair@example.com").await;

    async fn pair(
        srv: &TestServer,
        existing: &Session,
        name: &str,
        replaces: Option<&str>,
    ) -> Result<Session, ubs_client::ClientError> {
        let mut offer = existing.offer_pairing(device("Desktop")).await.unwrap();
        let mut joined = JoinedPairing::join(srv.client(), &offer.code.to_string(), device(name))
            .await
            .unwrap();
        exchange(&mut offer, &mut joined).await;
        let sas = joined.sas().unwrap().to_owned();
        assert!(offer.check_sas(&sas));
        offer.approve(replaces).await?;
        Ok(joined.poll().await.unwrap().expect("approved").0)
    }
    let code = |r: Result<Session, ubs_client::ClientError>| {
        r.err().and_then(|e| e.code().map(str::to_owned))
    };

    let first = pair(&srv, &desktop, "Browser", None).await.unwrap();
    first
        .push(
            "tabs",
            &[rec(&first.device_id, "from the first install")],
            None,
        )
        .await
        .unwrap();
    // The extension is removed: its token is lost, and it never logged out, so nothing is revoked.
    let old_id = first.device_id.clone();
    let old_client = first.client.clone();
    drop(first);

    // Added again with nothing said about the old one: a new device beside it.
    let second = pair(&srv, &desktop, "Browser", None).await.unwrap();
    assert_ne!(second.device_id, old_id);
    assert_eq!(desktop.devices().await.unwrap().len(), 3);
    assert_eq!(old_client.devices().await.unwrap().len(), 3, "still live");

    // Only another device of this account can be replaced, and a refusal leaves the pairing open.
    let other = srv.signup("repair-other@example.com").await;
    assert_eq!(
        code(pair(&srv, &desktop, "Browser", Some(&desktop.device_id)).await).as_deref(),
        Some("bad_request")
    );
    assert_eq!(
        code(pair(&srv, &desktop, "Browser", Some("not-a-uuid")).await).as_deref(),
        Some("bad_request")
    );
    for foreign in [
        other.device_id.as_str(),
        "00000000-0000-4000-8000-000000000000",
    ] {
        assert_eq!(
            code(pair(&srv, &desktop, "Browser", Some(foreign)).await).as_deref(),
            Some("not_found")
        );
    }
    assert_eq!(
        desktop.devices().await.unwrap().len(),
        3,
        "nothing was replaced or added"
    );
    assert_eq!(other.devices().await.unwrap().len(), 1);

    // Set up a third time, replacing the first install: its place is taken over, in one step.
    let third = pair(&srv, &desktop, "Browser", Some(&old_id))
        .await
        .unwrap();
    let listed = desktop.devices().await.unwrap();
    assert_eq!(listed.len(), 3);
    let ids: Vec<_> = listed.iter().map(|d| d.id.as_str()).collect();
    assert!(!ids.contains(&old_id.as_str()));
    assert!(ids.contains(&second.device_id.as_str()) && ids.contains(&third.device_id.as_str()));
    // Its token is dead and what it left behind went with it.
    assert_eq!(rejection(old_client.devices().await).0, Some(401));
    assert!(
        desktop
            .pull("tabs", 0, None)
            .await
            .unwrap()
            .records
            .is_empty()
    );
}

async fn pairing_token_reuse(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("pair-reuse@example.com").await;
    let fresh = srv.client();
    let token_hash = vec![7u8; 32];
    let one = a.offer_pairing(device("a")).await.unwrap();
    let two = a.offer_pairing(device("a")).await.unwrap();
    for offer in [&one, &two] {
        fresh
            .pairing_join(
                offer.code.channel_id(),
                &offer.code.join_token(),
                &join_request(&offer.code, token_hash.clone()),
            )
            .await
            .unwrap();
    }
    // These joiners have no real keys; mark them as revealed.
    sqlx::query("UPDATE pairing_channels SET new_public_key = zeroblob(1216)")
        .execute(&srv.db)
        .await
        .unwrap();
    a.client
        .pairing_complete(
            one.code.channel_id(),
            vec![0; ubs_crypto::pairing::MLKEM768_CT_LEN + 73],
            None,
        )
        .await
        .unwrap();
    let in_use = (Some(409), "token_in_use".to_owned());
    assert_eq!(
        rejection(
            a.client
                .pairing_complete(
                    two.code.channel_id(),
                    vec![0; ubs_crypto::pairing::MLKEM768_CT_LEN + 73],
                    None,
                )
                .await
        ),
        in_use
    );
    let three = a.offer_pairing(device("a")).await.unwrap();
    assert_eq!(
        rejection(
            fresh
                .pairing_join(
                    three.code.channel_id(),
                    &three.code.join_token(),
                    &join_request(&three.code, token_hash),
                )
                .await
        ),
        in_use,
        "a registered token can't join a new pairing"
    );

    // Malformed keys and hashes are refused up front.
    let offer = |meta_len: usize, join_hash: Vec<u8>| PairingOffer {
        meta: vec![2; meta_len],
        join_hash,
    };
    assert_eq!(
        rejection(a.client.pairing_offer(&offer(10, vec![1; 32])).await),
        bad_request()
    );
    assert_eq!(
        rejection(a.client.pairing_offer(&offer(64, vec![1; 5])).await),
        bad_request()
    );
    let short_key = PairingJoin {
        public_key_hash: vec![2; 31],
        ..join_request(&three.code, vec![8; 32])
    };
    let short_hash = join_request(&three.code, vec![8; 5]);
    for request in [short_key, short_hash] {
        assert_eq!(
            rejection(
                fresh
                    .pairing_join(three.code.channel_id(), &three.code.join_token(), &request)
                    .await
            ),
            bad_request()
        );
    }
    assert_eq!(
        rejection(
            a.client
                .pairing_complete(two.code.channel_id(), vec![0; 10], None)
                .await
        ),
        bad_request()
    );
}

async fn pairing_device_cap(dbs: &Databases) {
    let Store::Sqlite(mut sqlite) = dbs.fresh_db().await else {
        unreachable!()
    };
    sqlite.set_max_devices(2);
    let srv = TestServer::serve(Store::Sqlite(sqlite), Registration::Open, test_limits()).await;
    let a = srv.signup("pair-cap@example.com").await;
    for expected in [None, Some("too_many_devices")] {
        let mut offer = a.offer_pairing(device("a")).await.unwrap();
        let mut joined = JoinedPairing::join(srv.client(), &offer.code.to_string(), device("new"))
            .await
            .unwrap();
        exchange(&mut offer, &mut joined).await;
        assert_eq!(
            offer
                .approve(None)
                .await
                .err()
                .and_then(|e| e.code().map(str::to_owned))
                .as_deref(),
            expected
        );
    }
}

async fn length_checks(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let login = "lengths@example.com";
    let a = srv.signup(login).await;
    let c = srv.client();
    assert_eq!(
        rejection(
            c.login(&LoginRequest {
                login: login.into(),
                auth_key: vec![0; 31],
            })
            .await
        ),
        bad_request()
    );
    assert_eq!(
        rejection(
            c.recover_start(&RecoverStartRequest {
                login: login.into(),
                recovery_auth_key: vec![0; 5],
            })
            .await
        ),
        bad_request()
    );
    assert_eq!(
        rejection(
            a.client
                .delete_account(&DeleteAccountRequest {
                    auth_key: vec![0; 5]
                })
                .await
        ),
        bad_request()
    );
    let kdf = a.client.me().await.unwrap().kdf;
    assert_eq!(
        rejection(
            a.client
                .change_passphrase(&ChangePassphraseRequest {
                    current_auth_key: vec![0; 32],
                    new: NewPassphrase {
                        salt: vec![0; 15],
                        kdf,
                        auth_key: vec![0; 32],
                        wrapped_ak: vec![0; 73],
                    },
                    revoke_other_devices: false,
                })
                .await
        ),
        bad_request()
    );
    let record = |payload: Vec<u8>, ttl_secs| RecordUpload {
        id: "r".into(),
        schema: 1,
        deleted: false,
        payload,
        ttl_secs,
    };
    for bad in [
        record(vec![1], Some(3_000_000_000)),
        record(vec![], None), // only tombstones may be empty
    ] {
        assert_eq!(
            rejection(a.client.upload_records("tabs", &[bad], None).await),
            bad_request()
        );
    }
}

async fn trusted_proxy(dbs: &Databases) {
    let settings = Settings {
        trust_proxy: true,
        ..test_settings(Limits {
            rates: RateConfig {
                auth_requests_per_minute: 2,
                ..test_limits().rates
            },
            ..test_limits()
        })
    };
    let srv = TestServer::serve_with(dbs.fresh_db().await, settings).await;
    let http = reqwest::Client::new();
    let prelogin = |forwarded: &'static str| {
        let req = http
            .post(format!("{}/v1/auth/prelogin", srv.url))
            .header("x-forwarded-for", forwarded)
            .json(&serde_json::json!({ "login": "someone@example.com" }));
        async move { req.send().await.unwrap().status().as_u16() }
    };
    assert_eq!(prelogin("198.51.100.1").await, 200);
    assert_eq!(prelogin("198.51.100.1").await, 200);
    assert_eq!(prelogin("198.51.100.1").await, 429);
    assert_eq!(
        prelogin("198.51.100.2").await,
        200,
        "each client has its own budget"
    );
    // Only the address the proxy appended counts; a client can't prepend its own.
    assert_eq!(prelogin("192.0.2.77, 198.51.100.1").await, 429);
}

async fn background_maintenance(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("bg-purge@example.com").await;
    a.client
        .upload_records(
            "tabs",
            &[RecordUpload {
                id: "t".into(),
                schema: 1,
                deleted: false,
                payload: vec![1; 10],
                ttl_secs: Some(60),
            }],
            None,
        )
        .await
        .unwrap();
    sqlx::query("UPDATE records SET ttl_expires = $1")
        .bind(past())
        .execute(&srv.db)
        .await
        .unwrap();
    let state = AppState::new(srv.store(), test_settings(test_limits()));
    ubs_server::maintenance::spawn(state.clone(), std::time::Duration::from_millis(50));
    let backups = dbs
        .dir
        .join(format!("bg-backups-{}", uuid::Uuid::new_v4().simple()));
    ubs_server::store::backup::spawn(
        srv.store(),
        backups,
        std::time::Duration::from_secs(3600),
        3,
        state.metrics.clone(),
    );
    // Both run at start, and say so in the metrics.
    let mut metrics = String::new();
    for _ in 0..100 {
        metrics = ubs_server::metrics::render(axum::extract::State(state.clone())).await;
        if metrics.contains("ubs_purged_total{kind=\"records\"} 1\n")
            && metrics.contains("ubs_purge_last_success_timestamp_seconds ")
            && metrics.contains("ubs_backup_last_success_timestamp_seconds ")
        {
            let left: i64 = sqlx::query_scalar("SELECT count(*) FROM records")
                .fetch_one(&srv.db)
                .await
                .unwrap();
            assert_eq!(left, 0, "the background job purged the expired record");
            assert!(
                metrics.contains("ubs_backup_failures_total 0\n"),
                "{metrics}"
            );
            assert!(!metrics.contains("ubs_backup_last_bytes 0\n"), "{metrics}");
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the background jobs did not purge and back up:\n{metrics}");
}

async fn health_without_db(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let health = || async {
        reqwest::get(format!("{}/healthz", srv.url))
            .await
            .unwrap()
            .status()
            .as_u16()
    };
    // The container's health check asks the same endpoint.
    let bind: std::net::SocketAddr = srv.url.trim_start_matches("http://").parse().unwrap();
    let check = || ubs_server::serve::check_health(bind);
    assert_eq!(health().await, 200);
    check().await.unwrap();
    srv.store.close().await;
    assert_eq!(health().await, 503);
    let err = check().await.unwrap_err().to_string();
    assert!(
        err.contains("503") && err.contains("database unavailable"),
        "{err}"
    );

    let nothing = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed = nothing.local_addr().unwrap();
    drop(nothing);
    assert!(ubs_server::serve::check_health(closed).await.is_err());
}

async fn permanent_invites(dbs: &Databases) {
    let family = ubs_server::admin::new_invite_code(ubs_server::admin::PERMANENT_CODE_LEN);
    let settings = Settings {
        registration: Registration::Invite,
        invite_codes: vec![ubs_server::admin::permanent_invite_hash(SECRET, &family).unwrap()],
        ..test_settings(Limits {
            rates: RateConfig {
                invite_failures_per_minute: 3,
                ..test_limits().rates
            },
            ..test_limits()
        })
    };
    let srv = TestServer::serve_with(dbs.fresh_db().await, settings).await;
    let signup = |invite: &str| {
        let client = srv.client();
        let req = SignupRequest {
            login: format!("perm-{}@example.com", uuid::Uuid::new_v4().simple()),
            salt: vec![0; 16],
            kdf: KdfParams {
                alg: "argon2id".into(),
                m_cost: 64 * 1024,
                t_cost: 3,
                p_cost: 1,
            },
            auth_key: vec![1; 32],
            wrapped_ak: vec![2; 73],
            wrapped_ak_recovery: vec![3; 73],
            recovery_auth_key: vec![4; 32],
            invite: Some(invite.to_owned()),
        };
        async move {
            client
                .signup(&req)
                .await
                .map(drop)
                .map_err(|e| e.code().map(str::to_owned))
        }
    };

    // Reusable, and typed any way: lower case, spaces instead of dashes.
    signup(&family).await.unwrap();
    signup(&family.to_lowercase().replace('-', " "))
        .await
        .unwrap();
    assert_eq!(
        signup("not-the-code").await,
        Err(Some("invalid_invite".into()))
    );
    // Nothing about it is stored: it isn't an entry in the invites table.
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM invites")
        .fetch_one(&srv.db)
        .await
        .unwrap();
    assert_eq!(stored, 0);
    // Single-use codes still work beside it.
    let codes = ubs_server::admin::create_invites(&srv.store(), SECRET, 1, 7)
        .await
        .unwrap();
    signup(&codes[0]).await.unwrap();
    assert_eq!(signup(&codes[0]).await, Err(Some("invalid_invite".into())));

    // Valid codes cost nothing, but the third wrong one this minute (from any
    // address) uses up the server-wide budget, and then even a right one waits.
    assert_eq!(
        signup("still-wrong").await,
        Err(Some("invalid_invite".into()))
    );
    assert_eq!(signup(&family).await, Err(Some("too_many_attempts".into())));

    // Clients learn the mode before asking for a code, but not whether one is configured.
    let info: serde_json::Value = reqwest::get(format!("{}/v1/info", srv.url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["registration"], "invite");
    assert_eq!(
        info.as_object().unwrap().len(),
        4,
        "api, server, min_client, registration"
    );
}

/// Sends `request` over a raw connection and returns what comes back before
/// the server closes it, failing if it neither answers nor closes in time.
async fn raw_exchange(url: &str, request: &[u8]) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = url.trim_start_matches("http://");
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    conn.write_all(request).await.unwrap();
    let mut reply = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        conn.read_to_end(&mut reply),
    )
    .await
    .expect("the server should give up on a stalled request")
    .ok();
    String::from_utf8_lossy(&reply).into_owned()
}

async fn slow_clients(dbs: &Databases) {
    let limits = Limits {
        request_header_timeout: std::time::Duration::from_millis(300),
        request_body_idle_timeout: std::time::Duration::from_millis(300),
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    // Headers that never finish: the connection is closed.
    let reply = raw_exchange(&srv.url, b"GET /healthz HTTP/1.1\r\nHost: x\r\n").await;
    assert!(!reply.contains("200 OK"), "{reply}");
    // A body that stops halfway: the request fails instead of waiting.
    let stalled =
        b"POST /v1/auth/prelogin HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n\
        Content-Length: 100\r\nConnection: close\r\n\r\n{\"login\":";
    let reply = raw_exchange(&srv.url, stalled).await;
    assert!(reply.starts_with("HTTP/1.1 4"), "{reply}");
    // Normal requests are unaffected.
    let ok = reqwest::get(format!("{}/healthz", srv.url)).await.unwrap();
    assert_eq!(ok.status().as_u16(), 200);
}

async fn unauthenticated_push_cap(dbs: &Databases) {
    let limits = Limits {
        push: PushConfig {
            max_unauthenticated_push_per_address: 2,
            ..test_limits().push
        },
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    let a = srv.signup("ws-pending@example.com").await;
    // Two connections that haven't sent their token yet use up this address's share.
    let mut first = ws_raw(&a).await;
    let _second = ws_raw(&a).await;
    match tokio_tungstenite::connect_async(a.client.push_url()).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status().as_u16(), 429)
        }
        other => panic!("expected 429, got {other:?}"),
    }
    // Authenticating frees a slot.
    send_json(
        &mut first,
        &ClientMessage::Auth {
            token: a.device_token().to_owned(),
            options: Default::default(),
        },
    )
    .await;
    assert_eq!(next_push(&mut first).await, Some(PushMessage::Ready));
    let _third = ws_raw(&a).await;
}

async fn ws_oversized_frame_rejected_immediately(dbs: &Databases) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let srv = TestServer::new(dbs).await;
    let addr = srv.url.strip_prefix("http://").unwrap();
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET /v1/ws HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = [0u8; 512];
    let n = stream.read(&mut resp).await.unwrap();
    assert!(
        String::from_utf8_lossy(&resp[..n]).starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols"
    );

    // Send only the WebSocket frame header declaring a payload 1 byte over MAX_TUNNEL_REQUEST
    // (masked binary frame, 64-bit extended length), without sending the body. With
    // max_frame_size set, the server must reject the frame header immediately instead of
    // waiting to buffer up to 16 MiB.
    let oversized = (ubs_proto::MAX_TUNNEL_REQUEST + 1) as u64;
    let mut header = Vec::with_capacity(14);
    header.push(0x82); // FIN + Binary
    header.push(0x80 | 127); // MASK + 64-bit length
    header.extend_from_slice(&oversized.to_be_bytes());
    header.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]); // masking key
    stream.write_all(&header).await.unwrap();

    let mut buf = [0u8; 64];
    let closed = tokio::time::timeout(std::time::Duration::from_millis(500), async {
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return true,
                Ok(_) => continue,
            }
        }
    })
    .await;
    assert_eq!(
        closed,
        Ok(true),
        "server did not close oversized frame header immediately"
    );
}

async fn collections_per_account_are_capped(dbs: &Databases) {
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("many-collections@example.com").await;
    let rec = |id: &str| RecordUpload {
        id: id.into(),
        schema: 1,
        deleted: false,
        payload: b"v".to_vec(),
        ttl_secs: None,
    };
    for i in 0..64 {
        a.client
            .upload_records(&format!("c{i}"), &[rec("r1")], None)
            .await
            .unwrap();
    }
    // Uploading to an existing collection still succeeds.
    a.client
        .upload_records("c0", &[rec("r2")], None)
        .await
        .unwrap();
    // Creating one more collection is rejected with 409 too_many_collections.
    let err = a
        .client
        .upload_records("c64", &[rec("r1")], None)
        .await
        .expect_err("65th collection should be rejected");
    assert_eq!(err.status().map(|s| s.as_u16()), Some(409));
}

async fn revoked_device_cannot_finish_inflight_upload(dbs: &Databases) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let srv = TestServer::new(dbs).await;
    let a = srv.signup("revoke-race@example.com").await;
    let b = srv.login("revoke-race@example.com").await;

    let batch = vec![RecordUpload {
        id: "r-after-revoke".into(),
        schema: 1,
        deleted: false,
        payload: b"secret".to_vec(),
        ttl_secs: None,
    }];
    let mut body = Vec::new();
    ciborium::into_writer(&batch, &mut body).unwrap();

    let addr = srv.url.strip_prefix("http://").unwrap();
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /v1/collections/bookmarks HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Authorization: Bearer {}\r\n\
         Content-Type: application/cbor\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        b.device_token(),
        body.len()
    );
    // Send headers + first byte so DeviceAuth runs before the body finishes.
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&body[..1]).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Owner revokes device b while its upload is in flight.
    a.client.revoke_device(&b.device_id).await.unwrap();

    // Now finish sending the body: the write transaction must reject the revoked device.
    stream.write_all(&body[1..]).await.unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    let status_line = String::from_utf8_lossy(&resp)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    assert!(
        status_line.contains(" 401 "),
        "expected 401 after revocation, got: {status_line}"
    );
    let page = a
        .client
        .get_records("bookmarks", &RecordQuery::default())
        .await
        .unwrap();
    assert!(
        page.records.is_empty(),
        "revoked device's upload should not have landed"
    );
}

async fn stalled_page_reads_hit_per_account_cap(dbs: &Databases) {
    use tokio::io::AsyncWriteExt;

    let srv = TestServer::new(dbs).await;
    let a = srv.signup("stalled-reads@example.com").await;
    let other = srv.signup("other-reader@example.com").await;

    // 20 simultaneous small reads on one account must all succeed (no false 429s).
    other
        .client
        .upload_records(
            "history",
            &[RecordUpload {
                id: "small".into(),
                schema: 1,
                deleted: false,
                payload: vec![0x42; 300],
                ttl_secs: None,
            }],
            None,
        )
        .await
        .unwrap();
    let q = RecordQuery::default();
    let burst =
        futures_util::future::join_all((0..20).map(|_| other.client.get_records("history", &q)))
            .await;
    for res in burst {
        assert_eq!(res.unwrap().records.len(), 1);
    }

    // Upload ~15 MiB (larger than loopback TCP send+recv buffers) so 5 stalled
    // readers exceed the 64 MiB per-account buffered-page budget.
    let big = vec![0xABu8; 250 * 1024];
    for batch_i in 0..6 {
        let recs: Vec<RecordUpload> = (0..10)
            .map(|j| RecordUpload {
                id: format!("r{batch_i}-{j}"),
                schema: 1,
                deleted: false,
                payload: big.clone(),
                ttl_secs: None,
            })
            .collect();
        a.client
            .upload_records("history", &recs, None)
            .await
            .unwrap();
    }

    let addr = srv.url.strip_prefix("http://").unwrap();
    let req = format!(
        "GET /v1/collections/history HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Authorization: Bearer {}\r\n\
         Connection: close\r\n\r\n",
        a.device_token()
    );
    let mut stalled = Vec::new();
    for _ in 0..4 {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        stalled.push(s);
    }
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    // 5th concurrent ~15 MiB page read exceeds the 64 MiB budget and returns 429.
    let err = a
        .client
        .get_records("history", &RecordQuery::default())
        .await
        .expect_err("5th concurrent stalled large page read should be 429");
    assert_eq!(err.status().map(|s| s.as_u16()), Some(429));

    // Another account is unaffected (no cross-account global cap DoS).
    other
        .client
        .get_records("history", &RecordQuery::default())
        .await
        .unwrap();

    // A waiter blocked on budget must not have called read_records yet: start a
    // waiter, write a fresh record while it waits, then free the stalled sockets
    // and assert the waiter sees the record written while it was waiting.
    let waiter_client = a.client.clone();
    let waiter = tokio::spawn(async move {
        waiter_client
            .get_records("history", &RecordQuery::default())
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    a.client
        .upload_records(
            "history",
            &[RecordUpload {
                id: "written-while-waiting".into(),
                schema: 1,
                deleted: false,
                payload: b"fresh".to_vec(),
                ttl_secs: None,
            }],
            None,
        )
        .await
        .unwrap();

    // Closing the stalled sockets frees the budget so the waiter proceeds.
    drop(stalled);
    let page = waiter.await.unwrap().unwrap();
    assert!(
        page.records.iter().any(|r| r.id == "written-while-waiting"),
        "waiter should read from the store only after acquiring page budget"
    );
}

/// Bodies a client could send that no client of ours would: random bytes, a
/// valid-looking CBOR value cut or corrupted, nesting thousands deep, lengths
/// claiming gigabytes, JSON of the wrong shape. Whatever they are, the server
/// answers (a 4xx, or 2xx when it happens to be valid) and does not fall over.
/// `UBS_FUZZ_CASES` sets how many it sends to each endpoint (default 40).
async fn hostile_bodies(dbs: &Databases) {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

    let srv = TestServer::new(dbs).await;
    let a = srv.signup("hostile").await;
    let cases: usize = std::env::var("UBS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let seed = std::env::var("UBS_FUZZ_SEED").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    println!("UBS_FUZZ_SEED={seed}");
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &sha2::Sha256::digest(seed.as_bytes())),
    );

    let bytes = proptest::collection::vec(proptest::prelude::any::<u8>(), 0..512);
    // A CBOR array/map/bytes header claiming `n` items, followed by little or nothing.
    let claims = (
        proptest::sample::select(vec![
            0x80u8, 0x98, 0x99, 0x9a, 0x9b, 0xa0, 0xb9, 0xba, 0xbb, 0x58, 0x59, 0x5a, 0x5b, 0x78,
            0x79, 0x7a, 0x7b,
        ]),
        proptest::collection::vec(proptest::prelude::any::<u8>(), 0..16),
    )
        .prop_map(|(head, rest)| [vec![head], rest].concat());
    let nested = (
        1usize..20_000,
        proptest::sample::select(vec![0x81u8, 0xa1, 0x9f, 0xbf, 0xc1]),
    )
        .prop_map(|(depth, open)| {
            let mut v = vec![open; depth];
            v.push(0x00);
            v
        });
    let json = proptest::sample::select(vec![
        "{}",
        "[]",
        "null",
        "\"x\"",
        "1e999",
        "{\"a\":{\"a\":{\"a\":1}}}",
        "{\"login\":1}",
        "{\"id\":\"not a uuid\"}",
        "\u{0}",
        "",
    ])
    .prop_map(|s| s.as_bytes().to_vec());
    let deep_json =
        (1usize..20_000).prop_map(|d| format!("{}{}", "[".repeat(d), "]".repeat(d)).into_bytes());
    // Well-formed uploads with hostile field values, and the same cut or flipped.
    let upload = (
        proptest::string::string_regex("\\PC{0,80}").unwrap(),
        proptest::prelude::any::<u16>(),
        proptest::prelude::any::<bool>(),
        proptest::collection::vec(proptest::prelude::any::<u8>(), 0..3000),
        proptest::option::of(proptest::prelude::any::<u32>()),
    )
        .prop_map(|(id, schema, deleted, payload, ttl_secs)| RecordUpload {
            id,
            schema,
            deleted,
            payload,
            ttl_secs,
        });
    let batch = proptest::collection::vec(upload, 0..6)
        .prop_map(|b| {
            let mut out = Vec::new();
            ciborium::into_writer(&b, &mut out).unwrap();
            out
        })
        .boxed();
    let mangled = (
        batch.clone(),
        proptest::collection::vec(
            (
                proptest::prelude::any::<proptest::sample::Index>(),
                proptest::prelude::any::<u8>(),
            ),
            0..4,
        ),
        proptest::option::of(proptest::prelude::any::<proptest::sample::Index>()),
    )
        .prop_map(|(mut b, flips, cut)| {
            for (at, byte) in flips {
                if !b.is_empty() {
                    let i = at.index(b.len());
                    b[i] = byte;
                }
            }
            if let Some(c) = cut {
                b.truncate(c.index(b.len() + 1));
            }
            b
        });
    let body = proptest::prop_oneof![bytes, claims, nested, json, deep_json, batch, mangled];

    let id = uuid::Uuid::new_v4();
    let targets: Vec<(reqwest::Method, String, &str, bool)> = vec![
        (
            reqwest::Method::POST,
            "/v1/collections/tabs".into(),
            "application/cbor",
            true,
        ),
        (
            reqwest::Method::POST,
            "/v1/collections/history".into(),
            "application/cbor",
            true,
        ),
        (
            reqwest::Method::POST,
            "/v1/collections/%00..%2F%E2%80%AE".into(),
            "application/cbor",
            true,
        ),
        (
            reqwest::Method::POST,
            format!("/v1/devices/{id}/commands"),
            "application/cbor",
            true,
        ),
        (
            reqwest::Method::POST,
            "/v1/auth/prelogin".into(),
            "application/json",
            false,
        ),
        (
            reqwest::Method::POST,
            "/v1/auth/login".into(),
            "application/json",
            false,
        ),
        (
            reqwest::Method::POST,
            "/v1/accounts".into(),
            "application/json",
            false,
        ),
        (
            reqwest::Method::POST,
            "/v1/auth/recover/start".into(),
            "application/json",
            false,
        ),
        (
            reqwest::Method::POST,
            "/v1/auth/recover/finish".into(),
            "application/json",
            false,
        ),
        (
            reqwest::Method::POST,
            "/v1/accounts/passphrase".into(),
            "application/json",
            true,
        ),
        (
            reqwest::Method::POST,
            "/v1/pairing".into(),
            "application/json",
            true,
        ),
        (
            reqwest::Method::POST,
            format!("/v1/pairing/{id}/join"),
            "application/json",
            false,
        ),
        (
            reqwest::Method::POST,
            format!("/v1/pairing/{id}/respond"),
            "application/json",
            true,
        ),
        (
            reqwest::Method::POST,
            format!("/v1/pairing/{id}/reveal"),
            "application/json",
            false,
        ),
        (
            reqwest::Method::POST,
            format!("/v1/pairing/{id}/complete"),
            "application/json",
            true,
        ),
        (
            reqwest::Method::PATCH,
            format!("/v1/devices/{id}"),
            "application/json",
            true,
        ),
        (
            reqwest::Method::POST,
            format!("/v1/devices/{id}/blobs"),
            "application/json",
            true,
        ),
        (
            reqwest::Method::PUT,
            format!("/v1/blobs/{id}/chunks/0"),
            "application/octet-stream",
            true,
        ),
    ];
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .unwrap();
    for (method, path, content_type, authed) in targets {
        for _ in 0..cases {
            let data = body.new_tree(&mut runner).unwrap().current();
            let mut req = http
                .request(method.clone(), format!("{}{path}", srv.url))
                .header("Content-Type", content_type)
                .body(data.clone());
            if authed {
                req = req.bearer_auth(a.device_token());
            }
            let resp = req.send().await.unwrap_or_else(|e| {
                panic!(
                    "{method} {path} with {} bytes {:02x?}: {e}",
                    data.len(),
                    &data[..data.len().min(24)]
                )
            });
            assert!(
                resp.status().as_u16() < 500,
                "{method} {path} answered {} to {} bytes {:02x?}",
                resp.status(),
                data.len(),
                &data[..data.len().min(24)]
            );
        }
    }
    // The push channel: garbage before and after authenticating.
    let junk = proptest::prop_oneof![
        proptest::collection::vec(proptest::prelude::any::<u8>(), 0..200).prop_map(Message::binary),
        proptest::string::string_regex("\\PC{0,300}")
            .unwrap()
            .prop_map(Message::text),
        (1usize..5000).prop_map(|d| Message::text("[".repeat(d))),
        (1usize..9000).prop_map(|d| Message::text("x".repeat(d))),
        proptest::sample::select(vec![
            r#"{"type":"auth"}"#,
            r#"{"type":"auth","token":5}"#,
            r#"{"type":"nope"}"#,
            "null"
        ])
        .prop_map(Message::text),
    ];
    for authed in [false, true] {
        for _ in 0..cases.min(200) {
            let mut ws = if authed {
                push_channel(&a).await
            } else {
                ws_raw(&a).await
            };
            for _ in 0..3 {
                let m = junk.new_tree(&mut runner).unwrap().current();
                if ws.send(m).await.is_err() {
                    break;
                }
            }
            if authed {
                // Whatever it said, the channel still answers a ping or was closed cleanly.
                let _ = ws
                    .send(Message::text(
                        serde_json::to_string(&ClientMessage::Ping).unwrap(),
                    ))
                    .await;
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while let Some(Ok(m)) = ws.next().await {
                        if let Message::Text(t) = m
                            && t.contains("pong")
                        {
                            return;
                        }
                    }
                })
                .await
                .expect("push channel hung");
            }
        }
    }
    // Still serving.
    a.client.usage().await.unwrap();
}

/// Random uploads, tombstones, collection deletions, files and waiting blobs: after each step the
/// account's usage is what its records and blobs cost, no more and no less.
async fn usage_matches_what_is_stored(dbs: &Databases) {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

    let srv = TestServer::new(dbs).await;
    let login = "usage@example.com";
    let a = srv.signup(login).await;
    let b = srv.login(login).await;
    let cases: usize = std::env::var("UBS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let seed = std::env::var("UBS_FUZZ_SEED").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    println!("UBS_FUZZ_SEED={seed}");
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &sha2::Sha256::digest(seed.as_bytes())),
    );
    // (what to do, which record or collection, how big)
    let step = (0u8..7, 0usize..6, 0usize..3000);
    let mut waiting: Vec<String> = Vec::new();
    let (mut did_files, mut did_records) = (0, 0);
    for _ in 0..cases * 5 {
        let (what, n, size) = step.new_tree(&mut runner).unwrap().current();
        let collection = if n % 2 == 0 { "history" } else { "tabs" };
        match what {
            0 | 1 => {
                let data = "x".repeat(size);
                did_records += a
                    .push(collection, &[rec(&format!("r{n}"), &data)], None)
                    .await
                    .is_ok() as i32;
            }
            2 => {
                let _ = a.push(collection, &[(format!("r{n}"), None)], None).await;
            }
            3 => {
                let _ = a.client.delete_collection(collection).await;
            }
            4 => {
                let data = vec![7u8; size];
                did_files += a
                    .send_file(
                        &b.device_id,
                        "f.bin",
                        "application/octet-stream",
                        size as u64,
                        &data[..],
                        "laptop",
                    )
                    .await
                    .is_ok() as i32;
            }
            6 => {
                // A device that leaves with a file waiting for it, and its own tabs record.
                let d = srv.login(login).await;
                let _ = a.push("tabs", &[rec(&d.device_id, "tabs")], None).await;
                let _ = a
                    .send_file(
                        &d.device_id,
                        "g.bin",
                        "application/octet-stream",
                        size as u64,
                        &vec![1u8; size][..],
                        "laptop",
                    )
                    .await;
                a.client.revoke_device(&d.device_id).await.unwrap();
            }
            _ => {
                if waiting.len() > 3 || (size % 2 == 0 && !waiting.is_empty()) {
                    let id = waiting.remove(n % waiting.len());
                    a.client.delete_blob(&id).await.unwrap();
                } else if let Ok(created) = a.client.create_blob(&b.device_id, size as u64).await {
                    waiting.push(created.id);
                }
            }
        }
        assert_usage_is_stored(&srv.db, login).await;
    }
    for id in waiting {
        a.client.delete_blob(&id).await.unwrap();
    }
    for c in ["history", "tabs"] {
        a.client.delete_collection(c).await.unwrap();
    }
    assert_usage_is_stored(&srv.db, login).await;
    let (files, held): (i64, i64) =
        sqlx::query_as("SELECT count(*), coalesce(sum(cost), 0) FROM blobs")
            .fetch_one(&srv.db)
            .await
            .unwrap();
    // Only the files that were sent whole are left (nobody took them), and they hold all the usage.
    assert_eq!(used_bytes(&srv.db, login).await, held, "{files} files left");
    assert!(did_files > 0 && did_records > 0, "the steps did something");
}

async fn assert_usage_is_stored(db: &SqlitePool, login: &str) {
    let records: i64 =
        sqlx::query_scalar("SELECT coalesce(sum(length(payload) + $1), 0) FROM records")
            .bind(ubs_server::RECORD_OVERHEAD_BYTES)
            .fetch_one(db)
            .await
            .unwrap();
    let blobs: i64 = sqlx::query_scalar("SELECT coalesce(sum(cost), 0) FROM blobs")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(
        used_bytes(db, login).await,
        records + blobs,
        "usage is what the records and blobs cost"
    );
}

/// Random sends, acknowledgements (by the right and the wrong device) and expiries to three
/// devices with a small queue: each device's inbox is what a plain model says, in the order sent.
async fn command_queues_match_a_model(dbs: &Databases) {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

    let Store::Sqlite(mut sqlite) = dbs.fresh_db().await else {
        unreachable!()
    };
    sqlite.set_command_limits(ubs_server::store::CommandLimits {
        max_pending_commands: 4,
        ..ubs_server::store::DEFAULT_COMMAND_LIMITS
    });
    let srv = TestServer::serve(Store::Sqlite(sqlite), Registration::Open, test_limits()).await;
    let a = srv.signup("cmdmodel@example.com").await;
    let b = srv.login("cmdmodel@example.com").await;
    let c = srv.login("cmdmodel@example.com").await;
    let devices = [&a, &b, &c];
    let cases: usize = std::env::var("UBS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let seed = std::env::var("UBS_FUZZ_SEED").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    println!("UBS_FUZZ_SEED={seed}");
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &sha2::Sha256::digest(seed.as_bytes())),
    );
    let step = (0u8..4, 0usize..3, 0usize..3, 0usize..8);
    // What each device should have waiting: (id, payload), oldest first.
    let mut model: [Vec<(String, Vec<u8>)>; 3] = [vec![], vec![], vec![]];
    let mut sent = 0u32;
    // What the run got to, so a model that never reaches the interesting calls can't pass.
    let (mut acked, mut expired, mut refused) = (0, 0, 0);
    for _ in 0..cases * 5 {
        let (what, from, to, which) = step.new_tree(&mut runner).unwrap().current();
        match what {
            0 | 1 => {
                let payload = format!("p{sent}").into_bytes();
                sent += 1;
                match devices[from]
                    .client
                    .send_command(&devices[to].device_id, payload.clone())
                    .await
                {
                    Ok(made) => {
                        assert!(model[to].len() < 4, "sent past the queue's limit");
                        model[to].push((made.id, payload));
                    }
                    Err(e) => {
                        refused += 1;
                        assert_eq!(e.code(), Some("too_many_commands"));
                        assert_eq!(model[to].len(), 4, "refused with room in the queue");
                    }
                }
            }
            2 if !model[to].is_empty() => {
                let (id, _) = model[to][which % model[to].len()].clone();
                // The wrong device can't acknowledge it; the right one can, and again does nothing.
                let wrong = (to + 1) % 3;
                assert_eq!(
                    devices[wrong]
                        .client
                        .ack_command(&id)
                        .await
                        .err()
                        .unwrap()
                        .code(),
                    Some("not_found")
                );
                devices[to].client.ack_command(&id).await.unwrap();
                acked += 1;
                model[to].retain(|(i, _)| *i != id);
                assert_eq!(
                    devices[to]
                        .client
                        .ack_command(&id)
                        .await
                        .err()
                        .unwrap()
                        .code(),
                    Some("not_found")
                );
            }
            3 if !model[to].is_empty() => {
                expired += 1;
                let (id, _) = model[to].remove(which % model[to].len());
                sqlx::query("UPDATE commands SET expires_at = $2 WHERE id = $1")
                    .bind(uuid::Uuid::parse_str(&id).unwrap())
                    .bind(past())
                    .execute(&srv.db)
                    .await
                    .unwrap();
            }
            _ => {}
        }
        for (i, d) in devices.iter().enumerate() {
            let inbox: Vec<(String, Vec<u8>)> = d
                .client
                .commands()
                .await
                .unwrap()
                .into_iter()
                .map(|c| (c.id, c.payload))
                .collect();
            assert_eq!(inbox, model[i], "device {i}'s inbox");
        }
    }
    assert!(
        acked > 0 && expired > 0 && refused > 0,
        "{acked} {expired} {refused}"
    );
}

/// Random batches of uploads and tombstones from two devices, some with a baseline that is stale,
/// and pulls from any point in any page size: a pull returns exactly the records changed after
/// that point, once each, in order, as the last upload of each left them.
async fn records_match_a_model(dbs: &Databases) {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    use std::collections::BTreeMap;

    let srv = TestServer::new(dbs).await;
    let a = srv.signup("recmodel@example.com").await;
    let b = srv.login("recmodel@example.com").await;
    let devices = [&a, &b];
    let cases: usize = std::env::var("UBS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let seed = std::env::var("UBS_FUZZ_SEED").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    println!("UBS_FUZZ_SEED={seed}");
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &sha2::Sha256::digest(seed.as_bytes())),
    );
    let step = (
        0usize..2,
        0u8..4,
        proptest::collection::vec((0usize..6, 0u8..4, 0usize..50), 1..4),
        0u8..4,
        0usize..4,
        1u32..5,
    );
    // collection -> id -> (modified, data or None for a tombstone)
    type Stored = BTreeMap<String, (i64, Option<Vec<u8>>)>;
    let mut model: BTreeMap<&str, Stored> = BTreeMap::new();
    // What each device last heard of each collection's time.
    let mut heard = [[0i64; 2]; 2];
    // The newest time each collection reached, which an expired record doesn't take back.
    let mut last: BTreeMap<&str, i64> = BTreeMap::new();
    let mut times: Vec<i64> = vec![0];
    // What the run got to, so a model that never reaches the interesting calls can't pass.
    let (mut accepted, mut refused, mut pulled, mut expired) = (0, 0, 0, 0);
    for _ in 0..cases * 5 {
        let (who, what, batch, baseline, back, page) =
            step.new_tree(&mut runner).unwrap().current();
        let c = ["history", "tabs"][what as usize % 2];
        let ci = what as usize % 2;
        if what < 2 {
            let records: Vec<(String, Option<Vec<u8>>)> = {
                // Ids within a batch are distinct.
                let mut seen = std::collections::BTreeSet::new();
                batch
                    .iter()
                    .filter(|(id, _, _)| seen.insert(*id))
                    .map(|(id, kind, size)| {
                        (format!("r{id}"), (*kind != 0).then(|| vec![*kind; *size]))
                    })
                    .collect()
            };
            let truth = last.get(c).copied().unwrap_or(0);
            let since = match baseline {
                0 => None,
                1 => Some(heard[who][ci]),
                // A time the server never reached: it was restored from a backup, so refuse.
                3 => Some(truth + 1 + back as i64),
                _ => Some(truth),
            };
            match devices[who].push(c, &records, since).await {
                Ok(done) => {
                    // Accepted: the baseline was the collection's own time.
                    if let Some(since) = since {
                        assert_eq!(since, truth, "accepted a baseline that was not current");
                    }
                    assert!(done.modified > truth, "time moved on");
                    heard[who][ci] = done.modified;
                    last.insert(c, done.modified);
                    accepted += 1;
                    // Each record has its own time, between the old time and the new one.
                    let learned = devices[who].pull(c, truth, Some(page)).await.unwrap();
                    let mut ids: Vec<&String> = records.iter().map(|r| &r.0).collect();
                    ids.sort();
                    let mut got: Vec<&String> = learned.records.iter().map(|r| &r.id).collect();
                    got.sort();
                    assert_eq!(got, ids, "a push changes just the records in it");
                    let m = model.entry(c).or_default();
                    for r in &learned.records {
                        assert!(r.modified > truth && r.modified <= done.modified);
                        let data = records.iter().find(|x| x.0 == r.id).unwrap().1.clone();
                        m.insert(r.id.clone(), (r.modified, data));
                        times.push(r.modified);
                    }
                }
                Err(e) => {
                    refused += 1;
                    assert_eq!(e.code(), Some("modified_since"));
                    assert_ne!(since.unwrap(), truth, "refused a good baseline");
                }
            }
        } else if what == 3 {
            // A record whose time to live ran out is gone for everyone, but the collection's time stays.
            let coll = ["history", "tabs"][back % 2];
            let m = model.entry(coll).or_default();
            if let Some(id) = m.keys().nth(who + back).cloned() {
                m.remove(&id);
                expired += 1;
                sqlx::query(
                    "UPDATE records SET ttl_expires = $1 WHERE id = $2 AND collection = $3",
                )
                .bind(past())
                .bind(&id)
                .bind(coll)
                .execute(&srv.db)
                .await
                .unwrap();
            }
        } else {
            let from = times[times.len().saturating_sub(1 + back) % times.len()];
            let got = devices[who].pull(c, from, Some(page)).await.unwrap();
            let mut want: Vec<(i64, String, Option<Vec<u8>>)> = model
                .get(c)
                .into_iter()
                .flatten()
                .filter(|(_, v)| v.0 > from)
                .map(|(id, v)| (v.0, id.clone(), v.1.clone()))
                .collect();
            want.sort();
            let have: Vec<(i64, String, Option<Vec<u8>>)> = got
                .records
                .iter()
                .map(|r| {
                    (
                        r.modified,
                        r.id.clone(),
                        (!r.deleted).then(|| r.data.clone()),
                    )
                })
                .collect();
            pulled += have.len();
            assert_eq!(have, want, "pull since {from} in pages of {page}");
            heard[who][ci] = heard[who][ci].max(got.last_modified);
        }
    }
    assert!(
        accepted > 0 && refused > 0 && pulled > 0 && expired > 0,
        "{accepted} {refused} {pulled} {expired}"
    );
}

/// Random creating, uploading (in any order, twice, wrongly), reading and deleting of files by
/// three devices: only the sender can upload, only the target can read, and only once the file is
/// whole; the sender and the target can delete it, once; and the account is charged for what is
/// held.
async fn blobs_match_a_model(dbs: &Databases) {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    use std::collections::BTreeMap;

    let srv = TestServer::new(dbs).await;
    let login = "blobmodel@example.com";
    let a = srv.signup(login).await;
    let b = srv.login(login).await;
    let c = srv.login(login).await;
    let devices = [&a, &b, &c];
    let cases: usize = std::env::var("UBS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let seed = std::env::var("UBS_FUZZ_SEED").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    println!("UBS_FUZZ_SEED={seed}");
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &sha2::Sha256::digest(seed.as_bytes())),
    );
    struct Blob {
        id: String,
        sender: usize,
        target: usize,
        size: u64,
        chunks: BTreeMap<u64, Vec<u8>>,
        complete: bool,
    }
    let sizes = [10u64, 100, ubs_proto::FILE_CHUNK_LEN + 1];
    let step = (
        0u8..5,
        0usize..3,
        0usize..3,
        0usize..3,
        0u64..4,
        0usize..8,
        any_u8(),
        0u8..2,
    );
    let mut blobs: Vec<Blob> = Vec::new();
    // What the run got to, so a model that never reaches the interesting calls can't pass.
    let (mut finished, mut read, mut deleted) = (0, 0, 0);
    for _ in 0..cases * 5 {
        let (mut what, mut who, other, size, mut index, which, mut fill, honest) =
            step.new_tree(&mut runner).unwrap().current();
        // Half the steps do the right next thing to some file: send its next chunk, read it, or
        // delete it, so that files get all the way through.
        if honest == 0 && !blobs.is_empty() {
            let blob = &blobs[which % blobs.len()];
            let whole = ubs_proto::file_chunk_count(blob.size);
            if !blob.complete {
                (what, who) = (1, blob.sender);
                index = (0..whole).find(|i| !blob.chunks.contains_key(i)).unwrap();
                fill = fill.max(1) | 1;
            } else if fill % 5 == 0 {
                (what, who) = (
                    3,
                    if fill % 2 == 0 {
                        blob.sender
                    } else {
                        blob.target
                    },
                );
            } else {
                (what, who, index) = (2, blob.target, u64::from(fill) % whole);
            }
        }
        match what {
            0 => {
                if blobs.len() > 6 {
                    continue;
                }
                let size = sizes[size];
                let made = devices[who]
                    .client
                    .create_blob(&devices[other].device_id, size)
                    .await
                    .unwrap();
                assert_eq!(made.chunks, ubs_proto::file_chunk_count(size));
                blobs.push(Blob {
                    id: made.id,
                    sender: who,
                    target: other,
                    size,
                    chunks: BTreeMap::new(),
                    complete: false,
                });
            }
            1 if !blobs.is_empty() => {
                let n = which % blobs.len();
                let blob = &mut blobs[n];
                // A length that is right, or (sometimes) one byte short.
                let right = ubs_proto::sealed_chunk_len(blob.size, index);
                let len =
                    right.unwrap_or(5) - u64::from(fill % 5 == 0 && right.is_some_and(|l| l > 0));
                let data = vec![fill; len as usize];
                let got = devices[who]
                    .client
                    .put_blob_chunk(&blob.id, index as u32, data.clone())
                    .await;
                if who != blob.sender {
                    assert_eq!(status(&got), Some(404), "only the sender uploads");
                } else if blob.complete {
                    assert_eq!(got.err().unwrap().code(), Some("blob_complete"));
                } else if right != Some(len) {
                    assert_eq!(status(&got), Some(400));
                } else {
                    blob.chunks.insert(index, data);
                    let whole = blob.chunks.len() as u64 == ubs_proto::file_chunk_count(blob.size);
                    assert_eq!(got.unwrap(), whole, "true once the last chunk is in");
                    blob.complete = whole;
                    finished += whole as i32;
                }
            }
            2 if !blobs.is_empty() => {
                let blob = &blobs[which % blobs.len()];
                let got = devices[who]
                    .client
                    .get_blob_chunk(&blob.id, index as u32)
                    .await;
                match blob.chunks.get(&index) {
                    Some(data) if who == blob.target && blob.complete => {
                        assert_eq!(&got.unwrap(), data);
                        read += 1;
                    }
                    _ => assert_eq!(
                        status(&got),
                        Some(404),
                        "unread by anyone but the target, or before it is whole"
                    ),
                }
            }
            3 if !blobs.is_empty() => {
                let n = which % blobs.len();
                let allowed = who == blobs[n].sender || who == blobs[n].target;
                let got = devices[who].client.delete_blob(&blobs[n].id).await;
                if allowed {
                    got.unwrap();
                    deleted += 1;
                    let gone = blobs.remove(n);
                    assert_eq!(
                        status(
                            &devices[gone.target]
                                .client
                                .get_blob_chunk(&gone.id, 0)
                                .await
                        ),
                        Some(404)
                    );
                    assert_eq!(
                        status(&devices[gone.sender].client.delete_blob(&gone.id).await),
                        Some(404)
                    );
                } else {
                    assert_eq!(
                        status(&got),
                        Some(404),
                        "only the sender or the target delete"
                    );
                }
            }
            _ => {}
        }
        assert_usage_is_stored(&srv.db, login).await;
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM blobs")
            .fetch_one(&srv.db)
            .await
            .unwrap();
        assert_eq!(rows, blobs.len() as i64);
    }
    assert!(
        finished > 0 && read > 0 && deleted > 0,
        "{finished} {read} {deleted}"
    );
}

fn status<T>(r: &ubs_client::Result<T>) -> Option<u16> {
    r.as_ref()
        .err()
        .and_then(|e| e.status())
        .map(|s| s.as_u16())
}

fn any_u8() -> impl proptest::strategy::Strategy<Value = u8> {
    0u8..=255
}

/// Devices joining, being named and being revoked, by any device: every live device sees the same
/// list, with the names it was given and itself marked; a revoked device is locked out at once,
/// and what was waiting for it or sent by it is gone, with the storage given back.
async fn devices_match_a_model(dbs: &Databases) {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

    let srv = TestServer::new(dbs).await;
    let login = "devmodel@example.com";
    let first = srv.signup(login).await;
    let cases: usize = std::env::var("UBS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let seed = std::env::var("UBS_FUZZ_SEED").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    println!("UBS_FUZZ_SEED={seed}");
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &sha2::Sha256::digest(seed.as_bytes())),
    );
    let step = (0u8..6, 0usize..8, 0usize..8, 0u32..1000);
    // Live devices with the name each was last given.
    let mut live: Vec<(Session, Option<String>)> = vec![(first, None)];
    let mut revoked: Vec<Session> = Vec::new();
    let mut named = 0;
    // Logging in is slow by design, so fewer steps than the other models.
    for _ in 0..cases {
        let (what, x, y, n) = step.new_tree(&mut runner).unwrap().current();
        let (x, y) = (x % live.len(), y % live.len());
        match what {
            0 if live.len() < 6 => {
                let d = srv.login(login).await;
                live.push((d, None));
            }
            1 | 2 => {
                let name = format!("Device {n}");
                let target = live[y].0.device_id.clone();
                live[x]
                    .0
                    .set_device_meta(&target, &device(&name))
                    .await
                    .unwrap();
                live[y].1 = Some(name);
                named += 1;
            }
            3 if live.len() > 1 => {
                // Something waiting for it, something it sent, and a file it was to get.
                let gone = live[y].0.device_id.clone();
                let other = (y + 1) % live.len();
                let _ = live[other]
                    .0
                    .client
                    .send_command(&gone, b"waiting".to_vec())
                    .await;
                let _ = live[y]
                    .0
                    .client
                    .send_command(&live[other].0.device_id, b"sent".to_vec())
                    .await;
                let _ = live[other]
                    .0
                    .send_file(
                        &gone,
                        "f.bin",
                        "application/octet-stream",
                        10,
                        &[1u8; 10][..],
                        "x",
                    )
                    .await;
                live[x].0.client.revoke_device(&gone).await.unwrap();
                let (dead, _) = live.remove(y);
                let again = live
                    .first()
                    .unwrap()
                    .0
                    .client
                    .revoke_device(&dead.device_id)
                    .await;
                assert_eq!(again.err().unwrap().code(), Some("not_found"));
                revoked.push(dead);
                let id = uuid::Uuid::parse_str(&revoked.last().unwrap().device_id).unwrap();
                let left: i64 = sqlx::query_scalar(
                    "SELECT (SELECT count(*) FROM commands WHERE target_device = $1)
                          + (SELECT count(*) FROM blobs WHERE target_device = $1 OR sender_device = $1)",
                )
                .bind(id)
                .fetch_one(&srv.db)
                .await
                .unwrap();
                assert_eq!(left, 0, "nothing is kept for a revoked device");
            }
            _ => {}
        }
        for (i, (d, _)) in live.iter().enumerate() {
            let list = d.devices().await.unwrap();
            let mut ids: Vec<&str> = list.iter().map(|l| l.id.as_str()).collect();
            ids.sort();
            let mut want: Vec<&str> = live.iter().map(|l| l.0.device_id.as_str()).collect();
            want.sort();
            assert_eq!(ids, want, "device {i} sees the live devices");
            let current: Vec<&str> = list
                .iter()
                .filter(|l| l.current)
                .map(|l| l.id.as_str())
                .collect();
            assert_eq!(current, vec![d.device_id.as_str()]);
            for (other, name) in &live {
                let seen = list.iter().find(|l| l.id == other.device_id).unwrap();
                if let Some(name) = name {
                    assert_eq!(seen.meta.as_ref().unwrap().name, *name);
                }
            }
        }
        for dead in &revoked {
            let err = dead.client.collections().await.err().unwrap();
            assert_eq!(
                err.code(),
                Some("unauthorized"),
                "a revoked device is locked out"
            );
        }
    }
    assert_usage_is_stored(&srv.db, login).await;
    assert!(
        !revoked.is_empty() && named > 0,
        "{} {named}",
        revoked.len()
    );
}

/// Random passphrase changes (some signing the other devices out), logins with current and old
/// passphrases: a login works exactly with the current passphrase, a device is signed out exactly
/// when a change that signs others out was made by another one, and the data stays readable.
async fn passphrases_match_a_model(dbs: &Databases) {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

    // Wrong passphrases are the point here, so the throttle must not stop them.
    let limits = Limits {
        rates: RateConfig {
            login_failures_per_minute: 100_000,
            ..test_limits().rates
        },
        ..test_limits()
    };
    let srv = TestServer::start(dbs, Registration::Open, limits).await;
    let login = "passmodel@example.com";
    let first = srv.signup(login).await;
    first
        .push("history", &[rec("kept", "still here")], None)
        .await
        .unwrap();
    let cases: usize = std::env::var("UBS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let seed = std::env::var("UBS_FUZZ_SEED").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    println!("UBS_FUZZ_SEED={seed}");
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &sha2::Sha256::digest(seed.as_bytes())),
    );
    let step = (0u8..4, 0usize..4, any_bool());
    let mut passphrases = vec![PASS.to_owned()];
    let mut live: Vec<Session> = vec![first];
    let mut signed_out: Vec<Session> = Vec::new();
    let (mut changes, mut old_tried) = (0, 0);
    for i in 0..cases {
        let (what, who, others) = step.new_tree(&mut runner).unwrap().current();
        let current = passphrases.last().unwrap().clone();
        match what {
            0 => {
                let next = format!("passphrase number {i}");
                let who = who % live.len();
                // Changing needs the passphrase now in force, not an old one.
                if passphrases.len() > 1 {
                    let old = &passphrases[passphrases.len() - 2];
                    let refused = live[who].change_passphrase(old, "never used", false).await;
                    assert!(refused.is_err(), "an old passphrase changed it");
                }
                live[who]
                    .change_passphrase(&current, &next, others)
                    .await
                    .unwrap();
                passphrases.push(next);
                changes += 1;
                if others {
                    let keep = live.swap_remove(who);
                    signed_out.append(&mut live);
                    live.push(keep);
                }
            }
            1 if live.len() < 4 => {
                let d = Session::login(srv.client(), login, &current, device("joined"))
                    .await
                    .unwrap();
                live.push(d);
            }
            2 if passphrases.len() > 1 => {
                old_tried += 1;
                let old = &passphrases[passphrases.len() - 2];
                assert!(
                    Session::login(srv.client(), login, old, device("old"))
                        .await
                        .is_err(),
                    "an old passphrase still logs in"
                );
            }
            _ => {}
        }
        for d in &live {
            assert!(d.client.collections().await.is_ok());
            let pulled = d.pull("history", 0, None).await.unwrap();
            assert_eq!(pulled.records[0].data, b"still here");
        }
        for d in &signed_out {
            assert_eq!(
                d.client.collections().await.err().unwrap().code(),
                Some("unauthorized")
            );
        }
    }
    assert!(
        changes > 0 && old_tried > 0 && !signed_out.is_empty(),
        "{changes} {old_tried}"
    );
}

fn any_bool() -> impl proptest::strategy::Strategy<Value = bool> {
    proptest::prelude::any::<bool>()
}

/// Random writes, failed writes, deletions of collections and commands, with every device of an
/// account (and a stranger) listening: exactly the devices that should hear of each change hear
/// of it, once, and no others.
async fn pushes_match_a_model(dbs: &Databases) {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

    let srv = TestServer::new(dbs).await;
    let login = "pushmodel@example.com";
    let a = srv.signup(login).await;
    let b = srv.login(login).await;
    let c = srv.login(login).await;
    let stranger = srv.signup("pushmodel-stranger@example.com").await;
    let devices = [&a, &b, &c];
    let mut sockets = [
        push_channel(&a).await,
        push_channel(&b).await,
        push_channel(&c).await,
    ];
    let mut stranger_socket = push_channel(&stranger).await;
    let cases: usize = std::env::var("UBS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let seed = std::env::var("UBS_FUZZ_SEED").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    println!("UBS_FUZZ_SEED={seed}");
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &sha2::Sha256::digest(seed.as_bytes())),
    );
    let step = (0u8..5, 0usize..3, 0usize..3, 0usize..3);
    // How many steps of each kind ran, so a run that skipped a kind can't pass.
    let mut ran = [0u32; 5];
    for n in 0..cases {
        let (what, who, other, coll) = step.new_tree(&mut runner).unwrap().current();
        // The first steps go through every kind once, so a short run cannot miss one by chance.
        let what = if n < 5 { n as u8 } else { what };
        ran[what as usize] += 1;
        let collection = ["history", "tabs", "bookmarks"][coll];
        // Who should hear what, from this step.
        let mut expect: [Option<PushMessage>; 3] = [None, None, None];
        match what {
            0 | 1 => {
                devices[who]
                    .push(collection, &[rec("r", "x")], None)
                    .await
                    .unwrap();
                for (i, e) in expect.iter_mut().enumerate() {
                    if i != who {
                        *e = Some(PushMessage::Changed {
                            collections: vec![collection.into()],
                        });
                    }
                }
            }
            2 => {
                // Refused: nobody hears.
                let refused = devices[who]
                    .push(collection, &[rec("r", "y")], Some(1))
                    .await;
                assert!(refused.is_err());
            }
            3 => {
                devices[who]
                    .client
                    .send_command(&devices[other].device_id, b"open".to_vec())
                    .await
                    .unwrap();
                expect[other] = Some(PushMessage::Command);
            }
            _ => {
                devices[who]
                    .client
                    .delete_collection(collection)
                    .await
                    .unwrap();
                for (i, e) in expect.iter_mut().enumerate() {
                    if i != who {
                        *e = Some(PushMessage::Changed {
                            collections: vec![collection.into()],
                        });
                    }
                }
            }
        }
        for (i, socket) in sockets.iter_mut().enumerate() {
            match &expect[i] {
                Some(message) => assert_eq!(
                    next_push(socket).await.as_ref(),
                    Some(message),
                    "device {i}"
                ),
                None => assert_silent_for(socket, 40).await,
            }
        }
        assert_silent_for(&mut stranger_socket, 40).await;
    }
    assert!(ran.iter().all(|n| *n > 0), "{ran:?}");
    // Nothing was said twice.
    for socket in sockets.iter_mut() {
        assert_silent_for(socket, 100).await;
    }
}

async fn assert_silent_for(ws: &mut Ws, millis: u64) {
    // Keepalive pings are not messages.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(millis);
    loop {
        match tokio::time::timeout_at(deadline, ws.next()).await {
            Err(_) => return,
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            Ok(other) => panic!("unexpected push message: {other:?}"),
        }
    }
}

/// Pairing calls in any order, by the right and the wrong device, with the right and the wrong
/// secrets and keys: each call works exactly when the channel is in a state that allows it, and
/// the new device is only ever registered once the offering device approved a revealed key.
async fn pairing_channels_match_a_model(dbs: &Databases) {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
    enum Phase {
        Offered,
        Joined,
        Responded,
        Revealed,
        Completed,
    }
    let srv = TestServer::new(dbs).await;
    let a = srv.signup("pairmodel@example.com").await;
    let b = srv.login("pairmodel@example.com").await;
    let cases: usize = std::env::var("UBS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let seed = std::env::var("UBS_FUZZ_SEED").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    println!("UBS_FUZZ_SEED={seed}");
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &sha2::Sha256::digest(seed.as_bytes())),
    );
    let step = (0u8..7, any_bool(), any_bool(), 0u8..3);
    let meta = vec![2u8; ubs_crypto::ENVELOPE_OVERHEAD + 10];
    let sealed = vec![9u8; ubs_crypto::pairing::MLKEM768_CT_LEN + 48];
    let hash = |bytes: &[u8]| Sha256::digest(bytes).to_vec();
    let anon = srv.client();
    let mut devices = a.client.devices().await.unwrap().len();
    let mut opened = 0u32;
    let mut completed = 0u32;
    let mut steps = 0usize;

    // One channel at a time; when it is gone, the next is offered.
    'channels: loop {
        opened += 1;
        // Stay under the account's device limit however long the run is: when a new channel is
        // offered, the devices paired through earlier ones are no longer wanted.
        if devices >= 40 {
            let all = a.client.devices().await.unwrap();
            for d in all.iter().filter(|d| !d.current && d.id != b.device_id) {
                a.client.revoke_device(&d.id).await.unwrap();
                devices -= 1;
            }
        }
        let join_secret = format!("join-secret-{opened}");
        let offered = a
            .client
            .pairing_offer(&ubs_proto::PairingOffer {
                meta: meta.clone(),
                join_hash: hash(join_secret.as_bytes()),
            })
            .await
            .unwrap();
        let channel = offered.channel_id;
        let new_key = vec![opened as u8; ubs_crypto::pairing::PUBLIC_KEY_LEN];
        let existing_key = vec![100 + opened as u8; ubs_crypto::pairing::PUBLIC_KEY_LEN];
        let secret = format!("secret-{opened}");
        let token = ubs_proto::cell::token(CELL, &secret);
        let mut phase = Phase::Offered;
        // The key the offering device answered with, whichever it was.
        let mut answered: Option<Vec<u8>> = None;
        let mut revealed = false;
        loop {
            steps += 1;
            if steps > cases * 10 {
                break 'channels;
            }
            let (mut what, mut v, mut w, honest) = step.new_tree(&mut runner).unwrap().current();
            // A third of the steps are the right next call, so pairings get all the way through.
            if honest == 0 {
                (what, v, w) = match phase {
                    Phase::Offered => (0, false, false),
                    Phase::Joined => (1, false, true),
                    Phase::Responded => (2, false, false),
                    Phase::Revealed => (3, false, false),
                    Phase::Completed => (5, false, false),
                };
            }
            match what {
                0 => {
                    let used = if v { "wrong" } else { join_secret.as_str() };
                    let joined = anon
                        .pairing_join(
                            &channel,
                            used,
                            &ubs_proto::PairingJoin {
                                public_key_hash: hash(&new_key),
                                token_hash: hash(secret.as_bytes()),
                                meta: meta.clone(),
                            },
                        )
                        .await;
                    if v {
                        assert_eq!(status(&joined), Some(404));
                    } else if phase == Phase::Offered {
                        joined.unwrap();
                        phase = Phase::Joined;
                    } else {
                        assert_eq!(joined.err().unwrap().code(), Some("already_joined"));
                    }
                }
                1 => {
                    let who = if v { &b } else { &a };
                    let key = if w { &existing_key } else { &new_key };
                    let got = who.client.pairing_respond(&channel, key.clone()).await;
                    let fits =
                        !v && phase >= Phase::Joined && answered.as_ref().is_none_or(|k| k == key);
                    if fits {
                        got.unwrap();
                        answered = Some(key.clone());
                        phase = phase.max(Phase::Responded);
                    } else {
                        assert_eq!(status(&got), Some(404), "respond out of turn: {got:?}");
                    }
                }
                2 => {
                    let used = if v { "c7.nope" } else { token.as_str() };
                    let key = if w { &existing_key } else { &new_key };
                    let got = anon.pairing_reveal(&channel, used, key.clone()).await;
                    if !v && answered.is_some() && *key == new_key {
                        got.unwrap();
                        revealed = true;
                        phase = phase.max(Phase::Revealed);
                    } else {
                        assert_eq!(status(&got), Some(404), "reveal out of turn");
                    }
                }
                3 => {
                    let who = if v { &b } else { &a };
                    let got = who
                        .client
                        .pairing_complete(&channel, sealed.clone(), None)
                        .await;
                    if !v && phase == Phase::Revealed {
                        got.unwrap();
                        phase = Phase::Completed;
                        completed += 1;
                        devices += 1;
                    } else {
                        assert_eq!(status(&got), Some(404), "complete out of turn");
                    }
                    assert_eq!(a.client.devices().await.unwrap().len(), devices);
                }
                4 => {
                    let who = if v { &b } else { &a };
                    let got = who.client.pairing_cancel(&channel).await;
                    if !v && phase < Phase::Completed {
                        got.unwrap();
                        continue 'channels;
                    }
                    assert_eq!(status(&got), Some(404), "cancel out of turn");
                }
                5 => {
                    let used = if v { "c7.nope" } else { token.as_str() };
                    let got = anon.pairing_result(&channel, used).await;
                    if v || phase == Phase::Offered {
                        assert_eq!(status(&got), Some(404));
                    } else if phase < Phase::Completed {
                        let r = got.unwrap();
                        assert!(r.sealed.is_none() && r.session.is_none() && r.keys.is_none());
                        assert_eq!(r.existing_public_key, answered);
                    } else {
                        let r = got.unwrap();
                        assert_eq!(r.sealed.as_deref(), Some(&sealed[..]));
                        assert!(r.session.is_some() && r.keys.is_some());
                        // Handed out once; the channel is gone.
                        assert_eq!(
                            status(&anon.pairing_result(&channel, &token).await),
                            Some(404)
                        );
                        continue 'channels;
                    }
                }
                _ => {
                    let who = if v { &b } else { &a };
                    let got = who.client.pairing_status(&channel).await;
                    if v {
                        assert_eq!(status(&got), Some(404));
                    } else {
                        let st = got.unwrap();
                        assert_eq!(st.new_public_key_hash.is_some(), phase >= Phase::Joined);
                        assert_eq!(st.new_public_key.is_some(), revealed);
                    }
                }
            }
        }
    }
    assert!(completed > 0, "no pairing was ever approved");
}

/// Whatever an account holds, a move to another cell carries all of it over: every record and
/// tombstone with its time, each collection's epoch, the devices, the commands waiting and the
/// files, so that devices carry on with their old secrets and upload nothing again.
async fn a_moved_account_keeps_everything(dbs: &Databases) {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    use reqwest::Method;

    let from = TestServer::new(dbs).await;
    let to = TestServer::serve_with(
        dbs.fresh_db().await,
        Settings {
            cell: "c8".into(),
            ..test_settings(test_limits())
        },
    )
    .await;
    let login = "movemodel@example.com";
    let a = from.signup(login).await;
    let b = from.login(login).await;
    let c = from.login(login).await;
    let devices = [&a, &b, &c];
    // Devices with names, set by another device.
    a.set_device_meta(&b.device_id, &device("Laptop"))
        .await
        .unwrap();
    b.set_device_meta(&c.device_id, &device("Phone"))
        .await
        .unwrap();
    let cases: usize = std::env::var("UBS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let seed = std::env::var("UBS_FUZZ_SEED").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    println!("UBS_FUZZ_SEED={seed}");
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &sha2::Sha256::digest(seed.as_bytes())),
    );
    let step = (0u8..6, 0usize..3, 0usize..3, 0usize..3, 0usize..4, any_u8());
    let mut blobs: Vec<(String, usize)> = Vec::new();
    let (mut records, mut commands, mut files) = (0, 0, 0);
    for _ in 0..cases {
        let (what, who, other, coll, id, fill) = step.new_tree(&mut runner).unwrap().current();
        let collection = ["history", "tabs", "bookmarks"][coll];
        let device = devices[who];
        match what {
            0..=2 => {
                let id = format!("r{id}");
                let item = if fill % 4 == 0 {
                    (id, None)
                } else {
                    rec(&id, &format!("v{fill}"))
                };
                device.push(collection, &[item], None).await.unwrap();
                records += 1;
            }
            3 => {
                device.client.delete_collection(collection).await.unwrap();
            }
            4 => {
                device
                    .client
                    .send_command(&devices[other].device_id, vec![fill; 5])
                    .await
                    .unwrap();
                commands += 1;
            }
            _ if blobs.len() < 3 => {
                let made = device
                    .client
                    .create_blob(&devices[other].device_id, 10)
                    .await
                    .unwrap();
                // Some are finished, some are not.
                if fill % 3 != 0 {
                    let len = ubs_proto::sealed_chunk_len(10, 0).unwrap() as usize;
                    device
                        .client
                        .put_blob_chunk(&made.id, 0, vec![fill; len])
                        .await
                        .unwrap();
                    files += 1;
                }
                blobs.push((made.id, other));
            }
            _ => {}
        }
    }

    // Old tombstones are purged, as the hourly cleanup does, and the collections remember it.
    // (Whatever the random steps left, there is at least one tombstone to purge.)
    a.push("history", &[("gone".to_owned(), None)], None)
        .await
        .unwrap();
    sqlx::query("UPDATE records SET modified = modified - 400 * 86400000 WHERE deleted = 1")
        .execute(&from.db)
        .await
        .unwrap();
    ubs_server::maintenance::purge(&from.store()).await.unwrap();

    // What a device sees of the account.
    #[derive(Debug, PartialEq, Clone)]
    struct Seen {
        collections: Vec<(Vec<ubs_proto::Record>, String, i64, i64)>,
        devices: Vec<(String, Option<Vec<u8>>)>,
        used_bytes: i64,
        commands: Vec<Vec<ubs_proto::Command>>,
        files: Vec<Option<Vec<u8>>>,
    }
    let look = |clients: [ubs_client::Client; 3]| {
        let blobs = blobs.clone();
        async move {
            let mut collections = Vec::new();
            for name in ["history", "tabs", "bookmarks"] {
                let page = clients[0]
                    .get_records(name, &RecordQuery::default())
                    .await
                    .unwrap();
                collections.push((
                    page.records,
                    page.epoch.to_string(),
                    page.restored_until as i64,
                    page.tombstones_purged_until,
                ));
            }
            let mut devices: Vec<(String, Option<Vec<u8>>)> = clients[0]
                .devices()
                .await
                .unwrap()
                .into_iter()
                .map(|d| (d.id, d.meta))
                .collect();
            devices.sort();
            let used_bytes = clients[0].usage().await.unwrap().used_bytes;
            let mut commands = Vec::new();
            for client in &clients {
                commands.push(client.commands().await.unwrap());
            }
            let mut files = Vec::new();
            for (id, target) in &blobs {
                files.push(clients[*target].get_blob_chunk(id, 0).await.ok());
            }
            Seen {
                collections,
                devices,
                used_bytes,
                commands,
                files,
            }
        }
    };
    let before = look([a.client.clone(), b.client.clone(), c.client.clone()]).await;
    // The storage charged for the files that stay behind stays behind too.
    let file_costs: i64 = sqlx::query_scalar("SELECT coalesce(sum(cost), 0) FROM blobs")
        .fetch_one(&from.db)
        .await
        .unwrap();

    let put = |srv: &TestServer, method: Method, path: &str| admin(srv, method, path);
    let frozen = put(&from, Method::PUT, &format!("/accounts/{login}/frozen"))
        .json(&serde_json::json!({"frozen": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(frozen.status(), 204);
    let export = put(&from, Method::GET, &format!("/accounts/{login}/export"))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imported = put(&to, Method::POST, "/accounts/import")
        .header("content-type", "application/cbor")
        .body(export)
        .send()
        .await
        .unwrap();
    assert_eq!(imported.status(), 201);
    let moved = put(&from, Method::POST, &format!("/accounts/{login}/moved"))
        .json(&serde_json::json!({"cell": "c8"}))
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), 204);

    let carried = |s: &Session| {
        let (_, secret) = ubs_proto::cell::split_token(s.device_token()).unwrap();
        to.client().with_token(ubs_proto::cell::token("c8", secret))
    };
    let after = look([carried(&a), carried(&b), carried(&c)]).await;
    // Files waiting on the server don't move (documented): a device that asks gets a 404.
    assert_eq!(
        before.files.iter().flatten().count(),
        files,
        "the files were there before the move"
    );
    assert!(after.files.iter().all(Option::is_none), "files stay behind");
    let (mut before, mut after) = (before, after);
    before.files.clear();
    after.files.clear();
    assert_eq!(
        before.used_bytes - file_costs,
        after.used_bytes,
        "used bytes, less what the files were charged"
    );
    before.used_bytes = 0;
    after.used_bytes = 0;
    assert_eq!(
        before, after,
        "records {records}, commands {commands}, files {files}"
    );
    assert!(
        before.collections.iter().any(|c| c.3 > 0),
        "some tombstone was purged"
    );
    assert!(
        before.devices.iter().any(|d| d.1.is_some()),
        "a device name moved too"
    );
    // The new cell takes writes, and its times carry on after the old cell's.
    let latest = before
        .collections
        .iter()
        .flat_map(|c| c.0.iter().map(|r| r.modified))
        .max();
    let upload = RecordUpload {
        id: "after-the-move".into(),
        schema: 1,
        deleted: false,
        payload: b"v".to_vec(),
        ttl_secs: None,
    };
    // It arrived frozen: no write until the move is finished.
    let early = carried(&a)
        .upload_records("history", std::slice::from_ref(&upload), None)
        .await
        .err()
        .unwrap();
    assert_eq!(early.status().map(|s| s.as_u16()), Some(503));
    let unfrozen = put(&to, Method::PUT, &format!("/accounts/{login}/frozen"))
        .json(&serde_json::json!({"frozen": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(unfrozen.status(), 204);
    let wrote = carried(&a)
        .upload_records("history", &[upload], None)
        .await
        .unwrap();
    assert!(
        latest.is_none_or(|t| wrote.modified > t),
        "{} after {latest:?}",
        wrote.modified
    );
    // The old cell takes none, and the move left it frozen.
    let refused = a
        .client
        .upload_records("history", &[], None)
        .await
        .err()
        .unwrap();
    assert_eq!(refused.status().map(|s| s.as_u16()), Some(421));
    assert!(
        records > 0 && commands > 0 || cases < 20,
        "{records} {commands}"
    );
}
