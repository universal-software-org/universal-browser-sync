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
pub mod compress;
mod error;
mod file;
mod kdf;
mod keys;
mod labels;
pub mod pairing;
pub mod queue;
mod record;

pub use aead::{ENVELOPE_OVERHEAD, ENVELOPE_V2};
pub use error::{Error, Result};
pub use file::{FILE_CHUNK_LEN, FileKey, file_chunk_count};
pub use kdf::{KdfAlg, KdfParams, LoginKeys, derive_login_keys, generate_salt};
pub use keys::{AccountKey, Kek, RecoveryKey};
pub use record::CollectionKeys;

/// `N` bytes from the system random number generator (which cannot fail on the platforms this runs on).
pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("system random number generator");
    bytes
}

/// Length of every symmetric key in the system.
pub const KEY_LEN: usize = 32;
