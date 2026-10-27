//! Cryptography for Universal Browser Sync.
//!
//! Key hierarchy:
//!
//! ```text
//! passphrase ──Argon2id(salt)──► master ──HKDF──┬─► auth_key  (sent to server, which hashes it)
//!                                               └─► kek       (wraps the account key; never leaves the client)
//! recovery key ──HKDF──► recovery kek (second wrap of the account key)
//! account key ──HKDF("ubs/v1/coll/<name>")──► collection enc key + mac key
//! ```
//!
//! Every ciphertext is an [envelope](aead): `version || nonce || XChaCha20-Poly1305(ct)`,
//! bound to its context through associated data.

mod aead;
mod error;
mod file;
mod kdf;
mod keys;
pub mod pairing;
mod record;

pub use error::{Error, Result};
pub use file::{FILE_CHUNK_LEN, FileKey, file_chunk_count};
pub use kdf::{KdfAlg, KdfParams, LoginKeys, derive_login_keys, generate_salt};
pub use keys::{AccountKey, Kek, RecoveryKey};
pub use record::CollectionKeys;

/// Length of every symmetric key in the system.
pub const KEY_LEN: usize = 32;
