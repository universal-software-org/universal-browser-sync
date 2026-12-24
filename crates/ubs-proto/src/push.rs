//! Push over WebSocket at `/v1/ws`.

use serde::{Deserialize, Serialize};

/// WebSocket close codes the push endpoint ends a connection with (the private range, 4000-4999). The extension mirrors the ones it acts
/// on (`extension/src/background/push.ts`); `docs/protocol.md` lists them all.
pub mod close_code {
    pub const UNAUTHORIZED: u16 = 4401;
    pub const REVOKED: u16 = 4403;
    /// The account moved to another cell; the close reason is the cell.
    pub const MOVED: u16 = 4421;
    pub const TOO_MANY: u16 = 4429;
}

// ---- push (JSON over WebSocket at /v1/ws) ----
//
// The client authenticates with its first message ([`ClientMessage::Auth`]);
// browsers cannot set headers on a WebSocket, and a token in the URL would end
// up in access logs. Push messages carry no data, only "go fetch".

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Auth {
        token: String,
        #[serde(flatten)]
        options: PushOptions,
    },
    /// Replaces [`PushOptions::watch`].
    Watch { collections: Vec<String> },
    /// Replaces [`PushOptions::keepalive_ms`].
    Keepalive { ms: u32 },
    /// Keeps the connection (and a Chrome MV3 service worker) alive; answered with `Pong`.
    Ping,
}

/// The most a client can ask for in [`PushOptions::keepalive_ms`].
pub const MAX_KEEPALIVE_MS: u32 = 300_000;

/// What a client asks of its push channel. Leaving everything out gives JSON messages only.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PushOptions {
    /// `"server"` asks the server to send a 1-byte text frame every 25s (keeping Chrome MV3
    /// service workers alive) instead of WebSocket ping frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepalive: Option<String>,
    /// How long the channel may be quiet before such a frame, for a client that knows its network
    /// allows more than the server's own pace (which is the least, and [`MAX_KEEPALIVE_MS`] the most).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepalive_ms: Option<u32>,
    /// The client sends its API requests over this connection too, as [`TunnelRequest`]s, and gets
    /// `ready` as a [`TunnelMessage`] holding the state a full sync would ask for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requests: bool,
    /// Stands in for the `X-UBS-Client` header of those requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// The collections it wants to hear about; without a list, all of them. [`ClientMessage::Watch`]
    /// changes it later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<Vec<String>>,
    /// As in [`crate::StateQuery`], for the state in `ready`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known: Option<String>,
}

/// A small write to a collection, sent along with the news of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordChange {
    pub collection: String,
    /// The collection's last-modified time before the write. For a client that has read exactly up
    /// to here, `page` is what a pull would get; any other has to pull.
    pub since: crate::Timestamp,
    pub page: crate::RecordPage,
}

/// The most payload bytes a [`RecordChange`] carries. Larger writes are only announced.
pub const MAX_INLINE_CHANGE: usize = 16 * 1024;

/// An API request sent over the push channel: a binary frame of CBOR. It is handled exactly as the
/// same request over HTTP would be, for the device the channel belongs to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunnelRequest {
    /// Chosen by the client, not 0; the answer carries it.
    pub id: u32,
    pub method: String,
    /// With the query, as in `/v1/collections/history?since=0`.
    pub path: String,
    /// `X-If-Unmodified-Since`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<crate::Timestamp>,
    /// The body is JSON rather than CBOR.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub json: bool,
    #[serde(default, with = "serde_bytes", skip_serializing_if = "Vec::is_empty")]
    pub body: Vec<u8>,
}

/// A binary frame from the server on a channel opened with [`PushOptions::requests`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TunnelMessage {
    /// Replaces [`PushMessage::Ready`]. No `state` if it would be too large to send here.
    Ready {
        state: Option<Box<crate::StateResponse>>,
    },
    /// Replaces [`PushMessage::Changed`] for a small write.
    Records(Box<RecordChange>),
    /// Replaces [`PushMessage::Command`].
    Command(Box<crate::Command>),
    /// The answer to a [`TunnelRequest`]. Status 0: this one can't be handled here; ask over HTTP.
    Reply {
        id: u32,
        status: u16,
        #[serde(default, with = "serde_bytes")]
        body: Vec<u8>,
    },
}

/// The largest [`TunnelRequest`] frame a server takes. Larger requests go over HTTP.
pub const MAX_TUNNEL_REQUEST: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PushMessage {
    /// Authentication succeeded; events follow.
    Ready,
    /// Another device changed these collections. An empty list means "anything
    /// may have changed" (e.g. events were dropped), so sync everything.
    Changed {
        collections: Vec<String>,
    },
    /// A command is waiting at `GET /v1/commands`.
    Command,
    /// This device was revoked; the server closes the connection next.
    DeviceRevoked,
    /// The account moved to another cell; the server closes the connection
    /// next (4421). Put the cell in front of the token's secret and reconnect.
    AccountMoved {
        cell: String,
    },
    Pong,
}
