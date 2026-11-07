//! The subcommands long enough to be functions of their own.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use ubs_client::{Client, DeviceCommand, JoinedPairing, Session, parse_pairing_link};

use crate::session_file::{device, save};

const POLL_EVERY: Duration = Duration::from_millis(500);

/// Offers a pairing code and approves the device that joins it, once its number is confirmed.
pub async fn pair_offer(session: Session, sas: Option<String>) -> anyhow::Result<()> {
    let mut offer = session.offer_pairing(device()).await?;
    println!(
        "Pairing link: {}\nPairing code: {}",
        offer.link(),
        offer.code
    );
    while !offer.poll().await? {
        tokio::time::sleep(POLL_EVERY).await;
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
    Ok(())
}

/// Joins the account whose pairing code or link is given, and saves the session.
pub async fn pair_join(file: &PathBuf, server: Option<String>, code: &str) -> anyhow::Result<()> {
    let (linked, code) = parse_pairing_link(code)?;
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
        tokio::time::sleep(POLL_EVERY).await;
    };
    println!("Paired.");
    save(file, &server, &session)?;
    Ok(())
}

pub async fn devices(session: Session) -> anyhow::Result<()> {
    for d in session.devices().await? {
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
    Ok(())
}

pub async fn send_file(s: Session, device: &str, path: &Path, mime: &str) -> anyhow::Result<()> {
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
    let file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await?.len();
    let reader = tokio::io::BufReader::new(file);
    println!(
        "{}",
        s.send_file(device, &name, mime, size, reader, "ubs-cli")
            .await?
            .id
    );
    Ok(())
}

/// Prints the commands waiting for this device; saves the files among them when `save_to` is given, and acknowledges them with `ack`.
pub async fn commands(s: Session, ack: bool, save_to: Option<PathBuf>) -> anyhow::Result<()> {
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
                    save_received_file(&s, &file, dir).await?;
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
    Ok(())
}

/// Downloads a received file into `dir`.
async fn save_received_file(
    s: &Session,
    file: &ubs_client::SentFile,
    dir: &Path,
) -> anyhow::Result<()> {
    // Only the last path component: the name comes from another device.
    let name = Path::new(&file.name)
        .file_name()
        .context("the file has no usable name")?;
    // Written beside its final name, which it takes only once whole.
    let part = dir.join(format!(".{}.part", name.to_string_lossy()));
    let mut out = tokio::io::BufWriter::new(tokio::fs::File::create(&part).await?);
    match s.receive_file(file, &mut out).await {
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
    Ok(())
}
