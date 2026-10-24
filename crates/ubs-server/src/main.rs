use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use ubs_server::config::{Limits, Registration};
use ubs_server::{AppState, Settings, Store, admin, maintenance};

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
    /// Exit successfully if the server on this machine answers /healthz (it
    /// can reach its database). The container's HEALTHCHECK.
    Healthcheck {
        #[arg(long, env = "UBS_BIND", default_value = "0.0.0.0:8080")]
        bind: SocketAddr,
    },
    /// Operator commands against the database.
    Admin {
        /// Needed by every command except `generate-invite-code`.
        #[arg(long, env = "UBS_DATABASE_URL")]
        database_url: Option<String>,
        /// The server's UBS_SERVER_SECRET; `create-invite` keys its codes with it.
        #[arg(long, env = "UBS_SERVER_SECRET", hide_env_values = true)]
        server_secret: Option<String>,
        #[command(subcommand)]
        command: AdminCommand,
    },
}

#[derive(Subcommand)]
enum AdminCommand {
    /// Print a new code to put in UBS_INVITE_CODES (reusable; nothing is stored).
    /// Needs no database or secret.
    GenerateInviteCode,
    /// Create single-use invite codes (for UBS_REGISTRATION=invite). Needs
    /// UBS_SERVER_SECRET: codes are keyed with it and stop working if it changes.
    CreateInvite {
        #[arg(long, default_value_t = 1)]
        count: u32,
        #[arg(long, default_value_t = 30)]
        days: u32,
    },
    /// Set an account's storage quota in MiB, or `default`.
    SetQuota { login: String, mib: String },
    /// List accounts with device counts and storage use.
    ListAccounts,
    /// Delete an account and all of its data.
    DeleteAccount { login: String },
    /// Run the cleanup of expired data once.
    Purge,
    /// Tell devices the database was restored from a backup, so they upload
    /// what it lacks. Needed unless the dump left out the sync epoch (the
    /// compose backup job's dumps do).
    Restored,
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
    /// Reusable invite codes, comma-separated, accepted with UBS_REGISTRATION=invite
    /// besides single-use ones. At least 12 characters each.
    #[arg(
        long,
        env = "UBS_INVITE_CODES",
        value_delimiter = ',',
        hide_env_values = true
    )]
    invite_codes: Vec<String>,
    /// Default storage quota per account, in MiB.
    #[arg(long, env = "UBS_QUOTA_MIB", default_value_t = 100)]
    quota_mib: i64,
    /// Trust X-Forwarded-For for client IPs. Only behind a reverse proxy that sets it.
    #[arg(long, env = "UBS_TRUST_PROXY")]
    trust_proxy: bool,
    #[arg(long, env = "UBS_AUTH_RATE_PER_MIN", default_value_t = 30)]
    auth_rate_per_min: u32,
    #[arg(long, env = "UBS_RATE_PER_MIN", default_value_t = 1200)]
    rate_per_min: u32,
    /// Failed password checks per login per minute before it is locked for the rest of the minute.
    #[arg(long, env = "UBS_LOGIN_FAILURES_PER_MIN", default_value_t = 10)]
    login_failures_per_min: u32,
    /// Wrong invite codes per minute across the whole server, from any address.
    #[arg(long, env = "UBS_INVITE_FAILURES_PER_MIN", default_value_t = 60)]
    invite_failures_per_min: u32,
    /// Serve Prometheus metrics on this address (keep it private), e.g. 127.0.0.1:9100.
    #[arg(long, env = "UBS_METRICS_BIND")]
    metrics_bind: Option<SocketAddr>,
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
        Command::Healthcheck { bind } => ubs_server::serve::check_health(bind).await,
        Command::Admin {
            database_url,
            server_secret,
            command,
        } => {
            if let AdminCommand::GenerateInviteCode = command {
                println!("{}", admin::new_invite_code(admin::PERMANENT_CODE_LEN));
                return Ok(());
            }
            let url = database_url.context("set UBS_DATABASE_URL (or --database-url)")?;
            run_admin(&connect(&url, 2).await?, server_secret, command).await
        }
    }
}

async fn connect(url: &str, max_connections: u32) -> anyhow::Result<Store> {
    Store::connect(url, max_connections).await
}

async fn run_admin(
    db: &Store,
    server_secret: Option<String>,
    command: AdminCommand,
) -> anyhow::Result<()> {
    match command {
        AdminCommand::GenerateInviteCode => unreachable!("handled without a database"),
        AdminCommand::CreateInvite { count, days } => {
            let secret = server_secret.context(
                "set UBS_SERVER_SECRET to the server's own: invite codes are keyed with it",
            )?;
            check_server_secret(&secret)?;
            for code in admin::create_invites(db, secret.as_bytes(), count, days).await? {
                println!("{code}");
            }
        }
        AdminCommand::SetQuota { login, mib } => {
            let bytes = if mib == "default" {
                None
            } else {
                Some(mib.parse::<i64>()? * 1024 * 1024)
            };
            admin::set_quota(db, &login, bytes).await?;
        }
        AdminCommand::ListAccounts => {
            println!(
                "{:<40} {:>7} {:>12} {:>12}  created",
                "login", "devices", "used MiB", "quota MiB"
            );
            for a in admin::list_accounts(db).await? {
                let mib = |b: i64| format!("{:.1}", b as f64 / 1048576.0);
                let quota = a.quota_bytes.map_or_else(|| "default".into(), mib);
                println!(
                    "{:<40} {:>7} {:>12} {:>12}  {}",
                    a.login,
                    a.devices,
                    mib(a.used_bytes),
                    quota,
                    a.created
                );
            }
        }
        AdminCommand::DeleteAccount { login } => admin::delete_account(db, &login).await?,
        AdminCommand::Purge => println!("{:?}", maintenance::purge(db).await?),
        AdminCommand::Restored => admin::restored(db).await?,
    }
    Ok(())
}

async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,tower_http=info"));
    if args.log_json {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
    check_server_secret(&args.server_secret)?;

    let invite_codes = args
        .invite_codes
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .map(|c| admin::permanent_invite_hash(args.server_secret.as_bytes(), c))
        .collect::<anyhow::Result<Vec<_>>>()?;
    match (args.registration, invite_codes.is_empty()) {
        (Registration::Invite, true) => tracing::info!(
            "sign-up needs an invite: create single-use codes with `ubs-server admin create-invite`, \
             or set UBS_INVITE_CODES (see `ubs-server admin generate-invite-code`)"
        ),
        (Registration::Invite, false) => {
            tracing::info!(
                count = invite_codes.len(),
                "permanent invite codes accepted"
            )
        }
        (_, false) => tracing::warn!("UBS_INVITE_CODES is ignored unless UBS_REGISTRATION=invite"),
        (_, true) => {}
    }

    let db = connect(&args.database_url, args.db_max_connections).await?;
    let settings = Settings {
        server_secret: args.server_secret.into_bytes(),
        registration: args.registration,
        limits: Limits {
            default_quota_bytes: args.quota_mib * 1024 * 1024,
            auth_requests_per_minute: args.auth_rate_per_min,
            requests_per_minute: args.rate_per_min,
            login_failures_per_minute: args.login_failures_per_min,
            invite_failures_per_minute: args.invite_failures_per_min,
            ..Limits::default()
        },
        trust_proxy: args.trust_proxy,
        invite_codes,
    };
    let state = AppState::new(db, settings);
    maintenance::spawn(state.clone(), Duration::from_secs(3600));

    if let Some(addr) = args.metrics_bind {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        tracing::info!(%addr, "metrics listening");
        let app = ubs_server::metrics_app(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
    }

    let header_timeout = state.settings.limits.request_header_timeout;
    let (router, _) = ubs_server::app(state);
    let listener = tokio::net::TcpListener::bind(args.bind).await?;
    tracing::info!(addr = %args.bind, registration = ?args.registration, "listening");
    ubs_server::serve(listener, router, header_timeout, shutdown_signal()).await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl-C handler")
    };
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

fn check_server_secret(secret: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        secret.len() >= 32,
        "UBS_SERVER_SECRET must be at least 32 characters"
    );
    anyhow::ensure!(
        !secret.to_ascii_lowercase().contains("change-me"),
        "UBS_SERVER_SECRET is still the placeholder from .env.example; generate one with `openssl rand -base64 48`"
    );
    Ok(())
}
