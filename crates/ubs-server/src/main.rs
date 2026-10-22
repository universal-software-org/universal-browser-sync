use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, Subcommand};
use sqlx::postgres::PgPoolOptions;
use tracing_subscriber::EnvFilter;
use ubs_server::config::{Limits, Registration};
use ubs_server::{AppState, MIGRATOR, Settings};

#[derive(Parser)]
#[command(version, about = "Universal Browser Sync server")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run migrations and serve the API.
    Serve(ServeArgs),
    /// Print the OpenAPI document as JSON.
    Openapi,
}

#[derive(clap::Args)]
struct ServeArgs {
    #[arg(long, env = "UBS_DATABASE_URL")]
    database_url: String,
    #[arg(long, env = "UBS_BIND", default_value = "0.0.0.0:8080")]
    bind: SocketAddr,
    /// At least 32 characters; keys the fake salts returned for unknown logins.
    /// Keep it stable across restarts, or account existence becomes detectable.
    #[arg(long, env = "UBS_SERVER_SECRET", hide_env_values = true)]
    server_secret: String,
    #[arg(long, env = "UBS_REGISTRATION", value_enum, default_value = "open")]
    registration: Registration,
    #[arg(long, env = "UBS_DB_MAX_CONNECTIONS", default_value_t = 20)]
    db_max_connections: u32,
    /// Log as JSON lines (for log aggregators).
    #[arg(long, env = "UBS_LOG_JSON")]
    log_json: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Openapi => {
            println!("{}", ubs_server::openapi().to_pretty_json()?);
            Ok(())
        }
        Command::Serve(args) => serve(args).await,
    }
}

async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,tower_http=info"));
    if args.log_json {
        tracing_subscriber::fmt().with_env_filter(filter).json().init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
    anyhow::ensure!(args.server_secret.len() >= 32, "UBS_SERVER_SECRET must be at least 32 characters");

    let db = PgPoolOptions::new()
        .max_connections(args.db_max_connections)
        .acquire_timeout(Duration::from_secs(10))
        .connect(&args.database_url)
        .await
        .context("connecting to Postgres")?;
    MIGRATOR.run(&db).await.context("running migrations")?;

    let settings = Settings {
        server_secret: args.server_secret.into_bytes(),
        registration: args.registration,
        limits: Limits::default(),
    };
    let (router, _) = ubs_server::app(AppState { db, settings: Arc::new(settings) });
    let listener = tokio::net::TcpListener::bind(args.bind).await?;
    tracing::info!(addr = %args.bind, "listening");
    axum::serve(listener, router).with_graceful_shutdown(shutdown_signal()).await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async { tokio::signal::ctrl_c().await.expect("install Ctrl-C handler") };
    #[cfg(unix)]
    let term = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    tracing::info!("shutting down");
}
