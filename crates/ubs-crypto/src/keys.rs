//! The account key, the keys that wrap it, and the human-readable recovery key.

use data_encoding::BASE32_NOPAD;
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::record::CollectionKeys;
use crate::{Error, KEY_LEN, Result, aead};

const WRAP_AAD_LABEL: &str = "ubs/v1/wrap/ak";
const RECOVERY_CHECK_LABEL: &[u8] = b"ubs/v1/recovery-check";
/// Checksum bytes after the recovery key: 32 + 3 bytes is exactly 56 base32 characters.
const RECOVERY_CHECK_LEN: usize = 3;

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

/// Random 256-bit recovery secret, shown to the user once as grouped base32
/// with a checksum, so a mistyped key is caught before it is sent anywhere.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct RecoveryKey([u8; KEY_LEN]);

impl RecoveryKey {
    pub fn generate() -> Self {
        let mut key = [0u8; KEY_LEN];
        getrandom::fill(&mut key).expect("system random number generator");
        RecoveryKey(key)
    }

    fn checksum(key: &[u8; KEY_LEN]) -> [u8; RECOVERY_CHECK_LEN] {
        let digest = Sha256::new()
            .chain_update(RECOVERY_CHECK_LABEL)
            .chain_update(key)
            .finalize();
        digest[..RECOVERY_CHECK_LEN]
            .try_into()
            .expect("SHA-256 is longer than the checksum")
    }

    /// Formats as `XXXX-XXXX-...`: the key and a 24-bit checksum, 56 base32
    /// characters in 14 groups of four.
    pub fn to_display(&self) -> String {
        let mut bytes = Zeroizing::new([0u8; KEY_LEN + RECOVERY_CHECK_LEN]);
        bytes[..KEY_LEN].copy_from_slice(&self.0);
        bytes[KEY_LEN..].copy_from_slice(&Self::checksum(&self.0));
        let encoded = Zeroizing::new(BASE32_NOPAD.encode(bytes.as_ref()));
        encoded
            .as_bytes()
            .chunks(4)
            .map(|c| std::str::from_utf8(c).expect("base32 is ASCII"))
            .collect::<Vec<_>>()
            .join("-")
    }

    /// Parses user input, ignoring case, spaces and dashes. A typo fails the
    /// checksum with [`Error::MalformedKey`].
    pub fn parse(input: &str) -> Result<Self> {
        let normalized: Zeroizing<String> = Zeroizing::new(
            input
                .chars()
                .filter(|c| !c.is_whitespace() && *c != '-')
                .map(|c| c.to_ascii_uppercase())
                .collect(),
        );
        let bytes = Zeroizing::new(
            BASE32_NOPAD
                .decode(normalized.as_bytes())
                .map_err(|_| Error::MalformedKey)?,
        );
        if bytes.len() != KEY_LEN + RECOVERY_CHECK_LEN {
            return Err(Error::MalformedKey);
        }
        let (key, check) = bytes.split_at(KEY_LEN);
        let key: [u8; KEY_LEN] = key.try_into().expect("split at the key length");
        let out = RecoveryKey(key);
        if Self::checksum(&out.0)[..] != *check {
            return Err(Error::MalformedKey);
        }
        Ok(out)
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
