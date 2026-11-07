//! How fast the server takes uploads when it can't keep up: `--clients`
//! devices, each on its own account, upload one history record at a time, the
//! next as soon as the last is answered, for `--secs`. Prints one JSON line.
//!
//! The server runs in this process on a fresh database in `--dir`, which should
//! be on the disk being measured (not tmpfs). Absolute numbers depend on the
//! machine; `scripts/bench-compare.sh` runs two builds side by side on one.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::Parser;
use ubs_client::{Client, Session};
use ubs_proto::{Browser, DeviceMeta, RecordUpload};
use ubs_server::config::{Limits, RateConfig, Registration};
use ubs_server::{AppState, Settings, Store};

#[derive(Parser)]
struct Cli {
    #[arg(long, default_value_t = 64)]
    clients: usize,
    /// Seconds measured, after `--warmup`.
    #[arg(long, default_value_t = 20)]
    secs: u64,
    #[arg(long, default_value_t = 5)]
    warmup: u64,
    #[arg(long, default_value = "target/writebench")]
    dir: PathBuf,
    /// Fills the database to about this size first: a server's costs grow
    /// with its database, not only with its load.
    #[arg(long, default_value_t = 0)]
    prefill_mib: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let _ = std::fs::remove_dir_all(&cli.dir);
    std::fs::create_dir_all(&cli.dir)?;
    let mut sqlite = ubs_server::store::SqliteStore::connect(cli.dir.join("ubs.db"), 8).await?;
    sqlite.set_default_limits(ubs_server::store::DefaultLimits {
        quota_bytes: 1 << 40,
        ..ubs_server::store::default_account_limits()
    });
    let store = Store::Sqlite(sqlite);
    let settings = Settings {
        cell: "c1".into(),
        server_secret: b"bench-secret-bench-secret-bench-secret".to_vec(),
        registration: Registration::Open,
        limits: Limits {
            rates: RateConfig {
                auth_requests_per_minute: 1_000_000,
                requests_per_minute: 100_000_000,
                ..Limits::default().rates
            },
            ..Limits::default()
        },
        trust_proxy: false,
        metrics: false,
        invite_codes: vec![],
    };
    let (router, _) = ubs_server::app(AppState::new(store, settings));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(ubs_server::serve(
        listener,
        router,
        Duration::from_secs(300),
        std::future::pending(),
    ));

    if cli.prefill_mib > 0 {
        let meta = DeviceMeta {
            name: "prefill".into(),
            browser: Browser::Firefox,
            files: false,
        };
        let filler = Session::signup(
            Client::new(&url),
            "prefill@example.com",
            "a passphrase",
            meta,
        )
        .await?
        .0;
        let (mut since, mut n) = (0, 0u64);
        let db = cli.dir.join("ubs.db");
        let size = || std::fs::metadata(&db).map_or(0, |m| m.len()) / (1024 * 1024);
        let wal =
            || std::fs::metadata(cli.dir.join("ubs.db-wal")).map_or(0, |m| m.len()) / (1024 * 1024);
        while size() + wal() < cli.prefill_mib {
            let batch: Vec<RecordUpload> = (0..500)
                .map(|_| {
                    n += 1;
                    RecordUpload {
                        id: format!("f{n}"),
                        schema: 1,
                        deleted: false,
                        payload: vec![5; 2048],
                        ttl_secs: None,
                    }
                })
                .collect();
            since = filler
                .client
                .upload_records("history", &batch, Some(since))
                .await?
                .modified;
        }
    }

    let mut sessions = Vec::new();
    for i in 0..cli.clients {
        let meta = DeviceMeta {
            name: format!("bench {i}"),
            browser: Browser::Firefox,
            files: false,
        };
        let login = format!("bench{i}@example.com");
        sessions.push(
            Session::signup(Client::new(&url), &login, "a passphrase", meta)
                .await?
                .0,
        );
    }

    let measuring = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let mut tasks = Vec::new();
    for session in sessions {
        let (measuring, stop) = (measuring.clone(), stop.clone());
        tasks.push(tokio::spawn(async move {
            let mut latencies = Vec::new();
            let (mut since, mut n) = (0, 0u64);
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                let record = RecordUpload {
                    id: format!("v{n}"),
                    schema: 1,
                    deleted: false,
                    payload: vec![7; 256],
                    ttl_secs: None,
                };
                let start = Instant::now();
                since = session
                    .client
                    .upload_records("history", &[record], Some(since))
                    .await
                    .expect("upload")
                    .modified;
                if measuring.load(Ordering::Relaxed) {
                    latencies.push(start.elapsed());
                }
            }
            latencies
        }));
    }
    tokio::time::sleep(Duration::from_secs(cli.warmup)).await;
    measuring.store(true, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(cli.secs)).await;
    measuring.store(false, Ordering::Relaxed);
    stop.store(true, Ordering::Relaxed);
    let mut latencies = Vec::new();
    for task in tasks {
        latencies.extend(task.await?);
    }
    latencies.sort_unstable();
    let ms = |p: f64| {
        latencies[((latencies.len() as f64 * p) as usize).min(latencies.len() - 1)].as_secs_f64()
            * 1000.0
    };
    println!(
        "{}",
        serde_json::json!({
            "uploads_per_sec": latencies.len() as f64 / cli.secs as f64,
            "p50_ms": ms(0.5),
            "p99_ms": ms(0.99),
        })
    );
    let _ = std::fs::remove_dir_all(&cli.dir);
    Ok(())
}
