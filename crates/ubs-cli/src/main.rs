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
use ubs_client::{Client, DeviceCommand, JoinedPairing, Session, parse_pairing_link};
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
        #[arg(long, env = "UBS_PASSPHRASE", hide_env_values = true)]
        passphrase: String,
    },
    /// Log in as a new device and save the session.
    Login {
        #[arg(long)]
        server: String,
        #[arg(long)]
        login: String,
        #[arg(long, env = "UBS_PASSPHRASE", hide_env_values = true)]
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
    /// Show a pairing code for a new device, then approve it with the number it shows.
    PairOffer {
        /// The number the new device shows (otherwise it is read from stdin).
        #[arg(long)]
        sas: Option<String>,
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

#[derive(Serialize, Deserialize)]
struct SavedSession {
    server: String,
    login: String,
    device_id: String,
    device_token: String,
    account_key: String,
}

fn device() -> DeviceMeta {
    DeviceMeta {
        name: format!("ubs-cli on {}", std::env::consts::OS),
        browser: Browser::Other,
        files: false,
    }
}

fn save(path: &PathBuf, server: &str, s: &Session) -> anyhow::Result<()> {
    let saved = SavedSession {
        server: server.into(),
        login: s.login.clone(),
        device_id: s.device_id.clone(),
        device_token: s.device_token.clone(),
        account_key: STANDARD.encode(s.account_key.as_bytes()),
    };
    write_private(path, &serde_json::to_vec_pretty(&saved)?)?;
    eprintln!(
        "session saved to {} (contains the unlocked account key)",
        path.display()
    );
    Ok(())
}

/// Writes a file only its owner can read: it holds the unlocked account key.
fn write_private(path: &PathBuf, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        options.mode(0o600);
        // The mode applies only when the file is created; an existing one, made
        // some other way, may be readable by others.
        if path.exists() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    options.open(path)?.write_all(bytes)?;
    Ok(())
}

fn load(path: &PathBuf) -> anyhow::Result<Session> {
    let saved: SavedSession =
        serde_json::from_slice(&std::fs::read(path).context("no session; run signup or login")?)?;
    Ok(Session {
        client: Client::new(&saved.server).with_token(&saved.device_token),
        login: saved.login,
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
        Command::PairOffer { sas } => {
            let session = load(&cli.session)?;
            let mut offer = session.offer_pairing(device()).await?;
            println!(
                "Pairing link: {}\nPairing code: {}",
                offer.link(),
                offer.code
            );
            while !offer.poll().await? {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            let name = offer
                .new_device
                .as_ref()
                .map_or("Unnamed device", |d| d.name.as_str());
            println!("{name} wants to join.");
            let typed = match sas {
                Some(sas) => sas,
                None => {
                    eprint!("Enter the number it shows: ");
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line
                }
            };
            if !offer.check_sas(&typed) {
                offer.cancel().await?;
                anyhow::bail!("wrong number; pairing cancelled");
            }
            offer.approve().await?;
            println!("Approved.");
        }
        Command::PairJoin { server, code } => {
            let (linked, code) = parse_pairing_link(&code);
            let server = server
                .as_deref()
                .or(linked)
                .context("give --server or the pairing link")?
                .to_owned();
            let mut pairing = JoinedPairing::join(Client::new(&server), code, device()).await?;
            println!(
                "Joining {}'s account from {}.",
                pairing.offer.login, pairing.offer.device.name
            );
            let mut shown = false;
            let session = loop {
                let polled = pairing.poll().await?;
                if !shown && let Some(sas) = pairing.sas() {
                    println!("Enter this number on the other device: {sas}");
                    shown = true;
                }
                if let Some((session, _)) = polled {
                    break session;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            };
            println!("Paired.");
            save(&cli.session, &server, &session)?;
        }
        Command::Devices => {
            for d in load(&cli.session)?.devices().await? {
                let (browser, name) = d
                    .meta
                    .as_ref()
                    .map_or(("?".to_string(), "Unnamed device"), |m| {
                        (format!("{:?}", m.browser), m.name.as_str())
                    });
                let files = d.meta.as_ref().is_some_and(|m| m.files);
                println!(
                    "{}{}  {}  {}{}",
                    if d.current { "* " } else { "  " },
                    d.id,
                    browser,
                    name,
                    if files { "  (receives files)" } else { "" }
                );
            }
        }
        Command::DeviceId => println!("{}", load(&cli.session)?.device_id),
        Command::SendTab { device, url, title } => {
            let s = load(&cli.session)?;
            let title = if title.is_empty() { url.clone() } else { title };
            println!("{}", s.send_tab(&device, &url, &title, "ubs-cli").await?.id);
        }
        Command::SendFile { device, path, mime } => {
            let s = load(&cli.session)?;
            let accepts = s
                .devices()
                .await?
                .into_iter()
                .any(|d| d.id == device && d.meta.is_some_and(|m| m.files));
            anyhow::ensure!(accepts, "that device doesn't accept files");
            let name = path
                .file_name()
                .context("not a file")?
                .to_string_lossy()
                .into_owned();
            let file = tokio::fs::File::open(&path).await?;
            let size = file.metadata().await?.len();
            let reader = tokio::io::BufReader::new(file);
            println!(
                "{}",
                s.send_file(&device, &name, &mime, size, reader, "ubs-cli")
                    .await?
                    .id
            );
        }
        Command::ReceiveFiles { enabled } => {
            let s = load(&cli.session)?;
            let meta = DeviceMeta {
                files: enabled,
                ..device()
            };
            s.set_device_meta(&s.device_id, &meta).await?;
        }
        Command::Commands { ack, save_to } => {
            let s = load(&cli.session)?;
            for (command, opened) in s.receive_commands().await? {
                match opened {
                    Ok(DeviceCommand::OpenTab(tab)) => println!(
                        "{}\t{}\t{}\t{}",
                        command.id, tab.sender_name, tab.url, tab.title
                    ),
                    Ok(DeviceCommand::File(file)) => {
                        println!(
                            "{}\t{}\tfile\t{}\t{} bytes",
                            command.id, file.sender_name, file.name, file.size
                        );
                        if let Some(dir) = &save_to {
                            // Only the last path component: the name comes from another device.
                            let name = std::path::Path::new(&file.name)
                                .file_name()
                                .context("the file has no usable name")?;
                            // Written beside its final name, which it takes only once whole.
                            let part = dir.join(format!(".{}.part", name.to_string_lossy()));
                            let mut out =
                                tokio::io::BufWriter::new(tokio::fs::File::create(&part).await?);
                            match s.receive_file(&file, &mut out).await {
                                Ok(()) => {
                                    out.into_inner().sync_all().await?;
                                    tokio::fs::rename(&part, dir.join(name)).await?;
                                }
                                // Cancelled by the sender, or expired: nothing to save, and
                                // acknowledging the command is all that is left.
                                Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
                                    drop(out);
                                    let _ = tokio::fs::remove_file(&part).await;
                                    eprintln!("{}: gone from the server, not saved", file.name);
                                }
                                Err(e) => {
                                    drop(out);
                                    let _ = tokio::fs::remove_file(&part).await;
                                    return Err(e.into());
                                }
                            }
                        }
                    }
                    Ok(DeviceCommand::Receipt(receipt)) => println!(
                        "{}\t{}\treceipt\t{}\t{}",
                        command.id, receipt.sender_name, receipt.reference, receipt.status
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
