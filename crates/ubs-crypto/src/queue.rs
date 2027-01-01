//! Hybrid X25519 + ML-KEM-768 public-key sealing for the extension's local history queue.
//!
//! Visits are queued while the extension is locked (without the account key), so entries are
//! sealed to a long-lived public key whose private half is stored sealed under the account key.
//! One ephemeral hybrid encapsulation per background lifetime derives an XChaCha20-Poly1305 key,
//! so sealing each visit is a single symmetric encryption.

use std::collections::HashMap;

use hkdf::Hkdf;
use ml_kem::{
    B32, Ciphertext, Decapsulate, DecapsulationKey, EncapsulationKey, KeyExport, MlKem768, Seed,
};
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::pairing::{MLKEM768_CT_LEN, MLKEM768_EK_LEN, X25519_PUBLIC_KEY_LEN};
use crate::{Error, KEY_LEN, Result, aead, labels};

/// Format version byte prefixed to serialized queue keys and encapsulations.
pub const QUEUE_V1: u8 = 1;
const X25519_SECRET_LEN: usize = 32;
const MLKEM_SEED_LEN: usize = 64;

/// `[version(1) || x25519_pub(32) || mlkem768_ek(1184)]`.
pub const QUEUE_PUBLIC_KEY_LEN: usize = 1 + X25519_PUBLIC_KEY_LEN + MLKEM768_EK_LEN;
/// `[version(1) || x25519_secret(32) || mlkem768_seed(64)]`.
pub const QUEUE_PRIVATE_KEY_LEN: usize = 1 + X25519_SECRET_LEN + MLKEM_SEED_LEN;
/// `[version(1) || eph_x25519_pub(32) || mlkem768_ct(1088)]`.
pub const QUEUE_ENCAP_LEN: usize = 1 + X25519_PUBLIC_KEY_LEN + MLKEM768_CT_LEN;

fn encode_public(
    x25519_pk: &PublicKey,
    kem_ek: &EncapsulationKey<MlKem768>,
) -> [u8; QUEUE_PUBLIC_KEY_LEN] {
    let mut out = [0u8; QUEUE_PUBLIC_KEY_LEN];
    out[0] = QUEUE_V1;
    out[1..1 + X25519_PUBLIC_KEY_LEN].copy_from_slice(x25519_pk.as_bytes());
    out[1 + X25519_PUBLIC_KEY_LEN..].copy_from_slice(kem_ek.to_bytes().as_slice());
    out
}

fn derive_session_key(
    shared_x25519: &[u8; 32],
    ss_pq: &[u8],
    encap: &[u8],
    recipient_public: &[u8],
) -> Zeroizing<[u8; KEY_LEN]> {
    let mut ikm = Zeroizing::new(Vec::with_capacity(shared_x25519.len() + ss_pq.len()));
    ikm.extend_from_slice(shared_x25519);
    ikm.extend_from_slice(ss_pq);
    let hk = Hkdf::<Sha256>::new(Some(labels::QUEUE_SALT.as_bytes()), &ikm);
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    hk.expand_multi_info(
        &[labels::QUEUE_KEY.as_bytes(), encap, recipient_public],
        key.as_mut(),
    )
    .expect("32 bytes is a valid HKDF-SHA256 output length");
    key
}

/// Long-lived hybrid queue keypair. The public bytes stay in local storage; the private bytes are
/// sealed under the account key.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct QueueKeypair {
    x25519_secret: [u8; X25519_SECRET_LEN],
    mlkem_seed: [u8; MLKEM_SEED_LEN],
    #[zeroize(skip)]
    public_bytes: [u8; QUEUE_PUBLIC_KEY_LEN],
}

impl QueueKeypair {
    pub fn generate() -> Self {
        let x25519_secret: [u8; X25519_SECRET_LEN] = crate::random_bytes();
        let mlkem_seed: [u8; MLKEM_SEED_LEN] = crate::random_bytes();
        Self::from_parts(x25519_secret, mlkem_seed)
    }

    fn from_parts(
        x25519_secret: [u8; X25519_SECRET_LEN],
        mlkem_seed: [u8; MLKEM_SEED_LEN],
    ) -> Self {
        let x25519_sk = StaticSecret::from(x25519_secret);
        let x25519_pk = PublicKey::from(&x25519_sk);
        let kem_dk = DecapsulationKey::<MlKem768>::from_seed(Seed::from(mlkem_seed));
        let public_bytes = encode_public(&x25519_pk, kem_dk.encapsulation_key());

        QueueKeypair {
            x25519_secret,
            mlkem_seed,
            public_bytes,
        }
    }

    pub fn public_bytes(&self) -> &[u8; QUEUE_PUBLIC_KEY_LEN] {
        &self.public_bytes
    }

    pub fn private_bytes(&self) -> Zeroizing<[u8; QUEUE_PRIVATE_KEY_LEN]> {
        let mut out = Zeroizing::new([0u8; QUEUE_PRIVATE_KEY_LEN]);
        out[0] = QUEUE_V1;
        out[1..1 + X25519_SECRET_LEN].copy_from_slice(&self.x25519_secret);
        out[1 + X25519_SECRET_LEN..].copy_from_slice(&self.mlkem_seed);
        out
    }
}

/// Ephemeral sealing session: one hybrid encapsulation per background lifetime, reused to seal
/// many entries with fresh random 192-bit XChaCha20-Poly1305 nonces.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct QueueSealer {
    #[zeroize(skip)]
    encap: [u8; QUEUE_ENCAP_LEN],
    key: [u8; KEY_LEN],
}

impl QueueSealer {
    pub fn start(recipient_public: &[u8]) -> Result<Self> {
        if recipient_public.len() != QUEUE_PUBLIC_KEY_LEN {
            return Err(Error::MalformedKey);
        }
        if recipient_public[0] != QUEUE_V1 {
            return Err(Error::UnsupportedVersion(recipient_public[0]));
        }
        let recipient_x25519: [u8; X25519_PUBLIC_KEY_LEN] = recipient_public
            [1..1 + X25519_PUBLIC_KEY_LEN]
            .try_into()
            .map_err(|_| Error::MalformedKey)?;
        let recipient_ek_bytes = recipient_public[1 + X25519_PUBLIC_KEY_LEN..]
            .try_into()
            .map_err(|_| Error::MalformedKey)?;
        let recipient_ek = EncapsulationKey::<MlKem768>::new(&recipient_ek_bytes)
            .map_err(|_| Error::MalformedKey)?;

        let mut eph_bytes: [u8; X25519_SECRET_LEN] = crate::random_bytes();
        let eph_sk = StaticSecret::from(eph_bytes);
        eph_bytes.zeroize();
        let eph_pk = PublicKey::from(&eph_sk);

        let shared_x25519 = eph_sk.diffie_hellman(&PublicKey::from(recipient_x25519));
        if !shared_x25519.was_contributory() {
            return Err(Error::NonContributoryKey);
        }

        let mut m: [u8; 32] = crate::random_bytes();
        let (ct, mut ss_pq) = recipient_ek.encapsulate_deterministic(&B32::from(m));
        m.zeroize();

        let mut encap = [0u8; QUEUE_ENCAP_LEN];
        encap[0] = QUEUE_V1;
        encap[1..1 + X25519_PUBLIC_KEY_LEN].copy_from_slice(eph_pk.as_bytes());
        encap[1 + X25519_PUBLIC_KEY_LEN..].copy_from_slice(ct.as_slice());

        let key = derive_session_key(
            shared_x25519.as_bytes(),
            ss_pq.as_slice(),
            &encap,
            recipient_public,
        );
        ss_pq.zeroize();

        Ok(QueueSealer { encap, key: *key })
    }

    pub fn encap(&self) -> &[u8; QUEUE_ENCAP_LEN] {
        &self.encap
    }

    pub fn seal(&self, plaintext: &[u8]) -> Vec<u8> {
        aead::seal(
            &self.key,
            &aead::aad(labels::QUEUE_ENTRY, &[&self.encap]),
            plaintext,
        )
    }
}

/// Decapsulates session headers (cached per unique `encap`) and opens sealed queue entries.
pub struct QueueOpener {
    x25519_sk: StaticSecret,
    kem_dk: Box<DecapsulationKey<MlKem768>>,
    recipient_public: [u8; QUEUE_PUBLIC_KEY_LEN],
    sessions: HashMap<[u8; QUEUE_ENCAP_LEN], Zeroizing<[u8; KEY_LEN]>>,
}

impl QueueOpener {
    pub fn from_private_key(private_bytes: &[u8]) -> Result<Self> {
        if private_bytes.len() != QUEUE_PRIVATE_KEY_LEN {
            return Err(Error::MalformedKey);
        }
        if private_bytes[0] != QUEUE_V1 {
            return Err(Error::UnsupportedVersion(private_bytes[0]));
        }
        let mut x25519_secret: [u8; X25519_SECRET_LEN] = private_bytes[1..1 + X25519_SECRET_LEN]
            .try_into()
            .map_err(|_| Error::MalformedKey)?;
        let mut mlkem_seed: [u8; MLKEM_SEED_LEN] = private_bytes[1 + X25519_SECRET_LEN..]
            .try_into()
            .map_err(|_| Error::MalformedKey)?;

        let x25519_sk = StaticSecret::from(x25519_secret);
        let x25519_pk = PublicKey::from(&x25519_sk);
        let kem_dk = Box::new(DecapsulationKey::<MlKem768>::from_seed(Seed::from(
            mlkem_seed,
        )));
        x25519_secret.zeroize();
        mlkem_seed.zeroize();
        let recipient_public = encode_public(&x25519_pk, kem_dk.encapsulation_key());

        Ok(QueueOpener {
            x25519_sk,
            kem_dk,
            recipient_public,
            sessions: HashMap::new(),
        })
    }

    pub fn open(&mut self, encap: &[u8], envelope: &[u8]) -> Result<Vec<u8>> {
        if encap.len() != QUEUE_ENCAP_LEN {
            return Err(Error::MalformedEnvelope);
        }
        if encap[0] != QUEUE_V1 {
            return Err(Error::UnsupportedVersion(encap[0]));
        }
        let encap_arr: [u8; QUEUE_ENCAP_LEN] =
            encap.try_into().map_err(|_| Error::MalformedEnvelope)?;

        if !self.sessions.contains_key(&encap_arr) {
            let eph_x25519: [u8; X25519_PUBLIC_KEY_LEN] = encap_arr[1..1 + X25519_PUBLIC_KEY_LEN]
                .try_into()
                .map_err(|_| Error::MalformedEnvelope)?;
            let shared_x25519 = self.x25519_sk.diffie_hellman(&PublicKey::from(eph_x25519));
            if !shared_x25519.was_contributory() {
                return Err(Error::NonContributoryKey);
            }
            let ct = Ciphertext::<MlKem768>::try_from(&encap_arr[1 + X25519_PUBLIC_KEY_LEN..])
                .map_err(|_| Error::MalformedEnvelope)?;
            let mut ss_pq = self.kem_dk.decapsulate(&ct);
            let key = derive_session_key(
                shared_x25519.as_bytes(),
                ss_pq.as_slice(),
                &encap_arr,
                &self.recipient_public,
            );
            ss_pq.zeroize();
            self.sessions.insert(encap_arr, key);
        }

        let key = &self.sessions[&encap_arr];
        aead::open(
            key,
            &aead::aad(labels::QUEUE_ENTRY, &[&encap_arr]),
            envelope,
        )
    }
}
