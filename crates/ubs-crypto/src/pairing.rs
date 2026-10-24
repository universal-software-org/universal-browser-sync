//! Device pairing: an existing device hands the account key to a new device
//! through the server's relay, without the server being able to read or alter it.
//!
//! 1. The new device generates a [`PairingKeypair`] and a [`PairingCode`] (relay
//!    channel ID + 128-bit secret) and shows the code as a QR code or text.
//! 2. Both devices post their public keys to the relay channel.
//! 3. Each side calls [`PairingKeypair::finish`]. The shared key mixes the X25519
//!    result with the code secret. The server never sees the code secret, so a
//!    server that swaps in its own public keys derives different keys and every
//!    message fails to authenticate.
//! 4. Both devices show [`PairingChannel::sas`] so the user can confirm they match.
//! 5. The existing device sends the account key with [`PairingChannel::seal`].

use data_encoding::BASE32_NOPAD;
use hkdf::Hkdf;
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{Error, KEY_LEN, Result, aead};

const CODE_SECRET_LEN: usize = 16;
const MESSAGE_AAD_LABEL: &str = "ubs/v1/pair/msg";
const DEVICE_INFO_LABEL: &str = "ubs/v1/pair/device-info";

/// What the new device shows: `<channel_id>.<base32 secret>`.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct PairingCode {
    #[zeroize(skip)]
    channel_id: String,
    secret: [u8; CODE_SECRET_LEN],
}

impl PairingCode {
    /// `channel_id` is assigned by the server and must not contain `.`. Codes
    /// are case-insensitive, so it is normalized to upper case.
    pub fn new(channel_id: &str) -> Result<Self> {
        if channel_id.is_empty() || channel_id.contains('.') {
            return Err(Error::MalformedPairingCode);
        }
        let mut secret = [0u8; CODE_SECRET_LEN];
        getrandom::fill(&mut secret).expect("system random number generator");
        Ok(PairingCode {
            channel_id: channel_id.to_ascii_uppercase(),
            secret,
        })
    }

    pub fn channel_id(&self) -> &str {
        &self.channel_id
    }

    /// Seals the new device's name and browser for the approving device, which has
    /// the same code. The key comes from the code's secret alone, because the two
    /// devices have not exchanged keys yet; the server never sees the secret.
    /// The plaintext is padded, and the channel ID is bound in as associated data.
    pub fn seal_device_info(&self, plaintext: &[u8]) -> Vec<u8> {
        aead::seal_padded(
            &self.device_info_key(),
            &aead::aad(DEVICE_INFO_LABEL, &[self.channel_id.as_bytes()]),
            plaintext,
        )
    }

    /// Opens what [`seal_device_info`](Self::seal_device_info) produced.
    pub fn open_device_info(&self, envelope: &[u8]) -> Result<Vec<u8>> {
        aead::open(
            &self.device_info_key(),
            &aead::aad(DEVICE_INFO_LABEL, &[self.channel_id.as_bytes()]),
            envelope,
        )
    }

    fn device_info_key(&self) -> [u8; KEY_LEN] {
        let mut key = [0u8; KEY_LEN];
        Hkdf::<Sha256>::new(None, &self.secret)
            .expand(DEVICE_INFO_LABEL.as_bytes(), &mut key)
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        key
    }

    pub fn parse(input: &str) -> Result<Self> {
        let (channel_id, secret) = input
            .trim()
            .split_once('.')
            .ok_or(Error::MalformedPairingCode)?;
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

/// Ephemeral X25519 key pair for one pairing attempt.
pub struct PairingKeypair {
    secret: StaticSecret,
    public: PublicKey,
}

impl PairingKeypair {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("system random number generator");
        let secret = StaticSecret::from(bytes);
        bytes.zeroize();
        let public = PublicKey::from(&secret);
        PairingKeypair { secret, public }
    }

    pub fn public_bytes(&self) -> [u8; 32] {
        self.public.to_bytes()
    }

    pub fn finish(
        self,
        role: Role,
        code: &PairingCode,
        peer_public: &[u8; 32],
    ) -> Result<PairingChannel> {
        let peer = PublicKey::from(*peer_public);
        let shared = self.secret.diffie_hellman(&peer);
        if !shared.was_contributory() {
            return Err(Error::NonContributoryKey);
        }
        let (new_pub, existing_pub) = match role {
            Role::NewDevice => (self.public.to_bytes(), *peer_public),
            Role::ExistingDevice => (*peer_public, self.public.to_bytes()),
        };

        let mut ikm = [0u8; 32 + CODE_SECRET_LEN];
        ikm[..32].copy_from_slice(shared.as_bytes());
        ikm[32..].copy_from_slice(&code.secret);
        let hk = Hkdf::<Sha256>::new(Some(b"ubs/v1/pair"), &ikm);
        ikm.zeroize();

        let expand = |label: &[u8], out: &mut [u8]| {
            hk.expand_multi_info(&[label, &new_pub, &existing_pub], out)
                .expect("requested length is valid for HKDF-SHA256");
        };
        let mut channel = PairingChannel {
            role,
            to_existing: [0; KEY_LEN],
            to_new: [0; KEY_LEN],
            sas: String::new(),
        };
        expand(b"new->existing", &mut channel.to_existing);
        expand(b"existing->new", &mut channel.to_new);
        let mut sas = [0u8; 4];
        expand(b"sas", &mut sas);
        channel.sas = format!("{:06}", u32::from_be_bytes(sas) % 1_000_000);
        Ok(channel)
    }
}

/// Authenticated channel between the two devices, with one key per direction
/// so a message cannot be reflected back to its sender.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct PairingChannel {
    #[zeroize(skip)]
    role: Role,
    to_existing: [u8; KEY_LEN],
    to_new: [u8; KEY_LEN],
    sas: String,
}

impl PairingChannel {
    /// Six-digit short authentication string; both screens must show the same value.
    pub fn sas(&self) -> &str {
        &self.sas
    }

    pub fn seal(&self, plaintext: &[u8]) -> Vec<u8> {
        let key = match self.role {
            Role::NewDevice => &self.to_existing,
            Role::ExistingDevice => &self.to_new,
        };
        aead::seal(key, &aead::aad(MESSAGE_AAD_LABEL, &[]), plaintext)
    }

    pub fn open(&self, envelope: &[u8]) -> Result<Vec<u8>> {
        let key = match self.role {
            Role::NewDevice => &self.to_new,
            Role::ExistingDevice => &self.to_existing,
        };
        aead::open(key, &aead::aad(MESSAGE_AAD_LABEL, &[]), envelope)
    }
}
