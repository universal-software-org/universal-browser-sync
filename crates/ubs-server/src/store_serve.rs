//! `ubs-server store-serve`: serves a store over [`ubs_store_proto::wire`],
//! so sync servers with `UBS_STORE=remote` can share it.
//!
//! It is the reference implementation of the protocol, on SQLite: the
//! conformance tests run against it, and it shows the stateless servers in
//! front of one store working before a storage service built for scale
//! replaces it. Keep it private; every request needs
//! `Authorization: Bearer <UBS_STORE_TOKEN>`.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;
use ubs_store_proto::wire::{self, KEEPALIVE_SECS, Method, Published, REPLICA_HEADER};
use ubs_store_proto::{Committed, StoreError};
use uuid::Uuid;

use crate::error::ApiResult;
use crate::store::Store;

/// The fewest characters accepted in `UBS_STORE_TOKEN`.
pub const MIN_TOKEN_LEN: usize = 32;

/// An import holds an account's whole quota, and then some.
const MAX_REQUEST_BYTES: usize = 1 << 30;

/// Frames waiting for a slow follower before it misses some.
const EVENT_BUFFER: usize = 4096;

#[derive(Clone)]
pub(crate) struct Served {
    pub(crate) store: Store,
    /// Encoded frames of committed writes' events.
    events: broadcast::Sender<Arc<Vec<u8>>>,
    /// SHA-256 of the token: comparing digests leaks nothing about it through timing.
    token_hash: Arc<[u8; 32]>,
}

/// Router for `store-serve`.
pub fn store_app(store: Store, token: &str) -> Router {
    let served = Served {
        store,
        events: broadcast::channel(EVENT_BUFFER).0,
        token_hash: Arc::new(Sha256::digest(token.as_bytes()).into()),
    };
    crate::store::serve_methods(Router::new())
        .route("/store/v1/events", get(events))
        .layer(middleware::from_fn_with_state(
            served.clone(),
            require_token,
        ))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(served)
}

async fn require_token(State(served): State<Served>, req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| <[u8; 32]>::from(Sha256::digest(t.as_bytes())));
    if given.as_ref() != Some(&*served.token_hash) {
        return (StatusCode::UNAUTHORIZED, "wrong store token").into_response();
    }
    next.run(req).await
}

/// A request body that isn't the method's request.
pub(crate) struct Undecodable(String);

impl IntoResponse for Undecodable {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, self.0).into_response()
    }
}

impl Served {
    pub(crate) fn decode<M: Method>(&self, body: &[u8]) -> Result<M, Undecodable> {
        ciborium::from_reader(body)
            .map_err(|e| Undecodable(format!("{} request doesn't decode: {e}", M::NAME)))
    }

    /// Answers a call, and sends its events to every follower.
    pub(crate) async fn reply<T: Serialize>(
        &self,
        headers: &HeaderMap,
        result: ApiResult<Committed<T>>,
    ) -> Response {
        let reply: wire::Reply<T> = result.map_err(StoreError::from);
        if let Ok(committed) = &reply
            && !committed.events.is_empty()
        {
            let origin = headers
                .get(REPLICA_HEADER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<Uuid>().ok());
            let frame = wire::encode_frame(&Published {
                origin,
                events: committed.events.clone(),
            });
            // No followers is fine: nobody is connected to push.
            let _ = self.events.send(Arc::new(frame));
        }
        let mut body = Vec::new();
        ciborium::into_writer(&reply, &mut body).expect("CBOR into a Vec");
        ([(header::CONTENT_TYPE, "application/cbor")], body).into_response()
    }
}

/// `GET /store/v1/events`: every committed write's events from now on.
async fn events(State(served): State<Served>) -> Response {
    let rx = served.events.subscribe();
    let keepalive = tokio::time::interval(Duration::from_secs(KEEPALIVE_SECS));
    let stream =
        futures_util::stream::unfold((rx, keepalive), |(mut rx, mut keepalive)| async move {
            let frame = loop {
                tokio::select! {
                    frame = rx.recv() => match frame {
                        Ok(frame) => break Bytes::from(frame.as_ref().clone()),
                        // Too slow: it missed some. Devices catch up on their next sync.
                        Err(broadcast::error::RecvError::Lagged(missed)) => {
                            tracing::warn!(missed, "an event follower fell behind");
                        }
                        Err(broadcast::error::RecvError::Closed) => return None,
                    },
                    _ = keepalive.tick() => break Bytes::from_static(&[0, 0, 0, 0]),
                }
            };
            Some((Ok::<_, std::convert::Infallible>(frame), (rx, keepalive)))
        });
    (
        [(header::CONTENT_TYPE, "application/octet-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}
