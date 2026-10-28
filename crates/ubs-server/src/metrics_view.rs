//! `ubs-server admin metrics`: a running server's `/metrics`, summed up in the
//! terminal and refreshed until Ctrl-C. Rates are the difference between two
//! scrapes, so it needs nothing but the endpoint.

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;

/// Routes shown under Latency, busiest first.
const TOP_ROUTES: usize = 10;

/// One `name{labels} value` line.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub name: String,
    pub labels: Vec<(String, String)>,
    pub value: f64,
}

impl Sample {
    fn label(&self, key: &str) -> Option<&str> {
        self.labels
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// One read of `/metrics`.
#[derive(Debug, Clone, Default)]
pub struct Scrape {
    pub samples: Vec<Sample>,
}

impl Scrape {
    /// Reads the text exposition format, skipping comments and lines it can't read.
    pub fn parse(text: &str) -> Scrape {
        Scrape {
            samples: text.lines().filter_map(parse_line).collect(),
        }
    }

    /// The sample called `name` that has all of `labels`.
    fn get(&self, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        self.with(name)
            .find(|s| labels.iter().all(|(k, v)| s.label(k) == Some(v)))
            .map(|s| s.value)
    }

    fn with<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Sample> {
        self.samples.iter().filter(move |s| s.name == name)
    }
}

fn parse_line(line: &str) -> Option<Sample> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let name_end = line.find(['{', ' '])?;
    let name = line[..name_end].to_owned();
    let mut rest = &line[name_end..];
    let mut labels = Vec::new();
    if let Some(inner) = rest.strip_prefix('{') {
        let mut chars = inner.char_indices();
        loop {
            // Up to `=`, or the closing brace.
            let mut key = String::new();
            let closed = loop {
                match chars.next()? {
                    (i, '}') => break Some(i),
                    (_, '=') => break None,
                    (_, ',' | ' ') => {}
                    (_, c) => key.push(c),
                }
            };
            if let Some(i) = closed {
                rest = &inner[i + 1..];
                break;
            }
            if chars.next()?.1 != '"' {
                return None;
            }
            let mut value = String::new();
            loop {
                match chars.next()?.1 {
                    '"' => break,
                    '\\' => match chars.next()?.1 {
                        'n' => value.push('\n'),
                        c => value.push(c),
                    },
                    c => value.push(c),
                }
            }
            labels.push((key, value));
        }
    }
    let value = rest.split_whitespace().next()?.parse().ok()?;
    Some(Sample {
        name,
        labels,
        value,
    })
}

/// Reads `url` once.
pub async fn fetch(client: &reqwest::Client, url: &str) -> anyhow::Result<Scrape> {
    let text = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let scrape = Scrape::parse(&text);
    anyhow::ensure!(
        scrape.samples.iter().any(|s| s.name.starts_with("ubs_")),
        "{url} answered, but not with a ubs-server's metrics"
    );
    Ok(scrape)
}

const HINT: &str = "Is the server running with UBS_METRICS=true, and listening on this address \
(UBS_METRICS_BIND)? Point --url or UBS_METRICS_URL at it otherwise.";

/// Prints `url`'s metrics every `every` until Ctrl-C, or once with `once` or
/// when stdout isn't a terminal.
pub async fn watch(url: &str, every: Duration, once: bool) -> anyhow::Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    if once || !std::io::stdout().is_terminal() {
        let cur = fetch(&client, url)
            .await
            .with_context(|| format!("reading {url}. {HINT}"))?;
        print!("{}", render(&cur, None, SystemTime::now(), url));
        return Ok(());
    }
    let mut prev: Option<(Scrape, Instant)> = None;
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        let step = async {
            tick.tick().await;
            fetch(&client, url).await
        };
        let fetched = tokio::select! {
            _ = &mut ctrl_c => break,
            fetched = step => fetched,
        };
        let screen = match fetched {
            Ok(cur) => {
                let at = Instant::now();
                let last = prev.as_ref().map(|(p, t)| (p, at - *t));
                let screen = render(&cur, last, SystemTime::now(), url);
                prev = Some((cur, at));
                screen
            }
            Err(e) => {
                prev = None;
                format!("{url}\n\n{e:#}\n\n{HINT}\nRetrying.\n")
            }
        };
        let mut out = std::io::stdout().lock();
        write!(
            out,
            "\x1b[H\x1b[2J{screen}\nEvery {}s. Ctrl-C to quit.\n",
            every.as_secs()
        )?;
        out.flush()?;
    }
    Ok(())
}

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
    v.row(
        o,
        "records uploaded",
        "ubs_records_uploaded_total",
        &[],
        Unit::Count,
    );
    v.row(
        o,
        "record bytes uploaded",
        "ubs_bytes_uploaded_total",
        &[],
        Unit::Bytes,
    );
    v.row(o, "files sent", "ubs_files_created_total", &[], Unit::Count);
    v.row(
        o,
        "file bytes in",
        "ubs_file_bytes_uploaded_total",
        &[],
        Unit::Bytes,
    );
    v.row(
        o,
        "file bytes out",
        "ubs_file_bytes_downloaded_total",
        &[],
        Unit::Bytes,
    );
    v.row(
        o,
        "commands sent",
        "ubs_commands_sent_total",
        &[],
        Unit::Count,
    );
    v.row(o, "sign-ups", "ubs_signups_total", &[], Unit::Count);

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

struct View<'a> {
    cur: &'a Scrape,
    prev: Option<(&'a Scrape, Duration)>,
}

impl View<'_> {
    /// A counter's per-second rate and total.
    fn row(&self, o: &mut String, label: &str, name: &str, labels: &[(&str, &str)], unit: Unit) {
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
enum Unit {
    Count,
    Bytes,
}

impl Unit {
    fn total(self, n: f64) -> String {
        match self {
            Unit::Count => count(n),
            Unit::Bytes => bytes(n),
        }
    }

    fn rate(self, n: f64) -> String {
        match self {
            Unit::Count => format!("{n:.1}"),
            Unit::Bytes => format!("{}/s", bytes(n)),
        }
    }
}

/// A section's title, over the columns of [`View::row`] when it has `rates`.
fn section(o: &mut String, title: &str, rates: bool) {
    if rates {
        let _ = writeln!(o, "\n{title:<32}{:>14}{:>14}", "/s", "total");
    } else {
        let _ = writeln!(o, "\n{title}");
    }
}

/// p50/p95/p99 per route, from the difference in bucket counts.
fn latency(o: &mut String, v: &View) {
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

fn seconds(l: Latency) -> String {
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

fn sub(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    Some(a? - b?)
}

fn ratio(part: Option<f64>, whole: Option<f64>) -> Option<f64> {
    let whole = whole.filter(|w| *w > 0.0)?;
    Some(part? / whole)
}

fn opt(v: Option<f64>, unit: fn(f64) -> String) -> String {
    v.map_or("–".into(), unit)
}

fn count(n: f64) -> String {
    match n.abs() {
        n if n < 10_000.0 => format!("{:.0}", n),
        n if n < 10_000_000.0 => format!("{:.1}k", n / 1e3),
        n => format!("{:.1}M", n / 1e6),
    }
}

fn bytes(n: f64) -> String {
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
fn ago(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    match s {
        ..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        3600..86_400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d {}h", s / 86_400, s % 86_400 / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    const BEFORE: &str = r#"
# HELP ubs_build_info This server's version.
# TYPE ubs_build_info gauge
ubs_build_info{version="1.2.3"} 1
ubs_process_start_time_seconds 1000
ubs_http_responses_total{class="2xx"} 100
ubs_http_responses_total{class="5xx"} 0
ubs_records_uploaded_total 50
ubs_bytes_uploaded_total 1024
ubs_guesses_throttled_total{kind="login"} 0
ubs_http_request_duration_seconds_bucket{method="POST",route="/v1/collections/{name}",le="0.01"} 10
ubs_http_request_duration_seconds_bucket{method="POST",route="/v1/collections/{name}",le="0.1"} 10
ubs_http_request_duration_seconds_bucket{method="POST",route="/v1/collections/{name}",le="+Inf"} 10
ubs_accounts 3
"#;

    const AFTER: &str = r#"
ubs_build_info{version="1.2.3"} 1
ubs_process_start_time_seconds 1000
ubs_http_responses_total{class="2xx"} 118
ubs_http_responses_total{class="5xx"} 2
ubs_records_uploaded_total 70
ubs_bytes_uploaded_total 3072
ubs_guesses_throttled_total{kind="login"} 4
ubs_http_request_duration_seconds_bucket{method="POST",route="/v1/collections/{name}",le="0.01"} 15
ubs_http_request_duration_seconds_bucket{method="POST",route="/v1/collections/{name}",le="0.1"} 20
ubs_http_request_duration_seconds_bucket{method="POST",route="/v1/collections/{name}",le="+Inf"} 20
ubs_accounts 3
ubs_backup_last_success_timestamp_seconds 4600
ubs_backup_last_bytes 1048576
ubs_disk_free_bytes 524288000
ubs_disk_reserve_bytes 1073741824
"#;

    fn line<'a>(screen: &'a str, start: &str) -> &'a str {
        screen
            .lines()
            .find(|l| l.trim_start().starts_with(start))
            .unwrap_or_else(|| panic!("no {start:?} in\n{screen}"))
    }

    #[test]
    fn parses_labels_and_escapes() {
        let s = Scrape::parse(
            "# TYPE x counter\nx 3\ny{a=\"1\",b=\"q\\\"u\\\\o\"} 2.5\nbroken{a=\"1\" 4\n\nz{} 7 1700000000\n",
        );
        assert_eq!(s.get("x", &[]), Some(3.0));
        assert_eq!(s.get("y", &[("b", "q\"u\\o")]), Some(2.5));
        assert_eq!(s.get("broken", &[]), None);
        assert_eq!(s.get("z", &[]), Some(7.0));
    }

    #[test]
    fn first_frame_shows_totals() {
        let screen = render(&Scrape::parse(BEFORE), None, at(1000 + 3700), "u");
        assert!(
            screen.starts_with("ubs-server 1.2.3 · up 1h 1m · u\n"),
            "{screen}"
        );
        let server = line(&screen, "accounts");
        assert!(
            server.contains("accounts 3") && server.contains("devices –"),
            "{screen}"
        );
        let records = line(&screen, "records uploaded");
        assert!(
            records.contains('–') && records.trim_end().ends_with("50"),
            "{records}"
        );
        assert!(screen.contains("Latency, since start"), "{screen}");
        assert!(
            line(&screen, "last backup").contains("none yet"),
            "{screen}"
        );
        assert!(!screen.contains("disk free"), "{screen}");
    }

    #[test]
    fn rates_and_latency_over_the_interval() {
        let (before, after) = (Scrape::parse(BEFORE), Scrape::parse(AFTER));
        let screen = render(
            &after,
            Some((&before, Duration::from_secs(2))),
            at(5000),
            "u",
        );
        assert!(
            line(&screen, "records uploaded").contains("10.0"),
            "{screen}"
        );
        assert!(
            line(&screen, "record bytes uploaded").contains("1.0 KiB"),
            "{screen}"
        );
        assert!(line(&screen, "login").contains("2.0"), "{screen}");
        // 2 of the 20 responses in the interval.
        assert!(line(&screen, "5xx share").contains("10.0 %"), "{screen}");
        // Of the 10 in the interval, 5 under 10ms and 5 in 10–100ms.
        let route = line(&screen, "POST /v1/collections/{name}");
        let cols: Vec<_> = route.split_whitespace().collect();
        assert_eq!(cols[2..], ["10", "10ms", "91ms", "98ms"], "{screen}");
        assert!(
            line(&screen, "last backup").contains("6m 40s ago, 1.0 MiB"),
            "{screen}"
        );
        assert_eq!(
            line(&screen, "disk free").trim(),
            "disk free 500.0 MiB, keeping 1.0 GiB back (full: writes that add data are refused)"
        );
    }

    #[test]
    fn a_restart_starts_over() {
        let before = Scrape::parse(AFTER);
        let after =
            Scrape::parse(&BEFORE.replace("start_time_seconds 1000", "start_time_seconds 1900"));
        let screen = render(
            &after,
            Some((&before, Duration::from_secs(2))),
            at(2000),
            "u",
        );
        assert!(screen.contains("restarted"), "{screen}");
        assert!(
            line(&screen, "records uploaded").contains('–'),
            "no negative rate: {screen}"
        );
    }

    #[test]
    fn quantiles() {
        let b = [
            (0.01, 50.0),
            (0.1, 90.0),
            (1.0, 99.0),
            (f64::INFINITY, 100.0),
        ];
        assert_eq!(quantile(0.5, &b), Some(Latency::About(0.01)));
        let Some(Latency::About(p95)) = quantile(0.95, &b) else {
            panic!()
        };
        assert!((p95 - 0.6).abs() < 1e-9, "{p95}");
        assert_eq!(quantile(1.0, &b), Some(Latency::Over(1.0)));
        assert_eq!(quantile(0.5, &[(f64::INFINITY, 0.0)]), None);
    }

    #[test]
    fn units() {
        assert_eq!(bytes(512.0), "512 B");
        assert_eq!(bytes(1536.0), "1.5 KiB");
        assert_eq!(count(12_345.0), "12.3k");
        assert_eq!(ago(90_000.0), "1d 1h");
        assert_eq!(seconds(Latency::About(0.0004)), "1ms");
        assert_eq!(seconds(Latency::Over(10.0)), ">10.0s");
    }
}
