//! Passphrase → login keys.

use argon2::{Algorithm, Argon2, Params, Version};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use unicode_normalization::UnicodeNormalization;
use zeroize::{Zeroize, Zeroizing};

use crate::keys::Kek;
use crate::labels;
use crate::{Error, KEY_LEN, Result};

pub const SALT_LEN: usize = 16;

/// The passphrase KDF. Stored with each account, so a new one can be added
/// beside it and accounts move over as their passphrase changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KdfAlg {
    /// Argon2id, version 0x13.
    #[serde(rename = "argon2id")]
    Argon2id,
}

impl KdfAlg {
    pub fn as_str(self) -> &'static str {
        match self {
            KdfAlg::Argon2id => "argon2id",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "argon2id" => Ok(KdfAlg::Argon2id),
            _ => Err(Error::UnsupportedKdf),
        }
    }
}

/// KDF parameters, chosen by the client at signup and stored by the server.
///
/// The server hands these back at login, so a malicious server could try to
/// downgrade them to make offline cracking cheap. [`KdfParams::validate`] refuses
/// anything below the OWASP minimum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KdfParams {
    pub alg: KdfAlg,
    /// Memory cost in KiB.
    pub m_cost: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl KdfParams {
    pub const MIN: KdfParams = KdfParams {
        alg: KdfAlg::Argon2id,
        m_cost: 19 * 1024,
        t_cost: 2,
        p_cost: 1,
    };

    /// The one definition of the bounds: the server (`routes/accounts.rs`), the Rust client and, through `ubs-wasm`, the extension
    /// (`background/account.ts`) all call this and [`validate_for_login`](Self::validate_for_login) rather than keep numbers of their own.
    ///
    /// The floor ([`MIN`](Self::MIN)) and the ceilings are Argon2id's; another
    /// algorithm brings its own.
    pub fn validate(&self) -> Result<()> {
        let strong_enough = match self.alg {
            KdfAlg::Argon2id => {
                self.m_cost >= Self::MIN.m_cost
                    && self.t_cost >= Self::MIN.t_cost
                    && self.p_cost >= Self::MIN.p_cost
                    // Upper bounds stop a server from making clients burn absurd memory or time.
                    && self.m_cost <= 1024 * 1024
                    && self.t_cost <= 16
                    && self.p_cost <= 8
            }
        };
        if strong_enough {
            Ok(())
        } else {
            Err(Error::WeakKdfParams)
        }
    }
}

impl KdfParams {
    /// For parameters a server hands back at login. Every client creates accounts
    /// with [`KdfParams::default`], so anything weaker was not set by a client: a
    /// server serving the floor to an account made at the default would get an
    /// `auth_key` that is cheaper to crack than it should be.
    pub fn validate_for_login(&self) -> Result<()> {
        let d = KdfParams::default();
        // A server could otherwise serve an older, cheaper algorithm. When the
        // default changes, this decides which older ones login still accepts.
        if self.alg != d.alg {
            return Err(Error::WeakKdfParams);
        }
        if self.m_cost < d.m_cost || self.t_cost < d.t_cost || self.p_cost < d.p_cost {
            return Err(Error::WeakKdfParams);
        }
        self.validate()
    }
}

impl Default for KdfParams {
    fn default() -> Self {
        KdfParams {
            alg: KdfAlg::Argon2id,
            m_cost: 64 * 1024,
            t_cost: 3,
            p_cost: 1,
        }
    }
}

/// Keys derived from the passphrase.
pub struct LoginKeys {
    /// Proves knowledge of the passphrase to the server. Not secret from the server.
    pub auth_key: Zeroizing<[u8; KEY_LEN]>,
    /// Wraps the account key. Never sent anywhere.
    pub kek: Kek,
}

pub fn generate_salt() -> [u8; SALT_LEN] {
    crate::random_bytes()
}

/// Normalizes a passphrase to NFKC, so the same characters typed on another
/// system (composed on one, decomposed on another) give the same keys.
fn normalize_passphrase(passphrase: &str) -> Zeroizing<String> {
    Zeroizing::new(passphrase.nfkc().collect())
}

pub fn derive_login_keys(passphrase: &str, salt: &[u8], params: &KdfParams) -> Result<LoginKeys> {
    params.validate()?;
    if salt.len() != SALT_LEN {
        return Err(Error::InvalidSalt);
    }
    let passphrase = normalize_passphrase(passphrase);
    let mut master = Zeroizing::new([0u8; KEY_LEN]);
    match params.alg {
        KdfAlg::Argon2id => Argon2::new(
            Algorithm::Argon2id,
            Version::V0x13,
            Params::new(params.m_cost, params.t_cost, params.p_cost, Some(KEY_LEN))
                .map_err(|_| Error::Kdf)?,
        )
        .hash_password_into(passphrase.as_bytes(), salt, master.as_mut())
        .map_err(|_| Error::Kdf)?,
    }

    let hk = Hkdf::<Sha256>::new(None, master.as_ref());
    let mut auth_key = Zeroizing::new([0u8; KEY_LEN]);
    let mut kek = [0u8; KEY_LEN];
    hk.expand(labels::AUTH.as_bytes(), auth_key.as_mut())
        .map_err(|_| Error::Kdf)?;
    hk.expand(labels::KEK.as_bytes(), &mut kek)
        .map_err(|_| Error::Kdf)?;
    let out = LoginKeys {
        auth_key,
        kek: Kek::from_bytes(kek),
    };
    kek.zeroize();
    Ok(out)
}
