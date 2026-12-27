//! [`Client`]: the typed HTTP wrapper.

use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::*;

pub const CBOR: &str = "application/cbor";
/// Tries of a request the server answers `busy`. Between them the client waits
/// the server's `Retry-After` of two seconds, give or take one, so clients
/// turned away together don't all come back together.
pub(crate) const BUSY_ATTEMPTS: u32 = 10;
pub const IF_UNMODIFIED_SINCE: &str = "X-If-Unmodified-Since";

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
}

impl Client {
    /// `base` is the server origin, e.g. `https://sync.example.com`.
    pub fn new(base: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client");
        Client {
            http,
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

    pub async fn pairing_complete(
        &self,
        channel: &str,
        sealed: Vec<u8>,
        replaces: Option<&str>,
    ) -> Result<()> {
        self.empty(
            self.request(Method::POST, &format!("/pairing/{channel}/complete"))
                .json(&PairingComplete {
                    sealed,
                    replaces: replaces.map(str::to_owned),
                }),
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

    /// `known`: the `identity_tag` of a state already taken over, whose identity can be left out.
    pub async fn state(&self, known: Option<&str>) -> Result<StateResponse> {
        self.cbor(
            self.request(Method::GET, "/state")
                .query(&[("known", known)]),
        )
        .await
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

    /// Uploads to several collections at once, or to none if any is refused.
    pub async fn upload_collections(
        &self,
        uploads: &[CollectionUpload],
    ) -> Result<Vec<UploadResult>> {
        let req = self.request(Method::POST, "/collections");
        self.cbor(Self::cbor_body(req, &uploads)?).await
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
