//! Load benchmark for the hot request paths, run against a live server:
//!
//!     cargo run --release -p ubs-server --example dev_server   # in one shell
//!     cargo run --release -p ubs-server --example bench        # in another
//!
//! Environment:
//! - `UBS_BENCH_URL` (default `http://127.0.0.1:8080`)
//! - `UBS_BENCH_DEVICES` concurrent devices, one account each (default 16)
//! - `UBS_BENCH_SECS` how long to run (default 20)
//!
//! Every device repeatedly uploads a 100-record batch, pages the collection
//! back from the previous cursor and lists its collections. Payloads are
//! random bytes: the server never decrypts, so real encryption adds nothing.

use std::time::{Duration, Instant};

use ubs_client::{Client, Session};
use ubs_proto::{Browser, DeviceMeta, RecordQuery, RecordUpload};

const BATCH: usize = 100;
const PAYLOAD_BYTES: usize = 256;

#[derive(Default)]
struct Samples {
    upload: Vec<Duration>,
    page: Vec<Duration>,
    collections: Vec<Duration>,
}

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let url: String = env("UBS_BENCH_URL", "http://127.0.0.1:8080".to_owned());
    let devices: usize = env("UBS_BENCH_DEVICES", 16);
    let secs: u64 = env("UBS_BENCH_SECS", 20);

    let mut sessions = Vec::with_capacity(devices);
    for i in 0..devices {
        let login = format!("bench-{}-{i}@example.com", uuid::Uuid::new_v4().simple());
        let meta = DeviceMeta {
            name: format!("bench {i}"),
            browser: Browser::Firefox,
            files: false,
        };
        sessions.push(
            Session::signup(Client::new(&url), &login, "bench passphrase", meta)
                .await?
                .0,
        );
    }

    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut workers = Vec::new();
    for session in sessions {
        workers.push(tokio::spawn(async move {
            let client = session.client;
            let mut samples = Samples::default();
            let mut round = 0u64;
            let mut since = 0;
            while Instant::now() < deadline {
                let batch: Vec<RecordUpload> = (0..BATCH)
                    .map(|i| {
                        let mut payload = vec![0u8; PAYLOAD_BYTES];
                        getrandom::fill(&mut payload).expect("system random number generator");
                        RecordUpload {
                            // Half new records, half overwrites, as in a real history sync.
                            id: format!("r{}", (round * BATCH as u64 / 2) + i as u64),
                            schema: 1,
                            deleted: false,
                            payload,
                            ttl_secs: None,
                        }
                    })
                    .collect();
                let t = Instant::now();
                client.upload_records("history", &batch, None).await?;
                samples.upload.push(t.elapsed());

                let t = Instant::now();
                let page = client
                    .get_records(
                        "history",
                        &RecordQuery {
                            since,
                            after_id: None,
                            limit: None,
                            ..Default::default()
                        },
                    )
                    .await?;
                samples.page.push(t.elapsed());
                since = page.last_modified;

                let t = Instant::now();
                client.collections().await?;
                samples.collections.push(t.elapsed());
                round += 1;
            }
            anyhow::Ok(samples)
        }));
    }

    let mut all = Samples::default();
    for w in workers {
        let s = w.await??;
        all.upload.extend(s.upload);
        all.page.extend(s.page);
        all.collections.extend(s.collections);
    }
    let requests = all.upload.len() + all.page.len() + all.collections.len();
    println!(
        "{devices} devices, {secs}s: {requests} requests, {:.0} req/s",
        requests as f64 / secs as f64
    );
    for (name, mut v) in [
        ("upload (100 records)", all.upload),
        ("page read", all.page),
        ("list collections", all.collections),
    ] {
        v.sort();
        let pct = |p: f64| v[((v.len() as f64 * p) as usize).min(v.len() - 1)];
        println!(
            "{name:<22} n={:<6} p50={:>7.2?} p99={:>7.2?}",
            v.len(),
            pct(0.50),
            pct(0.99)
        );
    }
    Ok(())
}
