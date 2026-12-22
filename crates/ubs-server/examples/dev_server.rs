//! Local development server: a SQLite file plus the real API, no Docker needed.
//!
//!     cargo run --release -p ubs-server --example dev_server
//!
//! Environment:
//! - `UBS_DEV_PORT` (default 8080; 0 picks a free port)
//! - `UBS_DEV_EPHEMERAL=1` throws the database away on exit; otherwise it
//!   persists in `target/dev-data`.
//! - `UBS_DEV_DATA_DIR` keeps the database there instead (the default for an
//!   ephemeral database is the system temp directory).
//! - `UBS_DB_READERS` (default 8, as in production)
//! - `UBS_DEV_CELL` (default `c1`), the cell named in the tokens it makes.
//! - `UBS_DEV_ADMIN_PORT` also serves the admin API on this port (0 picks one),
//!   printed as `UBS_DEV_ADMIN_URL <url>`, with the token `DEV_ADMIN_TOKEN`.
//! - `UBS_DEV_METRICS_PORT` also serves `/metrics` on this port (0 picks one).
//! - `UBS_DEV_EXTRA_LISTENERS=N` serves the API on N more free ports, printed
//!   as `UBS_DEV_SERVER_ALSO <url>`. Load tests spread connections over them:
//!   each port has its own range of client ports, so one machine can open
//!   more connections than its ephemeral range allows.
//!
//! Prints `UBS_DEV_DATABASE <path>`, `UBS_DEV_METRICS_URL <url>` (with a
//! metrics port) and finally `UBS_DEV_SERVER_READY <url>` once it accepts
//! requests; the extension's integration tests wait for that line.

use std::path::PathBuf;

use ubs_server::config::{Limits, PushConfig, RateConfig, Registration};
use ubs_server::{AppState, Settings, Store};

fn env<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

/// The admin API's token on a dev server.
const DEV_ADMIN_TOKEN: &str = "dev-only-admin-token-dev-only-admin-token";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .init();
    let port: u16 = env("UBS_DEV_PORT").unwrap_or(8080);
    let ephemeral = std::env::var("UBS_DEV_EPHEMERAL").is_ok_and(|v| v == "1");

    let dir = match env::<PathBuf>("UBS_DEV_DATA_DIR") {
        Some(dir) => dir,
        None if ephemeral => {
            std::env::temp_dir().join(format!("ubs-dev-{}", uuid::Uuid::new_v4().simple()))
        }
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/dev-data"),
    };
    std::fs::create_dir_all(&dir)?;
    let database = dir.join("ubs.db");
    let store = Store::connect(&database, env("UBS_DB_READERS").unwrap_or(8)).await?;
    println!("UBS_DEV_DATABASE {}", database.display());

    let server_secret = b"dev-only-secret-dev-only-secret-dev".to_vec();
    let settings = Settings {
        cell: std::env::var("UBS_DEV_CELL").unwrap_or_else(|_| ubs_proto::cell::DEFAULT.into()),
        server_secret: server_secret.clone(),
        // UBS_DEV_INVITE_CODE makes sign-up need that (reusable) code.
        registration: if std::env::var("UBS_DEV_INVITE_CODE").is_ok() {
            Registration::Invite
        } else {
            Registration::Open
        },
        // Tests sign up many accounts quickly from one address.
        limits: Limits {
            rates: RateConfig {
                auth_requests_per_minute: 100_000,
                requests_per_minute: 1_000_000,
                file_chunk_requests_per_minute: 1_000_000,
                // The load test paces files as a shared server would.
                file_mib_per_sec: std::env::var("UBS_DEV_FILE_MIB_PER_SEC")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0),
                ..Limits::default().rates
            },
            push: PushConfig {
                // Load tests connect tens of thousands of browsers from one address.
                max_unauthenticated_push_per_address: 1_000_000,
                push_ping_interval: env::<u64>("UBS_DEV_PUSH_PING_MS")
                    .map(std::time::Duration::from_millis)
                    .unwrap_or(Limits::default().push.push_ping_interval),
                ..Limits::default().push
            },
            ..Limits::default()
        },
        trust_proxy: false,
        metrics: env::<u16>("UBS_DEV_METRICS_PORT").is_some(),
        invite_codes: std::env::var("UBS_DEV_INVITE_CODE")
            .into_iter()
            .map(|code| ubs_server::admin::permanent_invite_hash(&server_secret, &code))
            .collect::<anyhow::Result<_>>()?,
    };
    let state = AppState::new(store, settings);
    if let Some(port) = env::<u16>("UBS_DEV_METRICS_PORT") {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        println!(
            "UBS_DEV_METRICS_URL http://{}/metrics",
            listener.local_addr()?
        );
        let app = ubs_server::metrics_app(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
    }
    if let Some(port) = env::<u16>("UBS_DEV_ADMIN_PORT") {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        println!("UBS_DEV_ADMIN_URL http://{}", listener.local_addr()?);
        let app = ubs_server::admin_api::admin_app(state.clone(), DEV_ADMIN_TOKEN);
        tokio::spawn(async move { axum::serve(listener, app).await });
    }
    let header_timeout = state.settings.limits.request_header_timeout;
    let (router, _) = ubs_server::app(state);
    for _ in 0..env::<usize>("UBS_DEV_EXTRA_LISTENERS").unwrap_or(0) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        println!("UBS_DEV_SERVER_ALSO http://{}", listener.local_addr()?);
        let app = router.clone();
        tokio::spawn(ubs_server::serve(
            listener,
            app,
            header_timeout,
            std::future::pending(),
        ));
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    println!("UBS_DEV_SERVER_READY http://{}", listener.local_addr()?);

    let shutdown = async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
    };
    ubs_server::serve(listener, router, header_timeout, shutdown).await?;
    if ephemeral {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", database.display()));
        }
        let _ = std::fs::remove_dir_all(ubs_server::store::files_dir(&database));
        // Only if that left it empty: it may be a directory the caller named.
        let _ = std::fs::remove_dir(&dir);
    }
    Ok(())
}
