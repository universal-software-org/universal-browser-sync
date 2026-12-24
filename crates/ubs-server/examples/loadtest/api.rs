//! A device's API requests: over its push channel while that is up and the
//! model sends them there (`extension/src/api/tunnel.ts`), else over HTTP.
//! Counts each request and its bytes by the way it went.

use std::sync::{Arc, Mutex};

use serde::de::DeserializeOwned;
use ubs_client::{Client, ClientError};
use ubs_proto::{
    BlobCreate, BlobCreated, CollectionUpload, Command, CommandCreated, CommandUpload, RecordPage,
    RecordQuery, RecordUpload, StateResponse, TunnelRequest, UploadResult,
};

use crate::link::Link;
use crate::report::Stats;

type Result<T> = std::result::Result<T, ClientError>;

/// Typical HTTP/1.1 request and response header sizes for authenticated API calls.
pub const HTTP_REQ_HDR: u64 = 260;
pub const HTTP_RESP_HDR: u64 = 180;
/// Larger bodies don't fit a frame the server takes, so they go over HTTP.
const MAX_TUNNELLED_BODY: usize = 120 * 1024;

pub fn cbor<T: serde::Serialize>(value: &T) -> Vec<u8> {
    let mut buf = Vec::new();
    ciborium::into_writer(value, &mut buf).expect("serializes");
    buf
}

fn cbor_len<T: serde::Serialize>(value: &T) -> u64 {
    cbor(value).len() as u64
}

fn json_len<T: serde::Serialize>(value: &T) -> u64 {
    serde_json::to_vec(value).map_or(0, |v| v.len() as u64)
}

fn from_cbor<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    ciborium::from_reader(body).map_err(|e| ClientError::Cbor(e.to_string()))
}

fn from_json<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).map_err(|_| ClientError::Protocol("not the JSON expected"))
}

/// An error reply, as [`Client`] would report it.
fn api_error(status: u16, body: &[u8]) -> ClientError {
    let body: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let field = |k: &str| body.get(k).and_then(|v| v.as_str()).map(str::to_owned);
    ClientError::Api {
        status: reqwest::StatusCode::from_u16(status).unwrap_or_default(),
        error: field("error").unwrap_or_default(),
        message: field("message").unwrap_or_default(),
        cell: field("cell"),
    }
}

/// A request body and whether it is JSON.
struct Body {
    bytes: Vec<u8>,
    json: bool,
}

impl Body {
    fn none() -> Self {
        Body {
            bytes: vec![],
            json: false,
        }
    }
}

pub struct Api {
    /// HTTP, and what files' chunks always use.
    pub client: Client,
    stats: Arc<Stats>,
    /// The channel requests go over, while it is up.
    link: Mutex<Option<Link>>,
}

impl Api {
    pub fn new(client: Client, stats: Arc<Stats>) -> Self {
        Api {
            client,
            stats,
            link: Mutex::default(),
        }
    }

    /// Sends requests over `link` from now on, or over HTTP with `None`.
    pub fn set_link(&self, link: Option<Link>) {
        *self.link.lock().expect("link lock") = link;
    }

    /// The reply's body, or `None` if the request has to go over HTTP: the
    /// channel is down or can't carry it, or lost a read, which is safe to
    /// repeat.
    async fn tunnelled(
        &self,
        method: &str,
        path: String,
        since: Option<i64>,
        body: Body,
    ) -> Result<Option<Vec<u8>>> {
        let Some(link) = self.link.lock().expect("link lock").clone() else {
            return Ok(None);
        };
        if body.bytes.len() > MAX_TUNNELLED_BODY {
            return Ok(None);
        }
        self.stats.count_request(true);
        let request = TunnelRequest {
            id: 0,
            method: method.into(),
            path,
            since,
            json: body.json,
            body: body.bytes,
        };
        match link.ask(request).await {
            Some((0, _)) => Ok(None),
            Some((status, body)) if (200..300).contains(&status) => Ok(Some(body)),
            Some((status, body)) => Err(api_error(status, &body)),
            None if method == "GET" => Ok(None),
            None => Err(ClientError::Protocol(
                "the channel was lost before the answer",
            )),
        }
    }

    /// An HTTP request that sends `up` body bytes and gets `down` of its answer.
    async fn http<T>(
        &self,
        up: u64,
        request: impl Future<Output = Result<T>>,
        down: impl FnOnce(&T) -> u64,
    ) -> Result<T> {
        self.stats.count_request(false);
        let result = request.await;
        if let Ok(value) = &result {
            self.stats
                .record_http_bytes(up, HTTP_REQ_HDR, down(value), HTTP_RESP_HDR);
        }
        result
    }

    /// A file request, always over HTTP. Its bytes aren't counted: files would
    /// drown what syncing moves.
    pub async fn file<T>(&self, request: impl Future<Output = Result<T>>) -> Result<T> {
        self.stats.count_request(false);
        request.await
    }

    pub async fn state(&self, known: Option<&str>) -> Result<StateResponse> {
        let path = known.map_or("/v1/state".into(), |k| format!("/v1/state?known={k}"));
        match self.tunnelled("GET", path, None, Body::none()).await? {
            Some(body) => from_cbor(&body),
            None => self.http(0, self.client.state(known), cbor_len).await,
        }
    }

    pub async fn collections(&self) -> Result<Vec<ubs_proto::CollectionInfo>> {
        self.http(0, self.client.collections(), json_len).await
    }

    pub async fn me(&self) -> Result<ubs_proto::AccountKeys> {
        self.http(0, self.client.me(), json_len).await
    }

    pub async fn devices(&self) -> Result<Vec<ubs_proto::Device>> {
        self.http(0, self.client.devices(), json_len).await
    }

    pub async fn get_records(&self, collection: &str, query: &RecordQuery) -> Result<RecordPage> {
        let mut path = format!("/v1/collections/{collection}?since={}", query.since);
        if let Some(after) = &query.after_id {
            path = format!("{path}&after_id={after}");
        }
        match self.tunnelled("GET", path, None, Body::none()).await? {
            Some(body) => from_cbor(&body),
            None => {
                let request = self.client.get_records(collection, query);
                self.http(0, request, cbor_len).await
            }
        }
    }

    pub async fn upload_records(
        &self,
        collection: &str,
        records: &[RecordUpload],
        since: Option<i64>,
    ) -> Result<UploadResult> {
        let body = Body {
            bytes: cbor(&records),
            json: false,
        };
        let up = body.bytes.len() as u64;
        let path = format!("/v1/collections/{collection}");
        match self.tunnelled("POST", path, since, body).await? {
            Some(body) => from_cbor(&body),
            None => {
                let request = self.client.upload_records(collection, records, since);
                let result = self.http(up, request, cbor_len).await;
                // A conflict still carried the records.
                if let Err(e) = &result
                    && e.status().is_some_and(|s| s.as_u16() == 412)
                {
                    self.stats
                        .record_http_bytes(up, HTTP_REQ_HDR, 64, HTTP_RESP_HDR);
                }
                result
            }
        }
    }

    /// Uploads to several collections at once, or to none if any is refused.
    pub async fn upload_collections(
        &self,
        uploads: &[CollectionUpload],
    ) -> Result<Vec<UploadResult>> {
        let body = Body {
            bytes: cbor(&uploads),
            json: false,
        };
        let up = body.bytes.len() as u64;
        let path = "/v1/collections".into();
        match self.tunnelled("POST", path, None, body).await? {
            Some(body) => from_cbor(&body),
            None => {
                let request = self.client.upload_collections(uploads);
                self.http(up, request, cbor_len).await
            }
        }
    }

    pub async fn send_command(&self, to: &str, payload: Vec<u8>) -> Result<CommandCreated> {
        let body = Body {
            bytes: cbor(&CommandUpload {
                payload: payload.clone(),
            }),
            json: false,
        };
        let up = body.bytes.len() as u64;
        let path = format!("/v1/devices/{to}/commands");
        match self.tunnelled("POST", path, None, body).await? {
            Some(body) => from_json(&body),
            None => {
                let request = self.client.send_command(to, payload);
                self.http(up, request, json_len).await
            }
        }
    }

    pub async fn commands(&self) -> Result<Vec<Command>> {
        match self
            .tunnelled("GET", "/v1/commands".into(), None, Body::none())
            .await?
        {
            Some(body) => from_cbor(&body),
            None => {
                let request = self.client.commands();
                self.http(0, request, cbor_len).await
            }
        }
    }

    pub async fn ack_command(&self, id: &str) -> Result<()> {
        let path = format!("/v1/commands/{id}");
        match self.tunnelled("DELETE", path, None, Body::none()).await? {
            Some(_) => Ok(()),
            None => self.http(0, self.client.ack_command(id), |_| 0).await,
        }
    }

    pub async fn create_blob(&self, to: &str, size: u64) -> Result<BlobCreated> {
        let body = Body {
            bytes: serde_json::to_vec(&BlobCreate { size }).expect("serializes"),
            json: true,
        };
        let path = format!("/v1/devices/{to}/blobs");
        match self.tunnelled("POST", path, None, body).await? {
            Some(body) => from_json(&body),
            None => self.file(self.client.create_blob(to, size)).await,
        }
    }
}
