//! Devices (JSON).

use serde::{Deserialize, Serialize};

use crate::{Timestamp, b64, b64_opt};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Browser {
    Firefox,
    Chrome,
    Other,
}

/// A device's name and browser, and whether it accepts files. Only ever stored
/// sealed under the account key; the server holds an opaque blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceMeta {
    pub name: String,
    pub browser: Browser,
    /// The device lets the account's other devices send it files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files: bool,
}

/// What a signed-in device offering a pairing tells the joining device: its own
/// details and the account's login. Sealed under the pairing code's secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingOfferMeta {
    pub login: String,
    #[serde(flatten)]
    pub device: DeviceMeta,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Device {
    pub id: String,
    /// The device's `DeviceMeta`, sealed under the account key. Absent until the
    /// device has set it.
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub meta: Option<Vec<u8>>,
    pub last_seen: Timestamp,
    pub current: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SetDeviceMeta {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub meta: Vec<u8>,
}
