#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("KDF parameters are below the allowed minimum")]
    WeakKdfParams,
    #[error("unsupported KDF algorithm")]
    UnsupportedKdf,
    #[error("invalid salt length")]
    InvalidSalt,
    #[error("key derivation failed")]
    Kdf,
    #[error("decryption failed")]
    Decrypt,
    #[error("unsupported envelope version {0}")]
    UnsupportedVersion(u8),
    #[error("malformed ciphertext envelope")]
    MalformedEnvelope,
    #[error("malformed key encoding")]
    MalformedKey,
    #[error("malformed pairing code")]
    MalformedPairingCode,
    #[error("peer public key is not contributory")]
    NonContributoryKey,
}

pub type Result<T> = std::result::Result<T, Error>;
