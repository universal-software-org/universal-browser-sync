use std::path::Path;

use anyhow::Context;
use ubs_server::store::{LimitChange, LimitsChange, backup};
use ubs_server::{Store, admin, maintenance};

use super::args::{
    AdminCommand, BackupCommand, parse_collections, parse_file_mib, parse_quota_mib,
    parse_retention_days,
};
use super::check_server_secret;

/// Opens the database for an admin command. Unlike a server, which creates
/// it, a command refuses one that doesn't exist: a mistyped path would
/// otherwise give an empty database, and `backup create` would back it up in
/// place of the real one's backups.
pub async fn open_existing(database: &Path) -> anyhow::Result<Store> {
    anyhow::ensure!(
        database.is_file(),
        "no database at {}: set UBS_DATABASE or --database to the server's",
        database.display()
    );
    Store::connect(database, 2).await
}

/// Opens the database only to back it up: listing needs none, and a restore
/// replaces it.
pub async fn run_backup(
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

pub async fn run_admin(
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
