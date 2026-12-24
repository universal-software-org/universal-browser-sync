//! What each kind of request costs the database, counted rather than timed,
//! so the numbers are the same on any machine.
//!
//! - **Statements** sqlx ran per request, readers' and the writer's: each is
//!   a trip to a connection's thread, and the writer's trips set how many
//!   writes a server takes per second (see docs/performance.md).
//! - **WAL pages** the writer wrote per request: with automatic checkpoints
//!   off, the write-ahead log only grows, by one page and a header per page
//!   written.
//!
//! A request over its budget fails the test. If the extra cost is meant,
//! raise the budget in the same change, so the review sees it. Timing-only
//! regressions (a pragma that makes the same writes slower) don't show up
//! here; `scripts/bench-compare.sh` compares those.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use tracing_subscriber::layer::SubscriberExt;
use ubs_client::{Client, Session};
use ubs_proto::{Browser, CollectionUpload, DeviceMeta, RecordUpload};
use ubs_server::config::{Limits, RateConfig, Registration};
use ubs_server::{AppState, Settings, Store};

/// Statements sqlx ran, from its `sqlx::query` events. Not the pragmas that
/// set up a connection: the read pool opens one when reads overlap, which
/// depends on timing, and requests run no pragmas of their own.
static STATEMENTS: AtomicU64 = AtomicU64::new(0);

struct CountStatements;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CountStatements {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let mut summary = Summary(String::new());
        event.record(&mut summary);
        if !summary.0.starts_with("PRAGMA") {
            STATEMENTS.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A `sqlx::query` event's `summary`: the start of its SQL.
struct Summary(String);

impl tracing::field::Visit for Summary {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "summary" {
            self.0 = value.into();
        }
    }

    // sqlx gives `summary` as a string; the other fields don't matter.
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

/// The most each request may cost: statements, and WAL pages.
struct Budget {
    what: &'static str,
    statements: f64,
    wal_pages: f64,
}

const HISTORY_UPLOAD: Budget = Budget {
    what: "history upload (one new record)",
    statements: 3.0,
    wal_pages: 7.0,
};
const TABS_UPLOAD: Budget = Budget {
    what: "tabs upload (replacing the snapshot)",
    statements: 3.0,
    wal_pages: 5.0,
};
/// Both of the above in one request, as a page visit makes them.
const VISIT: Budget = Budget {
    what: "tabs and history in one upload",
    statements: 5.0,
    wal_pages: 9.0,
};
const COMMAND: Budget = Budget {
    what: "command sent and acknowledged",
    statements: 8.0,
    wal_pages: 12.0,
};
/// Chunks are files beside the database: the writer only notes that each
/// arrived. Through the writer, one of these was about 800 pages.
const FILE: Budget = Budget {
    what: "3 MiB file sent, fetched and deleted",
    statements: 36.0,
    wal_pages: 30.0,
};

const ROUNDS: usize = 300;
const FILES: usize = 20;
/// SQLite's default page size, plus each WAL frame's header.
const WAL_FRAME: f64 = 4096.0 + 24.0;

struct Meter<'a> {
    wal: &'a Path,
    failures: Vec<String>,
}

impl Meter<'_> {
    fn read(&self) -> (u64, u64) {
        let wal = std::fs::metadata(self.wal).map_or(0, |m| m.len());
        (STATEMENTS.load(Ordering::Relaxed), wal)
    }

    /// Runs `requests` and checks what they cost, `n` at a time, against `budget`.
    async fn check(&mut self, budget: Budget, n: usize, requests: impl Future<Output = ()>) {
        let (statements, wal) = self.read();
        requests.await;
        let (statements_after, wal_after) = self.read();
        let statements = (statements_after - statements) as f64 / n as f64;
        let pages = (wal_after - wal) as f64 / WAL_FRAME / n as f64;
        println!(
            "{:<38} {statements:>6.2} statements (budget {}), {pages:>6.2} WAL pages (budget {})",
            budget.what, budget.statements, budget.wal_pages
        );
        if statements > budget.statements {
            self.failures.push(format!(
                "{}: {statements:.2} statements, over {}",
                budget.what, budget.statements
            ));
        }
        if pages > budget.wal_pages {
            self.failures.push(format!(
                "{}: {pages:.2} WAL pages, over {}",
                budget.what, budget.wal_pages
            ));
        }
    }
}

fn record(id: String, len: usize) -> RecordUpload {
    RecordUpload {
        id,
        schema: 1,
        deleted: false,
        payload: vec![7; len],
        ttl_secs: None,
    }
}

fn device(name: &str) -> DeviceMeta {
    DeviceMeta {
        name: name.into(),
        browser: Browser::Firefox,
        files: true,
    }
}

async fn serve(store: Store) -> String {
    let settings = Settings {
        cell: "c1".into(),
        server_secret: b"cost-secret-cost-secret-cost-secret".to_vec(),
        registration: Registration::Open,
        limits: Limits {
            rates: RateConfig {
                auth_requests_per_minute: 100_000,
                requests_per_minute: 1_000_000,
                ..Limits::default().rates
            },
            ..Limits::default()
        },
        trust_proxy: false,
        metrics: true,
        invite_codes: vec![],
    };
    let (router, _) = ubs_server::app(AppState::new(store, settings));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(ubs_server::serve(
        listener,
        router,
        std::time::Duration::from_secs(300),
        std::future::pending(),
    ));
    url
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_stay_within_their_database_budgets() {
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::filter::Targets::new()
                    .with_target("sqlx::query", tracing::Level::TRACE),
            )
            .with(CountStatements),
    )
    .unwrap();
    let dir = std::env::temp_dir().join(format!("ubs-cost-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::connect(dir.join("ubs.db"), 4).await.unwrap();
    let writer = store.sqlite().unwrap().pool().clone();
    // Nothing is checkpointed, so the log's growth is everything written.
    sqlx::query("PRAGMA wal_autocheckpoint = 0")
        .execute(&writer)
        .await
        .unwrap();
    let url = serve(store).await;
    let login = "cost@example.com";
    let a = Session::signup(Client::new(&url), login, "a passphrase", device("a"))
        .await
        .unwrap()
        .0;
    let b = Session::login(Client::new(&url), login, "a passphrase", device("b"))
        .await
        .unwrap();
    let mut meter = Meter {
        wal: &dir.join("ubs.db-wal"),
        failures: vec![],
    };

    // Some history first, so uploads land in a table that already has pages.
    let mut history = 0;
    for i in 0..200 {
        history = a
            .client
            .upload_records("history", &[record(format!("old{i}"), 256)], Some(history))
            .await
            .unwrap()
            .modified;
    }
    meter
        .check(HISTORY_UPLOAD, ROUNDS, async {
            for i in 0..ROUNDS {
                history = a
                    .client
                    .upload_records("history", &[record(format!("new{i}"), 256)], Some(history))
                    .await
                    .unwrap()
                    .modified;
            }
        })
        .await;
    meter
        .check(TABS_UPLOAD, ROUNDS, async {
            let mut tabs = 0;
            for _ in 0..ROUNDS {
                tabs = a
                    .client
                    .upload_records("tabs", &[record(a.device_id.clone(), 1024)], Some(tabs))
                    .await
                    .unwrap()
                    .modified;
            }
        })
        .await;
    meter
        .check(VISIT, ROUNDS, async {
            for i in 0..ROUNDS {
                let part = |collection: &str, since, record| CollectionUpload {
                    collection: collection.into(),
                    since,
                    records: vec![record],
                };
                let uploads = [
                    part("tabs", None, record(a.device_id.clone(), 512)),
                    part("history", Some(history), record(format!("visit{i}"), 256)),
                ];
                let done = a.client.upload_collections(&uploads).await.unwrap();
                history = done[1].modified;
            }
        })
        .await;
    meter
        .check(COMMAND, ROUNDS, async {
            for _ in 0..ROUNDS {
                let sent = a
                    .client
                    .send_command(&b.device_id, vec![1; 200])
                    .await
                    .unwrap();
                b.client.ack_command(&sent.id).await.unwrap();
            }
        })
        .await;
    meter
        .check(FILE, FILES, async {
            let size = 3 * ubs_proto::FILE_CHUNK_LEN;
            for _ in 0..FILES {
                let blob = a.client.create_blob(&b.device_id, size).await.unwrap();
                for n in 0..blob.chunks {
                    let len = ubs_proto::sealed_chunk_len(size, n).unwrap() as usize;
                    a.client
                        .put_blob_chunk(&blob.id, n as u32, vec![3; len])
                        .await
                        .unwrap();
                }
                for n in 0..blob.chunks {
                    b.client.get_blob_chunk(&blob.id, n as u32).await.unwrap();
                }
                b.client.delete_blob(&blob.id).await.unwrap();
            }
        })
        .await;

    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        meter.failures.is_empty(),
        "over budget:\n  {}\nIf the extra cost is intended, raise the budget in tests/cost.rs.",
        meter.failures.join("\n  ")
    );
}
