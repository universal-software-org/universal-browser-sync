//! [`Session`]: sign-up, login and the end-to-end encryption of records, commands and files.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::stream::{self, FuturesUnordered, StreamExt};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use ubs_crypto::pairing::{PairingCode, PairingKeypair, Role};
use ubs_crypto::{
    AccountKey, FileKey, KdfParams as CryptoKdf, LoginKeys, RecoveryKey, derive_login_keys,
    generate_salt,
};

use crate::*;

/// File chunks uploaded or downloaded at once. One at a time, each costs a
/// round trip, which over a distant server leaves much of the link idle.
pub(crate) const CHUNKS_IN_FLIGHT: usize = 4;
/// Waits before each further try of a file chunk that failed on the way: the
/// network, a server error or the server asking it to slow down. A chunk gets
/// 15 s to get through before its file fails.
pub(crate) const CHUNK_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// A decrypted record.
#[derive(Debug, Clone, PartialEq)]
pub struct PlainRecord {
    pub id: String,
    pub modified: Timestamp,
    pub deleted: bool,
    pub data: Vec<u8>,
}

/// Collected result of pulling every page since a cursor.
#[derive(Debug, Clone)]
pub struct Pulled {
    pub records: Vec<PlainRecord>,
    pub last_modified: Timestamp,
}

/// An authenticated device holding the unlocked account key.
pub struct Session {
    pub client: Client,
    pub login: String,
    pub device_id: String,
    pub account_key: AccountKey,
}

impl Session {
    /// The token this device is signed in with: the client holds it, so there is one copy to update when the account moves.
    pub fn device_token(&self) -> &str {
        self.client
            .token()
            .expect("a session's client carries its device token")
    }
}

pub const RECORD_SCHEMA: u16 = 1;
pub const COMMANDS_COLLECTION: &str = "commands";
pub const COMMAND_SCHEMA: u16 = 1;
/// Device names are sealed with this collection's key, using the device ID as the record ID.
pub const DEVICES_COLLECTION: &str = "devices";
pub const DEVICE_SCHEMA: u16 = 1;

/// A device as its own account sees it, with the name and browser decrypted.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub meta: Option<DeviceMeta>,
    pub last_seen: Timestamp,
    pub current: bool,
}

/// A command to another device. The extension's `src/sync/commands.ts` defines the
/// same JSON; both encrypt it with the *target* device ID as the record ID.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum DeviceCommand {
    OpenTab(OpenTab),
    File(SentFile),
    Receipt(Receipt),
}

/// "Open this tab".
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenTab {
    pub id: String,
    pub url: String,
    pub title: String,
    pub sender_device_id: String,
    pub sender_name: String,
    pub sent: Timestamp,
}

/// "Save this file": a blob on the server, and the key its chunks are sealed with.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SentFile {
    pub id: String,
    pub blob_id: String,
    pub name: String,
    pub size: u64,
    pub mime: String,
    /// The file key, base64.
    pub key: String,
    pub sender_device_id: String,
    pub sender_name: String,
    pub sent: Timestamp,
}

/// What became of a tab or file at the device it was sent to; `reference` is that command's ID.
/// See docs/protocol.md for the statuses.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub id: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub status: String,
    pub sender_device_id: String,
    pub sender_name: String,
    pub sent: Timestamp,
}

/// What `send_file` was asked to send, and to whom.
#[derive(Clone, Copy)]
struct Outgoing<'a> {
    target_device: &'a str,
    name: &'a str,
    mime: &'a str,
    size: u64,
    sender_name: &'a str,
}

impl Session {
    /// Creates an account. Returns the session and the recovery key to show the user once.
    pub async fn signup(
        client: Client,
        login: &str,
        passphrase: &str,
        device: DeviceMeta,
    ) -> Result<(Session, String)> {
        let kdf = CryptoKdf::default();
        let salt = generate_salt();
        let keys = derive_login_keys(passphrase, &salt, &kdf)?;
        let account_key = AccountKey::generate();
        let recovery = RecoveryKey::generate();
        let resp = client
            .signup(&SignupRequest {
                login: login.into(),
                salt: salt.to_vec(),
                kdf: KdfParams::from(&kdf),
                auth_key: keys.auth_key.to_vec(),
                wrapped_ak: keys.kek.wrap(&account_key),
                wrapped_ak_recovery: recovery.kek().wrap(&account_key),
                recovery_auth_key: recovery.auth_key().to_vec(),
                invite: None,
            })
            .await?;
        let session = Session::established(client, login, resp, account_key, &device).await?;
        Ok((session, recovery.to_display()))
    }

    pub async fn login(
        client: Client,
        login: &str,
        passphrase: &str,
        device: DeviceMeta,
    ) -> Result<Session> {
        let pre = client.prelogin(login).await?;
        let kdf = CryptoKdf::try_from(&pre.kdf)?;
        // Refuse parameters a malicious server weakened to make the auth key cheaper to crack.
        kdf.validate_for_login()?;
        let keys = derive_login_keys(passphrase, &pre.salt, &kdf)?;
        let resp = client
            .login(&LoginRequest {
                login: login.into(),
                auth_key: keys.auth_key.to_vec(),
            })
            .await?;
        let account_key = keys.kek.unwrap(&resp.wrapped_ak)?;
        Session::established(client, login, resp, account_key, &device).await
    }

    /// Recovers an account with its recovery key, setting a new passphrase.
    pub async fn recover(
        client: Client,
        login: &str,
        recovery_key: &str,
        new_passphrase: &str,
        device: DeviceMeta,
    ) -> Result<Session> {
        let recovery = RecoveryKey::parse(recovery_key)?;
        let recovery_auth_key = recovery.auth_key().to_vec();
        let start = client
            .recover_start(&RecoverStartRequest {
                login: login.into(),
                recovery_auth_key: recovery_auth_key.clone(),
            })
            .await?;
        let account_key = recovery.kek().unwrap(&start.wrapped_ak_recovery)?;
        let new = new_passphrase_material(&account_key, new_passphrase)?;
        let resp = client
            .recover_finish(&RecoverFinishRequest {
                login: login.into(),
                recovery_auth_key,
                new,
            })
            .await?;
        Session::established(client, login, resp, account_key, &device).await
    }

    /// The session for a device the server just issued a token to, with its name and browser stored.
    async fn established(
        client: Client,
        login: &str,
        issued: SessionResponse,
        account_key: AccountKey,
        device: &DeviceMeta,
    ) -> Result<Session> {
        let session = Session {
            client: client.with_token(issued.device_token),
            login: login.into(),
            device_id: issued.device_id,
            account_key,
        };
        session.set_device_meta(&session.device_id, device).await?;
        Ok(session)
    }

    /// Sets a device's name and browser, sealed under the account key and bound to the device ID.
    pub async fn set_device_meta(&self, device_id: &str, meta: &DeviceMeta) -> Result<()> {
        let json = serde_json::to_vec(meta).expect("DeviceMeta serializes");
        let sealed = self
            .account_key
            .collection_keys(DEVICES_COLLECTION)
            .encrypt(device_id, DEVICE_SCHEMA, &json);
        self.client.set_device_meta(device_id, sealed).await
    }

    /// Whether the device `id` said it accepts files (a device that has not set its details yet doesn't).
    pub async fn device_accepts_files(&self, id: &str) -> Result<bool> {
        Ok(self
            .devices()
            .await?
            .into_iter()
            .any(|d| d.id == id && d.meta.is_some_and(|m| m.files)))
    }

    /// The account's devices with their names decrypted. A device that has not set its
    /// name yet, or whose name cannot be opened, has `meta: None`.
    pub async fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let keys = self.account_key.collection_keys(DEVICES_COLLECTION);
        Ok(self
            .client
            .devices()
            .await?
            .into_iter()
            .map(|d| {
                let meta = d
                    .meta
                    .as_deref()
                    .and_then(|sealed| keys.decrypt(&d.id, DEVICE_SCHEMA, sealed).ok())
                    .and_then(|json| serde_json::from_slice(&json).ok());
                DeviceInfo {
                    id: d.id,
                    meta,
                    last_seen: d.last_seen,
                    current: d.current,
                }
            })
            .collect())
    }

    /// Login keys for `passphrase`, checked before anything derived from it
    /// goes to the server: the parameters must be as strong as a client sets
    /// them, and the keys must unwrap the account's wrapped key to the one this
    /// session holds. A wrong passphrase fails here, and so do weakened
    /// parameters or a salt the server swapped in.
    async fn prove_login_keys(&self, passphrase: &str) -> Result<LoginKeys> {
        let keys = self.client.me().await?;
        let kdf = CryptoKdf::try_from(&keys.kdf)?;
        kdf.validate_for_login()?;
        let login_keys = derive_login_keys(passphrase, &keys.salt, &kdf)?;
        match login_keys.kek.unwrap(&keys.wrapped_ak) {
            Ok(ak) if ak.as_bytes() == self.account_key.as_bytes() => Ok(login_keys),
            _ => Err(ClientError::WrongPassphrase),
        }
    }

    /// Deletes the account and everything in it; needs the current passphrase.
    pub async fn delete_account(&self, passphrase: &str) -> Result<()> {
        let login_keys = self.prove_login_keys(passphrase).await?;
        self.client
            .delete_account(&DeleteAccountRequest {
                auth_key: login_keys.auth_key.to_vec(),
            })
            .await
    }

    /// Changes the passphrase; `current` must be the passphrase in use.
    /// With `revoke_other_devices`, every other device is signed out.
    pub async fn change_passphrase(
        &self,
        current: &str,
        new_passphrase: &str,
        revoke_other_devices: bool,
    ) -> Result<()> {
        let current_keys = self.prove_login_keys(current).await?;
        let new = new_passphrase_material(&self.account_key, new_passphrase)?;
        self.client
            .change_passphrase(&ChangePassphraseRequest {
                current_auth_key: current_keys.auth_key.to_vec(),
                new,
                revoke_other_devices,
            })
            .await
    }

    /// Offers a pairing: show [`OfferedPairing::link`] or its code to the new
    /// device, wait for it to join, then approve it with the number it shows.
    pub async fn offer_pairing(&self, device: DeviceMeta) -> Result<OfferedPairing<'_>> {
        let keypair = PairingKeypair::generate();
        let mut code = PairingCode::generate();
        let meta = PairingOfferMeta {
            login: self.login.clone(),
            device,
        };
        let offered = self
            .client
            .pairing_offer(&PairingOffer {
                meta: code.seal_device_info(
                    Role::ExistingDevice,
                    &serde_json::to_vec(&meta).expect("PairingOfferMeta serializes"),
                ),
                join_hash: Sha256::digest(code.join_token().as_bytes()).to_vec(),
            })
            .await?;
        code.assign(&offered.channel_id)?;
        Ok(OfferedPairing {
            session: self,
            keypair: Some(keypair),
            committed: None,
            answered: false,
            channel: None,
            code,
            expires: offered.expires,
            new_device: None,
        })
    }

    /// Encrypts and uploads `(record_id, data)` pairs; `None` data uploads a tombstone.
    pub async fn push(
        &self,
        collection: &str,
        records: &[(String, Option<Vec<u8>>)],
        if_unmodified_since: Option<Timestamp>,
    ) -> Result<UploadResult> {
        let keys = self.account_key.collection_keys(collection);
        let uploads: Vec<RecordUpload> = records
            .iter()
            .map(|(id, data)| RecordUpload {
                id: id.clone(),
                schema: RECORD_SCHEMA,
                deleted: data.is_none(),
                payload: data
                    .as_ref()
                    .map(|d| keys.encrypt(id, RECORD_SCHEMA, d))
                    .unwrap_or_default(),
                ttl_secs: None,
            })
            .collect();
        self.client
            .upload_records(collection, &uploads, if_unmodified_since)
            .await
    }

    /// Carries on in `cell` after the account moved there (see
    /// [`ClientError::moved_to`]): the same device and secret, with the new cell
    /// in front. False if the token already names it.
    pub fn follow_move(&mut self, cell: &str) -> bool {
        let Some((current, secret)) = ubs_proto::cell::split_token(self.device_token()) else {
            return false;
        };
        if current == cell || !ubs_proto::cell::is_valid(cell) {
            return false;
        }
        let moved = ubs_proto::cell::token(cell, secret);
        self.client = self.client.clone().with_token(moved);
        true
    }

    /// Encrypts an open-tab command for `target_device` and queues it.
    pub async fn send_tab(
        &self,
        target_device: &str,
        url: &str,
        title: &str,
        sender_name: &str,
    ) -> Result<CommandCreated> {
        let command = DeviceCommand::OpenTab(OpenTab {
            id: uuid::Uuid::new_v4().to_string(),
            url: url.into(),
            title: title.into(),
            sender_device_id: self.device_id.clone(),
            sender_name: sender_name.into(),
            sent: now_ms(),
        });
        self.send_command(target_device, &command).await
    }

    async fn send_command(
        &self,
        target_device: &str,
        command: &DeviceCommand,
    ) -> Result<CommandCreated> {
        let json = serde_json::to_vec(command).expect("command serializes");
        let payload = self
            .account_key
            .collection_keys(COMMANDS_COLLECTION)
            .encrypt(target_device, COMMAND_SCHEMA, &json);
        self.client.send_command(target_device, payload).await
    }

    /// Seals `size` bytes from `data` in chunks under a new key, uploads them for
    /// `target_device`, and sends that device a command naming the file. Chunks
    /// are read one at a time, so the file is never all in memory. If anything
    /// fails, the upload is deleted rather than left to expire.
    pub async fn send_file(
        &self,
        target_device: &str,
        name: &str,
        mime: &str,
        size: u64,
        mut data: impl AsyncRead + Unpin,
        sender_name: &str,
    ) -> Result<CommandCreated> {
        let key = FileKey::generate();
        let blob = self.client.create_blob(target_device, size).await?;
        let outgoing = Outgoing {
            target_device,
            name,
            mime,
            size,
            sender_name,
        };
        let sent = self.upload_file(&key, &blob, &outgoing, &mut data).await;
        if sent.is_err() {
            let _ = self.client.delete_blob(&blob.id).await;
        }
        sent
    }

    async fn upload_file(
        &self,
        key: &FileKey,
        blob: &BlobCreated,
        file: &Outgoing<'_>,
        data: &mut (impl AsyncRead + Unpin),
    ) -> Result<CommandCreated> {
        let Outgoing {
            target_device,
            name,
            mime,
            size,
            sender_name,
        } = *file;
        let chunks = file_chunk_count(size);
        if chunks != blob.chunks {
            return Err(ClientError::Protocol(
                "the server counts chunks differently",
            ));
        }
        let chunks = u32::try_from(chunks).map_err(|_| ClientError::Protocol("too many chunks"))?;
        // Read and sealed in order, a few on their way at once; the first error stops the rest.
        let mut chunk = Vec::with_capacity(FILE_CHUNK_LEN as usize);
        let mut in_flight = FuturesUnordered::new();
        let mut next = 0;
        loop {
            while in_flight.len() < CHUNKS_IN_FLIGHT && next < chunks {
                let len = (size - u64::from(next) * FILE_CHUNK_LEN).min(FILE_CHUNK_LEN) as usize;
                chunk.resize(len, 0);
                data.read_exact(&mut chunk).await?;
                let sealed = key.seal_chunk(&blob.id, next, next + 1 == chunks, &chunk);
                in_flight.push(self.client.put_blob_chunk(&blob.id, next, sealed));
                next += 1;
            }
            match in_flight.next().await {
                Some(put) => put?,
                None => break,
            };
        }
        let command = DeviceCommand::File(SentFile {
            id: uuid::Uuid::new_v4().to_string(),
            blob_id: blob.id.clone(),
            name: name.into(),
            size,
            mime: mime.into(),
            key: STANDARD.encode(key.as_bytes()),
            sender_device_id: self.device_id.clone(),
            sender_name: sender_name.into(),
            sent: now_ms(),
        });
        self.send_command(target_device, &command).await
    }

    /// Downloads and opens a file sent to this device into `out`, one chunk at
    /// a time, without deleting it from the server. On an error, `out` may hold
    /// part of the file.
    pub async fn download_file(
        &self,
        file: &SentFile,
        mut out: impl AsyncWrite + Unpin,
    ) -> Result<()> {
        let key = FileKey::from_slice(
            &STANDARD
                .decode(&file.key)
                .map_err(|_| ClientError::Protocol("bad file key"))?,
        )?;
        let chunks = u32::try_from(file_chunk_count(file.size))
            .map_err(|_| ClientError::Protocol("too many chunks"))?;
        let mut written = 0u64;
        // A few fetched ahead at once, written in order.
        let mut fetches = stream::iter(0..chunks)
            .map(|index| async move {
                (
                    index,
                    self.client.get_blob_chunk(&file.blob_id, index).await,
                )
            })
            .buffered(CHUNKS_IN_FLIGHT);
        while let Some((index, sealed)) = fetches.next().await {
            let sealed = sealed?;
            let last = index + 1 == chunks;
            let plain = key.open_chunk(&file.blob_id, index, last, &sealed)?;
            written += plain.len() as u64;
            if written > file.size {
                break;
            }
            out.write_all(&plain).await?;
        }
        if written != file.size {
            return Err(ClientError::Protocol(
                "the file is not the size it was sent as",
            ));
        }
        out.flush().await?;
        Ok(())
    }

    /// Downloads and opens a file sent to this device into `out`, one chunk at
    /// a time, then deletes it from the server. On an error, `out` may hold
    /// part of the file.
    pub async fn receive_file(&self, file: &SentFile, out: impl AsyncWrite + Unpin) -> Result<()> {
        self.download_file(file, out).await?;
        self.client.delete_blob(&file.blob_id).await?;
        Ok(())
    }

    /// Fetches this device's commands and decrypts each one. Commands encrypted
    /// for another device fail to decrypt.
    pub async fn receive_commands(&self) -> Result<Vec<(Command, Result<DeviceCommand>)>> {
        let keys = self.account_key.collection_keys(COMMANDS_COLLECTION);
        Ok(self
            .client
            .commands()
            .await?
            .into_iter()
            .map(|c| {
                let opened = keys
                    .decrypt(&self.device_id, COMMAND_SCHEMA, &c.payload)
                    .map_err(ClientError::from)
                    .and_then(|plain| {
                        serde_json::from_slice(&plain)
                            .map_err(|_| ClientError::Protocol("bad command JSON"))
                    });
                (c, opened)
            })
            .collect())
    }

    /// Fetches and decrypts every record changed after `since`, following page cursors.
    pub async fn pull(
        &self,
        collection: &str,
        since: Timestamp,
        page_size: Option<u32>,
    ) -> Result<Pulled> {
        let keys = self.account_key.collection_keys(collection);
        let mut query = RecordQuery {
            since,
            after_id: None,
            limit: page_size,
            ..Default::default()
        };
        let mut out = Pulled {
            records: Vec::new(),
            last_modified: 0,
        };
        loop {
            let page = self.client.get_records(collection, &query).await?;
            out.last_modified = page.last_modified;
            for r in page.records {
                let data = if r.deleted {
                    Vec::new()
                } else {
                    keys.decrypt(&r.id, r.schema, &r.payload)?
                };
                out.records.push(PlainRecord {
                    id: r.id,
                    modified: r.modified,
                    deleted: r.deleted,
                    data,
                });
            }
            match page.next {
                Some(cursor) => {
                    // A cursor that doesn't move forward would page forever.
                    let prev = (query.since, query.after_id.as_deref().unwrap_or(""));
                    if (cursor.since, cursor.after_id.as_str()) <= prev {
                        return Err(ClientError::Protocol("page cursor did not advance"));
                    }
                    query = RecordQuery {
                        since: cursor.since,
                        after_id: Some(cursor.after_id),
                        limit: page_size,
                        ..Default::default()
                    };
                }
                None => return Ok(out),
            }
        }
    }
}

/// Fresh salt, KDF parameters and wraps for `passphrase`.
pub(crate) fn new_passphrase_material(
    account_key: &AccountKey,
    passphrase: &str,
) -> Result<NewPassphrase> {
    let kdf = CryptoKdf::default();
    let salt = generate_salt();
    let keys = derive_login_keys(passphrase, &salt, &kdf)?;
    Ok(NewPassphrase {
        salt: salt.to_vec(),
        kdf: KdfParams::from(&kdf),
        auth_key: keys.auth_key.to_vec(),
        wrapped_ak: keys.kek.wrap(account_key),
    })
}

/// Runs `attempt` (one chunk's request; told whether it is a retry), trying
/// again after each of `delays` while it fails for passing reasons.
pub(crate) async fn retry_chunk<T, F, Fut>(delays: &[Duration], mut attempt: F) -> Result<T>
where
    F: FnMut(bool) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut waits = delays.iter();
    let mut again = false;
    loop {
        match attempt(again).await {
            Err(e) if e.is_passing() => match waits.next() {
                Some(wait) => tokio::time::sleep(*wait).await,
                None => return Err(e),
            },
            done => return done,
        }
        again = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command payloads the extension validates too (`docs/command-vectors.json`).
    #[derive(serde::Deserialize)]
    struct CommandVectors {
        collection: String,
        schema: u16,
        receipt_statuses: Vec<String>,
        commands: Vec<serde_json::Value>,
    }

    #[test]
    fn commands_agree_with_shared_vectors() {
        let vectors: CommandVectors =
            serde_json::from_str(include_str!("../../../docs/command-vectors.json")).unwrap();
        assert_eq!(vectors.collection, COMMANDS_COLLECTION);
        assert_eq!(vectors.schema, COMMAND_SCHEMA);

        let (mut open_tab, mut file, mut receipt) = (false, false, false);
        for expected in &vectors.commands {
            let cmd: DeviceCommand = serde_json::from_value(expected.clone()).unwrap();
            match &cmd {
                DeviceCommand::OpenTab(_) => open_tab = true,
                DeviceCommand::File(_) => file = true,
                DeviceCommand::Receipt(r) => {
                    assert!(
                        vectors.receipt_statuses.contains(&r.status),
                        "unknown receipt status {}",
                        r.status
                    );
                    receipt = true;
                }
            }
            let round_tripped = serde_json::to_value(&cmd).unwrap();
            assert_eq!(&round_tripped, expected);
        }
        assert!(open_tab && file && receipt, "fixture must cover every DeviceCommand variant");

        for status in &vectors.receipt_statuses {
            let raw = serde_json::json!({
                "kind": "receipt",
                "id": "r-status",
                "ref": "cmd-tab-1",
                "status": status,
                "senderDeviceId": "dev-receiver-1",
                "senderName": "Phone",
                "sent": 1_700_000_000_000_i64,
            });
            let cmd: DeviceCommand = serde_json::from_value(raw.clone()).unwrap();
            assert_eq!(serde_json::to_value(&cmd).unwrap(), raw);
        }
    }
}
