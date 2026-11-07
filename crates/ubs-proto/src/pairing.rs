//! Device pairing (JSON).

use serde::{Deserialize, Serialize};

use crate::accounts::AccountKeys;
use crate::{Timestamp, b64, b64_opt};

//
// The signed-in device offers, the new device joins (as Firefox does: the
// signed-in device shows the code, the new one scans it).
//
// 1. Existing device: POST /pairing with its details sealed under the code
//    secret and the hash of the code's join token. It shows the code
//    `CHANNEL.SECRET`; the server never sees the secret.
// 2. New device: POST /pairing/{id}/join (X-Pairing-Join: join token) with the
//    hash of its public key (a commitment), its sealed details and the hash of a
//    device token it made.
// 2b. Existing device, polling GET /pairing/{id}, sees the commitment and only
//    then POST /pairing/{id}/respond with its public key. The new device sees it
//    in GET /pairing/{id}/result (X-Pairing-Token) and only then POST
//    /pairing/{id}/reveal with its own key, which the existing device checks
//    against the commitment. Each key is fixed before the other is known, so a
//    relay that substitutes keys cannot tune them to make the short codes agree,
//    even if it learned the code's secret.
// 3. The new device shows the short code; the user types it on the existing
//    device, which polls GET /pairing/{id} to see the joiner.
// 4. Existing device: POST /pairing/{id}/complete with the account key sealed
//    to the new device; the server registers the new device.
// 5. New device: GET /pairing/{id}/result (X-Pairing-Token: its device token)
//    receives the sealed key and its session. The channel is then deleted.

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingOffer {
    /// The existing device's login, name and browser, sealed under the code's secret.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub meta: Vec<u8>,
    /// SHA-256 of the code's join token, which a joiner must present.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub join_hash: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingOffered {
    pub channel_id: String,
    pub expires: Timestamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingJoin {
    /// SHA-256 of the new device's public key. It commits to the key before it has seen the
    /// offering device's, and reveals it afterwards (`PairingReveal`), so a relay that
    /// substitutes keys cannot tune them to make the short codes agree.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub public_key_hash: Vec<u8>,
    /// SHA-256 of the device token the new device made for itself. The server
    /// never sees the token until the device uses it.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub token_hash: Vec<u8>,
    /// The new device's name and browser, sealed under the code's secret.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub meta: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingJoined {
    /// The existing device's sealed details, from its offer.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub existing_meta: Vec<u8>,
}

/// What the existing device sees while it waits for a joiner.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingStatus {
    /// What the joining device committed to; the key it reveals must hash to this.
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub new_public_key_hash: Option<Vec<u8>>,
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub new_public_key: Option<Vec<u8>>,
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub new_meta: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingRespond {
    /// The offering device's public key, sent only once a joiner has committed to its own.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub public_key: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingReveal {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub public_key: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingComplete {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub sealed: Vec<u8>,
}

/// What the new device sees while it waits for approval; all set once approved.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingResult {
    /// The offering device's public key, once it has answered the joiner's commitment.
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub existing_public_key: Option<Vec<u8>>,
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub sealed: Option<Vec<u8>>,
    pub session: Option<PairedSession>,
    pub keys: Option<AccountKeys>,
}

/// What a newly paired device is told. It made its own token, so none is returned.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairedSession {
    pub account_id: String,
    pub device_id: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak: Vec<u8>,
}
