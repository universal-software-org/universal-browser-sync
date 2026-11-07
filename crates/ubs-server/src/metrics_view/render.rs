//! Turning two scrapes into the screen: rates, latency quantiles and the formatting of numbers.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::*;

/// Routes shown under Latency, busiest first.
pub(super) const TOP_ROUTES: usize = 10;

/// The counters under Sync: what each is called on screen, its metric, and its unit.
const SYNC_ROWS: &[(&str, &str, Unit)] = &[
    (
        "records uploaded",
        "ubs_records_uploaded_total",
        Unit::Count,
    ),
    (
        "record bytes uploaded",
        "ubs_bytes_uploaded_total",
        Unit::Bytes,
    ),
    ("files sent", "ubs_files_created_total", Unit::Count),
    (
        "file bytes in",
        "ubs_file_bytes_uploaded_total",
        Unit::Bytes,
    ),
    (
        "file bytes out",
        "ubs_file_bytes_downloaded_total",
        Unit::Bytes,
    ),
    ("commands sent", "ubs_commands_sent_total", Unit::Count),
    ("sign-ups", "ubs_signups_total", Unit::Count),
];

/// The screen for `cur`; with the scrape `elapsed` before it, also rates and
/// latency over that interval.
pub fn render(
    cur: &Scrape,
    prev: Option<(&Scrape, Duration)>,
    now: SystemTime,
    source: &str,
) -> String {
    let started = cur.get("ubs_process_start_time_seconds", &[]);
    // A restart zeroes every counter: start over rather than show nonsense.
    let restarted =
        prev.is_some_and(|(p, _)| p.get("ubs_process_start_time_seconds", &[]) != started);
    let prev = prev.filter(|(_, e)| !restarted && !e.is_zero());
    let v = View { cur, prev };
    let now = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let mut out = String::new();
    let o = &mut out;

    let version = cur
        .with("ubs_build_info")
        .find_map(|s| s.label("version"))
        .unwrap_or("–");
    let uptime = started.map_or("–".into(), |s| ago(now - s));
    let _ = writeln!(o, "ubs-server {version} · up {uptime} · {source}");
    if restarted {
        let _ = writeln!(o, "The server restarted since the last refresh.");
    }

    section(o, "Server", false);
    let gauge = |name| cur.get(name, &[]);
    let _ = writeln!(
        o,
        "  accounts {}   devices {}   stored {}   push connections {}",
        opt(gauge("ubs_accounts"), count),
        opt(gauge("ubs_devices"), count),
        opt(gauge("ubs_stored_bytes"), bytes),
        opt(gauge("ubs_push_connections"), count),
    );
    if let Some(free) = gauge("ubs_disk_free_bytes") {
        let reserve = gauge("ubs_disk_reserve_bytes").unwrap_or(0.0);
        let full = if free < reserve {
            " (full: writes that add data are refused)"
        } else {
            ""
        };
        let _ = writeln!(
            o,
            "  disk free {}, keeping {} back{full}",
            bytes(free),
            bytes(reserve)
        );
    }

    section(o, "Traffic", true);
    let class = |c: &'static str| [("class", c)];
    for c in ["1xx", "2xx", "3xx", "4xx", "5xx"] {
        v.row(o, c, "ubs_http_responses_total", &class(c), Unit::Count);
    }
    let all = |s: &Scrape| -> Option<f64> {
        let mut seen = false;
        let sum = s
            .with("ubs_http_responses_total")
            .inspect(|_| seen = true)
            .map(|s| s.value)
            .sum();
        seen.then_some(sum)
    };
    let errors = |s: &Scrape| s.get("ubs_http_responses_total", &class("5xx"));
    let share = match prev {
        Some((p, _)) => ratio(sub(errors(cur), errors(p)), sub(all(cur), all(p))),
        None => ratio(errors(cur), all(cur)),
    };
    let _ = writeln!(
        o,
        "  {:<30}{:>14}",
        "5xx share",
        opt(share, |r| format!("{:.1} %", r * 100.0))
    );
    v.row(
        o,
        "rate limited (429)",
        "ubs_rate_limited_total",
        &[],
        Unit::Count,
    );

    let span = match prev {
        Some((_, e)) => format!("last {}s", e.as_secs_f64().round()),
        None => "since start".into(),
    };
    let _ = writeln!(o, "\nLatency, {span}");
    latency(o, &v);

    section(o, "Sync", true);
    for (label, name, unit) in SYNC_ROWS {
        v.row(o, label, name, &[], *unit);
    }

    section(o, "Guessing throttled", true);
    let kinds: Vec<_> = cur
        .with("ubs_guesses_throttled_total")
        .filter_map(|s| s.label("kind"))
        .collect();
    if kinds.is_empty() {
        let _ = writeln!(o, "  –");
    }
    for kind in kinds {
        v.row(
            o,
            kind,
            "ubs_guesses_throttled_total",
            &[("kind", kind)],
            Unit::Count,
        );
    }

    section(o, "Housekeeping", false);
    let backup = match gauge("ubs_backup_last_success_timestamp_seconds") {
        Some(at) => format!(
            "{} ago, {}",
            ago(now - at),
            opt(gauge("ubs_backup_last_bytes"), bytes)
        ),
        None => "none yet (or backups are off)".into(),
    };
    let failures = |name| opt(gauge(name), count);
    let _ = writeln!(
        o,
        "  last backup  {backup}; {} failed",
        failures("ubs_backup_failures_total")
    );
    let purge = gauge("ubs_purge_last_success_timestamp_seconds")
        .map_or("not yet".into(), |at| format!("{} ago", ago(now - at)));
    let _ = writeln!(
        o,
        "  last purge   {purge}; {} failed",
        failures("ubs_purge_failures_total")
    );
    let purged: Vec<_> = cur
        .with("ubs_purged_total")
        .map(|s| {
            let kind = s.label("kind").unwrap_or("?").replace('_', " ");
            format!("{kind} {}", count(s.value))
        })
        .collect();
    let purged = if purged.is_empty() {
        "–".into()
    } else {
        purged.join(" · ")
    };
    let _ = writeln!(o, "  purged       {purged}");
    out
}

pub(super) struct View<'a> {
    cur: &'a Scrape,
    prev: Option<(&'a Scrape, Duration)>,
}

impl View<'_> {
    /// A counter's per-second rate and total.
    pub(super) fn row(
        &self,
        o: &mut String,
        label: &str,
        name: &str,
        labels: &[(&str, &str)],
        unit: Unit,
    ) {
        let total = self.cur.get(name, labels);
        let rate = self.prev.and_then(|(p, e)| {
            sub(total, p.get(name, labels))
                .filter(|d| *d >= 0.0)
                .map(|d| d / e.as_secs_f64())
        });
        let _ = writeln!(
            o,
            "  {label:<30}{:>14}{:>14}",
            rate.map_or("–".into(), |r| unit.rate(r)),
            total.map_or("–".into(), |t| unit.total(t))
        );
    }
}

#[derive(Clone, Copy)]
pub(super) enum Unit {
    Count,
    Bytes,
}

impl Unit {
    pub(super) fn total(self, n: f64) -> String {
        match self {
            Unit::Count => count(n),
            Unit::Bytes => bytes(n),
        }
    }

    pub(super) fn rate(self, n: f64) -> String {
        match self {
            Unit::Count => format!("{n:.1}"),
            Unit::Bytes => format!("{}/s", bytes(n)),
        }
    }
}

/// A section's title, over the columns of [`View::row`] when it has `rates`.
pub(super) fn section(o: &mut String, title: &str, rates: bool) {
    if rates {
        let _ = writeln!(o, "\n{title:<32}{:>14}{:>14}", "/s", "total");
    } else {
        let _ = writeln!(o, "\n{title}");
    }
}

/// p50/p95/p99 per route, from the difference in bucket counts.
pub(super) fn latency(o: &mut String, v: &View) {
    const NAME: &str = "ubs_http_request_duration_seconds_bucket";
    let mut routes: Vec<(String, Vec<(f64, f64)>)> = Vec::new();
    for s in v.cur.with(NAME) {
        let (Some(method), Some(route), Some(le)) =
            (s.label("method"), s.label("route"), s.label("le"))
        else {
            continue;
        };
        let Ok(le) = le.parse::<f64>() else { continue };
        let labels = [
            ("method", method),
            ("route", route),
            ("le", s.label("le").unwrap_or("")),
        ];
        let before = v
            .prev
            .and_then(|(p, _)| p.get(NAME, &labels))
            .unwrap_or(0.0);
        let key = format!("{method} {route}");
        let n = (s.value - before).max(0.0);
        match routes.iter_mut().find(|(k, _)| *k == key) {
            Some((_, buckets)) => buckets.push((le, n)),
            None => routes.push((key, vec![(le, n)])),
        }
    }
    for (_, buckets) in &mut routes {
        buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    let total = |b: &[(f64, f64)]| b.last().map_or(0.0, |l| l.1);
    routes.retain(|(_, b)| total(b) > 0.0);
    routes.sort_by(|a, b| total(&b.1).total_cmp(&total(&a.1)).then(a.0.cmp(&b.0)));
    if routes.is_empty() {
        let _ = writeln!(o, "  no requests");
        return;
    }
    let width = routes
        .iter()
        .take(TOP_ROUTES)
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0)
        .max(30);
    let _ = writeln!(
        o,
        "  {:<width$}{:>9}{:>9}{:>9}{:>9}",
        "", "requests", "p50", "p95", "p99"
    );
    for (key, buckets) in routes.iter().take(TOP_ROUTES) {
        let q = |q| quantile(q, buckets).map_or("–".into(), seconds);
        let _ = writeln!(
            o,
            "  {key:<width$}{:>9}{:>9}{:>9}{:>9}",
            count(total(buckets)),
            q(0.5),
            q(0.95),
            q(0.99)
        );
    }
    if routes.len() > TOP_ROUTES {
        let _ = writeln!(o, "  and {} more", routes.len() - TOP_ROUTES);
    }
}

/// How long the `q` quantile took, from cumulative `(le, count)` buckets
/// ending at `+Inf`, interpolating within a bucket as Prometheus does. One in
/// the `+Inf` bucket is [`Latency::Over`] the last bound.
pub fn quantile(q: f64, buckets: &[(f64, f64)]) -> Option<Latency> {
    let total = buckets.last()?.1;
    if total <= 0.0 {
        return None;
    }
    let rank = q * total;
    let (mut lower, mut below) = (0.0, 0.0);
    for &(le, cum) in buckets {
        if cum >= rank {
            if le.is_infinite() {
                return Some(Latency::Over(lower));
            }
            let within = cum - below;
            let frac = if within > 0.0 {
                (rank - below) / within
            } else {
                0.0
            };
            return Some(Latency::About(lower + (le - lower) * frac));
        }
        (lower, below) = (le, cum);
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Latency {
    About(f64),
    Over(f64),
}

pub(super) fn seconds(l: Latency) -> String {
    let fmt = |s: f64| {
        if s < 1.0 {
            format!("{:.0}ms", (s * 1000.0).max(1.0))
        } else {
            format!("{s:.1}s")
        }
    };
    match l {
        Latency::About(s) => fmt(s),
        Latency::Over(s) => format!(">{}", fmt(s)),
    }
}

pub(super) fn sub(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    Some(a? - b?)
}

pub(super) fn ratio(part: Option<f64>, whole: Option<f64>) -> Option<f64> {
    let whole = whole.filter(|w| *w > 0.0)?;
    Some(part? / whole)
}

pub(super) fn opt(v: Option<f64>, unit: fn(f64) -> String) -> String {
    v.map_or("–".into(), unit)
}

pub(super) fn count(n: f64) -> String {
    match n.abs() {
        n if n < 10_000.0 => format!("{:.0}", n),
        n if n < 10_000_000.0 => format!("{:.1}k", n / 1e3),
        n => format!("{:.1}M", n / 1e6),
    }
}

pub(super) fn bytes(n: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut n = n;
    let mut unit = 0;
    while n >= 1024.0 && unit < UNITS.len() - 1 {
        n /= 1024.0;
        unit += 1;
    }
    match unit {
        0 => format!("{n:.0} B"),
        _ => format!("{n:.1} {}", UNITS[unit]),
    }
}

/// A duration in seconds, to the two largest units.
pub(super) fn ago(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    match s {
        ..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        3600..86_400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d {}h", s / 86_400, s % 86_400 / 3600),
    }
}
