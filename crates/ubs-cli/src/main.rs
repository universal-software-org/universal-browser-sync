//! `ubs`: a development client for exercising a server by hand.
//!
//! The session file holds the device token and the *unlocked account key* in
//! plain text. It is a developer tool, not a way to use the service day to day.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

mod run;
mod session_file;
use session_file::{SessionFile, device};
use ubs_client::{Client, Session};
use ubs_proto::DeviceMeta;

#[derive(Parser)]
#[command(version, about = "Universal Browser Sync development client")]
struct Cli {
    /// Where the session (device token + unlocked account key) is stored.
    #[arg(long, env = "UBS_SESSION_FILE", default_value = "ubs-session.json")]
    session: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create an account and save the session.
    Signup {
        #[arg(long)]
        server: String,
        #[arg(long)]
        login: String,
    },
    /// Log in as a new device and save the session.
    Login {
        #[arg(long)]
        server: String,
        #[arg(long)]
        login: String,
    },
    /// Recover an account with its recovery key, setting a new passphrase.
    Recover {
        #[arg(long)]
        server: String,
        #[arg(long)]
        login: String,
    },
    /// Change the passphrase (UBS_PASSPHRASE is the current one, UBS_NEW_PASSPHRASE the new).
    ChangePassphrase {
        /// Sign out every other device.
        #[arg(long)]
        revoke_others: bool,
    },
    /// Show a pairing code for a new device, then approve it with the number it shows.
    PairOffer {
        /// The number the new device shows (otherwise it is read from stdin).
        #[arg(long)]
        sas: Option<String>,
        /// Revoke this device (an ID from `devices`) as the new one is added: the same browser, set up again.
        #[arg(long)]
        replace: Option<String>,
    },
    /// Add this machine as a new device by joining a code shown on a signed-in device.
    PairJoin {
        /// Needed for a bare code; a link carries its server.
        #[arg(long)]
        server: Option<String>,
        /// The pairing code or link.
        code: String,
    },
    /// List the account's devices.
    Devices,
    /// Revoke a device by ID.
    Revoke { id: String },
    /// List collections with their last-modified times.
    Collections,
    /// Encrypt and upload a record. The record ID is derived from `natural_id`
    /// unless `--raw-id` is given (e.g. tabs records, whose ID is the device ID).
    Put {
        collection: String,
        natural_id: String,
        data: String,
        #[arg(long)]
        raw_id: bool,
    },
    /// Print this device's ID.
    DeviceId,
    /// Send a tab to another device of the account.
    SendTab {
        device: String,
        url: String,
        #[arg(long, default_value = "")]
        title: String,
    },
    /// Send a file to another device of the account. It must accept files.
    SendFile {
        device: String,
        path: PathBuf,
        #[arg(long, default_value = "application/octet-stream")]
        mime: String,
    },
    /// Turn receiving files on or off for this device.
    ReceiveFiles {
        #[arg(action = clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Show (and with --ack, acknowledge) commands sent to this device. With
    /// --save-to, files sent to it are saved in that directory.
    Commands {
        #[arg(long)]
        ack: bool,
        #[arg(long)]
        save_to: Option<PathBuf>,
    },
    /// Download and decrypt all records in a collection.
    Get {
        collection: String,
        #[arg(long, default_value_t = 0)]
        since: i64,
    },
}

/// A secret from the environment, else one line from stdin: never a command-line argument, which would stay in the process list
/// and the shell's history. (Signup, login and recovery read `UBS_PASSPHRASE`; recovery also `UBS_RECOVERY_KEY`.)
fn secret(var: &str, what: &str) -> anyhow::Result<String> {
    if let Ok(value) = std::env::var(var)
        && !value.is_empty()
    {
        return Ok(value);
    }
    eprintln!("{what} (or set {var}):");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let line = line.trim_end_matches(['\r', '\n']);
    anyhow::ensure!(!line.is_empty(), "no {what} given");
    Ok(line.to_owned())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let file = &SessionFile(cli.session);
    match cli.command {
        Command::Signup { server, login } => {
            run::check_server_url(&server)?;
            let passphrase = secret("UBS_PASSPHRASE", "Passphrase")?;
            let (session, recovery) =
                Session::signup(Client::new(&server), &login, &passphrase, device()).await?;
            println!("Recovery key (store it somewhere safe, it is shown once):\n{recovery}");
            file.save(&server, &session)?;
        }
        Command::Login { server, login } => {
            run::check_server_url(&server)?;
            let passphrase = secret("UBS_PASSPHRASE", "Passphrase")?;
            let session =
                Session::login(Client::new(&server), &login, &passphrase, device()).await?;
            file.save(&server, &session)?;
        }
        Command::Recover { server, login } => {
            run::check_server_url(&server)?;
            let recovery_key = secret("UBS_RECOVERY_KEY", "Recovery key")?;
            let passphrase = secret("UBS_PASSPHRASE", "New passphrase")?;
            let session = Session::recover(
                Client::new(&server),
                &login,
                &recovery_key,
                &passphrase,
                device(),
            )
            .await?;
            println!("Recovered; the passphrase is now the one you gave.");
            file.save(&server, &session)?;
        }
        Command::ChangePassphrase { revoke_others } => {
            let current = secret("UBS_PASSPHRASE", "Current passphrase")?;
            let new = secret("UBS_NEW_PASSPHRASE", "New passphrase")?;
            file.load()?
                .change_passphrase(&current, &new, revoke_others)
                .await?;
            println!("Passphrase changed.");
        }
        Command::PairOffer { sas, replace } => run::pair_offer(file.load()?, sas, replace).await?,
        Command::PairJoin { server, code } => run::pair_join(file, server, &code).await?,
        Command::Devices => run::devices(file.load()?).await?,
        Command::DeviceId => println!("{}", file.load()?.device_id),
        Command::SendTab { device, url, title } => {
            let s = file.load()?;
            let title = if title.is_empty() { url.clone() } else { title };
            println!("{}", s.send_tab(&device, &url, &title, "ubs-cli").await?.id);
        }
        Command::SendFile { device, path, mime } => {
            run::send_file(file.load()?, &device, &path, &mime).await?
        }
        Command::ReceiveFiles { enabled } => {
            let s = file.load()?;
            let meta = DeviceMeta {
                files: enabled,
                ..self::device()
            };
            s.set_device_meta(&s.device_id, &meta).await?;
        }
        Command::Commands { ack, save_to } => run::commands(file.load()?, ack, save_to).await?,
        Command::Revoke { id } => file.load()?.client.revoke_device(&id).await?,
        Command::Collections => {
            for c in file.load()?.client.collections().await? {
                println!("{}\t{}", c.name, c.last_modified);
            }
        }
        Command::Put {
            collection,
            natural_id,
            data,
            raw_id,
        } => {
            let s = file.load()?;
            let id = if raw_id {
                natural_id
            } else {
                s.account_key
                    .collection_keys(&collection)
                    .record_id(&natural_id)
            };
            let result = s
                .push(&collection, &[(id.clone(), Some(data.into_bytes()))], None)
                .await?;
            println!("{id}\t{}", result.modified);
        }
        Command::Get { collection, since } => {
            let pulled = file.load()?.pull(&collection, since, None).await?;
            for r in pulled.records {
                let data = if r.deleted {
                    "<deleted>".into()
                } else {
                    String::from_utf8_lossy(&r.data).into_owned()
                };
                println!("{}\t{}\t{data}", r.id, r.modified);
            }
        }
    }
    Ok(())
}
