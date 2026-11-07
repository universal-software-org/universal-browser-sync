//! The two handlers that sit outside the versioned API: the liveness check and the page a pairing link opens in a plain browser.

use axum::extract::State;
use axum::http::{StatusCode, header};

use crate::AppState;
use crate::store::OpsStore;

/// Pairing links point here (`/pair#CODE`). The code after `#` never reaches the
/// server; this page only tells someone who opened the link in a plain browser
/// where to use it.
pub(crate) async fn pair_help() -> impl axum::response::IntoResponse {
    // The only HTML the server serves: no scripts, and never inside a frame.
    let csp = (
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
    );
    (
        [csp],
        axum::response::Html(concat!(
            "<!doctype html><meta charset=utf-8>",
            "<meta name=viewport content=\"width=device-width,initial-scale=1\">",
            "<title>Pair a device</title>",
            "<body style=\"font:16px/1.5 system-ui,sans-serif;max-width:32rem;margin:2rem auto;padding:0 1rem\">",
            "<h1>Pair a device</h1>",
            "<p>This code adds a browser to a Universal Browser Sync account. ",
            "In the browser you want to add, open the extension's settings, choose ",
            "<b>Pair with a device</b> and scan the code again from there.</p>",
            "<p>If you didn't expect to see this, close the page.</p>"
        )),
    )
}

/// Liveness and database reachability, for load balancers and orchestrators.
pub(crate) async fn healthz(State(state): State<AppState>) -> (StatusCode, &'static str) {
    if state.store.ping().await {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "database unavailable")
    }
}
