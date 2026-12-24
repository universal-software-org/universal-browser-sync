//! API requests sent over the push channel ([`TunnelRequest`]), so a browser needs one connection.
//!
//! Each request runs through the same router as an HTTP one, rate limits, version check and handlers
//! included, with the headers the client would have sent. The channel's token is checked again for
//! every request, so a revoked device or a moved account is answered as over HTTP.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::extract::ws::Message;
use axum::http::{HeaderValue, Method, Request, header};
use tower::ServiceExt;
use ubs_proto::{MAX_TUNNEL_REQUEST, TunnelMessage, TunnelRequest, frame};

use crate::cbor;
use crate::routes::records::IF_UNMODIFIED_SINCE;
use crate::version::CLIENT_HEADER;

/// The largest frame the server sends. A larger answer has to be fetched over HTTP, which streams
/// it instead of holding all of it for one slow connection.
pub const MAX_FRAME: usize = 256 * 1024;
/// Requests of one channel handled at once; more wait in its socket.
pub const MAX_AT_ONCE: usize = 8;

/// The router requests go to, put into the push request's extensions by [`crate::app`].
#[derive(Clone)]
pub struct Tunnel(pub Router);

/// A channel's way into the API.
pub struct Requests {
    pub router: Router,
    /// `Bearer <token>`.
    pub authorization: HeaderValue,
    pub client: Option<HeaderValue>,
    /// The address the channel's own request counted for.
    pub ip: IpAddr,
}

/// Paths a channel may ask for: the API, but not another push channel, nor files, whose chunks
/// would hold everything else up.
fn allowed(path: &str) -> bool {
    path.starts_with("/v1/") && path != "/v1/ws" && !path.starts_with("/v1/blobs/")
}

impl Requests {
    /// Answers one request; `None` if the frame isn't one.
    pub async fn answer(&self, frame: &[u8]) -> Option<Message> {
        let message = frame::unpack(frame, MAX_TUNNEL_REQUEST)?;
        let request: TunnelRequest = ciborium::from_reader(&*message).ok()?;
        let id = request.id;
        let (status, body) = self.run(request).await.unwrap_or_default();
        encode(&TunnelMessage::Reply { id, status, body }).or_else(|| {
            encode(&TunnelMessage::Reply {
                id,
                status: 0,
                body: vec![],
            })
        })
    }

    async fn run(&self, request: TunnelRequest) -> Option<(u16, Vec<u8>)> {
        let method: Method = request.method.parse().ok()?;
        let uri: axum::http::Uri = request.path.parse().ok()?;
        if uri.authority().is_some() || !allowed(uri.path()) {
            return None;
        }
        let mut http = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, self.authorization.clone())
            // Only read where a proxy is trusted, which is then where `ip` came from.
            .header("x-forwarded-for", self.ip.to_string())
            .extension(ConnectInfo(SocketAddr::new(self.ip, 0)));
        if let Some(client) = &self.client {
            http = http.header(CLIENT_HEADER, client.clone());
        }
        if let Some(since) = request.since {
            http = http.header(IF_UNMODIFIED_SINCE, since);
        }
        if !request.body.is_empty() {
            let kind = if request.json {
                "application/json"
            } else {
                cbor::CONTENT_TYPE
            };
            http = http.header(header::CONTENT_TYPE, kind);
        }
        let http = http.body(Body::from(request.body)).ok()?;
        let response = self.router.clone().oneshot(http).await.ok()?;
        let status = response.status().as_u16();
        // Too large: only a read can be, so asking again over HTTP repeats nothing.
        let body = axum::body::to_bytes(response.into_body(), MAX_FRAME)
            .await
            .ok()?;
        Some((status, body.into()))
    }
}

/// A message as a frame, unless it is too large for one.
pub fn encode(message: &TunnelMessage) -> Option<Message> {
    let mut buf = Vec::new();
    ciborium::into_writer(message, &mut buf).ok()?;
    (buf.len() <= MAX_FRAME).then(|| Message::Binary(frame::pack(buf).into()))
}
