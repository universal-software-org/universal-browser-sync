//! Rust client for the `/v1` API.
//!
//! [`Client`] is a thin typed wrapper over HTTP. [`Session`] adds the
//! end-to-end encryption on top: it signs up or logs in, holds the unlocked
//! account key, and encrypts and decrypts records.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use futures_util::stream::{self, FuturesUnordered, StreamExt};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use ubs_crypto::pairing::{PairingChannel, PairingCode, PairingKeypair, Role};
use ubs_crypto::{
    AccountKey, FileKey, KdfParams as CryptoKdf, LoginKeys, RecoveryKey, derive_login_keys,
    generate_salt,
};
use ubs_proto::*;

pub const CBOR: &str = "application/cbor";
/// Tries of a request the server answers `busy`. Between them the client waits
/// the server's `Retry-After` of two seconds, give or take one, so clients
/// turned away together don't all come back together.
const BUSY_ATTEMPTS: u32 = 10;
pub const IF_UNMODIFIED_SINCE: &str = "X-If-Unmodified-Since";
/// File chunks uploaded or downloaded at once. One at a time, each costs a
/// round trip, which over a distant server leaves much of the link idle.
const CHUNKS_IN_FLIGHT: usize = 4;
/// Waits before each further try of a file chunk that failed on the way: the
/// network, a server error or the server asking it to slow down. A chunk gets
/// 15 s to get through before its file fails.
const CHUNK_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{status}: {error}: {message}")]
    Api {
        status: StatusCode,
        error: String,
        message: String,
        /// With `account_moved`: the cell the account is on now.
        cell: Option<String>,
    },
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("CBOR: {0}")]
    Cbor(String),
    #[error(transparent)]
    Crypto(#[from] ubs_crypto::Error),
    /// Reading a file to send, or writing one received.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("protocol violation: {0}")]
    Protocol(&'static str),
    /// Checked locally, before anything was sent.
    #[error("wrong passphrase")]
    WrongPassphrase,
}

impl ClientError {
    /// The server's machine-readable error code, if this is an API error.
    pub fn code(&self) -> Option<&str> {
        match self {
            ClientError::Api { error, .. } => Some(error),
            _ => None,
        }
    }

    pub fn status(&self) -> Option<StatusCode> {
        match self {
            ClientError::Api { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Worth trying again: the network, the server or something in front of it
    /// failing for now.
    fn is_passing(&self) -> bool {
        match self {
            ClientError::Http(_) => true,
            ClientError::Api { status, .. } => {
                *status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
            }
            _ => false,
        }
    }

    /// The cell the account moved to (`421 account_moved`). The device carries on
    /// there with the same token secret; see [`Session::follow_move`].
    pub fn moved_to(&self) -> Option<&str> {
        match self {
            ClientError::Api {
                error,
                cell: Some(cell),
                ..
            } if error == "account_moved" && ubs_proto::cell::is_valid(cell) => Some(cell),
            _ => None,
        }
    }

    /// The account is being copied to another cell (`503 account_moving`);
    /// writes work again within seconds.
    pub fn is_moving(&self) -> bool {
        self.code() == Some("account_moving")
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
}

impl Client {
    /// `base` is the server origin, e.g. `https://sync.example.com`.
    pub fn new(base: impl Into<String>) -> Self {
        Client {
            http: reqwest::Client::new(),
            base: base.into().trim_end_matches('/').to_owned(),
            token: None,
        }
    }

    /// Like [`Client::new`], but sending through `http`, e.g. one bound to a
    /// particular local address.
    pub fn with_http(base: impl Into<String>, http: reqwest::Client) -> Self {
        Client {
            http,
            ..Client::new(base)
        }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let req = self
            .http
            .request(method, format!("{}/v1{path}", self.base))
            // Lets a server that has outgrown this client say so (426) instead of failing obscurely.
            .header("X-UBS-Client", concat!("cli/", env!("CARGO_PKG_VERSION")));
        match &self.token {
            Some(token) => req.bearer_auth(token),
            None => req,
        }
    }

    async fn check(resp: Response) -> Result<Response> {
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status();
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let field = |k: &str| {
            body.get(k)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned()
        };
        Err(ClientError::Api {
            status,
            error: field("error"),
            message: field("message"),
            cell: body.get("cell").and_then(|v| v.as_str()).map(str::to_owned),
        })
    }

    /// Sends `req`, trying again while the server answers `busy`: it has as
    /// many passphrase hashes running as it allows, or its database is
    /// contended, and asks for a retry shortly.
    async fn send(req: RequestBuilder) -> Result<Response> {
        let mut req = req;
        for attempt in 1.. {
            let again = req.try_clone();
            match Self::check(req.send().await?).await {
                Err(e) if e.code() == Some("busy") && attempt < BUSY_ATTEMPTS => {
                    let Some(next) = again else { return Err(e) };
                    let mut jitter = [0u8; 2];
                    getrandom::fill(&mut jitter).expect("system random number generator");
                    let ms = 1000 + u64::from(u16::from_le_bytes(jitter)) % 2000;
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    req = next;
                }
                done => return done,
            }
        }
        unreachable!("the loop returns by the last attempt")
    }

    async fn json<T: DeserializeOwned>(&self, req: RequestBuilder) -> Result<T> {
        Ok(Self::send(req).await?.json().await?)
    }

    async fn empty(&self, req: RequestBuilder) -> Result<()> {
        Self::send(req).await.map(drop)
    }

    async fn cbor<T: DeserializeOwned>(&self, req: RequestBuilder) -> Result<T> {
        let bytes = Self::send(req).await?.bytes().await?;
        ciborium::from_reader(bytes.as_ref()).map_err(|e| ClientError::Cbor(e.to_string()))
    }

    fn cbor_body(req: RequestBuilder, body: &impl Serialize) -> Result<RequestBuilder> {
        let mut buf = Vec::new();
        ciborium::into_writer(body, &mut buf).map_err(|e| ClientError::Cbor(e.to_string()))?;
        Ok(req.header(reqwest::header::CONTENT_TYPE, CBOR).body(buf))
    }

    pub async fn prelogin(&self, login: &str) -> Result<PreloginResponse> {
        self.json(
            self.request(Method::POST, "/auth/prelogin")
                .json(&PreloginRequest {
                    login: login.into(),
                }),
        )
        .await
    }

    pub async fn signup(&self, req: &SignupRequest) -> Result<SessionResponse> {
        self.json(self.request(Method::POST, "/accounts").json(req))
            .await
    }

    pub async fn login(&self, req: &LoginRequest) -> Result<SessionResponse> {
        self.json(self.request(Method::POST, "/auth/login").json(req))
            .await
    }

    pub async fn usage(&self) -> Result<AccountUsage> {
        self.json(self.request(Method::GET, "/accounts/usage"))
            .await
    }

    pub async fn me(&self) -> Result<AccountKeys> {
        self.json(self.request(Method::GET, "/accounts/me")).await
    }

    pub async fn change_passphrase(&self, req: &ChangePassphraseRequest) -> Result<()> {
        self.empty(self.request(Method::POST, "/accounts/passphrase").json(req))
            .await
    }

    pub async fn recover_start(&self, req: &RecoverStartRequest) -> Result<RecoverStartResponse> {
        self.json(self.request(Method::POST, "/auth/recover/start").json(req))
            .await
    }

    pub async fn recover_finish(&self, req: &RecoverFinishRequest) -> Result<SessionResponse> {
        self.json(self.request(Method::POST, "/auth/recover/finish").json(req))
            .await
    }

    /// The server origin this client talks to.
    pub fn base(&self) -> &str {
        &self.base
    }

    pub async fn pairing_offer(&self, req: &PairingOffer) -> Result<PairingOffered> {
        self.json(self.request(Method::POST, "/pairing").json(req))
            .await
    }

    pub async fn pairing_join(
        &self,
        channel: &str,
        join_token: &str,
        req: &PairingJoin,
    ) -> Result<PairingJoined> {
        self.json(
            self.request(Method::POST, &format!("/pairing/{channel}/join"))
                .header("X-Pairing-Join", join_token)
                .json(req),
        )
        .await
    }

    pub async fn pairing_respond(&self, channel: &str, public_key: Vec<u8>) -> Result<()> {
        self.empty(
            self.request(Method::POST, &format!("/pairing/{channel}/respond"))
                .json(&PairingRespond { public_key }),
        )
        .await
    }

    pub async fn pairing_reveal(
        &self,
        channel: &str,
        token: &str,
        public_key: Vec<u8>,
    ) -> Result<()> {
        self.empty(
            self.request(Method::POST, &format!("/pairing/{channel}/reveal"))
                .header("X-Pairing-Token", token)
                .json(&PairingReveal { public_key }),
        )
        .await
    }

    pub async fn pairing_status(&self, channel: &str) -> Result<PairingStatus> {
        self.json(self.request(Method::GET, &format!("/pairing/{channel}")))
            .await
    }

    pub async fn pairing_complete(&self, channel: &str, sealed: Vec<u8>) -> Result<()> {
        self.empty(
            self.request(Method::POST, &format!("/pairing/{channel}/complete"))
                .json(&PairingComplete { sealed }),
        )
        .await
    }

    pub async fn pairing_cancel(&self, channel: &str) -> Result<()> {
        self.empty(self.request(Method::DELETE, &format!("/pairing/{channel}")))
            .await
    }

    pub async fn pairing_result(&self, channel: &str, token: &str) -> Result<PairingResult> {
        self.json(
            self.request(Method::GET, &format!("/pairing/{channel}/result"))
                .header("X-Pairing-Token", token),
        )
        .await
    }

    pub async fn delete_account(&self, req: &DeleteAccountRequest) -> Result<()> {
        self.empty(self.request(Method::DELETE, "/accounts").json(req))
            .await
    }

    pub async fn devices(&self) -> Result<Vec<Device>> {
        self.json(self.request(Method::GET, "/devices")).await
    }

    /// Sets a device's name and browser, already sealed under the account key.
    pub async fn set_device_meta(&self, id: &str, meta: Vec<u8>) -> Result<()> {
        self.empty(
            self.request(Method::PATCH, &format!("/devices/{id}"))
                .json(&SetDeviceMeta { meta }),
        )
        .await
    }

    pub async fn revoke_device(&self, id: &str) -> Result<()> {
        self.empty(self.request(Method::DELETE, &format!("/devices/{id}")))
            .await
    }

    pub async fn collections(&self) -> Result<Vec<CollectionInfo>> {
        self.json(self.request(Method::GET, "/collections")).await
    }

    pub async fn get_records(&self, collection: &str, query: &RecordQuery) -> Result<RecordPage> {
        self.cbor(
            self.request(Method::GET, &format!("/collections/{collection}"))
                .query(query),
        )
        .await
    }

    pub async fn upload_records(
        &self,
        collection: &str,
        records: &[RecordUpload],
        if_unmodified_since: Option<Timestamp>,
    ) -> Result<UploadResult> {
        let mut req = self.request(Method::POST, &format!("/collections/{collection}"));
        if let Some(ts) = if_unmodified_since {
            req = req.header(IF_UNMODIFIED_SINCE, ts.to_string());
        }
        self.cbor(Self::cbor_body(req, &records)?).await
    }

    pub async fn delete_collection(&self, collection: &str) -> Result<()> {
        self.empty(self.request(Method::DELETE, &format!("/collections/{collection}")))
            .await
    }

    pub async fn send_command(
        &self,
        target_device: &str,
        payload: Vec<u8>,
    ) -> Result<CommandCreated> {
        let req = self.request(Method::POST, &format!("/devices/{target_device}/commands"));
        self.json(Self::cbor_body(req, &CommandUpload { payload })?)
            .await
    }

    pub async fn commands(&self) -> Result<Vec<Command>> {
        self.cbor(self.request(Method::GET, "/commands")).await
    }

    pub async fn ack_command(&self, id: &str) -> Result<()> {
        self.empty(self.request(Method::DELETE, &format!("/commands/{id}")))
            .await
    }

    pub async fn create_blob(&self, target_device: &str, size: u64) -> Result<BlobCreated> {
        self.json(
            self.request(Method::POST, &format!("/devices/{target_device}/blobs"))
                .json(&BlobCreate { size }),
        )
        .await
    }

    /// Uploads a sealed chunk, trying again a few times if it fails on the way;
    /// true once it was the last one missing.
    pub async fn put_blob_chunk(&self, id: &str, index: u32, sealed: Vec<u8>) -> Result<bool> {
        retry_chunk(&CHUNK_RETRY_DELAYS, |again| {
            let req = self
                .request(Method::PUT, &format!("/blobs/{id}/chunks/{index}"))
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(sealed.clone());
            async move {
                match Self::send(req).await {
                    Ok(resp) => Ok(resp.status() == StatusCode::CREATED),
                    // The last chunk arrived, but its answer didn't.
                    Err(e) if again && e.code() == Some("blob_complete") => Ok(true),
                    Err(e) => Err(e),
                }
            }
        })
        .await
    }

    /// Downloads a sealed chunk, trying again a few times if it fails on the way.
    pub async fn get_blob_chunk(&self, id: &str, index: u32) -> Result<Vec<u8>> {
        retry_chunk(&CHUNK_RETRY_DELAYS, |_| {
            let req = self.request(Method::GET, &format!("/blobs/{id}/chunks/{index}"));
            async move { Ok(Self::send(req).await?.bytes().await?.to_vec()) }
        })
        .await
    }

    pub async fn delete_blob(&self, id: &str) -> Result<()> {
        self.empty(self.request(Method::DELETE, &format!("/blobs/{id}")))
            .await
    }

    /// `ws://` or `wss://` URL of the push channel. It names the token's cell,
    /// which a router in front of several cells needs before the token arrives.
    pub fn push_url(&self) -> String {
        let url = format!("{}/v1/ws", self.base.replacen("http", "ws", 1));
        match self.token.as_deref().and_then(ubs_proto::cell::split_token) {
            Some((cell, _)) => format!("{url}?cell={cell}"),
            None => url,
        }
    }

    /// The token, if signed in.
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }
}

fn now_ms() -> Timestamp {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after 1970")
        .as_millis() as Timestamp
}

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
    pub device_token: String,
    pub account_key: AccountKey,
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
        let keys = derive_login_keys(passphrase.as_bytes(), &salt, &kdf)?;
        let account_key = AccountKey::generate();
        let recovery = RecoveryKey::generate();
        let resp = client
            .signup(&SignupRequest {
                login: login.into(),
                salt: salt.to_vec(),
                kdf: KdfParams {
                    m_cost: kdf.m_cost,
                    t_cost: kdf.t_cost,
                    p_cost: kdf.p_cost,
                },
                auth_key: keys.auth_key.to_vec(),
                wrapped_ak: keys.kek.wrap(&account_key),
                wrapped_ak_recovery: recovery.kek().wrap(&account_key),
                recovery_auth_key: recovery.auth_key().to_vec(),
                invite: None,
            })
            .await?;
        let session = Session {
            client: client.with_token(&resp.device_token),
            login: login.into(),
            device_id: resp.device_id,
            device_token: resp.device_token,
            account_key,
        };
        session.set_device_meta(&session.device_id, &device).await?;
        Ok((session, recovery.to_display()))
    }

    pub async fn login(
        client: Client,
        login: &str,
        passphrase: &str,
        device: DeviceMeta,
    ) -> Result<Session> {
        let pre = client.prelogin(login).await?;
        let kdf = CryptoKdf {
            m_cost: pre.kdf.m_cost,
            t_cost: pre.kdf.t_cost,
            p_cost: pre.kdf.p_cost,
        };
        // Refuse parameters a malicious server weakened to make the auth key cheaper to crack.
        kdf.validate_for_login()?;
        let keys = derive_login_keys(passphrase.as_bytes(), &pre.salt, &kdf)?;
        let resp = client
            .login(&LoginRequest {
                login: login.into(),
                auth_key: keys.auth_key.to_vec(),
            })
            .await?;
        let account_key = keys.kek.unwrap(&resp.wrapped_ak)?;
        let session = Session {
            client: client.with_token(&resp.device_token),
            login: login.into(),
            device_id: resp.device_id,
            device_token: resp.device_token,
            account_key,
        };
        session.set_device_meta(&session.device_id, &device).await?;
        Ok(session)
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
        let session = Session {
            client: client.with_token(&resp.device_token),
            login: login.into(),
            device_id: resp.device_id,
            device_token: resp.device_token,
            account_key,
        };
        session.set_device_meta(&session.device_id, &device).await?;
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
        let kdf = CryptoKdf {
            m_cost: keys.kdf.m_cost,
            t_cost: keys.kdf.t_cost,
            p_cost: keys.kdf.p_cost,
        };
        kdf.validate_for_login()?;
        let login_keys = derive_login_keys(passphrase.as_bytes(), &keys.salt, &kdf)?;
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
        let Some((current, secret)) = ubs_proto::cell::split_token(&self.device_token) else {
            return false;
        };
        if current == cell || !ubs_proto::cell::is_valid(cell) {
            return false;
        }
        self.device_token = ubs_proto::cell::token(cell, secret);
        self.client = self.client.clone().with_token(&self.device_token);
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
        let sent = self
            .upload_file(
                &key,
                &blob,
                target_device,
                name,
                mime,
                size,
                &mut data,
                sender_name,
            )
            .await;
        if sent.is_err() {
            let _ = self.client.delete_blob(&blob.id).await;
        }
        sent
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_file(
        &self,
        key: &FileKey,
        blob: &BlobCreated,
        target_device: &str,
        name: &str,
        mime: &str,
        size: u64,
        data: &mut (impl AsyncRead + Unpin),
        sender_name: &str,
    ) -> Result<CommandCreated> {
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
    /// a time, then deletes it from the server. On an error, `out` may hold
    /// part of the file.
    pub async fn receive_file(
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
fn new_passphrase_material(account_key: &AccountKey, passphrase: &str) -> Result<NewPassphrase> {
    let kdf = CryptoKdf::default();
    let salt = generate_salt();
    let keys = derive_login_keys(passphrase.as_bytes(), &salt, &kdf)?;
    Ok(NewPassphrase {
        salt: salt.to_vec(),
        kdf: KdfParams {
            m_cost: kdf.m_cost,
            t_cost: kdf.t_cost,
            p_cost: kdf.p_cost,
        },
        auth_key: keys.auth_key.to_vec(),
        wrapped_ak: keys.kek.wrap(account_key),
    })
}

/// What the code's QR shows: a link to the server's `/pair` help page, with the
/// code in the fragment so it never reaches a server.
pub fn pairing_link(server: &str, code: &PairingCode) -> String {
    format!("{}/pair#{code}", server.trim_end_matches('/'))
}

/// Splits a scanned link into its server and code; a bare code has no server.
pub fn parse_pairing_link(input: &str) -> (Option<&str>, &str) {
    match input.trim().split_once("/pair#") {
        Some((server, code)) => (Some(server), code),
        None => (None, input.trim()),
    }
}

/// The signed-in device's side of a pairing it offered.
pub struct OfferedPairing<'a> {
    session: &'a Session,
    keypair: Option<PairingKeypair>,
    /// What the joining device committed to, as first seen; its key must match.
    committed: Option<Vec<u8>>,
    answered: bool,
    channel: Option<PairingChannel>,
    pub code: PairingCode,
    /// When the server drops the offer (ms since the epoch).
    pub expires: Timestamp,
    /// What the joining device says it is called, once one has joined and if it could be read.
    pub new_device: Option<DeviceMeta>,
}

impl OfferedPairing<'_> {
    pub fn link(&self) -> String {
        pairing_link(self.session.client.base(), &self.code)
    }

    /// Whether a device has joined and both devices hold each other's keys. Call it until it
    /// says so: it answers the joiner's commitment with this device's key, then waits for the
    /// joiner's key, which must be the one committed to. Fails with 404 once the offer expires.
    pub async fn poll(&mut self) -> Result<bool> {
        if self.channel.is_some() {
            return Ok(true);
        }
        let status = self
            .session
            .client
            .pairing_status(self.code.channel_id())
            .await?;
        let Some(hash) = status.new_public_key_hash else {
            return Ok(false);
        };
        // Our key goes out only once the joiner's is fixed, and the joiner's must stay the one
        // first seen: otherwise a relay could pick each after seeing the other.
        if self.committed.get_or_insert_with(|| hash.clone()) != &hash {
            return Err(ClientError::Protocol("pairing commitment changed"));
        }
        if !self.answered {
            let keypair = self
                .keypair
                .as_ref()
                .ok_or(ClientError::Protocol("pairing already finished"))?;
            self.session
                .client
                .pairing_respond(self.code.channel_id(), keypair.public_bytes().to_vec())
                .await?;
            self.answered = true;
        }
        let Some(peer) = status.new_public_key else {
            return Ok(false);
        };
        if Sha256::digest(&peer).as_slice() != hash.as_slice() {
            return Err(ClientError::Protocol(
                "pairing key does not match its commitment",
            ));
        }
        let peer: [u8; 32] = peer
            .as_slice()
            .try_into()
            .map_err(|_| ClientError::Protocol("bad public key"))?;
        let keypair = self
            .keypair
            .take()
            .ok_or(ClientError::Protocol("pairing already finished"))?;
        self.channel = Some(keypair.finish(Role::ExistingDevice, &self.code, &peer)?);
        // Sealed under the code's secret; unreadable means unnamed.
        self.new_device = status
            .new_meta
            .and_then(|sealed| self.code.open_device_info(Role::NewDevice, &sealed).ok())
            .and_then(|json| serde_json::from_slice(&json).ok());
        Ok(true)
    }

    /// Whether `typed` is the number the joined device shows (spaces ignored).
    pub fn check_sas(&self, typed: &str) -> bool {
        let typed: String = typed.chars().filter(|c| !c.is_whitespace()).collect();
        self.channel.as_ref().is_some_and(|c| c.sas() == typed)
    }

    /// Sends the account key, sealed to the joined device. Check its number first.
    pub async fn approve(self) -> Result<()> {
        let channel = self
            .channel
            .as_ref()
            .ok_or(ClientError::Protocol("no device has joined"))?;
        let sealed = channel.seal(self.session.account_key.as_bytes());
        self.session
            .client
            .pairing_complete(self.code.channel_id(), sealed)
            .await
    }

    pub async fn cancel(self) -> Result<()> {
        self.session
            .client
            .pairing_cancel(self.code.channel_id())
            .await
    }
}

/// The new device's side of a pairing, after joining an offer.
pub struct JoinedPairing {
    client: Client,
    /// Held until the offering device's key arrives; then it is revealed and used up.
    keypair: Option<PairingKeypair>,
    channel: Option<PairingChannel>,
    code: PairingCode,
    /// The token this device made for itself; the server only ever sees its hash.
    token: String,
    device: DeviceMeta,
    /// The account and device that offered, as they describe themselves.
    pub offer: PairingOfferMeta,
}

impl JoinedPairing {
    /// Joins the offer behind `code` (the text code, or the link without its server).
    pub async fn join(client: Client, code: &str, device: DeviceMeta) -> Result<JoinedPairing> {
        let code = PairingCode::parse(code)?;
        // The device lives in the cell that opened the channel; its token says so.
        let cell = ubs_proto::cell::channel_cell(code.channel_id())
            .ok_or(ClientError::Protocol("pairing code names no cell"))?;
        let keypair = PairingKeypair::generate();
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).expect("system random number generator");
        let secret = URL_SAFE_NO_PAD.encode(raw);
        let token = ubs_proto::cell::token(&cell, &secret);
        let joined = client
            .pairing_join(
                code.channel_id(),
                &code.join_token(),
                &PairingJoin {
                    public_key_hash: Sha256::digest(keypair.public_bytes()).to_vec(),
                    token_hash: Sha256::digest(secret.as_bytes()).to_vec(),
                    meta: code.seal_device_info(
                        Role::NewDevice,
                        &serde_json::to_vec(&device).expect("DeviceMeta serializes"),
                    ),
                },
            )
            .await?;
        // A server without the code can't write this, so it also proves the offer is genuine.
        let offer = code
            .open_device_info(Role::ExistingDevice, &joined.existing_meta)
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .ok_or(ClientError::Protocol("unreadable pairing offer"))?;
        Ok(JoinedPairing {
            client,
            keypair: Some(keypair),
            channel: None,
            code,
            token,
            device,
            offer,
        })
    }

    /// The device token this joiner made, for tests that speak the protocol by hand.
    #[doc(hidden)]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The number to enter on the offering device, once [`poll`](Self::poll) has exchanged keys.
    pub fn sas(&self) -> Option<&str> {
        self.channel.as_ref().map(PairingChannel::sas)
    }

    /// The session once the offering device approves; `None` until then. The first calls
    /// exchange keys: the offering device's arrives only after it has seen this device's
    /// commitment, and this device reveals its own only after that. Fails with 404 if the
    /// offering device cancelled or the offer expired.
    pub async fn poll(&mut self) -> Result<Option<(Session, AccountKeys)>> {
        let result = self
            .client
            .pairing_result(self.code.channel_id(), &self.token)
            .await?;
        if self.channel.is_none() {
            let Some(peer) = result.existing_public_key else {
                return Ok(None);
            };
            let peer: [u8; 32] = peer
                .as_slice()
                .try_into()
                .map_err(|_| ClientError::Protocol("bad public key"))?;
            // Taken only after the reveal succeeds, so a failed call can be retried.
            let keypair = self
                .keypair
                .as_ref()
                .ok_or(ClientError::Protocol("pairing already finished"))?;
            self.client
                .pairing_reveal(
                    self.code.channel_id(),
                    &self.token,
                    keypair.public_bytes().to_vec(),
                )
                .await?;
            let keypair = self.keypair.take().expect("checked above");
            self.channel = Some(keypair.finish(Role::NewDevice, &self.code, &peer)?);
        }
        let channel = self.channel.as_ref().expect("set above");
        let (Some(sealed), Some(session), Some(keys)) =
            (result.sealed, result.session, result.keys)
        else {
            return Ok(None);
        };
        let account_key = AccountKey::from_slice(&channel.open(&sealed)?)?;
        let session = Session {
            client: self.client.clone().with_token(&self.token),
            login: self.offer.login.clone(),
            device_id: session.device_id,
            device_token: self.token.clone(),
            account_key,
        };
        session
            .set_device_meta(&session.device_id, &self.device)
            .await?;
        Ok(Some((session, keys)))
    }
}

/// Runs `attempt` (one chunk's request; told whether it is a retry), trying
/// again after each of `delays` while it fails for passing reasons.
async fn retry_chunk<T, F, Fut>(delays: &[Duration], mut attempt: F) -> Result<T>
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

    fn api(status: StatusCode) -> ClientError {
        ClientError::Api {
            status,
            error: String::new(),
            message: String::new(),
            cell: None,
        }
    }

    #[tokio::test]
    async fn chunks_are_tried_again_only_while_failing_for_now() {
        let delays = [Duration::ZERO; 2];
        let tries = std::cell::Cell::new(0);
        let failing = |status| {
            let tries = &tries;
            move |again: bool| {
                assert_eq!(again, tries.get() > 0);
                tries.set(tries.get() + 1);
                async move { Err::<(), _>(api(status)) }
            }
        };
        for (status, expected) in [
            (StatusCode::BAD_GATEWAY, 3),
            (StatusCode::TOO_MANY_REQUESTS, 3),
            (StatusCode::PAYLOAD_TOO_LARGE, 1),
        ] {
            tries.set(0);
            assert!(retry_chunk(&delays, failing(status)).await.is_err());
            assert_eq!(tries.get(), expected, "{status}");
        }

        tries.set(0);
        let healed = retry_chunk(&delays, |_| {
            tries.set(tries.get() + 1);
            let n = tries.get();
            async move {
                if n < 3 {
                    Err(api(StatusCode::SERVICE_UNAVAILABLE))
                } else {
                    Ok(n)
                }
            }
        });
        assert_eq!(healed.await.unwrap(), 3);
    }

    #[test]
    fn reads_a_receipt_as_the_extension_writes_it() {
        let json = r#"{"kind":"receipt","id":"r1","ref":"c1","status":"saved","senderDeviceId":"d","senderName":"Phone","sent":1}"#;
        let DeviceCommand::Receipt(receipt) = serde_json::from_str(json).unwrap() else {
            panic!("not a receipt");
        };
        assert_eq!(
            (receipt.reference.as_str(), receipt.status.as_str()),
            ("c1", "saved")
        );
    }
}
