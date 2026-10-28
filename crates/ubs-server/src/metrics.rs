//! Prometheus metrics, served on a separate listener (`UBS_METRICS_BIND`) so
//! they are never exposed on the public port by accident, and only with
//! `UBS_METRICS` on. No per-account labels, nothing derived from user data:
//! requests are labelled by route template, never by path.

use std::collections::BTreeMap;
use std::fmt::{Display, Write as _};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{MatchedPath, Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;

use crate::AppState;
use crate::limits::Guess;
use crate::store::{OpsStore, PurgeReport, Totals};

/// Upper bounds of the request duration buckets, in seconds.
pub const DURATION_BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// What [`PurgeReport`] counts, as `ubs_purged_total`'s `kind`.
const PURGED: [&str; 4] = ["records", "commands", "pairing_channels", "files"];

pub struct Metrics {
    started: SystemTime,
    /// Responses by status class: 1xx..5xx.
    responses: [AtomicU64; 5],
    rate_limited: AtomicU64,
    /// Attempts refused by the guessing throttles, by [`Guess`].
    throttled: [AtomicU64; Guess::ALL.len()],
    /// Time to the response's headers, by method and route template.
    request_duration: Mutex<BTreeMap<(&'static str, String), Arc<Histogram>>>,
    pub push_connections: AtomicI64,
    pub records_uploaded: AtomicU64,
    pub bytes_uploaded: AtomicU64,
    pub commands_sent: AtomicU64,
    pub signups: AtomicU64,
    pub files_created: AtomicU64,
    pub file_bytes_uploaded: AtomicU64,
    pub file_bytes_downloaded: AtomicU64,
    /// By [`PURGED`].
    purged: [AtomicU64; PURGED.len()],
    purge_failures: AtomicU64,
    /// Unix seconds; 0 until the first.
    purge_last_success: AtomicU64,
    backup_failures: AtomicU64,
    /// Unix seconds; 0 until the first.
    backup_last_success: AtomicU64,
    backup_last_bytes: AtomicU64,
}

impl Default for Metrics {
    fn default() -> Self {
        Metrics {
            started: SystemTime::now(),
            responses: Default::default(),
            rate_limited: Default::default(),
            throttled: Default::default(),
            request_duration: Default::default(),
            push_connections: Default::default(),
            records_uploaded: Default::default(),
            bytes_uploaded: Default::default(),
            commands_sent: Default::default(),
            signups: Default::default(),
            files_created: Default::default(),
            file_bytes_uploaded: Default::default(),
            file_bytes_downloaded: Default::default(),
            purged: Default::default(),
            purge_failures: Default::default(),
            purge_last_success: Default::default(),
            backup_failures: Default::default(),
            backup_last_success: Default::default(),
            backup_last_bytes: Default::default(),
        }
    }
}

impl Metrics {
    pub fn inc(counter: &AtomicU64, by: u64) {
        counter.fetch_add(by, Ordering::Relaxed);
    }

    pub fn throttled(&self, guess: Guess) {
        Self::inc(&self.throttled[guess as usize], 1);
    }

    pub fn purged(&self, r: &PurgeReport) {
        let counts = [r.records, r.commands, r.pairing_channels, r.blobs];
        for (slot, n) in self.purged.iter().zip(counts) {
            Self::inc(slot, n);
        }
        self.purge_last_success
            .store(unix(SystemTime::now()), Ordering::Relaxed);
    }

    pub fn purge_failed(&self) {
        Self::inc(&self.purge_failures, 1);
    }

    /// A backup of `bytes` was taken at `at`.
    pub fn backed_up(&self, at: SystemTime, bytes: u64) {
        self.backup_last_success.store(unix(at), Ordering::Relaxed);
        self.backup_last_bytes.store(bytes, Ordering::Relaxed);
    }

    pub fn backup_failed(&self) {
        Self::inc(&self.backup_failures, 1);
    }

    fn histogram(&self, method: &'static str, route: &str) -> Arc<Histogram> {
        let mut map = self
            .request_duration
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry((method, route.to_owned())).or_default().clone()
    }
}

/// A Prometheus histogram over [`DURATION_BUCKETS`].
#[derive(Default)]
pub struct Histogram {
    /// Observations per bucket, not cumulative; those over the last bound are
    /// only in `count`.
    buckets: [AtomicU64; DURATION_BUCKETS.len()],
    sum_micros: AtomicU64,
    count: AtomicU64,
}

impl Histogram {
    pub fn observe(&self, took: Duration) {
        let secs = took.as_secs_f64();
        if let Some(i) = DURATION_BUCKETS.iter().position(|&le| secs <= le) {
            Metrics::inc(&self.buckets[i], 1);
        }
        Metrics::inc(&self.sum_micros, took.as_micros() as u64);
        Metrics::inc(&self.count, 1);
    }

    fn render(&self, out: &mut Out, name: &str, labels: &str) {
        let mut cumulative = 0;
        for (le, n) in DURATION_BUCKETS.iter().zip(&self.buckets) {
            cumulative += n.load(Ordering::Relaxed);
            out.sample(
                &format!("{name}_bucket"),
                &format!("{labels},le=\"{le}\""),
                cumulative,
            );
        }
        let count = self.count.load(Ordering::Relaxed);
        out.sample(
            &format!("{name}_bucket"),
            &format!("{labels},le=\"+Inf\""),
            count,
        );
        let sum = self.sum_micros.load(Ordering::Relaxed) as f64 / 1e6;
        out.sample(&format!("{name}_sum"), labels, sum);
        out.sample(&format!("{name}_count"), labels, count);
    }
}

pub async fn track(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let started = std::time::Instant::now();
    let method = method_label(req.method());
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned());
    let resp = next.run(req).await;
    let m = &state.metrics;
    m.histogram(method, route.as_deref().unwrap_or("unmatched"))
        .observe(started.elapsed());
    let status = resp.status().as_u16();
    if let Some(slot) = m.responses.get((status / 100) as usize - 1) {
        Metrics::inc(slot, 1);
    }
    if status == 429 {
        Metrics::inc(&m.rate_limited, 1);
    }
    resp
}

/// The standard methods; anything else is `other`, so a client can't add series.
fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::PATCH => "PATCH",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        _ => "other",
    }
}

/// The text exposition format, a series at a time.
#[derive(Default)]
struct Out(String);

impl Out {
    fn head(&mut self, name: &str, kind: &str, help: &str) {
        let _ = writeln!(self.0, "# HELP {name} {help}\n# TYPE {name} {kind}");
    }

    fn sample(&mut self, name: &str, labels: &str, value: impl Display) {
        if labels.is_empty() {
            let _ = writeln!(self.0, "{name} {value}");
        } else {
            let _ = writeln!(self.0, "{name}{{{labels}}} {value}");
        }
    }

    fn single(&mut self, name: &str, kind: &str, help: &str, value: impl Display) {
        self.head(name, kind, help);
        self.sample(name, "", value);
    }
}

fn label_value(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// `GET /metrics` on the metrics listener.
pub async fn render(State(state): State<AppState>) -> String {
    let m = &state.metrics;
    let load = |c: &AtomicU64| c.load(Ordering::Relaxed);
    let mut out = Out::default();
    out.head("ubs_build_info", "gauge", "This server's version.");
    out.sample(
        "ubs_build_info",
        &format!("version=\"{}\"", env!("CARGO_PKG_VERSION")),
        1,
    );
    out.single(
        "ubs_process_start_time_seconds",
        "gauge",
        "When the server started, in Unix seconds.",
        unix(m.started),
    );
    for (name, help, c) in [
        (
            "ubs_records_uploaded_total",
            "Records uploaded.",
            &m.records_uploaded,
        ),
        (
            "ubs_bytes_uploaded_total",
            "Encrypted payload bytes uploaded.",
            &m.bytes_uploaded,
        ),
        (
            "ubs_commands_sent_total",
            "Device commands queued.",
            &m.commands_sent,
        ),
        ("ubs_signups_total", "Accounts created.", &m.signups),
        (
            "ubs_files_created_total",
            "Files reserved for sending to a device.",
            &m.files_created,
        ),
        (
            "ubs_file_bytes_uploaded_total",
            "Encrypted file bytes uploaded.",
            &m.file_bytes_uploaded,
        ),
        (
            "ubs_file_bytes_downloaded_total",
            "Encrypted file bytes downloaded.",
            &m.file_bytes_downloaded,
        ),
        (
            "ubs_rate_limited_total",
            "Requests rejected by rate limits.",
            &m.rate_limited,
        ),
    ] {
        out.single(name, "counter", help, load(c));
    }
    // A climbing `login` count means someone is guessing a login's passphrase,
    // or keeping its owner from signing in on a new device.
    out.head(
        "ubs_guesses_throttled_total",
        "counter",
        "Attempts refused by the per-login and invite guessing caps, by what was guessed.",
    );
    for guess in Guess::ALL {
        out.sample(
            "ubs_guesses_throttled_total",
            &format!("kind=\"{}\"", guess.label()),
            load(&m.throttled[guess as usize]),
        );
    }
    out.head(
        "ubs_http_responses_total",
        "counter",
        "HTTP responses by status class.",
    );
    for (i, c) in m.responses.iter().enumerate() {
        out.sample(
            "ubs_http_responses_total",
            &format!("class=\"{}xx\"", i + 1),
            load(c),
        );
    }
    out.head(
        "ubs_http_request_duration_seconds",
        "histogram",
        "Time to the response's headers, by method and route template.",
    );
    let histograms: Vec<_> = m
        .request_duration
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(k, h)| (k.clone(), h.clone()))
        .collect();
    for ((method, route), h) in histograms {
        let labels = format!("method=\"{method}\",route=\"{}\"", label_value(&route));
        h.render(&mut out, "ubs_http_request_duration_seconds", &labels);
    }
    out.single(
        "ubs_push_connections",
        "gauge",
        "Open push connections.",
        m.push_connections.load(Ordering::Relaxed),
    );
    out.head(
        "ubs_purged_total",
        "counter",
        "Expired items removed by the hourly cleanup, by kind.",
    );
    for (kind, c) in PURGED.iter().zip(&m.purged) {
        out.sample("ubs_purged_total", &format!("kind=\"{kind}\""), load(c));
    }
    out.single(
        "ubs_purge_failures_total",
        "counter",
        "Cleanup runs that failed.",
        load(&m.purge_failures),
    );
    out.single(
        "ubs_backup_failures_total",
        "counter",
        "Backups that failed.",
        load(&m.backup_failures),
    );
    // Left out until there is one, so `absent()` and age alerts see the difference.
    for (name, help, c) in [
        (
            "ubs_purge_last_success_timestamp_seconds",
            "When the cleanup last succeeded, in Unix seconds.",
            &m.purge_last_success,
        ),
        (
            "ubs_backup_last_success_timestamp_seconds",
            "When the newest backup was taken, in Unix seconds.",
            &m.backup_last_success,
        ),
    ] {
        if load(c) > 0 {
            out.single(name, "gauge", help, load(c));
        }
    }
    if load(&m.backup_last_success) > 0 {
        out.single(
            "ubs_backup_last_bytes",
            "gauge",
            "Size of the newest backup.",
            load(&m.backup_last_bytes),
        );
    }
    if let Some(disk) = state.store.sqlite().and_then(|s| s.disk()) {
        if let Some(free) = disk.refresh() {
            out.single(
                "ubs_disk_free_bytes",
                "gauge",
                "Free space on the database's disk.",
                free,
            );
        }
        out.single(
            "ubs_disk_reserve_bytes",
            "gauge",
            "Free space kept back (UBS_MIN_FREE_MIB): below it, writes that add data get 507.",
            disk.reserve(),
        );
    }
    let totals = state.store.totals().await;
    if let Ok(Totals {
        accounts,
        devices,
        stored_bytes: bytes,
    }) = totals
    {
        for (name, help, v) in [
            ("ubs_accounts", "Accounts.", accounts),
            ("ubs_devices", "Registered devices.", devices),
            ("ubs_stored_bytes", "Encrypted bytes stored.", bytes),
        ] {
            out.single(name, "gauge", help, v);
        }
    }
    out.0
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_buckets_are_cumulative() {
        let h = Histogram::default();
        for ms in [1, 3, 20, 20, 700, 30_000] {
            h.observe(Duration::from_millis(ms));
        }
        let mut out = Out::default();
        h.render(&mut out, "d", "route=\"/x\"");
        let value = |le: &str| -> f64 {
            let line = format!("d_bucket{{route=\"/x\",le=\"{le}\"}} ");
            let rest = out.0.lines().find_map(|l| l.strip_prefix(line.as_str()));
            rest.unwrap_or_else(|| panic!("{le} in {}", out.0))
                .parse()
                .unwrap()
        };
        assert_eq!(value("0.005"), 2.0);
        assert_eq!(value("0.025"), 4.0);
        assert_eq!(value("1"), 5.0);
        assert_eq!(value("10"), 5.0);
        assert_eq!(value("+Inf"), 6.0);
        assert!(out.0.contains("d_count{route=\"/x\"} 6\n"), "{}", out.0);
        assert!(out.0.contains("d_sum{route=\"/x\"} 30.744\n"), "{}", out.0);
    }

    #[test]
    fn unusual_methods_share_a_label() {
        assert_eq!(method_label(&Method::GET), "GET");
        assert_eq!(method_label(&Method::from_bytes(b"BREW").unwrap()), "other");
    }
}
