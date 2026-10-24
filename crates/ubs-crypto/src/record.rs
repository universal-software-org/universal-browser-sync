//! Per-collection keys, opaque record IDs and record encryption.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{KEY_LEN, Result, aead};

const RECORD_AAD_LABEL: &str = "ubs/v1/rec";
/// 22 base64url characters = 132 bits of the HMAC, plenty to avoid collisions.
const RECORD_ID_LEN: usize = 22;

#[derive(Zeroize, ZeroizeOnDrop)]
pub struct CollectionKeys {
    #[zeroize(skip)]
    collection: String,
    enc: [u8; KEY_LEN],
    mac: [u8; KEY_LEN],
}

impl CollectionKeys {
    pub(crate) fn derive(account_key: &[u8; KEY_LEN], collection: &str) -> Self {
        let hk = Hkdf::<Sha256>::new(None, account_key);
        let mut okm = [0u8; KEY_LEN * 2];
        hk.expand_multi_info(&[b"ubs/v1/coll/", collection.as_bytes()], &mut okm)
            .expect("64 bytes is a valid HKDF-SHA256 output length");
        let mut keys = CollectionKeys {
            collection: collection.to_owned(),
            enc: [0; KEY_LEN],
            mac: [0; KEY_LEN],
        };
        keys.enc.copy_from_slice(&okm[..KEY_LEN]);
        keys.mac.copy_from_slice(&okm[KEY_LEN..]);
        okm.zeroize();
        keys
    }

    pub fn collection(&self) -> &str {
        &self.collection
    }

    /// Deterministic, opaque ID for a natural key such as a URL, so every device
    /// computes the same ID without the server learning the URL.
    pub fn record_id(&self, natural_id: &str) -> String {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.mac)
            .expect("HMAC accepts any key length");
        mac.update(natural_id.as_bytes());
        let digest = mac.finalize().into_bytes();
        let mut id = URL_SAFE_NO_PAD.encode(digest);
        id.truncate(RECORD_ID_LEN);
        id
    }

    /// Writes a padded (version 2) envelope; [`decrypt`](Self::decrypt) also reads
    /// the unpadded version 1 that older clients wrote.
    pub fn encrypt(&self, record_id: &str, schema_version: u16, plaintext: &[u8]) -> Vec<u8> {
        aead::seal_padded(&self.enc, &self.aad(record_id, schema_version), plaintext)
    }

    pub fn decrypt(
        &self,
        record_id: &str,
        schema_version: u16,
        envelope: &[u8],
    ) -> Result<Vec<u8>> {
        aead::open(&self.enc, &self.aad(record_id, schema_version), envelope)
    }

    /// Binds a ciphertext to its slot so the server cannot move it to another
    /// record, collection or schema version.
    fn aad(&self, record_id: &str, schema_version: u16) -> Vec<u8> {
        aead::aad(
            RECORD_AAD_LABEL,
            &[
                self.collection.as_bytes(),
                record_id.as_bytes(),
                &schema_version.to_be_bytes(),
            ],
        )
    }
}
