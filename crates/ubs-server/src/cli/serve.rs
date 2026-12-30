use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tracing_subscriber::EnvFilter;
use ubs_server::config::{Limits, RateConfig, Registration};
use ubs_server::metrics::Metrics;
use ubs_server::store::{RemoteStore, backup};
use ubs_server::{AppState, Settings, Store, admin, admin_api, auth, maintenance, store_serve};

use super::args::{ServeArgs, SqliteServeArgs, StoreKind, StoreServeArgs};
use super::check_server_secret;

fn init_logging(json: bool) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,tower_http=info"));
    if json {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

/// Says at start when the disk is already too full for writes, or smaller than one account's quota.
fn warn_about_disk(store: &Store, quota_bytes: Option<u64>) {
    let Some(disk) = store.sqlite().and_then(|s| s.disk()) else {
        return;
    };
    let Some(free) = disk.free() else { return };
    let mib = |b: u64| b / (1024 * 1024);
    if free < disk.reserve() {
        tracing::warn!(
            free_mib = mib(free),
            min_free_mib = mib(disk.reserve()),
            "the disk has less free space than UBS_MIN_FREE_MIB: writes that add data are \
             refused until some is freed"
        );
    } else if let Some(quota) = quota_bytes.filter(|&q| q > free - disk.reserve()) {
        tracing::warn!(
            free_mib = mib(free),
            min_free_mib = mib(disk.reserve()),
            quota_mib = mib(quota),
            "UBS_QUOTA_MIB is more than the free disk: accounts can fill it before their quotas, \
             and then get 507 server_full; see \"Disk space\" in docs/self-hosting.md"
        );
    }
}

fn spawn_backup(store: Store, sqlite: &SqliteServeArgs, metrics: Arc<Metrics>) {
    let Some(dir) = sqlite.backup_dir.clone() else {
        return;
    };
    let every = Duration::from_secs(sqlite.backup_every_hours.max(1) * 3600);
    tracing::info!(
        dir = %dir.display(),
        hours = sqlite.backup_every_hours,
        keep = sqlite.backup_keep,
        "backing up"
    );
    backup::spawn(store, dir, every, sqlite.backup_keep, metrics);
}

pub async fn serve_store(args: StoreServeArgs) -> anyhow::Result<()> {
    init_logging(args.sqlite.log_json);
    anyhow::ensure!(
        args.store_token.len() >= auth::MIN_TOKEN_LEN,
        "UBS_STORE_TOKEN must be at least {} characters",
        auth::MIN_TOKEN_LEN
    );
    let store = Store::open_to_serve(
        &args.database,
        args.sqlite.db_readers,
        args.sqlite.min_free_mib * 1024 * 1024,
        args.account_defaults.limits()?,
    )
    .await?;
    warn_about_disk(&store, None);
    // Nothing serves metrics here.
    spawn_backup(store.clone(), &args.sqlite, Default::default());
    let listener = tokio::net::TcpListener::bind(args.bind).await?;
    tracing::info!(addr = %args.bind, "serving the store");
    axum::serve(listener, store_serve::store_app(store, &args.store_token))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

pub async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    init_logging(args.sqlite.log_json);
    check_server_secret(&args.server_secret)?;
    anyhow::ensure!(
        ubs_proto::cell::is_valid(&args.cell_id),
        "UBS_CELL_ID must be c1 to c{}, not {:?}",
        ubs_proto::cell::MAX,
        args.cell_id
    );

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
    if args.account_defaults.max_file_mib > args.account_defaults.quota_mib {
        tracing::warn!(
            max_file_mib = args.account_defaults.max_file_mib,
            quota_mib = args.account_defaults.quota_mib,
            "UBS_MAX_FILE_MIB is more than UBS_QUOTA_MIB: files waiting for their device count \
             against the quota, so the largest ones can't be sent unless an account's quota is raised"
        );
    }
    if args.registration == Registration::Open && args.file_mib_per_sec == 0 {
        tracing::warn!(
            quota_mib = args.account_defaults.quota_mib,
            max_file_mib = args.account_defaults.max_file_mib,
            "anyone who can reach this server can sign up, with limits meant for a private one: \
             set UBS_REGISTRATION=invite or closed, or see \"Running a hosted service\" in docs/self-hosting.md"
        );
    }

    let db = match args.store {
        StoreKind::Sqlite => {
            let store = Store::open_to_serve(
                &args.database,
                args.sqlite.db_readers,
                args.sqlite.min_free_mib * 1024 * 1024,
                args.account_defaults.limits()?,
            )
            .await?;
            warn_about_disk(
                &store,
                Some(args.account_defaults.quota_mib as u64 * 1024 * 1024),
            );
            store
        }
        StoreKind::Remote => {
            let url = args
                .store_url
                .as_deref()
                .context("UBS_STORE=remote needs UBS_STORE_URL")?;
            let token = args
                .store_token
                .as_deref()
                .context("UBS_STORE=remote needs UBS_STORE_TOKEN")?;
            anyhow::ensure!(
                args.sqlite.backup_dir.is_none(),
                "UBS_BACKUP_DIR needs UBS_STORE=sqlite: back up the storage service instead"
            );
            let store = Store::Remote(RemoteStore::new(url, token));
            tracing::info!(url, "using a remote store");
            store
        }
    };
    let settings = Settings {
        cell: args.cell_id,
        server_secret: args.server_secret.into_bytes(),
        registration: args.registration,
        limits: Limits {
            rates: RateConfig {
                auth_requests_per_minute: args.auth_rate_per_min,
                requests_per_minute: args.rate_per_min,
                file_chunk_requests_per_minute: args.file_chunks_per_min,
                file_mib_per_sec: args.file_mib_per_sec,
                login_failures_per_minute: args.login_failures_per_min,
                invite_failures_per_minute: args.invite_failures_per_min,
            },
            ..Limits::default()
        },
        trust_proxy: args.trust_proxy,
        metrics: args.metrics,
        invite_codes,
    };
    let state = AppState::new(db, settings);
    maintenance::spawn(state.clone(), Duration::from_secs(3600));
    spawn_backup(state.store.clone(), &args.sqlite, state.metrics.clone());

    if args.metrics {
        let addr = args.metrics_bind;
        let listener = tokio::net::TcpListener::bind(addr).await?;
        tracing::info!(%addr, "metrics listening");
        let app = ubs_server::metrics_app(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
    }
    if let Some(addr) = args.admin_bind {
        let token = args
            .admin_token
            .as_deref()
            .context("UBS_ADMIN_BIND needs UBS_ADMIN_TOKEN")?;
        anyhow::ensure!(
            token.len() >= auth::MIN_TOKEN_LEN,
            "UBS_ADMIN_TOKEN must be at least {} characters",
            auth::MIN_TOKEN_LEN
        );
        let listener = tokio::net::TcpListener::bind(addr).await?;
        tracing::info!(%addr, "admin API listening");
        let app = admin_api::admin_app(state.clone(), token);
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
