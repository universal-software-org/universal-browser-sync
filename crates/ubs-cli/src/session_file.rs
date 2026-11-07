//! The session file: the device token and the unlocked account key, written for the owner only.

use std::path::PathBuf;

use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use ubs_client::{Client, Session};
use ubs_crypto::AccountKey;
use ubs_proto::{Browser, DeviceMeta};

#[derive(Serialize, Deserialize)]
pub(crate) struct SavedSession {
    server: String,
    login: String,
    device_id: String,
    device_token: String,
    account_key: String,
}

pub(crate) fn device() -> DeviceMeta {
    DeviceMeta {
        name: format!("ubs-cli on {}", std::env::consts::OS),
        browser: Browser::Other,
        files: false,
    }
}

/// The session file's place, with the two things done to it.
pub(crate) struct SessionFile(pub(crate) PathBuf);

impl SessionFile {
    pub(crate) fn save(&self, server: &str, s: &Session) -> anyhow::Result<()> {
        save(&self.0, server, s)
    }

    pub(crate) fn load(&self) -> anyhow::Result<Session> {
        load(&self.0)
    }
}

fn save(path: &PathBuf, server: &str, s: &Session) -> anyhow::Result<()> {
    let saved = SavedSession {
        server: server.into(),
        login: s.login.clone(),
        device_id: s.device_id.clone(),
        device_token: s.device_token().to_owned(),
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
        account_key: AccountKey::from_slice(&STANDARD.decode(saved.account_key)?)?,
    })
}
