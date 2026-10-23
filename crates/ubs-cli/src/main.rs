//! `ubs`: a development client for exercising a server by hand.
//!
//! The session file holds the device token and the *unlocked account key* in
//! plain text. It is a developer tool, not a way to use the service day to day.

use std::path::PathBuf;

use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use ubs_client::{Client, NewDevicePairing, PairingProgress, Session};
use ubs_crypto::AccountKey;
use ubs_proto::{Browser, DeviceMeta};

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
        #[arg(long, env = "UBS_PASSPHRASE")]
        passphrase: String,
    },
    /// Log in as a new device and save the session.
    Login {
        #[arg(long)]
        server: String,
        #[arg(long)]
        login: String,
        #[arg(long, env = "UBS_PASSPHRASE")]
        passphrase: String,
    },
    /// Recover an account with its recovery key, setting a new passphrase (UBS_PASSPHRASE).
    Recover {
        #[arg(long)]
        server: String,
        #[arg(long)]
        login: String,
        #[arg(long, env = "UBS_RECOVERY_KEY", hide_env_values = true)]
        recovery_key: String,
        #[arg(long, env = "UBS_PASSPHRASE", hide_env_values = true)]
        passphrase: String,
    },
    /// Change the passphrase.
    ChangePassphrase {
        #[arg(long, env = "UBS_PASSPHRASE", hide_env_values = true)]
        current: String,
        #[arg(long, env = "UBS_NEW_PASSPHRASE", hide_env_values = true)]
        new: String,
        /// Sign out every other device.
        #[arg(long)]
        revoke_others: bool,
    },
    /// Add this machine as a new device by pairing with a signed-in device.
    PairNew {
        #[arg(long)]
        server: String,
    },
    /// Approve a pairing code shown on a new device.
    PairApprove {
        code: String,
        /// Skip the prompt to compare codes (for scripts and tests).
        #[arg(long)]
        yes: bool,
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
    /// Show (and with --ack, acknowledge) commands sent to this device.
    Commands {
        #[arg(long)]
        ack: bool,
    },
    /// Download and decrypt all records in a collection.
    Get {
        collection: String,
        #[arg(long, default_value_t = 0)]
        since: i64,
    },
}

#[derive(Serialize, Deserialize)]
struct SavedSession {
    server: String,
    device_id: String,
    device_token: String,
    account_key: String,
}

fn device() -> DeviceMeta {
    DeviceMeta {
        name: format!("ubs-cli on {}", std::env::consts::OS),
        browser: Browser::Other,
    }
}

fn save(path: &PathBuf, server: &str, s: &Session) -> anyhow::Result<()> {
    let saved = SavedSession {
        server: server.into(),
        device_id: s.device_id.clone(),
        device_token: s.device_token.clone(),
        account_key: STANDARD.encode(s.account_key.as_bytes()),
    };
    std::fs::write(path, serde_json::to_vec_pretty(&saved)?)?;
    eprintln!(
        "session saved to {} (contains the unlocked account key)",
        path.display()
    );
    Ok(())
}

fn load(path: &PathBuf) -> anyhow::Result<Session> {
    let saved: SavedSession =
        serde_json::from_slice(&std::fs::read(path).context("no session; run signup or login")?)?;
    Ok(Session {
        client: Client::new(&saved.server).with_token(&saved.device_token),
        device_id: saved.device_id,
        device_token: saved.device_token,
        account_key: AccountKey::from_slice(&STANDARD.decode(saved.account_key)?)?,
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Signup {
            server,
            login,
            passphrase,
        } => {
            let (session, recovery) =
                Session::signup(Client::new(&server), &login, &passphrase, device()).await?;
            println!("Recovery key (store it somewhere safe, it is shown once):\n{recovery}");
            save(&cli.session, &server, &session)?;
        }
        Command::Login {
            server,
            login,
            passphrase,
        } => {
            let session =
                Session::login(Client::new(&server), &login, &passphrase, device()).await?;
            save(&cli.session, &server, &session)?;
        }
        Command::Recover {
            server,
            login,
            recovery_key,
            passphrase,
        } => {
            let session = Session::recover(
                Client::new(&server),
                &login,
                &recovery_key,
                &passphrase,
                device(),
            )
            .await?;
            println!("Recovered; the passphrase is now the one you gave.");
            save(&cli.session, &server, &session)?;
        }
        Command::ChangePassphrase {
            current,
            new,
            revoke_others,
        } => {
            load(&cli.session)?
                .change_passphrase(&current, &new, revoke_others)
                .await?;
            println!("Passphrase changed.");
        }
        Command::PairNew { server } => {
            let mut pairing = NewDevicePairing::start(Client::new(&server), device()).await?;
            println!("Pairing code: {}", pairing.code);
            let mut shown = false;
            loop {
                match pairing.poll().await? {
                    PairingProgress::Waiting => {}
                    PairingProgress::Joined { sas } if !shown => {
                        println!("Confirm the other device shows: {sas}");
                        shown = true;
                    }
                    PairingProgress::Joined { .. } => {}
                    PairingProgress::Done(session, _) => {
                        println!("Paired.");
                        save(&cli.session, &server, &session)?;
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
        Command::PairApprove { code, yes } => {
            let session = load(&cli.session)?;
            let approval = session.join_pairing(&code).await?;
            let name = approval
                .new_device
                .as_ref()
                .map_or("Unnamed device", |d| d.name.as_str());
            println!("New device: {name}\nCode: {}", approval.sas());
            if !yes {
                eprint!("Does the new device show the same code? [y/N] ");
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                anyhow::ensure!(answer.trim().eq_ignore_ascii_case("y"), "pairing cancelled");
            }
            approval.approve().await?;
            println!("Approved.");
        }
        Command::Devices => {
            for d in load(&cli.session)?.devices().await? {
                let (browser, name) = d
                    .meta
                    .as_ref()
                    .map_or(("?".to_string(), "Unnamed device"), |m| {
                        (format!("{:?}", m.browser), m.name.as_str())
                    });
                println!(
                    "{}{}  {}  {}",
                    if d.current { "* " } else { "  " },
                    d.id,
                    browser,
                    name
                );
            }
        }
        Command::DeviceId => println!("{}", load(&cli.session)?.device_id),
        Command::SendTab { device, url, title } => {
            let s = load(&cli.session)?;
            let title = if title.is_empty() { url.clone() } else { title };
            println!("{}", s.send_tab(&device, &url, &title, "ubs-cli").await?.id);
        }
        Command::Commands { ack } => {
            let s = load(&cli.session)?;
            for (command, opened) in s.receive_commands().await? {
                match opened {
                    Ok(tab) => println!(
                        "{}\t{}\t{}\t{}",
                        command.id, tab.sender_name, tab.url, tab.title
                    ),
                    Err(e) => println!("{}\t<unreadable: {e}>", command.id),
                }
                if ack {
                    s.client.ack_command(&command.id).await?;
                }
            }
        }
        Command::Revoke { id } => load(&cli.session)?.client.revoke_device(&id).await?,
        Command::Collections => {
            for c in load(&cli.session)?.client.collections().await? {
                println!("{}\t{}", c.name, c.last_modified);
            }
        }
        Command::Put {
            collection,
            natural_id,
            data,
            raw_id,
        } => {
            let s = load(&cli.session)?;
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
            let pulled = load(&cli.session)?.pull(&collection, since, None).await?;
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
