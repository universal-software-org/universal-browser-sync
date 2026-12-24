//! Latency and outcome recording, server sampling, and the report.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

/// Everything devices record. Samples are kept only while `recording` is on,
/// so each stage measures its own window.
#[derive(Default)]
pub struct Stats {
    recording: AtomicBool,
    inner: Mutex<Window>,
    /// WebSocket connections that dropped and had to be reopened.
    pub ws_drops: AtomicU64,
}

#[derive(Default)]
struct Window {
    latencies: HashMap<&'static str, Vec<u32>>,
    outcomes: BTreeMap<(&'static str, String), u64>,
    errors: BTreeMap<&'static str, Vec<String>>,
    http_req_body_bytes: u64,
    http_req_hdr_bytes: u64,
    http_resp_body_bytes: u64,
    http_resp_hdr_bytes: u64,
    ws_keepalive_bytes: u64,
    ws_keepalive_frames: u64,
    ws_data_bytes: u64,
    bytes_up: u64,
    bytes_down: u64,
    http_requests: u64,
    channel_requests: u64,
}

const ERRORS_KEPT: usize = 3;

/// One operation's summary over a window.
pub struct OpSummary {
    pub op: &'static str,
    pub count: usize,
    pub p50: Duration,
    pub p95: Duration,
    pub p99: Duration,
    pub max: Duration,
}

pub struct Snapshot {
    pub ops: Vec<OpSummary>,
    /// A few distinct error messages per operation.
    pub errors: BTreeMap<&'static str, Vec<String>>,
    /// `(op, outcome)` → count; outcome is `ok`, an HTTP status or `transport`.
    pub outcomes: BTreeMap<(&'static str, String), u64>,
    pub http_req_body_bytes: u64,
    pub http_req_hdr_bytes: u64,
    pub http_resp_body_bytes: u64,
    pub http_resp_hdr_bytes: u64,
    pub ws_keepalive_bytes: u64,
    pub ws_keepalive_frames: u64,
    pub ws_data_bytes: u64,
    /// Everything sent to and received from the server, but files' chunks.
    pub bytes_up: u64,
    pub bytes_down: u64,
    /// API requests by the way they went.
    pub http_requests: u64,
    pub channel_requests: u64,
}

impl Snapshot {
    pub fn op(&self, name: &str) -> Option<&OpSummary> {
        self.ops.iter().find(|o| o.op == name)
    }

    pub fn total(&self) -> u64 {
        self.outcomes.values().sum()
    }

    /// Outcomes other than success and expected conflicts (412, which the
    /// client resolves by merging, is normal sync behaviour).
    pub fn errors(&self) -> u64 {
        self.outcomes
            .iter()
            .filter(|((_, outcome), _)| outcome != "ok" && outcome != "412")
            .map(|(_, n)| n)
            .sum()
    }
}

impl Stats {
    pub fn start(&self) {
        *self.inner.lock().unwrap() = Window::default();
        self.recording.store(true, Ordering::SeqCst);
    }

    pub fn stop(&self) -> Snapshot {
        self.recording.store(false, Ordering::SeqCst);
        let window = std::mem::take(&mut *self.inner.lock().unwrap());
        let mut ops: Vec<OpSummary> = window
            .latencies
            .into_iter()
            .map(|(op, mut v)| {
                v.sort_unstable();
                let at = |p: f64| {
                    Duration::from_micros(
                        v[((v.len() as f64 * p) as usize).min(v.len() - 1)].into(),
                    )
                };
                OpSummary {
                    op,
                    count: v.len(),
                    p50: at(0.50),
                    p95: at(0.95),
                    p99: at(0.99),
                    max: at(1.0),
                }
            })
            .collect();
        ops.sort_by_key(|o| o.op);
        Snapshot {
            ops,
            outcomes: window.outcomes,
            errors: window.errors,
            http_req_body_bytes: window.http_req_body_bytes,
            http_req_hdr_bytes: window.http_req_hdr_bytes,
            http_resp_body_bytes: window.http_resp_body_bytes,
            http_resp_hdr_bytes: window.http_resp_hdr_bytes,
            ws_keepalive_bytes: window.ws_keepalive_bytes,
            ws_keepalive_frames: window.ws_keepalive_frames,
            ws_data_bytes: window.ws_data_bytes,
            bytes_up: window.bytes_up,
            bytes_down: window.bytes_down,
            http_requests: window.http_requests,
            channel_requests: window.channel_requests,
        }
    }

    pub fn record_http_bytes(&self, req_body: u64, req_hdr: u64, resp_body: u64, resp_hdr: u64) {
        if !self.recording.load(Ordering::Relaxed) {
            return;
        }
        let mut w = self.inner.lock().unwrap();
        w.http_req_body_bytes += req_body;
        w.http_req_hdr_bytes += req_hdr;
        w.http_resp_body_bytes += resp_body;
        w.http_resp_hdr_bytes += resp_hdr;
        w.bytes_up += req_body + req_hdr;
        w.bytes_down += resp_body + resp_hdr;
    }

    pub fn record_ws_keepalive(&self, up: u64, down: u64, frames: u64) {
        if !self.recording.load(Ordering::Relaxed) {
            return;
        }
        let mut w = self.inner.lock().unwrap();
        w.ws_keepalive_bytes += up + down;
        w.ws_keepalive_frames += frames;
        w.bytes_up += up;
        w.bytes_down += down;
    }

    pub fn record_ws_data(&self, up: u64, down: u64) {
        if !self.recording.load(Ordering::Relaxed) {
            return;
        }
        let mut w = self.inner.lock().unwrap();
        w.ws_data_bytes += up + down;
        w.bytes_up += up;
        w.bytes_down += down;
    }

    /// Counts an API request, over the push channel or over HTTP.
    pub fn count_request(&self, over_channel: bool) {
        if !self.recording.load(Ordering::Relaxed) {
            return;
        }
        let mut w = self.inner.lock().unwrap();
        if over_channel {
            w.channel_requests += 1;
        } else {
            w.http_requests += 1;
        }
    }

    /// Records one finished operation.
    pub fn record(&self, op: &'static str, took: Duration, outcome: &str) {
        if !self.recording.load(Ordering::Relaxed) {
            return;
        }
        let mut w = self.inner.lock().unwrap();
        if outcome == "ok" {
            w.latencies
                .entry(op)
                .or_default()
                .push(took.as_micros().min(u32::MAX as u128) as u32);
        }
        *w.outcomes.entry((op, outcome.to_owned())).or_default() += 1;
    }

    /// Keeps an error message as an example of why `op` failed.
    pub fn error(&self, op: &'static str, message: String) {
        if !self.recording.load(Ordering::Relaxed) {
            return;
        }
        let mut w = self.inner.lock().unwrap();
        let kept = w.errors.entry(op).or_default();
        if kept.len() < ERRORS_KEPT && !kept.contains(&message) {
            kept.push(message);
        }
    }

    /// Records a latency that isn't a request (push delivery, recovery time).
    pub fn latency(&self, op: &'static str, took: Duration) {
        self.record(op, took, "ok");
    }
}

/// CPU seconds and memory of a process, from `/proc`.
#[derive(Clone, Copy, Default)]
pub struct ProcSample {
    pub cpu_secs: f64,
    pub rss_mib: f64,
    pub threads: u64,
}

pub fn sample_process(pid: u32) -> Option<ProcSample> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the command name, which is in parentheses and may contain spaces.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks = 100.0; // USER_HZ on Linux
    let cpu_secs =
        (fields.get(11)?.parse::<f64>().ok()? + fields.get(12)?.parse::<f64>().ok()?) / ticks;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.split_whitespace().next()?.parse::<f64>().ok())
    };
    Some(ProcSample {
        cpu_secs,
        rss_mib: field("VmRSS:")? / 1024.0,
        threads: field("Threads:")? as u64,
    })
}

/// One stage's results.
pub struct StageResult {
    pub label: String,
    pub users: usize,
    pub devices: usize,
    pub connected: usize,
    pub hold: Duration,
    /// Timer speedup factor; used to compute per-user-simulated-hour rates.
    pub speed: f64,
    pub snapshot: Snapshot,
    pub server_cpu_cores: Option<f64>,
    pub server: Option<ProcSample>,
    pub generator_cpu_cores: Option<f64>,
    /// The database file and its write-ahead log.
    pub db_size_mib: Option<f64>,
    pub push_connections: Option<f64>,
    pub failures: Vec<String>,
}

impl StageResult {
    fn requests(&self) -> u64 {
        self.snapshot.http_requests + self.snapshot.channel_requests
    }

    fn per_sec(&self, n: u64) -> f64 {
        n as f64 / self.hold.as_secs_f64()
    }

    pub fn requests_per_sec(&self) -> f64 {
        self.per_sec(self.requests())
    }

    /// Requests per second over HTTP and over the push channel.
    fn by_transport(&self) -> String {
        format!(
            "{:.0} / {:.0}",
            self.per_sec(self.snapshot.http_requests),
            self.per_sec(self.snapshot.channel_requests)
        )
    }

    /// KiB per second sent to and received from the server.
    fn traffic(&self) -> String {
        format!(
            "{:.0} / {:.0}",
            self.per_sec(self.snapshot.bytes_up) / 1024.0,
            self.per_sec(self.snapshot.bytes_down) / 1024.0
        )
    }

    fn user_hours(&self) -> f64 {
        let speed = self.speed.max(f64::MIN_POSITIVE);
        (self.users.max(1) as f64) * (self.hold.as_secs_f64() * speed / 3600.0)
    }

    pub fn ops_per_user_hour(&self) -> f64 {
        self.requests() as f64 / self.user_hours()
    }

    pub fn sync_kb_per_user_hour(&self) -> f64 {
        let s = &self.snapshot;
        let bytes = s.http_req_body_bytes
            + s.http_req_hdr_bytes
            + s.http_resp_body_bytes
            + s.http_resp_hdr_bytes
            + s.ws_data_bytes;
        (bytes as f64 / 1024.0) / self.user_hours()
    }

    pub fn ws_keepalive_kb_per_user_hour(&self) -> f64 {
        (self.snapshot.ws_keepalive_bytes as f64 / 1024.0) / self.user_hours()
    }

    pub fn ws_keepalive_frames_per_user_hour(&self) -> f64 {
        self.snapshot.ws_keepalive_frames as f64 / self.user_hours()
    }

    pub fn error_pct(&self) -> f64 {
        let total = self.snapshot.total();
        if total == 0 {
            0.0
        } else {
            100.0 * self.snapshot.errors() as f64 / total as f64
        }
    }

    pub fn print(&self) {
        println!(
            "\n== {}: {} users, {} devices ({} connected), {:.0} req/s, {:.2}% errors",
            self.label,
            self.users,
            self.devices,
            self.connected,
            self.requests_per_sec(),
            self.error_pct()
        );
        for o in &self.snapshot.ops {
            println!(
                "   {:<16} n={:<7} p50={:>9.2?} p95={:>9.2?} p99={:>9.2?} max={:>9.2?}",
                o.op, o.count, o.p50, o.p95, o.p99, o.max
            );
        }
        let bad: Vec<String> = self
            .snapshot
            .outcomes
            .iter()
            .filter(|((_, outcome), _)| outcome != "ok")
            .map(|((op, outcome), n)| format!("{op}:{outcome}={n}"))
            .collect();
        if !bad.is_empty() {
            println!("   non-ok: {}", bad.join(" "));
        }
        for (op, messages) in &self.snapshot.errors {
            for m in messages {
                println!("   {op} error: {m}");
            }
        }
        println!(
            "   requests/s HTTP / channel: {} | KiB/s sent / received: {}",
            self.by_transport(),
            self.traffic()
        );
        println!(
            "   per user-hour ({:.1}x): {:.1} ops | sync {:.1} KiB (req_body={:.1} resp_body={:.1} hdr={:.1} ws_data={:.1}) | ws_keepalive {:.2} KiB ({:.0} frames)",
            self.speed,
            self.ops_per_user_hour(),
            self.sync_kb_per_user_hour(),
            (self.snapshot.http_req_body_bytes as f64 / 1024.0) / self.user_hours(),
            (self.snapshot.http_resp_body_bytes as f64 / 1024.0) / self.user_hours(),
            ((self.snapshot.http_req_hdr_bytes + self.snapshot.http_resp_hdr_bytes) as f64
                / 1024.0)
                / self.user_hours(),
            (self.snapshot.ws_data_bytes as f64 / 1024.0) / self.user_hours(),
            self.ws_keepalive_kb_per_user_hour(),
            self.ws_keepalive_frames_per_user_hour(),
        );
        let opt = |v: Option<f64>, unit: &str| v.map_or("-".into(), |v| format!("{v:.1}{unit}"));
        println!(
            "   server: cpu {} rss {} threads {} | generator cpu {} | db size {} | push conns {}",
            self.server_cpu_cores
                .map_or("-".into(), |c| format!("{c:.2} cores")),
            opt(self.server.map(|s| s.rss_mib), " MiB"),
            self.server.map_or("-".into(), |s| s.threads.to_string()),
            self.generator_cpu_cores
                .map_or("-".into(), |c| format!("{c:.2} cores")),
            opt(self.db_size_mib, " MiB"),
            opt(self.push_connections, ""),
        );
        for f in &self.failures {
            println!("   FAILED: {f}");
        }
    }

    fn to_json(&self) -> Value {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        json!({
            "label": self.label,
            "users": self.users,
            "devices": self.devices,
            "connected": self.connected,
            "hold_secs": self.hold.as_secs_f64(),
            "requests_per_sec": self.requests_per_sec(),
            "http_requests": self.snapshot.http_requests,
            "channel_requests": self.snapshot.channel_requests,
            "bytes_up": self.snapshot.bytes_up,
            "bytes_down": self.snapshot.bytes_down,
            "error_pct": self.error_pct(),
            "ops": self.snapshot.ops.iter().map(|o| json!({
                "op": o.op, "count": o.count,
                "p50_ms": ms(o.p50), "p95_ms": ms(o.p95), "p99_ms": ms(o.p99), "max_ms": ms(o.max),
            })).collect::<Vec<_>>(),
            "outcomes": self.snapshot.outcomes.iter()
                .map(|((op, outcome), n)| json!({"op": op, "outcome": outcome, "count": n}))
                .collect::<Vec<_>>(),
            "server_cpu_cores": self.server_cpu_cores,
            "server_rss_mib": self.server.map(|s| s.rss_mib),
            "server_threads": self.server.map(|s| s.threads),
            "generator_cpu_cores": self.generator_cpu_cores,
            "db_size_mib": self.db_size_mib,
            "push_connections": self.push_connections,
            "failures": self.failures,
            "errors": self.snapshot.errors,
        })
    }
}

/// Writes `report-<unix time>.json` and `.md` under `dir`; returns the Markdown path.
pub fn write(
    dir: &std::path::Path,
    title: &str,
    config: &[(String, String)],
    stages: &[StageResult],
    conclusion: &str,
) -> anyhow::Result<std::path::PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let json = json!({
        "title": title,
        "config": config.iter().map(|(k, v)| (k.clone(), Value::from(v.clone()))).collect::<serde_json::Map<_, _>>(),
        "stages": stages.iter().map(StageResult::to_json).collect::<Vec<_>>(),
        "conclusion": conclusion,
    });
    std::fs::write(
        dir.join(format!("report-{stamp}.json")),
        serde_json::to_string_pretty(&json)?,
    )?;

    let mut md = format!("# {title}\n\n");
    for (k, v) in config {
        let _ = writeln!(md, "- **{k}:** {v}");
    }
    md.push_str("\n| stage | users | devices | connected | req/s | HTTP / channel | KiB/s sent / received | errors | slowest p99 | server cpu | server rss | db size |\n|---|---|---|---|---|---|---|---|---|---|---|---|\n");
    for s in stages {
        let slowest = s
            .snapshot
            .ops
            .iter()
            .filter(|o| !o.op.starts_with("push") && !o.op.starts_with("storm"))
            .max_by_key(|o| o.p99)
            .map_or("-".into(), |o| format!("{} {:.1?}", o.op, o.p99));
        let _ = writeln!(
            md,
            "| {} | {} | {} | {} | {:.0} | {} | {} | {:.2}% | {} | {} | {} | {} |",
            s.label,
            s.users,
            s.devices,
            s.connected,
            s.requests_per_sec(),
            s.by_transport(),
            s.traffic(),
            s.error_pct(),
            slowest,
            s.server_cpu_cores
                .map_or("-".into(), |c| format!("{c:.2} cores")),
            s.server
                .map_or("-".into(), |p| format!("{:.0} MiB", p.rss_mib)),
            s.db_size_mib.map_or("-".into(), |m| format!("{m:.0} MiB")),
        );
    }
    for s in stages {
        let _ = writeln!(
            md,
            "\n## {}\n\n| op | n | p50 | p95 | p99 | max |\n|---|---|---|---|---|---|",
            s.label
        );
        for o in &s.snapshot.ops {
            let _ = writeln!(
                md,
                "| {} | {} | {:.1?} | {:.1?} | {:.1?} | {:.1?} |",
                o.op, o.count, o.p50, o.p95, o.p99, o.max
            );
        }
        for f in &s.failures {
            let _ = writeln!(md, "\n**Failed:** {f}");
        }
    }
    let _ = writeln!(md, "\n## Conclusion\n\n{conclusion}");
    let path = dir.join(format!("report-{stamp}.md"));
    std::fs::write(&path, md)?;
    Ok(path)
}
