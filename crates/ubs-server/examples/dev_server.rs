//! Local development server: embedded Postgres plus the real API, no Docker needed.
//!
//!     cargo run --release -p ubs-server --example dev_server
//!
//! Environment:
//! - `UBS_DEV_PORT` (default 8080; 0 picks a free port)
//! - `UBS_DEV_EPHEMERAL=1` throws the database away on exit; otherwise it
//!   persists in `target/dev-pg`.
//! - `UBS_DEV_DATA_DIR` keeps the database files there instead (the default
//!   for an ephemeral database is the system temp directory, often a small tmpfs).
//! - `UBS_DB_MAX_CONNECTIONS` (default 20, as in production)
//! - `UBS_DEV_METRICS_PORT` also serves `/metrics` on this port (0 picks one).
//! - `UBS_DEV_EXTRA_LISTENERS=N` serves the API on N more free ports, printed
//!   as `UBS_DEV_SERVER_ALSO <url>`. Load tests spread connections over them:
//!   each port has its own range of client ports, so one machine can open
//!   more connections than its ephemeral range allows.
//!
//! Prints `UBS_DEV_DATABASE_URL <url>`, `UBS_DEV_METRICS_URL <url>` (with a
//! metrics port) and finally `UBS_DEV_SERVER_READY <url>` once it accepts
//! requests; the extension's integration tests wait for that line.

use postgresql_embedded::{PostgreSQL, Settings as PgSettings};
use ubs_server::config::{Limits, Registration};
use ubs_server::{AppState, Settings, Store};

fn env<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .init();
    let port: u16 = env("UBS_DEV_PORT").unwrap_or(8080);
    let ephemeral = std::env::var("UBS_DEV_EPHEMERAL").is_ok_and(|v| v == "1");

    let mut settings = PgSettings::default();
    if !ephemeral {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/dev-pg");
        std::fs::create_dir_all(&dir)?;
        settings.data_dir = dir.join("data");
        settings.password_file = dir.join(".pgpass");
        settings.password = "ubs-dev".into();
        settings.port = 54329;
        settings.temporary = false;
    }
    if let Ok(dir) = std::env::var("UBS_DEV_DATA_DIR") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir)?;
        settings.data_dir = dir.join("data");
        settings.password_file = dir.join(".pgpass");
    }
    // Load tests hold many pools open (server, listener, seeding, sampling).
    settings
        .configuration
        .insert("max_connections".into(), "300".into());
    let mut pg = PostgreSQL::new(settings);
    pg.setup().await?;
    pg.start().await?;
    if !pg.database_exists("ubs").await? {
        pg.create_database("ubs").await?;
    }
    let database_url = pg.settings().url("ubs");
    let store = Store::connect(&database_url, env("UBS_DB_MAX_CONNECTIONS").unwrap_or(20)).await?;
    println!("UBS_DEV_DATABASE_URL {database_url}");

    let settings = Settings {
        server_secret: b"dev-only-secret-dev-only-secret-dev".to_vec(),
        registration: Registration::Open,
        // Tests sign up many accounts quickly from one address.
        limits: Limits {
            auth_requests_per_minute: 100_000,
            requests_per_minute: 1_000_000,
            // Load tests connect tens of thousands of browsers from one address.
            max_unauthenticated_push_per_address: 1_000_000,
            ..Limits::default()
        },
        trust_proxy: false,
        invite_codes: vec![],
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
    pg.stop().await?;
    Ok(())
}
