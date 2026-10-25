//! Prometheus metrics, served on a separate listener (`UBS_METRICS_BIND`) so
//! they are never exposed on the public port by accident. Counters only: no
//! per-account labels, nothing derived from user data.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;

use crate::AppState;
use crate::limits::Guess;
use crate::store::{OpsStore, Totals};

#[derive(Default)]
pub struct Metrics {
    /// Responses by status class: 1xx..5xx.
    responses: [AtomicU64; 5],
    rate_limited: AtomicU64,
    /// Attempts refused by the guessing throttles, by [`Guess`].
    throttled: [AtomicU64; Guess::ALL.len()],
    pub push_connections: AtomicI64,
    pub records_uploaded: AtomicU64,
    pub bytes_uploaded: AtomicU64,
    pub commands_sent: AtomicU64,
    pub signups: AtomicU64,
}

impl Metrics {
    pub fn inc(counter: &AtomicU64, by: u64) {
        counter.fetch_add(by, Ordering::Relaxed);
    }

    pub fn throttled(&self, guess: Guess) {
        Self::inc(&self.throttled[guess as usize], 1);
    }
}

pub async fn track(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let resp = next.run(req).await;
    let status = resp.status().as_u16();
    if let Some(slot) = state.metrics.responses.get((status / 100) as usize - 1) {
        Metrics::inc(slot, 1);
    }
    if status == 429 {
        Metrics::inc(&state.metrics.rate_limited, 1);
    }
    resp
}

/// `GET /metrics` on the metrics listener.
pub async fn render(State(state): State<AppState>) -> String {
    let m = &state.metrics;
    let mut out = String::new();
    let mut counter = |name: &str, help: &str, value: u64| {
        let _ = writeln!(
            out,
            "# HELP {name} {help}\n# TYPE {name} counter\n{name} {value}"
        );
    };
    counter(
        "ubs_records_uploaded_total",
        "Records uploaded.",
        m.records_uploaded.load(Ordering::Relaxed),
    );
    counter(
        "ubs_bytes_uploaded_total",
        "Encrypted payload bytes uploaded.",
        m.bytes_uploaded.load(Ordering::Relaxed),
    );
    counter(
        "ubs_commands_sent_total",
        "Device commands queued.",
        m.commands_sent.load(Ordering::Relaxed),
    );
    counter(
        "ubs_signups_total",
        "Accounts created.",
        m.signups.load(Ordering::Relaxed),
    );
    counter(
        "ubs_rate_limited_total",
        "Requests rejected by rate limits.",
        m.rate_limited.load(Ordering::Relaxed),
    );
    // A climbing `login` count means someone is guessing a login's passphrase,
    // or keeping its owner from signing in on a new device.
    let _ = writeln!(
        out,
        "# HELP ubs_guesses_throttled_total Attempts refused by the per-login and invite guessing caps, by what was guessed.\n# TYPE ubs_guesses_throttled_total counter"
    );
    for guess in Guess::ALL {
        let _ = writeln!(
            out,
            "ubs_guesses_throttled_total{{kind=\"{}\"}} {}",
            guess.label(),
            m.throttled[guess as usize].load(Ordering::Relaxed)
        );
    }
    let _ = writeln!(
        out,
        "# HELP ubs_http_responses_total HTTP responses by status class.\n# TYPE ubs_http_responses_total counter"
    );
    for (i, c) in m.responses.iter().enumerate() {
        let _ = writeln!(
            out,
            "ubs_http_responses_total{{class=\"{}xx\"}} {}",
            i + 1,
            c.load(Ordering::Relaxed)
        );
    }
    let _ = writeln!(
        out,
        "# HELP ubs_push_connections Open push connections.\n# TYPE ubs_push_connections gauge\nubs_push_connections {}",
        m.push_connections.load(Ordering::Relaxed)
    );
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
            let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}");
        }
    }
    out
}
