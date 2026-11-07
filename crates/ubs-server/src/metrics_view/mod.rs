//! `ubs-server admin metrics`: a running server's `/metrics`, summed up in the
//! terminal and refreshed until Ctrl-C. Rates are the difference between two
//! scrapes, so it needs nothing but the endpoint.

mod render;
mod scrape;

use std::io::{IsTerminal as _, Write as _};
#[cfg(test)]
use std::time::UNIX_EPOCH;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context as _;

#[cfg(test)]
use render::*;
pub use render::{Latency, quantile, render};
pub use scrape::*;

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
