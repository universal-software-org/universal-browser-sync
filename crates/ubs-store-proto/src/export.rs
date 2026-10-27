//! What a storage backend holds for an account, in a form any backend can
//! write and read back.
//!
//! An [`AccountExport`] is everything needed to carry on with an account on
//! another server: moving it between cells, or between kinds of backend, is an
//! export from one and an import into the other. It travels as CBOR, so the
//! ciphertext stays raw bytes. The server only ever held ciphertext and hashes,
//! so an export holds nothing more.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The version of [`AccountExport`] written now. Importers refuse others.
pub const EXPORT_FORMAT: u16 = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountExport {
    pub format: u16,
    pub account: Account,
    pub devices: Vec<Device>,
    pub collections: Vec<Collection>,
    pub records: Vec<Record>,
    /// Commands not yet delivered.
    pub commands: Vec<Command>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: Uuid,
    pub login: String,
    /// Argon2id PHC strings of the client's auth key and of the recovery key's.
    pub auth_hash: String,
    pub recovery_auth_hash: String,
    #[serde(with = "serde_bytes")]
    pub kdf_salt: Vec<u8>,
    pub kdf_alg: String,
    pub kdf_m_cost: i64,
    pub kdf_t_cost: i64,
    pub kdf_p_cost: i64,
    #[serde(with = "serde_bytes")]
    pub wrapped_ak: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub wrapped_ak_recovery: Vec<u8>,
    /// The highest timestamp given out, so `modified` stays monotonic after the move.
    pub last_modified: i64,
    pub used_bytes: i64,
    /// The account's own limits; each `None` is the server's default.
    pub limits: crate::AccountLimits,
    /// Kept, so devices see no restore and upload nothing again.
    pub sync_epoch: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub id: Uuid,
    /// Sealed under the account key; empty until the device sets it.
    #[serde(with = "serde_bytes")]
    pub meta: Vec<u8>,
    /// SHA-256 of the token's secret, so devices keep their tokens.
    #[serde(with = "serde_bytes")]
    pub token_hash: Vec<u8>,
    pub last_seen: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collection {
    pub name: String,
    pub last_modified: i64,
    pub tombstones_purged_until: i64,
    pub restored_until: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub collection: String,
    pub id: String,
    pub modified: i64,
    pub schema: i64,
    pub deleted: bool,
    #[serde(with = "serde_bytes")]
    pub payload: Vec<u8>,
    pub ttl_expires: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub id: Uuid,
    pub target_device: Uuid,
    pub sender_device: Uuid,
    #[serde(with = "serde_bytes")]
    pub payload: Vec<u8>,
    pub created_at: i64,
    pub expires_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_round_trip_through_cbor_with_raw_bytes() {
        let export = AccountExport {
            format: EXPORT_FORMAT,
            account: Account {
                id: Uuid::nil(),
                login: "a@example.com".into(),
                auth_hash: "$argon2id$...".into(),
                recovery_auth_hash: "$argon2id$...".into(),
                kdf_salt: vec![1; 16],
                kdf_alg: "argon2id".into(),
                kdf_m_cost: 65536,
                kdf_t_cost: 3,
                kdf_p_cost: 1,
                wrapped_ak: vec![2; 73],
                wrapped_ak_recovery: vec![3; 73],
                last_modified: 5,
                used_bytes: 300,
                limits: crate::AccountLimits {
                    retention_days: Some(365),
                    ..Default::default()
                },
                sync_epoch: "e".into(),
                created_at: 1,
            },
            devices: vec![],
            collections: vec![],
            records: vec![Record {
                collection: "tabs".into(),
                id: "t".into(),
                modified: 5,
                schema: 1,
                deleted: false,
                payload: vec![0xAB; 200],
                ttl_expires: Some(9),
            }],
            commands: vec![],
        };
        let mut bytes = Vec::new();
        ciborium::into_writer(&export, &mut bytes).unwrap();
        // A byte string (major type 2, one-byte length 200), not an array of integers.
        let mut raw = vec![0x58, 200];
        raw.extend([0xAB; 200]);
        assert!(bytes.windows(raw.len()).any(|w| w == raw));
        let back: AccountExport = ciborium::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(back, export);
    }
}
