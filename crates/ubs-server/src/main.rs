use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use ubs_server::config::{Limits, RateConfig, Registration};
use ubs_server::store::{DefaultLimits, LimitChange, LimitsChange, RemoteStore, backup};
use ubs_server::{
    AppState, Settings, Store, admin, admin_api, auth, maintenance, metrics_view, store_serve,
};

#[derive(Parser)]
#[command(version, about = "Universal Browser Sync server")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Open (or create) the database, run migrations and serve the API.
    Serve(Box<ServeArgs>),
    /// Serve the database to sync servers with UBS_STORE=remote, so several
    /// can share it. Keep it private.
    StoreServe(StoreServeArgs),
    /// Print the OpenAPI document as JSON.
    Openapi,
    /// Exit successfully if the server on this machine answers /healthz (it
    /// can read its database). The container's HEALTHCHECK.
    Healthcheck {
        #[arg(long, env = "UBS_BIND", default_value = "0.0.0.0:8080")]
        bind: SocketAddr,
    },
    /// Operator commands against the database.
    Admin {
        #[arg(long, env = "UBS_DATABASE", default_value = DEFAULT_DATABASE)]
        database: PathBuf,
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
    /// Change an account's limits. Each takes a value, or `default` for the
    /// server's (UBS_QUOTA_MIB, UBS_DENY_COLLECTIONS, UBS_RETENTION_DAYS, UBS_MAX_FILE_MIB).
    SetLimits {
        login: String,
        /// Storage quota in MiB.
        #[arg(long)]
        quota_mib: Option<String>,
        /// Collections the account may not grow, comma-separated; "" for none.
        #[arg(long)]
        deny: Option<String>,
        /// The longest a record may be kept, in days.
        #[arg(long)]
        retention_days: Option<String>,
        /// The largest file a device may send, in MiB (at most 2048); 0 turns files off.
        #[arg(long)]
        max_file_mib: Option<String>,
    },
    /// List accounts with device counts and storage use.
    ListAccounts,
    /// Delete an account and all of its data.
    DeleteAccount { login: String },
    /// Run the cleanup of expired data once.
    Purge,
    /// Tell devices the database was restored from a backup, so they upload
    /// what it lacks. Not needed for the server's own backups, which are
    /// marked as backups; needed for any other copy.
    Restored {
        /// Only this account, after restoring it alone (an export of it, say).
        #[arg(long)]
        account: Option<String>,
    },
    /// Stop writes to an account while it is copied to another server.
    FreezeAccount { login: String },
    /// Let writes to an account through again.
    UnfreezeAccount { login: String },
    /// Write everything an account holds to a file (CBOR), to import elsewhere.
    /// Freeze the account first, or it may change after the copy.
    ExportAccount {
        login: String,
        #[arg(long)]
        out: PathBuf,
    },
    /// Add an account from `export-account`. It arrives frozen: unfreeze it
    /// once its devices come here.
    ImportAccount { file: PathBuf },
    /// After importing a frozen account elsewhere, delete it here and send its
    /// devices to `cell`, the other server's UBS_CELL_ID.
    MarkMoved {
        login: String,
        #[arg(long)]
        cell: String,
    },
    /// Show a running server's metrics (UBS_METRICS) live, refreshing until Ctrl-C.
    /// Needs no database or secret.
    Metrics {
        /// The server's /metrics, at UBS_METRICS_BIND.
        #[arg(
            long,
            env = "UBS_METRICS_URL",
            default_value = "http://127.0.0.1:9100/metrics"
        )]
        url: String,
        /// Seconds between refreshes.
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..))]
        every: u64,
        /// Print one snapshot and exit (also what happens when not on a terminal).
        #[arg(long)]
        once: bool,
    },
    /// Take, list and restore backups of the database.
    Backup {
        /// Where the backups are (UBS_BACKUP_DIR, as the server uses).
        #[arg(long, env = "UBS_BACKUP_DIR", global = true)]
        dir: Option<PathBuf>,
        #[command(subcommand)]
        command: BackupCommand,
    },
}

#[derive(Subcommand)]
enum BackupCommand {
    /// Take a backup now, as the server does every UBS_BACKUP_EVERY_HOURS.
    Create {
        /// Backups to keep in the directory, this one included.
        #[arg(long, env = "UBS_BACKUP_KEEP", default_value_t = 14)]
        keep: usize,
    },
    /// List the backups, newest first.
    List,
    /// Replace the database with a backup. Stop the server first: this
    /// refuses while one runs. The replaced database is kept beside it, and
    /// every account starts a new sync epoch, so devices upload what the
    /// backup lacks.
    Restore {
        /// `latest`, a name from `list`, or the path of any copy of the database.
        backup: String,
    },
}

/// Where the image keeps its database (its `/data` volume).
const DEFAULT_DATABASE: &str = "/data/ubs.db";

/// Where a server keeps accounts.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum StoreKind {
    /// The SQLite database at UBS_DATABASE.
    Sqlite,
    /// A storage service at UBS_STORE_URL (`ubs-server store-serve`, or
    /// another implementation of the storage protocol).
    Remote,
}

/// What accounts without limits of their own get. The store applies them, so the process that holds the database takes these:
/// `serve` with the SQLite store, or `store-serve`.
#[derive(clap::Args)]
struct AccountDefaultArgs {
    /// Default storage quota per account, in MiB.
    #[arg(long, env = "UBS_QUOTA_MIB", default_value = "2048", value_parser = parse_quota_mib)]
    quota_mib: i64,
    /// Collections accounts may not grow unless set per account, comma-separated.
    #[arg(long, env = "UBS_DENY_COLLECTIONS", value_delimiter = ',')]
    deny_collections: Vec<String>,
    /// The longest a record is kept unless set per account, in days.
    #[arg(long, env = "UBS_RETENTION_DAYS", default_value = "90", value_parser = parse_retention_days)]
    retention_days: u32,
    /// The largest file a device may send unless set per account, in MiB (at most 2048).
    /// 0 turns sending files off. Files waiting for their device count against the quota.
    #[arg(long, env = "UBS_MAX_FILE_MIB", default_value = "1024", value_parser = parse_file_mib)]
    max_file_mib: i64,
}

impl AccountDefaultArgs {
    fn limits(&self) -> anyhow::Result<DefaultLimits> {
        Ok(DefaultLimits {
            quota_bytes: self.quota_mib * 1024 * 1024,
            denied_collections: parse_collections(&self.deny_collections.join(","))?,
            retention_days: self.retention_days,
            max_file_bytes: self.max_file_mib * 1024 * 1024,
        })
    }
}

#[derive(clap::Args)]
struct StoreServeArgs {
    #[command(flatten)]
    account_defaults: AccountDefaultArgs,
    #[arg(long, env = "UBS_DATABASE", default_value = DEFAULT_DATABASE)]
    database: PathBuf,
    #[arg(long, env = "UBS_STORE_BIND", default_value = "127.0.0.1:8090")]
    bind: SocketAddr,
    /// At least 32 characters; what servers send as UBS_STORE_TOKEN.
    #[arg(long, env = "UBS_STORE_TOKEN", hide_env_values = true)]
    store_token: String,
    #[arg(long, env = "UBS_DB_READERS", default_value_t = 8)]
    db_readers: u32,
    /// Free disk to keep, in MiB: writes that add data are refused (507 server_full)
    /// rather than leave less. 0 holds nothing back.
    #[arg(long, env = "UBS_MIN_FREE_MIB", default_value_t = 1024)]
    min_free_mib: u64,
    /// Back up the database into this directory (see `admin backup create`). Unset: no backups.
    #[arg(long, env = "UBS_BACKUP_DIR")]
    backup_dir: Option<PathBuf>,
    #[arg(long, env = "UBS_BACKUP_EVERY_HOURS", default_value_t = 24)]
    backup_every_hours: u64,
    #[arg(long, env = "UBS_BACKUP_KEEP", default_value_t = 14)]
    backup_keep: usize,
    #[arg(long, env = "UBS_LOG_JSON")]
    log_json: bool,
}

#[derive(clap::Args)]
struct ServeArgs {
    /// Where accounts are kept.
    #[arg(long, env = "UBS_STORE", value_enum, default_value = "sqlite")]
    store: StoreKind,
    /// The SQLite database file, with UBS_STORE=sqlite. Created, with its
    /// directory's write-ahead log beside it, if it doesn't exist.
    #[arg(long, env = "UBS_DATABASE", default_value = DEFAULT_DATABASE)]
    database: PathBuf,
    /// The storage service, with UBS_STORE=remote, e.g. http://store:8090.
    #[arg(long, env = "UBS_STORE_URL")]
    store_url: Option<String>,
    /// The storage service's token, with UBS_STORE=remote.
    #[arg(long, env = "UBS_STORE_TOKEN", hide_env_values = true)]
    store_token: Option<String>,
    #[arg(long, env = "UBS_BIND", default_value = "0.0.0.0:8080")]
    bind: SocketAddr,
    /// At least 32 characters; keys the fake salts returned for unknown logins.
    /// Keep it stable across restarts, or account existence becomes detectable.
    #[arg(long, env = "UBS_SERVER_SECRET", hide_env_values = true)]
    server_secret: String,
    #[arg(long, env = "UBS_REGISTRATION", value_enum, default_value = "open")]
    registration: Registration,
    /// Which cell this server is, `c1` to `c1023`. Only matters with several
    /// servers behind a router; every token it makes starts with it.
    #[arg(long, env = "UBS_CELL_ID", default_value = ubs_proto::cell::DEFAULT)]
    cell_id: String,
    /// Reusable invite codes, comma-separated, accepted with UBS_REGISTRATION=invite
    /// besides single-use ones. At least 12 characters each.
    #[arg(
        long,
        env = "UBS_INVITE_CODES",
        value_delimiter = ',',
        hide_env_values = true
    )]
    invite_codes: Vec<String>,
    #[command(flatten)]
    account_defaults: AccountDefaultArgs,
    /// Trust X-Forwarded-For for client IPs. Only behind a reverse proxy that sets it.
    #[arg(long, env = "UBS_TRUST_PROXY")]
    trust_proxy: bool,
    #[arg(long, env = "UBS_AUTH_RATE_PER_MIN", default_value_t = 30)]
    auth_rate_per_min: u32,
    #[arg(long, env = "UBS_RATE_PER_MIN", default_value_t = 1200)]
    rate_per_min: u32,
    /// File chunks (1 MiB each) per minute per client IP, counted apart from UBS_RATE_PER_MIN.
    #[arg(long, env = "UBS_FILE_CHUNKS_PER_MIN", default_value_t = 12_000)]
    file_chunks_per_min: u32,
    /// MiB of files per second one account may upload, after a first 32; faster uploads
    /// are slowed down. 0 doesn't pace them.
    #[arg(long, env = "UBS_FILE_MIB_PER_SEC", default_value_t = 0)]
    file_mib_per_sec: u32,
    /// Failed password checks per login per minute, across servers sharing a store, before it is locked for the rest of the minute.
    #[arg(long, env = "UBS_LOGIN_FAILURES_PER_MIN", default_value_t = 10)]
    login_failures_per_min: u32,
    /// Wrong invite codes per minute across servers sharing a store, from any address.
    #[arg(long, env = "UBS_INVITE_FAILURES_PER_MIN", default_value_t = 60)]
    invite_failures_per_min: u32,
    /// Count requests and serve Prometheus metrics on UBS_METRICS_BIND.
    #[arg(long, env = "UBS_METRICS")]
    metrics: bool,
    /// Where to serve metrics, with UBS_METRICS (keep it private).
    #[arg(long, env = "UBS_METRICS_BIND", default_value = "127.0.0.1:9100")]
    metrics_bind: SocketAddr,
    /// Serve the admin API, for moving accounts between cells, on this address
    /// (keep it private). Needs UBS_ADMIN_TOKEN.
    #[arg(long, env = "UBS_ADMIN_BIND")]
    admin_bind: Option<SocketAddr>,
    /// At least 32 characters; the admin API's bearer token.
    #[arg(long, env = "UBS_ADMIN_TOKEN", hide_env_values = true)]
    admin_token: Option<String>,
    /// Connections reading the database at once. Writes go through one more.
    #[arg(long, env = "UBS_DB_READERS", default_value_t = 8)]
    db_readers: u32,
    /// Free disk to keep, in MiB: writes that add data are refused (507 server_full)
    /// rather than leave less. 0 holds nothing back.
    #[arg(long, env = "UBS_MIN_FREE_MIB", default_value_t = 1024)]
    min_free_mib: u64,
    /// Back up the database into this directory (see `admin backup create`). Unset: no backups.
    #[arg(long, env = "UBS_BACKUP_DIR")]
    backup_dir: Option<PathBuf>,
    #[arg(long, env = "UBS_BACKUP_EVERY_HOURS", default_value_t = 24)]
    backup_every_hours: u64,
    /// Backups to keep; older ones are deleted.
    #[arg(long, env = "UBS_BACKUP_KEEP", default_value_t = 14)]
    backup_keep: usize,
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
        Command::Serve(args) => serve(*args).await,
        Command::StoreServe(args) => serve_store(args).await,
        Command::Healthcheck { bind } => ubs_server::serve::check_health(bind).await,
        Command::Admin {
            database,
            server_secret,
            command,
        } => match command {
            AdminCommand::GenerateInviteCode => {
                println!("{}", admin::new_invite_code(admin::PERMANENT_CODE_LEN));
                Ok(())
            }
            AdminCommand::Metrics { url, every, once } => {
                metrics_view::watch(&url, Duration::from_secs(every), once).await
            }
            AdminCommand::Backup { dir, command } => {
                run_backup(&database, dir.as_deref(), command).await
            }
            command => run_admin(&open_existing(&database).await?, server_secret, command).await,
        },
    }
}

/// Opens the database for an admin command. Unlike a server, which creates
/// it, a command refuses one that doesn't exist: a mistyped path would
/// otherwise give an empty database, and `backup create` would back it up in
/// place of the real one's backups.
async fn open_existing(database: &Path) -> anyhow::Result<Store> {
    anyhow::ensure!(
        database.is_file(),
        "no database at {}: set UBS_DATABASE or --database to the server's",
        database.display()
    );
    Store::connect(database, 2).await
}

/// Opens the database only to back it up: listing needs none, and a restore
/// replaces it.
async fn run_backup(
    database: &Path,
    dir: Option<&Path>,
    command: BackupCommand,
) -> anyhow::Result<()> {
    let need_dir = || dir.context("set UBS_BACKUP_DIR or --dir");
    match command {
        BackupCommand::Create { keep } => {
            let db = open_existing(database).await?;
            println!("{}", backup::run(&db, need_dir()?, keep).await?.display());
        }
        BackupCommand::List => {
            let dir = need_dir()?;
            let backups =
                backup::list(dir).with_context(|| format!("reading {}", dir.display()))?;
            println!("{:<26} {:<23} {:>10} {:>6}", "name", "taken", "MiB", "age");
            for path in backups.iter().rev() {
                let meta = std::fs::metadata(path)?;
                let age = meta.modified()?.elapsed().unwrap_or_default().as_secs();
                println!(
                    "{:<26} {:<23} {:>10.1} {:>6}",
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    backup::taken_at(path).unwrap_or_default(),
                    meta.len() as f64 / 1048576.0,
                    match age {
                        ..3600 => format!("{}m", age / 60),
                        3600..86_400 => format!("{}h", age / 3600),
                        _ => format!("{}d", age / 86_400),
                    }
                );
            }
        }
        BackupCommand::Restore { backup: which } => {
            let source = backup::resolve(dir, &which)?;
            let restored = ubs_server::store::restore::restore(database, &source).await?;
            println!("restored {} to {}", source.display(), database.display());
            if let Some(previous) = restored.previous {
                println!(
                    "the database it replaced is now {}: delete it once the server works",
                    previous.display()
                );
            }
        }
    }
    Ok(())
}

/// A limit given on the command line: absent keeps it, `default` resets it.
fn limit_change<T>(
    arg: Option<String>,
    parse: impl Fn(&str) -> anyhow::Result<T>,
) -> anyhow::Result<LimitChange<T>> {
    Ok(match arg.as_deref().map(str::trim) {
        None => LimitChange::Keep,
        Some("default") => LimitChange::Default,
        Some(value) => LimitChange::Set(parse(value)?),
    })
}

/// A storage quota in MiB: not negative, and small enough to count in bytes.
fn parse_quota_mib(s: &str) -> Result<i64, String> {
    let mib: i64 = s.trim().parse().map_err(|e| format!("{e}"))?;
    let ceiling = i64::MAX / (1024 * 1024);
    if !(0..=ceiling).contains(&mib) {
        return Err(format!("must be 0 to {ceiling} MiB"));
    }
    Ok(mib)
}

/// How long records are kept, in days: at least one, or they would expire as
/// they arrive.
fn parse_retention_days(s: &str) -> Result<u32, String> {
    match s.trim().parse::<u32>().map_err(|e| format!("{e}"))? {
        0 => Err("must be at least 1 day".into()),
        days => Ok(days),
    }
}

/// A file size limit in MiB: 0 (no files) up to the ceiling.
fn parse_file_mib(s: &str) -> Result<i64, String> {
    let mib: i64 = s.trim().parse().map_err(|e| format!("{e}"))?;
    let ceiling = ubs_server::store::rules::MAX_FILE_BYTES_CEILING / (1024 * 1024);
    if !(0..=ceiling).contains(&mib) {
        return Err(format!("must be 0 to {ceiling} MiB"));
    }
    Ok(mib)
}

/// Comma-separated collection names to deny; empty for none.
fn parse_collections(list: &str) -> anyhow::Result<Vec<String>> {
    list.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| {
            ubs_server::routes::validate_deniable(name)
                .map(|()| name.to_owned())
                .map_err(|e| anyhow::anyhow!("{e}"))
        })
        .collect()
}

async fn run_admin(
    db: &Store,
    server_secret: Option<String>,
    command: AdminCommand,
) -> anyhow::Result<()> {
    match command {
        AdminCommand::GenerateInviteCode | AdminCommand::Metrics { .. } => {
            unreachable!("handled without a database")
        }
        AdminCommand::CreateInvite { count, days } => {
            let secret = server_secret.context(
                "set UBS_SERVER_SECRET to the server's own: invite codes are keyed with it",
            )?;
            check_server_secret(&secret)?;
            for code in admin::create_invites(db, secret.as_bytes(), count, days).await? {
                println!("{code}");
            }
        }
        AdminCommand::SetLimits {
            login,
            quota_mib,
            deny,
            retention_days,
            max_file_mib,
        } => {
            let change = LimitsChange {
                quota_bytes: limit_change(quota_mib, |s| {
                    Ok(parse_quota_mib(s).map_err(anyhow::Error::msg)? * 1024 * 1024)
                })?,
                denied_collections: limit_change(deny, parse_collections)?,
                retention_days: limit_change(retention_days, |s| {
                    parse_retention_days(s).map_err(anyhow::Error::msg)
                })?,
                max_file_bytes: limit_change(max_file_mib, |s| {
                    Ok(parse_file_mib(s).map_err(anyhow::Error::msg)? * 1024 * 1024)
                })?,
            };
            anyhow::ensure!(
                !(matches!(change.quota_bytes, LimitChange::Keep)
                    && matches!(change.denied_collections, LimitChange::Keep)
                    && matches!(change.retention_days, LimitChange::Keep)
                    && matches!(change.max_file_bytes, LimitChange::Keep)),
                "nothing to change: give --quota-mib, --deny, --retention-days or --max-file-mib"
            );
            admin::set_limits(db, &login, &change).await?;
        }
        AdminCommand::ListAccounts => {
            println!(
                "{:<40} {:>7} {:>12} {:>12} {:>16} {:>9} {:>12}  created",
                "login", "devices", "used MiB", "quota MiB", "denied", "retention", "max file MiB"
            );
            for a in admin::list_accounts(db).await? {
                let mib = |b: i64| format!("{:.1}", b as f64 / 1048576.0);
                let or_default = |v: Option<String>| v.unwrap_or_else(|| "default".into());
                println!(
                    "{:<40} {:>7} {:>12} {:>12} {:>16} {:>9} {:>12}  {}",
                    a.login,
                    a.devices,
                    mib(a.used_bytes),
                    or_default(a.limits.quota_bytes.map(mib)),
                    or_default(a.limits.denied_collections.map(|d| d.join(","))),
                    or_default(a.limits.retention_days.map(|d| d.to_string())),
                    or_default(a.limits.max_file_bytes.map(mib)),
                    a.created
                );
            }
        }
        AdminCommand::DeleteAccount { login } => admin::delete_account(db, &login).await?,
        AdminCommand::Purge => println!("{:?}", maintenance::purge(db).await?),
        AdminCommand::Restored { account } => admin::restored(db, account.as_deref()).await?,
        AdminCommand::FreezeAccount { login } => admin::set_frozen(db, &login, true).await?,
        AdminCommand::UnfreezeAccount { login } => admin::set_frozen(db, &login, false).await?,
        AdminCommand::ExportAccount { login, out } => {
            admin::export_account(db, &login, &out).await?
        }
        AdminCommand::ImportAccount { file } => admin::import_account(db, &file).await?,
        AdminCommand::MarkMoved { login, cell } => admin::mark_moved(db, &login, &cell).await?,
        AdminCommand::Backup { .. } => unreachable!("handled by run_backup"),
    }
    Ok(())
}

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

async fn serve_store(args: StoreServeArgs) -> anyhow::Result<()> {
    init_logging(args.log_json);
    anyhow::ensure!(
        args.store_token.len() >= auth::MIN_TOKEN_LEN,
        "UBS_STORE_TOKEN must be at least {} characters",
        auth::MIN_TOKEN_LEN
    );
    let store = Store::open_to_serve(
        &args.database,
        args.db_readers,
        args.min_free_mib * 1024 * 1024,
        args.account_defaults.limits()?,
    )
    .await?;
    warn_about_disk(&store, None);
    if let Some(dir) = args.backup_dir {
        let every = Duration::from_secs(args.backup_every_hours.max(1) * 3600);
        tracing::info!(dir = %dir.display(), hours = args.backup_every_hours, keep = args.backup_keep, "backing up");
        // Nothing serves metrics here.
        backup::spawn(
            store.clone(),
            dir,
            every,
            args.backup_keep,
            Default::default(),
        );
    }
    let listener = tokio::net::TcpListener::bind(args.bind).await?;
    tracing::info!(addr = %args.bind, "serving the store");
    axum::serve(listener, store_serve::store_app(store, &args.store_token))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    init_logging(args.log_json);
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
                args.db_readers,
                args.min_free_mib * 1024 * 1024,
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
                args.backup_dir.is_none(),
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
    if let Some(dir) = args.backup_dir {
        let every = Duration::from_secs(args.backup_every_hours.max(1) * 3600);
        tracing::info!(dir = %dir.display(), hours = args.backup_every_hours, keep = args.backup_keep, "backing up");
        backup::spawn(
            state.store.clone(),
            dir,
            every,
            args.backup_keep,
            state.metrics.clone(),
        );
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_are_checked() {
        assert_eq!(parse_quota_mib(" 500 "), Ok(500));
        assert_eq!(parse_quota_mib("0"), Ok(0));
        assert!(parse_quota_mib("-5").is_err());
        // Would overflow once counted in bytes.
        assert!(parse_quota_mib(&(i64::MAX / 1024).to_string()).is_err());
        assert_eq!(parse_retention_days("365"), Ok(365));
        assert!(parse_retention_days("0").is_err());
        assert!(parse_retention_days("-1").is_err());
    }
}
