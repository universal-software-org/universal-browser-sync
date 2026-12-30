mod cli;

use std::time::Duration;

use clap::Parser;
use ubs_server::{admin, metrics_view};

use crate::cli::admin::{open_existing, run_admin, run_backup};
use crate::cli::args::{AdminCommand, Cli, Command};
use crate::cli::serve::{serve, serve_store};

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
