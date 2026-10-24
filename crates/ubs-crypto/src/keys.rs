//! The account key, the keys that wrap it, and the human-readable recovery key.

use data_encoding::BASE32_NOPAD;
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::record::CollectionKeys;
use crate::{Error, KEY_LEN, Result, aead};

const WRAP_AAD_LABEL: &str = "ubs/v1/wrap/ak";

/// Root secret of an account. Every data key is derived from it.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct AccountKey([u8; KEY_LEN]);

impl AccountKey {
    pub fn generate() -> Self {
        let mut key = [0u8; KEY_LEN];
        getrandom::fill(&mut key).expect("system random number generator");
        AccountKey(key)
    }

    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        AccountKey(bytes)
    }

    pub fn from_slice(bytes: &[u8]) -> Result<Self> {
        Ok(AccountKey(
            bytes.try_into().map_err(|_| Error::MalformedKey)?,
        ))
    }

    pub fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    pub fn collection_keys(&self, collection: &str) -> CollectionKeys {
        CollectionKeys::derive(&self.0, collection)
    }
}

impl std::fmt::Debug for AccountKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccountKey(..)")
    }
}

/// Key-encryption key: wraps the [`AccountKey`] for storage on the server.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct Kek([u8; KEY_LEN]);

impl Kek {
    pub(crate) fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Kek(bytes)
    }

    pub fn wrap(&self, account_key: &AccountKey) -> Vec<u8> {
        aead::seal(&self.0, &aead::aad(WRAP_AAD_LABEL, &[]), &account_key.0)
    }

    pub fn unwrap(&self, wrapped: &[u8]) -> Result<AccountKey> {
        let mut plain = aead::open(&self.0, &aead::aad(WRAP_AAD_LABEL, &[]), wrapped)?;
        let key = AccountKey::from_slice(&plain);
        plain.zeroize();
        key
    }
}

/// Random 256-bit recovery secret, shown to the user once as grouped base32.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct RecoveryKey([u8; KEY_LEN]);

impl RecoveryKey {
    pub fn generate() -> Self {
        let mut key = [0u8; KEY_LEN];
        getrandom::fill(&mut key).expect("system random number generator");
        RecoveryKey(key)
    }

    /// Formats as `XXXX-XXXX-...` (52 base32 characters in groups of four).
    pub fn to_display(&self) -> String {
        let encoded = BASE32_NOPAD.encode(&self.0);
        encoded
            .as_bytes()
            .chunks(4)
            .map(|c| std::str::from_utf8(c).expect("base32 is ASCII"))
            .collect::<Vec<_>>()
            .join("-")
    }

    /// Parses user input, ignoring case, spaces and dashes.
    pub fn parse(input: &str) -> Result<Self> {
        let normalized: String = input
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let mut bytes = BASE32_NOPAD
            .decode(normalized.as_bytes())
            .map_err(|_| Error::MalformedKey)?;
        let key = bytes.as_slice().try_into().map_err(|_| Error::MalformedKey);
        bytes.zeroize();
        Ok(RecoveryKey(key?))
    }

    /// Proves possession of the recovery key to the server (which stores only
    /// a hash), so a user who forgot the passphrase can still authenticate.
    pub fn auth_key(&self) -> zeroize::Zeroizing<[u8; KEY_LEN]> {
        let mut key = zeroize::Zeroizing::new([0u8; KEY_LEN]);
        Hkdf::<Sha256>::new(None, &self.0)
            .expand(b"ubs/v1/recovery-auth", key.as_mut())
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        key
    }

    /// The KEK this recovery key wraps the account key with.
    pub fn kek(&self) -> Kek {
        let mut kek = [0u8; KEY_LEN];
        Hkdf::<Sha256>::new(None, &self.0)
            .expand(b"ubs/v1/recovery-kek", &mut kek)
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        let out = Kek(kek);
        kek.zeroize();
        out
    }
}
