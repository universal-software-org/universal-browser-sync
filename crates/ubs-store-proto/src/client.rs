//! A client for the wire protocol, for sync servers and test runners.

use std::time::Duration;

use futures_util::StreamExt;
use uuid::Uuid;

use crate::wire::{self, KEEPALIVE_SECS, Method, Published, REPLICA_HEADER, Reply};

/// Why a call got no [`Reply`].
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// The backend couldn't be reached or didn't answer in time.
    #[error("storage unreachable: {0}")]
    Unreachable(reqwest::Error),
    /// It answered, but not with a reply (a wrong token, an unknown method).
    #[error("storage refused the call: {status}: {body}")]
    Refused {
        status: reqwest::StatusCode,
        body: String,
    },
    #[error("storage reply doesn't decode: {0}")]
    Decode(String),
}

#[derive(Clone)]
pub struct StoreClient {
    http: reqwest::Client,
    /// Without a timeout for the whole response: the event stream never ends.
    streaming: reqwest::Client,
    base: String,
    token: String,
    replica: Uuid,
}

impl StoreClient {
    /// A client of the backend at `base` (e.g. `http://store:8090`), naming
    /// itself `replica`.
    pub fn new(base: &str, token: &str, replica: Uuid) -> Self {
        let builder = || reqwest::Client::builder().connect_timeout(Duration::from_secs(5));
        StoreClient {
            http: builder()
                .timeout(Duration::from_secs(60))
                .build()
                .expect("HTTP client"),
            streaming: builder().build().expect("HTTP client"),
            base: base.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
            replica,
        }
    }

    pub fn replica(&self) -> Uuid {
        self.replica
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Runs one storage operation.
    pub async fn call<M: Method>(&self, method: &M) -> Result<Reply<M::Output>, CallError> {
        let mut body = Vec::new();
        ciborium::into_writer(method, &mut body).map_err(|e| CallError::Decode(e.to_string()))?;
        let resp = self
            .http
            .post(format!("{}/store/v1/{}", self.base, M::NAME))
            .bearer_auth(&self.token)
            .header(REPLICA_HEADER, self.replica.to_string())
            .header(reqwest::header::CONTENT_TYPE, "application/cbor")
            .body(body)
            .send()
            .await
            .map_err(CallError::Unreachable)?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(CallError::Unreachable)?;
        if status != reqwest::StatusCode::OK {
            return Err(CallError::Refused {
                status,
                body: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        ciborium::from_reader(bytes.as_ref()).map_err(|e| CallError::Decode(e.to_string()))
    }

    /// Follows the event stream, calling `on` for each write's events, until
    /// the connection fails or goes quiet for longer than the keepalive.
    pub async fn follow_events(&self, mut on: impl FnMut(Published)) -> Result<(), CallError> {
        let resp = self
            .streaming
            .get(format!("{}/store/v1/events", self.base))
            .bearer_auth(&self.token)
            .header(REPLICA_HEADER, self.replica.to_string())
            .send()
            .await
            .map_err(CallError::Unreachable)?;
        if resp.status() != reqwest::StatusCode::OK {
            return Err(CallError::Refused {
                status: resp.status(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        let quiet = Duration::from_secs(KEEPALIVE_SECS * 3);
        loop {
            let chunk = match tokio::time::timeout(quiet, stream.next()).await {
                Ok(Some(chunk)) => chunk.map_err(CallError::Unreachable)?,
                Ok(None) => return Ok(()),
                Err(_) => return Err(CallError::Decode("event stream went quiet".into())),
            };
            buf.extend_from_slice(&chunk);
            while let Some(frame) = wire::decode_frame(&mut buf) {
                if let Some(published) = frame.map_err(CallError::Decode)? {
                    on(published);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// Proves that `ubs-server` release builds (which depend on `ubs-store-proto/client`,
    /// not `ubs-cli`) negotiate hybrid post-quantum TLS first when talking to a remote store.
    #[test]
    fn tls_prefers_post_quantum_key_exchange() {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        assert_eq!(
            provider.kx_groups[0].name(),
            rustls::NamedGroup::X25519MLKEM768
        );
    }
}
