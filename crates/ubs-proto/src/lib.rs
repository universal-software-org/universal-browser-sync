//! Wire types for the `/v1` API.
//!
//! Control endpoints speak JSON, where binary fields are base64 (see [`b64`]).
//! Record and command bodies speak CBOR, where the same `Vec<u8>` fields travel
//! as raw byte strings.

use serde::{Deserialize, Serialize};

pub mod collections {
    pub const BOOKMARKS: &str = "bookmarks";
    pub const HISTORY: &str = "history";
    pub const TABS: &str = "tabs";
    pub const ALL: [&str; 3] = [BOOKMARKS, HISTORY, TABS];
}

/// Milliseconds since the Unix epoch, assigned by the server. Server timestamps
/// are monotonic per account, so they double as sync cursors.
pub type Timestamp = i64;

// ---- accounts & auth (JSON) ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KdfParams {
    pub m_cost: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreloginRequest {
    pub login: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreloginResponse {
    #[serde(with = "b64")]
    pub salt: Vec<u8>,
    pub kdf: KdfParams,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignupRequest {
    pub login: String,
    #[serde(with = "b64")]
    pub salt: Vec<u8>,
    pub kdf: KdfParams,
    #[serde(with = "b64")]
    pub auth_key: Vec<u8>,
    #[serde(with = "b64")]
    pub wrapped_ak: Vec<u8>,
    #[serde(with = "b64")]
    pub wrapped_ak_recovery: Vec<u8>,
    pub invite: Option<String>,
    pub device: NewDevice,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginRequest {
    pub login: String,
    #[serde(with = "b64")]
    pub auth_key: Vec<u8>,
    pub device: NewDevice,
}

/// Returned by signup and login: everything a device needs to unlock and sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionResponse {
    pub account_id: String,
    pub device_id: String,
    pub device_token: String,
    #[serde(with = "b64")]
    pub wrapped_ak: Vec<u8>,
}

// ---- devices (JSON) ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Browser {
    Firefox,
    Chrome,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewDevice {
    pub name: String,
    pub browser: Browser,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub browser: Browser,
    pub last_seen: Timestamp,
    pub current: bool,
}

// ---- records (CBOR) ----

/// A stored record as returned by the server. `payload` is an encrypted
/// envelope, empty for tombstones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub modified: Timestamp,
    pub schema: u16,
    pub deleted: bool,
    #[serde(with = "serde_bytes")]
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordUpload {
    pub id: String,
    pub schema: u16,
    pub deleted: bool,
    #[serde(with = "serde_bytes")]
    pub payload: Vec<u8>,
    /// Seconds until the server may purge the record; `None` keeps it forever.
    pub ttl_secs: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordPage {
    pub records: Vec<Record>,
    /// The collection's last-modified time when the page was read.
    pub last_modified: Timestamp,
    /// Pass back as `offset` to fetch the next page; `None` when done.
    pub next_offset: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadResult {
    /// New last-modified time of the collection; also the `modified` of every uploaded record.
    pub modified: Timestamp,
}

// ---- send tab (CBOR) ----

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandUpload {
    #[serde(with = "serde_bytes")]
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Command {
    pub id: String,
    pub sender_device: String,
    pub created: Timestamp,
    #[serde(with = "serde_bytes")]
    pub payload: Vec<u8>,
}

// ---- push (JSON over WebSocket) ----

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PushMessage {
    Changed { collections: Vec<String> },
    Command,
    DeviceRevoked,
}

/// Standard base64 for binary fields in JSON bodies.
pub mod b64 {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        STANDARD.decode(s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_binary_fields_are_base64() {
        let r = PreloginResponse { salt: vec![0, 1, 2, 255], kdf: KdfParams { m_cost: 1, t_cost: 2, p_cost: 3 } };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains(r#""salt":"AAEC/w==""#), "{json}");
        let back: PreloginResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back.salt, r.salt);
    }

    #[test]
    fn push_message_is_tagged() {
        let json = serde_json::to_string(&PushMessage::Changed { collections: vec!["tabs".into()] }).unwrap();
        assert_eq!(json, r#"{"type":"changed","collections":["tabs"]}"#);
    }
}
