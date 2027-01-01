//! Device pairing: an existing device hands the account key to a new device
//! through the server's relay, without the server being able to read or alter it.
//!
//! 1. The existing (signed-in) device generates a [`PairingKeypair`] and a
//!    [`PairingCode`] (relay channel ID + 128-bit secret) and shows the code as a
//!    QR code or text. It registers the channel with the hash of the code's
//!    [`join_token`](PairingCode::join_token), so a channel ID alone can't join.
//! 2. The new device scans or types the code, joins with the SHA-256 commitment of
//!    its hybrid X25519 + ML-KEM-768 public key, receives the offering device's key,
//!    and then reveals its own key (commit-then-reveal).
//! 3. Each side calls [`PairingKeypair::finish`]. The base key mixes the X25519
//!    result with the code secret and binds both full hybrid public keys into the
//!    six-digit [`PairingChannel::sas`].
//! 4. The new device shows [`PairingChannel::sas`] and the user types it on the
//!    existing device, which checks it against its own.
//! 5. The existing device seals the account key with [`PairingChannel::seal`],
//!    encapsulating an ML-KEM-768 shared secret bound in AAD.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use data_encoding::BASE32_NOPAD;
use hkdf::Hkdf;
use ml_kem::{
    B32, Ciphertext, Decapsulate, DecapsulationKey, EncapsulationKey, KeyExport, MlKem768, Seed,
};
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::labels;
use crate::{Error, KEY_LEN, Result, aead};

const CODE_SECRET_LEN: usize = 16;
pub const X25519_PUBLIC_KEY_LEN: usize = 32;
pub const MLKEM768_EK_LEN: usize = 1184;
pub const MLKEM768_CT_LEN: usize = 1088;
pub const PUBLIC_KEY_LEN: usize = X25519_PUBLIC_KEY_LEN + MLKEM768_EK_LEN;

/// What the existing device shows: `<channel_id>.<base32 secret>`.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct PairingCode {
    #[zeroize(skip)]
    channel_id: String,
    secret: [u8; CODE_SECRET_LEN],
}

impl PairingCode {
    /// A fresh secret whose channel the server has not assigned yet. The join
    /// token and device info need only the secret, so the offering device can
    /// send both when it asks for the channel, then [`assign`](Self::assign) it.
    pub fn generate() -> Self {
        PairingCode {
            channel_id: String::new(),
            secret: crate::random_bytes(),
        }
    }

    /// Sets the channel ID the server assigned. It must not contain `.`. Codes
    /// are case-insensitive, so it is normalized to upper case.
    pub fn assign(&mut self, channel_id: &str) -> Result<()> {
        if channel_id.is_empty() || channel_id.contains('.') {
            return Err(Error::MalformedPairingCode);
        }
        self.channel_id = channel_id.to_ascii_uppercase();
        Ok(())
    }

    /// [`generate`](Self::generate) then [`assign`](Self::assign).
    pub fn new(channel_id: &str) -> Result<Self> {
        let mut code = Self::generate();
        code.assign(channel_id)?;
        Ok(code)
    }

    pub fn channel_id(&self) -> &str {
        &self.channel_id
    }

    /// What the new device presents to join the channel. The existing device
    /// registers only its SHA-256, so the server can check a joiner without
    /// learning the secret, and knowing the channel ID alone is not enough.
    pub fn join_token(&self) -> String {
        let mut token = Zeroizing::new([0u8; KEY_LEN]);
        Hkdf::<Sha256>::new(None, &self.secret)
            .expand(labels::PAIR_JOIN.as_bytes(), token.as_mut())
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        URL_SAFE_NO_PAD.encode(token.as_ref())
    }

    /// Seals what `role`'s device tells the other one about itself (its name and
    /// browser; the existing device adds the account's login). The key comes from
    /// the code's secret alone, because the two devices have not exchanged keys
    /// yet; the server never sees the secret. The plaintext is padded, and the
    /// role is bound in as associated data, so one side's blob can't be passed
    /// off as the other's. (The key is already unique to this code.)
    pub fn seal_device_info(&self, role: Role, plaintext: &[u8]) -> Vec<u8> {
        aead::seal_padded(
            &self.device_info_key(),
            &Self::device_info_aad(role),
            plaintext,
        )
    }

    /// Opens what [`seal_device_info`](Self::seal_device_info) produced for `role`.
    pub fn open_device_info(&self, role: Role, envelope: &[u8]) -> Result<Vec<u8>> {
        aead::open_padded(
            &self.device_info_key(),
            &Self::device_info_aad(role),
            envelope,
        )
    }

    fn device_info_aad(role: Role) -> Vec<u8> {
        let role: &[u8] = match role {
            Role::NewDevice => b"new",
            Role::ExistingDevice => b"existing",
        };
        aead::aad(labels::PAIR_DEVICE_INFO, &[role])
    }

    fn device_info_key(&self) -> Zeroizing<[u8; KEY_LEN]> {
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        Hkdf::<Sha256>::new(None, &self.secret)
            .expand(labels::PAIR_DEVICE_INFO.as_bytes(), key.as_mut())
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        key
    }

    pub fn parse(input: &str) -> Result<Self> {
        // Typed from a screen or paper: spaces and dashes are separators, and 0, 1 and 8 (which
        // base32 never uses) can only be the O, I and B they look like.
        let input: String = input
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| match c {
                '0' => 'O',
                '1' => 'I',
                '8' => 'B',
                c => c,
            })
            .collect();
        let (channel_id, secret) = input.split_once('.').ok_or(Error::MalformedPairingCode)?;
        if channel_id.is_empty() {
            return Err(Error::MalformedPairingCode);
        }
        let mut bytes = BASE32_NOPAD
            .decode(secret.to_ascii_uppercase().as_bytes())
            .map_err(|_| Error::MalformedPairingCode)?;
        let secret = bytes
            .as_slice()
            .try_into()
            .map_err(|_| Error::MalformedPairingCode);
        bytes.zeroize();
        // Codes are base32, so accept them typed in any case.
        Ok(PairingCode {
            channel_id: channel_id.to_ascii_uppercase(),
            secret: secret?,
        })
    }
}

impl std::fmt::Display for PairingCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}.{}",
            self.channel_id,
            BASE32_NOPAD.encode(&self.secret)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    NewDevice,
    ExistingDevice,
}

/// Ephemeral hybrid X25519 + ML-KEM-768 key pair for one pairing attempt.
pub struct PairingKeypair {
    secret: StaticSecret,
    public: PublicKey,
    kem_dk: Box<DecapsulationKey<MlKem768>>,
}

impl PairingKeypair {
    pub fn generate() -> Self {
        let mut bytes: [u8; 32] = crate::random_bytes();
        let secret = StaticSecret::from(bytes);
        bytes.zeroize();
        let public = PublicKey::from(&secret);

        let mut seed_bytes: [u8; 64] = crate::random_bytes();
        let kem_dk = Box::new(DecapsulationKey::<MlKem768>::from_seed(Seed::from(
            seed_bytes,
        )));
        seed_bytes.zeroize();

        PairingKeypair {
            secret,
            public,
            kem_dk,
        }
    }

    /// Serialized public key: `x25519_pub (32 B) || mlkem768_ek (1184 B)`.
    pub fn public_bytes(&self) -> [u8; PUBLIC_KEY_LEN] {
        let mut out = [0u8; PUBLIC_KEY_LEN];
        out[..X25519_PUBLIC_KEY_LEN].copy_from_slice(self.public.as_bytes());
        out[X25519_PUBLIC_KEY_LEN..]
            .copy_from_slice(self.kem_dk.encapsulation_key().to_bytes().as_slice());
        out
    }

    pub fn finish(
        self,
        role: Role,
        code: &PairingCode,
        peer_public: &[u8],
    ) -> Result<PairingChannel> {
        if peer_public.len() != PUBLIC_KEY_LEN {
            return Err(Error::MalformedKey);
        }
        let (peer_x25519_bytes, peer_ek_bytes) = peer_public.split_at(X25519_PUBLIC_KEY_LEN);
        let peer_x25519: [u8; X25519_PUBLIC_KEY_LEN] = peer_x25519_bytes
            .try_into()
            .map_err(|_| Error::MalformedKey)?;
        let peer_ek_key = peer_ek_bytes.try_into().map_err(|_| Error::MalformedKey)?;
        let peer_ek = Box::new(
            EncapsulationKey::<MlKem768>::new(&peer_ek_key).map_err(|_| Error::MalformedKey)?,
        );

        let peer = PublicKey::from(peer_x25519);
        let shared = self.secret.diffie_hellman(&peer);
        if !shared.was_contributory() {
            return Err(Error::NonContributoryKey);
        }
        let own_pub = self.public_bytes();
        let (new_pub, existing_pub): (&[u8], &[u8]) = match role {
            Role::NewDevice => (&own_pub, peer_public),
            Role::ExistingDevice => (peer_public, &own_pub),
        };

        let mut ikm = [0u8; 32 + CODE_SECRET_LEN];
        ikm[..32].copy_from_slice(shared.as_bytes());
        ikm[32..].copy_from_slice(&code.secret);
        let hk = Hkdf::<Sha256>::new(Some(labels::PAIR_SALT.as_bytes()), &ikm);
        ikm.zeroize();

        let expand = |label: &[u8], out: &mut [u8]| {
            hk.expand_multi_info(&[label, new_pub, existing_pub], out)
                .expect("requested length is valid for HKDF-SHA256");
        };
        let mut channel = PairingChannel {
            role,
            to_existing: [0; KEY_LEN],
            to_new: [0; KEY_LEN],
            sas: String::new(),
            own_dk: self.kem_dk,
            peer_ek,
        };
        expand(
            labels::PAIR_TO_EXISTING.as_bytes(),
            &mut channel.to_existing,
        );
        expand(labels::PAIR_TO_NEW.as_bytes(), &mut channel.to_new);
        let mut sas = [0u8; 4];
        expand(labels::PAIR_SAS.as_bytes(), &mut sas);
        channel.sas = format!("{:06}", u32::from_be_bytes(sas) % 1_000_000);
        Ok(channel)
    }
}

/// Authenticated hybrid (X25519 + ML-KEM-768) channel between the two devices,
/// with one base key per direction so a message cannot be reflected back to its sender.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct PairingChannel {
    #[zeroize(skip)]
    role: Role,
    to_existing: [u8; KEY_LEN],
    to_new: [u8; KEY_LEN],
    sas: String,
    // `DecapsulationKey` implements `ZeroizeOnDrop` internally.
    #[zeroize(skip)]
    own_dk: Box<DecapsulationKey<MlKem768>>,
    #[zeroize(skip)]
    peer_ek: Box<EncapsulationKey<MlKem768>>,
}

impl PairingChannel {
    /// Six-digit short authentication string; both screens must show the same value.
    pub fn sas(&self) -> &str {
        &self.sas
    }

    fn derive_message_key(base_key: &[u8; KEY_LEN], pq_shared: &[u8]) -> [u8; KEY_LEN] {
        let mut msg_key = [0u8; KEY_LEN];
        Hkdf::<Sha256>::new(Some(base_key), pq_shared)
            .expand(labels::PAIR_PQ_SEAL.as_bytes(), &mut msg_key)
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        msg_key
    }

    pub fn seal(&self, plaintext: &[u8]) -> Vec<u8> {
        let base_key = match self.role {
            Role::NewDevice => &self.to_existing,
            Role::ExistingDevice => &self.to_new,
        };
        let mut m: [u8; 32] = crate::random_bytes();
        let (ct, mut ss_pq) = self.peer_ek.encapsulate_deterministic(&B32::from(m));
        m.zeroize();

        let mut msg_key = Self::derive_message_key(base_key, ss_pq.as_slice());
        ss_pq.zeroize();
        let envelope = aead::seal(
            &msg_key,
            &aead::aad(labels::PAIR_MESSAGE, &[ct.as_slice()]),
            plaintext,
        );
        msg_key.zeroize();

        let mut out = Vec::with_capacity(MLKEM768_CT_LEN + envelope.len());
        out.extend_from_slice(ct.as_slice());
        out.extend_from_slice(&envelope);
        out
    }

    pub fn open(&self, message: &[u8]) -> Result<Vec<u8>> {
        if message.len() < MLKEM768_CT_LEN {
            return Err(Error::Decrypt);
        }
        let (ct_bytes, envelope) = message.split_at(MLKEM768_CT_LEN);
        let ct = Ciphertext::<MlKem768>::try_from(ct_bytes).map_err(|_| Error::Decrypt)?;

        let base_key = match self.role {
            Role::NewDevice => &self.to_new,
            Role::ExistingDevice => &self.to_existing,
        };
        let mut ss_pq = self.own_dk.decapsulate(&ct);
        let mut msg_key = Self::derive_message_key(base_key, ss_pq.as_slice());
        ss_pq.zeroize();
        let res = aead::open(
            &msg_key,
            &aead::aad(labels::PAIR_MESSAGE, &[ct_bytes]),
            envelope,
        );
        msg_key.zeroize();
        res
    }
}
