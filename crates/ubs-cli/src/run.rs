//! The subcommands long enough to be functions of their own.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use ubs_client::{Client, DeviceCommand, JoinedPairing, Session, parse_pairing_link};

use crate::session_file::{SessionFile, device};

const POLL_EVERY: Duration = Duration::from_millis(500);

/// Offers a pairing code and approves the device that joins it, once its number is confirmed.
pub async fn pair_offer(
    session: Session,
    sas: Option<String>,
    replace: Option<String>,
) -> anyhow::Result<()> {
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
    offer.approve(replace.as_deref()).await?;
    println!("Approved.");
    Ok(())
}

/// Joins the account whose pairing code or link is given, and saves the session.
pub async fn pair_join(
    file: &SessionFile,
    server: Option<String>,
    code: &str,
) -> anyhow::Result<()> {
    let (linked, code) = parse_pairing_link(code)?;
    let server = server
        .as_deref()
        .or(linked)
        .context("give --server or the pairing link")?
        .to_owned();
    check_server_url(&server)?;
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
    file.save(&server, &session)?;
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
    anyhow::ensure!(
        s.device_accepts_files(device).await?,
        "that device doesn't accept files"
    );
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
                command.id,
                clean_terminal(&tab.sender_name),
                clean_terminal(&tab.url),
                clean_terminal(&tab.title)
            ),
            Ok(DeviceCommand::File(file)) => {
                println!(
                    "{}\t{}\tfile\t{}\t{} bytes",
                    command.id,
                    clean_terminal(&file.sender_name),
                    clean_terminal(&file.name),
                    file.size
                );
                if let Some(dir) = &save_to {
                    save_received_file(&s, &file, dir).await?;
                }
            }
            Ok(DeviceCommand::Receipt(receipt)) => println!(
                "{}\t{}\treceipt\t{}\t{}",
                command.id,
                clean_terminal(&receipt.sender_name),
                clean_terminal(&receipt.reference),
                clean_terminal(&receipt.status)
            ),
            Err(e) => println!("{}\t<unreadable: {e}>", command.id),
        }
        if ack {
            s.client.ack_command(&command.id).await?;
        }
    }
    Ok(())
}

/// Strips control characters (including ANSI escapes) from untrusted remote text before printing.
fn clean_terminal(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Makes a filename from another device safe: single component, no leading dots, no control or bidi chars.
fn sanitize_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|&c| {
            !matches!(
                c,
                '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{061C}'
            )
        })
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_start_matches(['.', ' ']).trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        "file".to_owned()
    } else {
        trimmed.chars().take(120).collect()
    }
}

/// Downloads a received file into `dir`, refusing to overwrite an existing file.
async fn save_received_file(
    s: &Session,
    file: &ubs_client::SentFile,
    dir: &Path,
) -> anyhow::Result<()> {
    let name = sanitize_filename(&file.name);
    let dest = dir.join(&name);
    anyhow::ensure!(!dest.exists(), "{}: already exists, refusing to overwrite", dest.display());
    // Random temp file created exclusively so it never follows a pre-existing symlink.
    let part = dir.join(format!(".{name}.{}.part", uuid::Uuid::new_v4().simple()));
    let temp = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .await?;
    let mut out = tokio::io::BufWriter::new(temp);
    match s.receive_file(file, &mut out).await {
        Ok(()) => {
            out.into_inner().sync_all().await?;
            // hard_link fails with AlreadyExists rather than overwriting `dest`.
            let linked = tokio::fs::hard_link(&part, &dest).await;
            let _ = tokio::fs::remove_file(&part).await;
            linked.with_context(|| format!("saving {}", dest.display()))?;
        }
        // Cancelled by the sender, or expired: nothing to save, and
        // acknowledging the command is all that is left.
        Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
            drop(out);
            let _ = tokio::fs::remove_file(&part).await;
            eprintln!("{}: gone from the server, not saved", clean_terminal(&file.name));
        }
        Err(e) => {
            drop(out);
            let _ = tokio::fs::remove_file(&part).await;
            return Err(e.into());
        }
    }
    Ok(())
}

/// Refuses plain `http://` to non-local hosts, matching the browser extension's rule.
pub(crate) fn check_server_url(url: &str) -> anyhow::Result<()> {
    let trimmed = url.trim();
    if trimmed.starts_with("https://") {
        return Ok(());
    }
    let Some(rest) = trimmed.strip_prefix("http://") else {
        anyhow::bail!("server URL must start with https:// or http://");
    };
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or("").to_owned()
    };
    anyhow::ensure!(
        is_private_host(&host),
        "refusing plain http:// to non-local host {host:?}; use https://"
    );
    Ok(())
}

fn is_private_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    if h == "localhost" || h == "[::1]" {
        return true;
    }
    if let Ok(ip) = h.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_private() || v4.is_link_local()
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    !h.contains('.') || h.ends_with(".local")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_filename_strips_paths_dots_and_bidi() {
        assert_eq!(sanitize_filename("../../.bashrc"), "bashrc");
        assert_eq!(sanitize_filename("report_\u{202e}fdp.exe"), "report_fdp.exe");
        assert_eq!(sanitize_filename("..."), "file");
        assert_eq!(clean_terminal("hi\x1b[31mred"), "hi [31mred");
    }

    #[test]
    fn check_server_url_blocks_public_http() {
        assert!(check_server_url("https://sync.example.com").is_ok());
        assert!(check_server_url("http://127.0.0.1:8080").is_ok());
        assert!(check_server_url("http://localhost:8080").is_ok());
        assert!(check_server_url("http://192.168.1.10:8080").is_ok());
        assert!(check_server_url("http://sync.example.com").is_err());
    }
}
