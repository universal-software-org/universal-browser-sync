//! End-to-end load test: many simulated browsers against a live server.
//!
//! Run it through `scripts/loadtest.sh`, which starts a fresh local server
//! and passes its addresses in the environment:
//!
//!     scripts/loadtest.sh ramp                       # find the ceiling
//!     scripts/loadtest.sh ramp --stages 200,1000 --hold 20
//!     scripts/loadtest.sh storm --users 5000         # everyone reconnects at once
//!     scripts/loadtest.sh logins                     # Argon2-bound sign-ins
//!
//! Users are created directly in the database (see `seed.rs`), each with
//! `--devices-per-user` browsers that behave like the extension (see
//! `device.rs`). Every stage reports latency per operation, error rates,
//! push delivery time, and the server's CPU, memory and database load, and
//! writes a JSON and Markdown report to `--out`.

mod api;
mod device;
mod link;
mod model;
mod report;
mod seed;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tokio::sync::watch;
use ubs_client::Client;
use ubs_proto::LoginRequest;

use device::{Behaviour, ClientModel, Device, Shard, Shared};
use report::{ProcSample, StageResult, sample_process};
use seed::{AUTH_KEY, SeedConfig, SeededUser};

#[derive(Parser)]
#[command(about = "End-to-end load test for ubs-server")]
struct Cli {
    /// Server origin.
    #[arg(long, env = "UBS_LOADTEST_URL")]
    url: String,
    /// More origins of the same server (other ports) to spread connections over.
    #[arg(long, env = "UBS_LOADTEST_EXTRA_URLS", value_delimiter = ',')]
    extra_urls: Vec<String>,
    /// The server's database file, for seeding users and sampling its size.
    #[arg(long, env = "UBS_LOADTEST_DATABASE")]
    database: PathBuf,
    /// The server's `/metrics` URL, if exposed.
    #[arg(long, env = "UBS_LOADTEST_METRICS_URL")]
    metrics_url: Option<String>,
    /// The server's process ID, to sample its CPU and memory.
    #[arg(long, env = "UBS_LOADTEST_SERVER_PID")]
    server_pid: Option<u32>,
    /// The server's cell (its UBS_CELL_ID), named in the tokens of seeded devices.
    #[arg(long, env = "UBS_LOADTEST_CELL", default_value = ubs_proto::cell::DEFAULT)]
    cell: String,
    #[arg(long, global = true, default_value_t = 2)]
    devices_per_user: usize,
    /// History records each user already has.
    #[arg(long, global = true, default_value_t = 100)]
    history: usize,
    /// Bookmarks each user already has.
    #[arg(long, global = true, default_value_t = 50)]
    bookmarks: usize,
    /// Runs every device's timers this many times faster, so each simulated
    /// device sends the requests of this many real ones.
    #[arg(long, global = true, default_value_t = 1.0)]
    speed: f64,
    /// Which version of the extension's request pattern to simulate: the
    /// current one (`tunnel`), or an earlier one (`v1-opt`, `lean`,
    /// `targeted`, `full`).
    #[arg(long, global = true, value_enum, default_value_t = ClientModel::Tunnel)]
    client: ClientModel,
    /// Size of one device's sealed snapshot of its open tabs, in bytes (24 KiB
    /// is about 100 tabs).
    #[arg(long, global = true, default_value_t = 24 * 1024,
          value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(16..=200 * 1024))]
    tabs_bytes: usize,
    /// Share of devices, from 0 to 1, that are old Firefox: the `v1-opt`
    /// client, stopped 30 s after its last event and woken every 5 minutes.
    #[arg(long, global = true, default_value_t = 0.0)]
    old_firefox: f64,
    /// Mean seconds between files each device sends to another; 0 sends none.
    #[arg(long, global = true, default_value_t = 14400.0)]
    send_file_secs: f64,
    /// The largest file sent, in MiB; sizes spread on a log scale from 16 KiB.
    #[arg(long, global = true, default_value_t = 25)]
    max_file_mib: u64,
    /// Also spreads connections over this many loopback source addresses.
    /// Avoid inside sandboxes that mediate `bind()`; use more server ports instead.
    #[arg(long, global = true, default_value_t = 0)]
    source_ips: usize,
    #[arg(long, global = true, default_value = "target/loadtest")]
    out: PathBuf,
    /// Stops adding users once the server uses this much memory, so a test on
    /// a workstation ends before the OOM killer does (default: 70% of RAM).
    #[arg(long, global = true, default_value_t = default_rss_guard())]
    max_server_rss_mib: u64,
    #[command(subcommand)]
    mode: Mode,
}

#[derive(Subcommand)]
enum Mode {
    /// Adds users stage by stage until a limit breaks.
    Ramp {
        #[arg(
            long,
            value_delimiter = ',',
            default_value = "100,500,1000,2500,5000,10000,20000,40000"
        )]
        stages: Vec<usize>,
        /// Seconds each stage is measured for.
        #[arg(long, default_value_t = 60)]
        hold: u64,
        /// Seconds over which a stage's new devices connect.
        #[arg(long, default_value_t = 10)]
        ramp: u64,
        /// Limit on the p99 latency of any API request.
        #[arg(long, default_value_t = 500)]
        slo_p99_ms: u64,
        /// Limit on failed requests, in percent (412 conflicts don't count).
        #[arg(long, default_value_t = 0.5)]
        slo_error_pct: f64,
        /// Limit on the p99 time from an upload to the other device's push.
        #[arg(long, default_value_t = 2000)]
        slo_push_p99_ms: u64,
    },
    /// Connects every device, then makes them all reconnect and resync at once.
    Storm {
        #[arg(long, default_value_t = 5000)]
        users: usize,
        /// Seconds to wait for devices to recover.
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },
    /// Real passphrase logins at increasing concurrency.
    Logins {
        #[arg(long, value_delimiter = ',', default_value = "4,16,32,64,128")]
        concurrency: Vec<usize>,
        /// Seconds per concurrency level.
        #[arg(long, default_value_t = 10)]
        secs: u64,
        #[arg(long, default_value_t = 2000)]
        accounts: usize,
    },
}

fn default_rss_guard() -> u64 {
    let total_kib = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| {
            m.lines()
                .find_map(|l| l.strip_prefix("MemTotal:"))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        })
        .unwrap_or(8 * 1024 * 1024);
    total_kib * 7 / 10 / 1024
}

/// Server and database load over a window.
struct Sampler {
    pid: Option<u32>,
    database: PathBuf,
    metrics_url: Option<String>,
    http: reqwest::Client,
}

struct Start {
    at: Instant,
    server: Option<ProcSample>,
    generator: Option<ProcSample>,
}

impl Sampler {
    /// The database file and its write-ahead log, in MiB.
    fn db_size_mib(&self) -> Option<f64> {
        let size = |suffix: &str| {
            let mut path = self.database.clone().into_os_string();
            path.push(suffix);
            std::fs::metadata(path).map(|m| m.len()).ok()
        };
        Some((size("")? + size("-wal").unwrap_or(0)) as f64 / 1048576.0)
    }

    async fn begin(&self) -> Start {
        Start {
            at: Instant::now(),
            server: self.pid.and_then(sample_process),
            generator: sample_process(std::process::id()),
        }
    }

    async fn end(&self, start: Start, result: &mut StageResult) {
        let secs = start.at.elapsed().as_secs_f64();
        let server = self.pid.and_then(sample_process);
        let cores =
            |a: Option<ProcSample>, b: Option<ProcSample>| Some((b?.cpu_secs - a?.cpu_secs) / secs);
        result.server_cpu_cores = cores(start.server, server);
        result.server = server;
        result.generator_cpu_cores = cores(start.generator, sample_process(std::process::id()));
        result.db_size_mib = self.db_size_mib();
        if let Some(url) = &self.metrics_url
            && let Ok(resp) = self.http.get(url).send().await
            && let Ok(body) = resp.text().await
        {
            result.push_connections = body
                .lines()
                .find_map(|l| l.strip_prefix("ubs_push_connections "))
                .and_then(|v| v.trim().parse().ok());
        }
    }
}

fn server_addr(url: &str) -> anyhow::Result<SocketAddr> {
    let host = url.split("://").nth(1).unwrap_or(url).trim_end_matches('/');
    host.to_socket_addrs()?
        .next()
        .ok_or_else(|| anyhow::anyhow!("cannot resolve {host}"))
}

fn shards(urls: &[String], source_ips: usize) -> anyhow::Result<Vec<Arc<Shard>>> {
    let mut shards = Vec::new();
    for url in urls {
        let server = server_addr(url)?;
        if !server.ip().is_loopback() || source_ips == 0 {
            shards.push(Arc::new(Shard::new(url, server, None)?));
            continue;
        }
        for i in 0..source_ips.min(250) {
            let local = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2 + i as u8));
            shards.push(Arc::new(Shard::new(url, server, Some(local))?));
        }
    }
    Ok(shards)
}

struct Run {
    cli: Cli,
    db: SqlitePool,
    sampler: Sampler,
    shared: Arc<Shared>,
    shards: Vec<Arc<Shard>>,
    seed: SeedConfig,
    auth_hash: String,
    users: Vec<SeededUser>,
    devices: usize,
    stop: watch::Sender<bool>,
    storm: watch::Sender<u64>,
}

impl Run {
    /// The server's memory, if it is over the limit.
    fn over_memory(&self) -> Option<String> {
        let rss = self.sampler.pid.and_then(sample_process)?.rss_mib;
        (rss > self.cli.max_server_rss_mib as f64).then(|| {
            format!(
                "server memory {rss:.0} MiB passed the {} MiB guard",
                self.cli.max_server_rss_mib
            )
        })
    }

    /// Seeds users up to `target` and starts their devices over `ramp`.
    /// Stops early, with the reason, if the server's memory passes the guard.
    async fn grow(&mut self, target: usize, ramp: Duration) -> anyhow::Result<Option<String>> {
        if target <= self.users.len() {
            return Ok(None);
        }
        let t = Instant::now();
        let new = seed::seed(
            &self.db,
            &self.seed,
            &self.auth_hash,
            self.users.len(),
            target,
        )
        .await?;
        println!("seeded {} users in {:.1?}", new.len(), t.elapsed());
        let count: usize = new.iter().map(|u| u.devices.len()).sum();
        let pause = ramp.div_f64(count.max(1) as f64 / 100.0);
        let mut started = 0;
        for user in &new {
            for d in 0..user.devices.len() {
                let shard = &self.shards[(self.devices + started) % self.shards.len()];
                tokio::spawn(Device::new(user, d, shard, self.shared.clone()).run());
                started += 1;
                if started % 100 == 0 {
                    tokio::time::sleep(pause).await;
                    if let Some(reason) = self.over_memory() {
                        self.devices += started;
                        self.users.extend(new);
                        return Ok(Some(reason));
                    }
                }
            }
        }
        self.devices += count;
        self.users.extend(new);
        // Wait for the push channels, then let the connection burst settle.
        let deadline = Instant::now() + ramp + Duration::from_secs(60);
        while self.shared.up() < self.devices && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        Ok(self.over_memory())
    }

    fn result(&self, label: String, hold: Duration, snapshot: report::Snapshot) -> StageResult {
        StageResult {
            label,
            users: self.users.len(),
            devices: self.devices,
            connected: self.shared.connected.load(Ordering::Relaxed),
            hold,
            speed: self.shared.behaviour.speed,
            snapshot,
            server_cpu_cores: None,
            server: None,
            generator_cpu_cores: None,
            db_size_mib: None,
            push_connections: None,
            failures: vec![],
        }
    }

    fn config(&self) -> Vec<(String, String)> {
        let b = &self.shared.behaviour;
        vec![
            ("server".into(), self.cli.url.clone()),
            (
                "devices per user".into(),
                self.cli.devices_per_user.to_string(),
            ),
            (
                "seeded records per user".into(),
                format!(
                    "{} history, {} bookmarks",
                    self.cli.history, self.cli.bookmarks
                ),
            ),
            ("speed".into(), format!("{}x", b.speed)),
            ("client model".into(), format!("{:?}", b.client)),
            ("tab snapshot".into(), format!("{} bytes", b.tabs_bytes)),
            ("old Firefox devices".into(), format!("{}", b.old_firefox)),
            (
                "device behaviour (mean seconds at 1x)".into(),
                format!(
                    "full sync {}, tab change {}, history visit {}, bookmark change {}, send tab {}, send file {} (16 KiB to {} MiB)",
                    b.full_sync,
                    b.tab_change,
                    b.history_visit,
                    b.bookmark_change,
                    b.send_tab,
                    b.send_file,
                    b.max_file_bytes / (1024 * 1024)
                ),
            ),
            (
                "connection shards".into(),
                format!(
                    "{} ({} server ports, {} source addresses)",
                    self.shards.len(),
                    1 + self.cli.extra_urls.len(),
                    self.cli.source_ips
                ),
            ),
            (
                "machine".into(),
                format!(
                    "{} CPUs; server, its database and the load generator share it",
                    std::thread::available_parallelism().map_or(0, usize::from)
                ),
            ),
        ]
    }

    async fn ramp(
        &mut self,
        stages: Vec<usize>,
        hold: Duration,
        ramp: Duration,
        slo: (Duration, f64, Duration),
    ) -> anyhow::Result<(Vec<StageResult>, String)> {
        let (slo_p99, slo_errors, slo_push) = slo;
        let mut results: Vec<StageResult> = Vec::new();
        for &target in &stages {
            let memory = self.grow(target, ramp).await?;
            let start = self.sampler.begin().await;
            self.shared.stats.start();
            if memory.is_none() {
                tokio::time::sleep(hold).await;
            }
            let snapshot = self.shared.stats.stop();
            let mut r = self.result(format!("{target} users"), hold, snapshot);
            self.sampler.end(start, &mut r).await;
            r.failures.extend(memory);

            for o in &r.snapshot.ops {
                let api = !matches!(
                    o.op,
                    "sync"
                        | "push-delivery"
                        | "ws-connect"
                        | "storm-recovery"
                        | "file-upload"
                        | "file-delivery"
                        | "file-receipt"
                );
                if api && o.p99 > slo_p99 {
                    r.failures
                        .push(format!("{} p99 {:.0?} over {:?}", o.op, o.p99, slo_p99));
                }
            }
            if r.error_pct() > slo_errors {
                r.failures.push(format!(
                    "{:.2}% of requests failed (limit {slo_errors}%)",
                    r.error_pct()
                ));
            }
            if let Some(push) = r.snapshot.op("push-delivery")
                && push.p99 > slo_push
            {
                r.failures.push(format!(
                    "push delivery p99 {:.0?} over {:?}",
                    push.p99, slo_push
                ));
            }
            let up = self.shared.up();
            if up < r.devices {
                r.failures.push(format!(
                    "only {up} of {} push channels connected or stopped on purpose",
                    r.devices
                ));
            }
            let drops = self.shared.stats.ws_drops.swap(0, Ordering::Relaxed);
            if drops > 0 {
                r.failures.push(format!("{drops} push channels dropped"));
            }
            r.print();
            let failed = !r.failures.is_empty();
            results.push(r);
            if failed {
                break;
            }
        }
        let speed = self.shared.behaviour.speed;
        let load = |users: usize| {
            if speed == 1.0 {
                String::new()
            } else {
                format!(
                    " (request load of {:.0} users at {speed}x)",
                    users as f64 * speed
                )
            }
        };
        let passed: Vec<&StageResult> = results.iter().filter(|r| r.failures.is_empty()).collect();
        let conclusion = match (results.last(), passed.last()) {
            (Some(last), _) if last.failures.is_empty() => format!(
                "No limit broke up to {} users{}, {} devices.",
                last.users,
                load(last.users),
                last.devices
            ),
            (Some(last), Some(ok)) => format!(
                "Ceiling between {} users{} and {} users. First failure: {}.",
                ok.users,
                load(ok.users),
                last.users,
                last.failures.join("; ")
            ),
            (Some(last), None) => format!(
                "Failed at the first stage ({} users): {}.",
                last.users,
                last.failures.join("; ")
            ),
            (None, _) => "No stages ran.".into(),
        };
        Ok((results, conclusion))
    }

    async fn storm(
        &mut self,
        users: usize,
        timeout: Duration,
    ) -> anyhow::Result<(Vec<StageResult>, String)> {
        if let Some(reason) = self.grow(users, Duration::from_secs(20)).await? {
            anyhow::bail!("{reason} while connecting {users} users");
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
        let start = self.sampler.begin().await;
        self.shared.stats.start();
        let t0 = Instant::now();
        self.storm.send_modify(|n| *n += 1);
        let want = self.devices * 99 / 100;
        let deadline = t0 + timeout;
        while self.shared.storm_recovered.load(Ordering::Relaxed) < want
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let p99_at = t0.elapsed();
        let recovered = self.shared.storm_recovered.load(Ordering::Relaxed);
        let snapshot = self.shared.stats.stop();
        let mut r = self.result("reconnect storm".into(), p99_at, snapshot);
        self.sampler.end(start, &mut r).await;
        if recovered < want {
            r.failures.push(format!(
                "only {recovered} of {} devices recovered within {timeout:?}",
                self.devices
            ));
        }
        r.print();
        let conclusion = format!(
            "{recovered} of {} devices reconnected and resynced; 99% took {:.1?}. {}",
            self.devices,
            p99_at,
            r.failures.join("; ")
        );
        Ok((vec![r], conclusion))
    }

    async fn logins(
        &mut self,
        levels: Vec<usize>,
        secs: Duration,
        accounts: usize,
    ) -> anyhow::Result<(Vec<StageResult>, String)> {
        let t = Instant::now();
        self.users = seed::seed(&self.db, &self.seed, &self.auth_hash, 0, accounts).await?;
        println!("seeded {accounts} accounts in {:.1?}", t.elapsed());
        let logins: Arc<Vec<String>> =
            Arc::new(self.users.iter().map(|u| u.login.clone()).collect());
        let next = Arc::new(AtomicUsize::new(0));
        let mut results = Vec::new();
        for c in levels {
            let start = self.sampler.begin().await;
            self.shared.stats.start();
            let deadline = Instant::now() + secs;
            let workers: Vec<_> = (0..c)
                .map(|i| {
                    let client = Client::with_http(
                        &self.cli.url,
                        self.shards[i % self.shards.len()].http.clone(),
                    );
                    let (logins, next, shared) =
                        (logins.clone(), next.clone(), self.shared.clone());
                    tokio::spawn(async move {
                        while Instant::now() < deadline {
                            let login =
                                logins[next.fetch_add(1, Ordering::Relaxed) % logins.len()].clone();
                            let t = Instant::now();
                            let r = client
                                .login(&LoginRequest {
                                    login,
                                    auth_key: AUTH_KEY.to_vec(),
                                })
                                .await;
                            let outcome = match &r {
                                Ok(_) => "ok".to_owned(),
                                Err(e) => e
                                    .status()
                                    .map_or("transport".into(), |s| s.as_u16().to_string()),
                            };
                            shared.stats.count_request(false);
                            shared.stats.record("login", t.elapsed(), &outcome);
                        }
                    })
                })
                .collect();
            for w in workers {
                w.await?;
            }
            let snapshot = self.shared.stats.stop();
            let mut r = self.result(format!("{c} concurrent"), secs, snapshot);
            self.sampler.end(start, &mut r).await;
            r.print();
            results.push(r);
        }
        let best = results
            .iter()
            .map(|r| {
                let ok = r
                    .snapshot
                    .outcomes
                    .get(&("login", "ok".to_owned()))
                    .copied()
                    .unwrap_or(0);
                (ok as f64 / r.hold.as_secs_f64(), r.label.clone())
            })
            .fold((0.0, String::new()), |a, b| if b.0 > a.0 { b } else { a });
        let conclusion = format!(
            "Peak {:.0} logins/s at {}. Past the Argon2 limit (2 hashes per CPU) the server answers 503 busy rather than queueing.",
            best.0, best.1
        );
        Ok((results, conclusion))
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let urls: Vec<String> = std::iter::once(cli.url.clone())
        .chain(cli.extra_urls.iter().filter(|u| !u.is_empty()).cloned())
        .collect();
    // Seeding writes beside the running server, so it waits its turn for the lock.
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&cli.database)
                .foreign_keys(true)
                .busy_timeout(Duration::from_secs(60)),
        )
        .await?;
    let (stop, stop_rx) = watch::channel(false);
    let (storm, storm_rx) = watch::channel(0u64);
    let behaviour = Behaviour {
        client: cli.client,
        speed: cli.speed,
        full_sync: 300.0,
        tab_change: 120.0,
        history_visit: 60.0,
        bookmark_change: 3600.0,
        send_tab: 7200.0,
        send_file: cli.send_file_secs,
        max_file_bytes: cli.max_file_mib * 1024 * 1024,
        tabs_bytes: cli.tabs_bytes,
        old_firefox: cli.old_firefox,
    };
    let shared = Arc::new(Shared::new(behaviour, stop_rx, storm_rx));
    let auth_hash = ubs_server::password::hash_auth_key(AUTH_KEY.to_vec())
        .await
        .map_err(|e| anyhow::anyhow!("hashing the auth key: {e}"))?;
    let run_id = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
    let mut run = Run {
        sampler: Sampler {
            pid: cli.server_pid,
            database: cli.database.clone(),
            metrics_url: cli.metrics_url.clone(),
            http: reqwest::Client::new(),
        },
        shards: shards(&urls, cli.source_ips)?,
        seed: SeedConfig {
            run: run_id,
            cell: cli.cell.clone(),
            devices_per_user: cli.devices_per_user,
            history: cli.history,
            bookmarks: cli.bookmarks,
        },
        db,
        shared,
        auth_hash,
        users: Vec::new(),
        devices: 0,
        stop,
        storm,
        cli,
    };

    let mode = std::mem::replace(
        &mut run.cli.mode,
        Mode::Storm {
            users: 0,
            timeout: 0,
        },
    );
    let (title, (results, conclusion)) = match mode {
        Mode::Ramp {
            stages,
            hold,
            ramp,
            slo_p99_ms,
            slo_error_pct,
            slo_push_p99_ms,
        } => (
            "Load test: ramp",
            run.ramp(
                stages,
                Duration::from_secs(hold),
                Duration::from_secs(ramp),
                (
                    Duration::from_millis(slo_p99_ms),
                    slo_error_pct,
                    Duration::from_millis(slo_push_p99_ms),
                ),
            )
            .await?,
        ),
        Mode::Storm { users, timeout } => (
            "Load test: reconnect storm",
            run.storm(users, Duration::from_secs(timeout)).await?,
        ),
        Mode::Logins {
            concurrency,
            secs,
            accounts,
        } => (
            "Load test: logins",
            run.logins(concurrency, Duration::from_secs(secs), accounts)
                .await?,
        ),
    };
    let _ = run.stop.send(true);
    println!("\n{conclusion}");
    let path = report::write(&run.cli.out, title, &run.config(), &results, &conclusion)?;
    println!("report: {}", path.display());
    Ok(())
}
