//! Rust client for the `/v1` API.
//!
//! [`Client`] is a thin typed wrapper over HTTP. [`Session`] adds the
//! end-to-end encryption on top: it signs up or logs in, holds the unlocked
//! account key, and encrypts and decrypts records.

use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use ubs_crypto::{AccountKey, KdfParams as CryptoKdf, RecoveryKey, derive_login_keys, generate_salt};
use ubs_proto::*;

pub const CBOR: &str = "application/cbor";
pub const IF_UNMODIFIED_SINCE: &str = "X-If-Unmodified-Since";

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{status}: {error}: {message}")]
    Api { status: StatusCode, error: String, message: String },
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("CBOR: {0}")]
    Cbor(String),
    #[error(transparent)]
    Crypto(#[from] ubs_crypto::Error),
    #[error("protocol violation: {0}")]
    Protocol(&'static str),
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
        Client { http: reqwest::Client::new(), base: base.into().trim_end_matches('/').to_owned(), token: None }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let req = self.http.request(method, format!("{}/v1{path}", self.base));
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
        let field = |k: &str| body.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_owned();
        Err(ClientError::Api { status, error: field("error"), message: field("message") })
    }

    async fn json<T: DeserializeOwned>(&self, req: RequestBuilder) -> Result<T> {
        Ok(Self::check(req.send().await?).await?.json().await?)
    }

    async fn empty(&self, req: RequestBuilder) -> Result<()> {
        Self::check(req.send().await?).await.map(drop)
    }

    async fn cbor<T: DeserializeOwned>(&self, req: RequestBuilder) -> Result<T> {
        let bytes = Self::check(req.send().await?).await?.bytes().await?;
        ciborium::from_reader(bytes.as_ref()).map_err(|e| ClientError::Cbor(e.to_string()))
    }

    fn cbor_body(req: RequestBuilder, body: &impl Serialize) -> Result<RequestBuilder> {
        let mut buf = Vec::new();
        ciborium::into_writer(body, &mut buf).map_err(|e| ClientError::Cbor(e.to_string()))?;
        Ok(req.header(reqwest::header::CONTENT_TYPE, CBOR).body(buf))
    }

    pub async fn prelogin(&self, login: &str) -> Result<PreloginResponse> {
        self.json(self.request(Method::POST, "/auth/prelogin").json(&PreloginRequest { login: login.into() })).await
    }

    pub async fn signup(&self, req: &SignupRequest) -> Result<SessionResponse> {
        self.json(self.request(Method::POST, "/accounts").json(req)).await
    }

    pub async fn login(&self, req: &LoginRequest) -> Result<SessionResponse> {
        self.json(self.request(Method::POST, "/auth/login").json(req)).await
    }

    pub async fn delete_account(&self) -> Result<()> {
        self.empty(self.request(Method::DELETE, "/accounts")).await
    }

    pub async fn devices(&self) -> Result<Vec<Device>> {
        self.json(self.request(Method::GET, "/devices")).await
    }

    pub async fn rename_device(&self, id: &str, name: &str) -> Result<()> {
        self.empty(self.request(Method::PATCH, &format!("/devices/{id}")).json(&serde_json::json!({ "name": name })))
            .await
    }

    pub async fn revoke_device(&self, id: &str) -> Result<()> {
        self.empty(self.request(Method::DELETE, &format!("/devices/{id}"))).await
    }

    pub async fn collections(&self) -> Result<Vec<CollectionInfo>> {
        self.json(self.request(Method::GET, "/collections")).await
    }

    pub async fn get_records(&self, collection: &str, query: &RecordQuery) -> Result<RecordPage> {
        self.cbor(self.request(Method::GET, &format!("/collections/{collection}")).query(query)).await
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
        self.empty(self.request(Method::DELETE, &format!("/collections/{collection}"))).await
    }

    pub async fn send_command(&self, target_device: &str, payload: Vec<u8>) -> Result<CommandCreated> {
        let req = self.request(Method::POST, &format!("/devices/{target_device}/commands"));
        self.json(Self::cbor_body(req, &CommandUpload { payload })?).await
    }

    pub async fn commands(&self) -> Result<Vec<Command>> {
        self.cbor(self.request(Method::GET, "/commands")).await
    }

    pub async fn ack_command(&self, id: &str) -> Result<()> {
        self.empty(self.request(Method::DELETE, &format!("/commands/{id}"))).await
    }

    /// `ws://` or `wss://` URL of the push channel.
    pub fn push_url(&self) -> String {
        format!("{}/v1/ws", self.base.replacen("http", "ws", 1))
    }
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
    pub device_id: String,
    pub device_token: String,
    pub account_key: AccountKey,
}

pub const RECORD_SCHEMA: u16 = 1;
pub const COMMANDS_COLLECTION: &str = "commands";
pub const COMMAND_SCHEMA: u16 = 1;

/// "Open this tab" command. The extension's `src/sync/commands.ts` defines the
/// same JSON; both encrypt it with the *target* device ID as the record ID.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind", rename = "openTab")]
pub struct OpenTab {
    pub id: String,
    pub url: String,
    pub title: String,
    pub sender_device_id: String,
    pub sender_name: String,
    pub sent: Timestamp,
}

impl Session {
    /// Creates an account. Returns the session and the recovery key to show the user once.
    pub async fn signup(client: Client, login: &str, passphrase: &str, device: NewDevice) -> Result<(Session, String)> {
        let kdf = CryptoKdf::default();
        let salt = generate_salt();
        let keys = derive_login_keys(passphrase.as_bytes(), &salt, &kdf)?;
        let account_key = AccountKey::generate();
        let recovery = RecoveryKey::generate();
        let resp = client
            .signup(&SignupRequest {
                login: login.into(),
                salt: salt.to_vec(),
                kdf: KdfParams { m_cost: kdf.m_cost, t_cost: kdf.t_cost, p_cost: kdf.p_cost },
                auth_key: keys.auth_key.to_vec(),
                wrapped_ak: keys.kek.wrap(&account_key),
                wrapped_ak_recovery: recovery.kek().wrap(&account_key),
                invite: None,
                device,
            })
            .await?;
        let session = Session {
            client: client.with_token(&resp.device_token),
            device_id: resp.device_id,
            device_token: resp.device_token,
            account_key,
        };
        Ok((session, recovery.to_display()))
    }

    pub async fn login(client: Client, login: &str, passphrase: &str, device: NewDevice) -> Result<Session> {
        let pre = client.prelogin(login).await?;
        // derive_login_keys rejects KDF parameters a malicious server weakened.
        let kdf = CryptoKdf { m_cost: pre.kdf.m_cost, t_cost: pre.kdf.t_cost, p_cost: pre.kdf.p_cost };
        let keys = derive_login_keys(passphrase.as_bytes(), &pre.salt, &kdf)?;
        let resp = client.login(&LoginRequest { login: login.into(), auth_key: keys.auth_key.to_vec(), device }).await?;
        let account_key = keys.kek.unwrap(&resp.wrapped_ak)?;
        Ok(Session {
            client: client.with_token(&resp.device_token),
            device_id: resp.device_id,
            device_token: resp.device_token,
            account_key,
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
                payload: data.as_ref().map(|d| keys.encrypt(id, RECORD_SCHEMA, d)).unwrap_or_default(),
                ttl_secs: None,
            })
            .collect();
        self.client.upload_records(collection, &uploads, if_unmodified_since).await
    }

    /// Encrypts an open-tab command for `target_device` and queues it.
    pub async fn send_tab(&self, target_device: &str, url: &str, title: &str, sender_name: &str) -> Result<CommandCreated> {
        let sent = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after 1970")
            .as_millis() as Timestamp;
        let command = OpenTab {
            id: uuid::Uuid::new_v4().to_string(),
            url: url.into(),
            title: title.into(),
            sender_device_id: self.device_id.clone(),
            sender_name: sender_name.into(),
            sent,
        };
        let json = serde_json::to_vec(&command).expect("command serializes");
        let payload = self.account_key.collection_keys(COMMANDS_COLLECTION).encrypt(target_device, COMMAND_SCHEMA, &json);
        self.client.send_command(target_device, payload).await
    }

    /// Fetches this device's commands and decrypts each one. Commands encrypted
    /// for another device fail to decrypt.
    pub async fn receive_commands(&self) -> Result<Vec<(Command, Result<OpenTab>)>> {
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
                    .and_then(|plain| serde_json::from_slice(&plain).map_err(|_| ClientError::Protocol("bad command JSON")));
                (c, opened)
            })
            .collect())
    }

    /// Fetches and decrypts every record changed after `since`, following page cursors.
    pub async fn pull(&self, collection: &str, since: Timestamp, page_size: Option<u32>) -> Result<Pulled> {
        let keys = self.account_key.collection_keys(collection);
        let mut query = RecordQuery { since, after_id: None, limit: page_size };
        let mut out = Pulled { records: Vec::new(), last_modified: 0 };
        loop {
            let page = self.client.get_records(collection, &query).await?;
            out.last_modified = page.last_modified;
            for r in page.records {
                let data = if r.deleted { Vec::new() } else { keys.decrypt(&r.id, r.schema, &r.payload)? };
                out.records.push(PlainRecord { id: r.id, modified: r.modified, deleted: r.deleted, data });
            }
            match page.next {
                Some(cursor) => {
                    // A cursor that doesn't move forward would page forever.
                    let prev = (query.since, query.after_id.as_deref().unwrap_or(""));
                    if (cursor.since, cursor.after_id.as_str()) <= prev {
                        return Err(ClientError::Protocol("page cursor did not advance"));
                    }
                    query = RecordQuery { since: cursor.since, after_id: Some(cursor.after_id), limit: page_size };
                }
                None => return Ok(out),
            }
        }
    }
}
