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
    println!("{} wants to join.", clean_terminal(name));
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
        clean_terminal(&pairing.offer.login),
        clean_terminal(&pairing.offer.device.name)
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
            clean_terminal(name),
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
    let mut failed = 0usize;
    for (command, opened) in s.receive_commands().await? {
        let mut should_ack = ack;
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
                if let Some(dir) = &save_to
                    && let Err(e) = save_received_file(&s, &file, dir).await
                {
                    eprintln!("{}: failed to save: {e:#}", clean_terminal(&file.name));
                    failed += 1;
                    should_ack = false;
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
        if should_ack {
            s.client.ack_command(&command.id).await?;
        }
    }
    if failed > 0 {
        anyhow::bail!("{failed} file(s) could not be saved");
    }
    Ok(())
}

fn is_bidi_format(c: char) -> bool {
    matches!(
        c,
        '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{061C}'
    )
}

/// Strips control characters (including ANSI escapes) and bidi overrides from untrusted remote text before printing.
fn clean_terminal(s: &str) -> String {
    s.chars()
        .filter(|&c| !is_bidi_format(c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn is_windows_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com0"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt0"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

/// Truncates `s` to at most `max_bytes` UTF-8 bytes on a character boundary.
fn truncate_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Makes a filename from another device safe: single component, no leading dots, no control or bidi chars,
/// no Windows reserved device names, and bounded in UTF-8 bytes so filesystems never reject it.
fn sanitize_filename(raw: &str) -> String {
    const MAX_BYTES: usize = 120;
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|&c| !is_bidi_format(c))
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned
        .trim_start_matches(['.', ' '])
        .trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return "file".to_owned();
    }
    let mut name = if is_windows_reserved(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    };
    if name.len() > MAX_BYTES {
        let ext = name
            .rfind('.')
            .filter(|&dot| dot > 0 && name.len() - dot <= 16)
            .map(|dot| name[dot..].to_owned())
            .unwrap_or_default();
        let stem_budget = MAX_BYTES.saturating_sub(ext.len());
        let stem = truncate_bytes(&name, stem_budget).trim_end_matches(['.', ' ']);
        name = format!("{stem}{ext}");
    }
    if name.is_empty() {
        "file".to_owned()
    } else {
        name
    }
}

/// Splits `name` into `(stem, ext)` where `ext` includes the leading `.` (or empty).
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= 16 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    }
}

/// Moves `part` to a non-existing filename in `dir` starting with `name`, adding ` (1)`, ` (2)`, ...
/// on collision. Falls back to `rename` on filesystems without hard links (e.g. exFAT/FAT32).
async fn place_unique(part: &Path, dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    let (stem, ext) = split_ext(name);
    for attempt in 0u32..1000 {
        let candidate = if attempt == 0 {
            dir.join(name)
        } else {
            dir.join(format!("{stem} ({attempt}){ext}"))
        };
        match tokio::fs::hard_link(part, &candidate).await {
            Ok(()) => {
                let _ = tokio::fs::remove_file(part).await;
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                if tokio::fs::symlink_metadata(&candidate).await.is_ok() {
                    continue;
                }
                tokio::fs::rename(part, &candidate).await?;
                return Ok(candidate);
            }
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "too many files with the same name",
    ))
}

/// Downloads a received file into `dir`, picking a unique filename and deleting the server's copy
/// only after the file is safely saved at its final path.
async fn save_received_file(
    s: &Session,
    file: &ubs_client::SentFile,
    dir: &Path,
) -> anyhow::Result<()> {
    let name = sanitize_filename(&file.name);
    // Random temp file created exclusively so it never follows a pre-existing symlink.
    let part = dir.join(format!(".{name}.{}.part", uuid::Uuid::new_v4().simple()));
    let temp = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .await?;
    let mut out = tokio::io::BufWriter::new(temp);
    match s.download_file(file, &mut out).await {
        Ok(()) => {
            out.into_inner().sync_all().await?;
            if let Err(e) = place_unique(&part, dir, &name).await {
                let _ = tokio::fs::remove_file(&part).await;
                return Err(e).with_context(|| format!("saving {}", dir.join(&name).display()));
            }
            // Only remove the server copy once the local file is safely at its final path.
            // If cleanup fails, warn and still succeed so the command is acknowledged and
            // won't be re-downloaded as a duplicate (the blob expires on its own).
            if let Err(e) = s.client.delete_blob(&file.blob_id).await {
                eprintln!(
                    "{}: saved locally, but could not remove server copy: {e}",
                    clean_terminal(&file.name)
                );
            }
        }
        // Cancelled by the sender, or expired: nothing to save, and
        // acknowledging the command is all that is left.
        Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
            drop(out);
            let _ = tokio::fs::remove_file(&part).await;
            eprintln!(
                "{}: gone from the server, not saved",
                clean_terminal(&file.name)
            );
        }
        Err(e) => {
            drop(out);
            let _ = tokio::fs::remove_file(&part).await;
            return Err(e.into());
        }
    }
    Ok(())
}

/// Refuses plain `http://` to non-local hosts and any userinfo, matching the browser extension's rule.
pub(crate) fn check_server_url(url: &str) -> anyhow::Result<()> {
    let parsed = reqwest::Url::parse(url.trim()).context("invalid server URL")?;
    anyhow::ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "server URL must not include credentials"
    );
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let host = parsed.host_str().context("server URL has no host")?;
            anyhow::ensure!(
                is_private_host(host),
                "refusing plain http:// to non-local host {host:?}; use https://"
            );
            Ok(())
        }
        _ => anyhow::bail!("server URL must start with https:// or http://"),
    }
}

fn is_private_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    if h == "localhost" || h == "[::1]" {
        return true;
    }
    if let Ok(ip) = h.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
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
        assert_eq!(
            sanitize_filename("report_\u{202e}fdp.exe"),
            "report_fdp.exe"
        );
        assert_eq!(sanitize_filename("..."), "file");
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("nul"), "_nul");
        let cjk = format!("{}.txt", "中".repeat(90));
        let sanitized = sanitize_filename(&cjk);
        assert!(
            sanitized.len() <= 120,
            "byte len {} exceeds 120",
            sanitized.len()
        );
        assert!(sanitized.ends_with(".txt"));
        assert_eq!(clean_terminal("hi\x1b[31mred"), "hi [31mred");
        assert_eq!(clean_terminal("a\u{202e}b"), "ab");
    }

    #[test]
    fn check_server_url_blocks_public_http() {
        assert!(check_server_url("https://sync.example.com").is_ok());
        assert!(check_server_url("http://127.0.0.1:8080").is_ok());
        assert!(check_server_url("http://localhost:8080").is_ok());
        assert!(check_server_url("http://192.168.1.10:8080").is_ok());
        assert!(check_server_url("http://sync.example.com").is_err());
        assert!(check_server_url("http://localhost:x@evil.invalid").is_err());
        assert!(check_server_url("http://[::1]@evil.invalid").is_err());
        assert!(check_server_url("http://evil.invalid\\.local").is_err());
        assert!(check_server_url("https://user:pass@sync.example.com").is_err());
    }
}
