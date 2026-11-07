//! Accounts and authentication (JSON).

use serde::{Deserialize, Serialize};

use crate::b64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct KdfParams {
    /// Which KDF, such as `argon2id`. Clients know the names; the server only
    /// checks that it's one they know.
    pub alg: String,
    pub m_cost: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl From<&ubs_crypto::KdfParams> for KdfParams {
    fn from(kdf: &ubs_crypto::KdfParams) -> Self {
        KdfParams {
            alg: kdf.alg.as_str().into(),
            m_cost: kdf.m_cost,
            t_cost: kdf.t_cost,
            p_cost: kdf.p_cost,
        }
    }
}

/// Fails for an algorithm name this build doesn't know.
impl TryFrom<&KdfParams> for ubs_crypto::KdfParams {
    type Error = ubs_crypto::Error;

    fn try_from(kdf: &KdfParams) -> Result<Self, Self::Error> {
        Ok(ubs_crypto::KdfParams {
            alg: ubs_crypto::KdfAlg::parse(&kdf.alg)?,
            m_cost: kdf.m_cost,
            t_cost: kdf.t_cost,
            p_cost: kdf.p_cost,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PreloginRequest {
    pub login: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PreloginResponse {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub salt: Vec<u8>,
    pub kdf: KdfParams,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SignupRequest {
    pub login: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub salt: Vec<u8>,
    pub kdf: KdfParams,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub auth_key: Vec<u8>,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak: Vec<u8>,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak_recovery: Vec<u8>,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub recovery_auth_key: Vec<u8>,
    pub invite: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LoginRequest {
    pub login: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub auth_key: Vec<u8>,
}

/// Returned by signup and login: everything a device needs to unlock and sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionResponse {
    pub account_id: String,
    pub device_id: String,
    pub device_token: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak: Vec<u8>,
}

/// The account's key material, so devices can follow passphrase changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountKeys {
    pub login: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub salt: Vec<u8>,
    pub kdf: KdfParams,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountUsage {
    pub used_bytes: i64,
    pub quota_bytes: i64,
    /// Collections this account may not grow: uploads that would are refused
    /// with `403 collection_denied`. What they hold can still be read and deleted.
    pub denied_collections: Vec<String>,
    /// The longest the server keeps a record, in days: longer TTLs are cut to it.
    pub retention_days: u32,
    /// The largest file a device may send; 0 when this account can't send files.
    pub max_file_bytes: i64,
}

/// New passphrase material: replaces the salt, KDF parameters, auth key and
/// the passphrase-wrapped account key. The recovery wrap is unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NewPassphrase {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub salt: Vec<u8>,
    pub kdf: KdfParams,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub auth_key: Vec<u8>,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ChangePassphraseRequest {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub current_auth_key: Vec<u8>,
    pub new: NewPassphrase,
    /// Sign out every other device, e.g. after a suspected compromise.
    #[serde(default)]
    pub revoke_other_devices: bool,
}

/// Deleting an account needs the passphrase as well as a device token, so a
/// stolen token alone cannot destroy the account.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DeleteAccountRequest {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub auth_key: Vec<u8>,
}

/// Step 1 of recovery: prove the recovery key, receive the account key wrapped by it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecoverStartRequest {
    pub login: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub recovery_auth_key: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecoverStartResponse {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak_recovery: Vec<u8>,
}

/// Step 2 of recovery: set a new passphrase and register this device.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecoverFinishRequest {
    pub login: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub recovery_auth_key: Vec<u8>,
    pub new: NewPassphrase,
}
