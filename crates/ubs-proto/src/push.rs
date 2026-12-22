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
        /// Opt-in keepalive mode. `"server"` asks the server to send a 1-byte
        /// text frame every 25s (keeping Chrome MV3 service workers alive)
        /// instead of bidirectional JSON ping/pong + WebSocket Ping frames.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keepalive: Option<String>,
    },
    /// Keeps the connection (and a Chrome MV3 service worker) alive; answered with `Pong`.
    Ping,
}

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
