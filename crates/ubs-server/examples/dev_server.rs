//! Local development server: embedded Postgres plus the real API, no Docker needed.
//!
//!     cargo run --release -p ubs-server --example dev_server
//!
//! Environment:
//! - `UBS_DEV_PORT` (default 8080; 0 picks a free port)
//! - `UBS_DEV_EPHEMERAL=1` throws the database away on exit; otherwise it
//!   persists in `target/dev-pg`.
//!
//! Prints `UBS_DEV_SERVER_READY <url>` once it accepts requests; the
//! extension's integration tests wait for that line.

use postgresql_embedded::{PostgreSQL, Settings as PgSettings};
use ubs_server::config::{Limits, Registration};
use ubs_server::{AppState, MIGRATOR, Settings, Store};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .init();
    let port: u16 = std::env::var("UBS_DEV_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);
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
    let mut pg = PostgreSQL::new(settings);
    pg.setup().await?;
    pg.start().await?;
    if !pg.database_exists("ubs").await? {
        pg.create_database("ubs").await?;
    }
    let db = sqlx::PgPool::connect(&pg.settings().url("ubs")).await?;
    MIGRATOR.run(&db).await?;

    let settings = Settings {
        server_secret: b"dev-only-secret-dev-only-secret-dev".to_vec(),
        registration: Registration::Open,
        // Tests sign up many accounts quickly from one address.
        limits: Limits {
            auth_requests_per_minute: 100_000,
            requests_per_minute: 1_000_000,
            ..Limits::default()
        },
        trust_proxy: false,
    };
    let (router, _) = ubs_server::app(AppState::new(Store::new(db), settings));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    println!("UBS_DEV_SERVER_READY http://{}", listener.local_addr()?);

    let shutdown = async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
    };
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await?;
    pg.stop().await?;
    Ok(())
}
