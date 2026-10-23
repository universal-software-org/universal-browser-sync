//! JavaScript bindings for `ubs-crypto`, built with `wasm-pack --target web`.
//!
//! Secrets stay inside WASM-owned handles. The account key is only exported as
//! bytes through [`AccountKey::to_bytes`], which the extension uses to keep it
//! in `storage.session` while unlocked.

use ubs_crypto as c;
use ubs_crypto::pairing as p;
use wasm_bindgen::prelude::*;

fn js_err(e: c::Error) -> JsError {
    JsError::new(&e.to_string())
}

#[wasm_bindgen(js_name = generateSalt)]
pub fn generate_salt() -> Vec<u8> {
    c::generate_salt().to_vec()
}

/// Returns `undefined` when the parameters are acceptable, or throws.
#[wasm_bindgen(js_name = validateKdfParams)]
pub fn validate_kdf_params(m_cost: u32, t_cost: u32, p_cost: u32) -> Result<(), JsError> {
    c::KdfParams {
        m_cost,
        t_cost,
        p_cost,
    }
    .validate()
    .map_err(js_err)
}

/// Like `validateKdfParams`, for parameters a server returned at login: also
/// rejects anything weaker than the defaults clients create accounts with.
#[wasm_bindgen(js_name = validateLoginKdfParams)]
pub fn validate_login_kdf_params(m_cost: u32, t_cost: u32, p_cost: u32) -> Result<(), JsError> {
    c::KdfParams {
        m_cost,
        t_cost,
        p_cost,
    }
    .validate_for_login()
    .map_err(js_err)
}

#[wasm_bindgen(js_name = defaultKdfParams)]
pub fn default_kdf_params() -> Vec<u32> {
    let d = c::KdfParams::default();
    vec![d.m_cost, d.t_cost, d.p_cost]
}

#[wasm_bindgen]
pub struct LoginKeys(c::LoginKeys);

#[wasm_bindgen]
impl LoginKeys {
    #[wasm_bindgen(js_name = derive)]
    pub fn derive(
        passphrase: &str,
        salt: &[u8],
        m_cost: u32,
        t_cost: u32,
        p_cost: u32,
    ) -> Result<LoginKeys, JsError> {
        c::derive_login_keys(
            passphrase.as_bytes(),
            salt,
            &c::KdfParams {
                m_cost,
                t_cost,
                p_cost,
            },
        )
        .map(LoginKeys)
        .map_err(js_err)
    }

    #[wasm_bindgen(js_name = authKey)]
    pub fn auth_key(&self) -> Vec<u8> {
        self.0.auth_key.to_vec()
    }

    #[wasm_bindgen(js_name = wrapAccountKey)]
    pub fn wrap_account_key(&self, ak: &AccountKey) -> Vec<u8> {
        self.0.kek.wrap(&ak.0)
    }

    #[wasm_bindgen(js_name = unwrapAccountKey)]
    pub fn unwrap_account_key(&self, wrapped: &[u8]) -> Result<AccountKey, JsError> {
        self.0.kek.unwrap(wrapped).map(AccountKey).map_err(js_err)
    }
}

#[wasm_bindgen]
pub struct AccountKey(c::AccountKey);

#[wasm_bindgen]
impl AccountKey {
    pub fn generate() -> AccountKey {
        AccountKey(c::AccountKey::generate())
    }

    #[wasm_bindgen(js_name = fromBytes)]
    pub fn from_bytes(bytes: &[u8]) -> Result<AccountKey, JsError> {
        c::AccountKey::from_slice(bytes)
            .map(AccountKey)
            .map_err(js_err)
    }

    #[wasm_bindgen(js_name = toBytes)]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.0.as_bytes().to_vec()
    }

    pub fn collection(&self, name: &str) -> CollectionKeys {
        CollectionKeys(self.0.collection_keys(name))
    }
}

#[wasm_bindgen]
pub struct CollectionKeys(c::CollectionKeys);

#[wasm_bindgen]
impl CollectionKeys {
    #[wasm_bindgen(js_name = recordId)]
    pub fn record_id(&self, natural_id: &str) -> String {
        self.0.record_id(natural_id)
    }

    pub fn encrypt(&self, record_id: &str, schema: u16, plaintext: &[u8]) -> Vec<u8> {
        self.0.encrypt(record_id, schema, plaintext)
    }

    pub fn decrypt(
        &self,
        record_id: &str,
        schema: u16,
        envelope: &[u8],
    ) -> Result<Vec<u8>, JsError> {
        self.0.decrypt(record_id, schema, envelope).map_err(js_err)
    }
}

#[wasm_bindgen]
pub struct RecoveryKey(c::RecoveryKey);

#[wasm_bindgen]
impl RecoveryKey {
    pub fn generate() -> RecoveryKey {
        RecoveryKey(c::RecoveryKey::generate())
    }

    pub fn parse(input: &str) -> Result<RecoveryKey, JsError> {
        c::RecoveryKey::parse(input)
            .map(RecoveryKey)
            .map_err(js_err)
    }

    #[wasm_bindgen(js_name = toDisplay)]
    pub fn to_display(&self) -> String {
        self.0.to_display()
    }

    #[wasm_bindgen(js_name = wrapAccountKey)]
    pub fn wrap_account_key(&self, ak: &AccountKey) -> Vec<u8> {
        self.0.kek().wrap(&ak.0)
    }

    #[wasm_bindgen(js_name = unwrapAccountKey)]
    pub fn unwrap_account_key(&self, wrapped: &[u8]) -> Result<AccountKey, JsError> {
        self.0.kek().unwrap(wrapped).map(AccountKey).map_err(js_err)
    }

    #[wasm_bindgen(js_name = authKey)]
    pub fn auth_key(&self) -> Vec<u8> {
        self.0.auth_key().to_vec()
    }
}

#[wasm_bindgen]
pub struct PairingCode(p::PairingCode);

#[wasm_bindgen]
impl PairingCode {
    #[wasm_bindgen(constructor)]
    pub fn new(channel_id: &str) -> Result<PairingCode, JsError> {
        p::PairingCode::new(channel_id)
            .map(PairingCode)
            .map_err(js_err)
    }

    pub fn parse(input: &str) -> Result<PairingCode, JsError> {
        p::PairingCode::parse(input)
            .map(PairingCode)
            .map_err(js_err)
    }

    #[wasm_bindgen(js_name = channelId)]
    pub fn channel_id(&self) -> String {
        self.0.channel_id().to_owned()
    }

    #[wasm_bindgen(js_name = toString)]
    pub fn to_string_js(&self) -> String {
        self.0.to_string()
    }

    /// Seals the new device's name and browser under a key from this code's secret.
    #[wasm_bindgen(js_name = sealDeviceInfo)]
    pub fn seal_device_info(&self, plaintext: &[u8]) -> Vec<u8> {
        self.0.seal_device_info(plaintext)
    }

    #[wasm_bindgen(js_name = openDeviceInfo)]
    pub fn open_device_info(&self, envelope: &[u8]) -> Result<Vec<u8>, JsError> {
        self.0.open_device_info(envelope).map_err(js_err)
    }
}

/// Consumed by [`PairingKeypair::finish`]; the JS object is invalid afterwards.
#[wasm_bindgen]
pub struct PairingKeypair(p::PairingKeypair);

#[wasm_bindgen]
impl PairingKeypair {
    pub fn generate() -> PairingKeypair {
        PairingKeypair(p::PairingKeypair::generate())
    }

    #[wasm_bindgen(js_name = publicKey)]
    pub fn public_key(&self) -> Vec<u8> {
        self.0.public_bytes().to_vec()
    }

    /// `is_new_device` selects the role: `true` on the device being added.
    pub fn finish(
        self,
        is_new_device: bool,
        code: &PairingCode,
        peer_public: &[u8],
    ) -> Result<PairingChannel, JsError> {
        let peer: [u8; 32] = peer_public
            .try_into()
            .map_err(|_| js_err(c::Error::MalformedKey))?;
        let role = if is_new_device {
            p::Role::NewDevice
        } else {
            p::Role::ExistingDevice
        };
        self.0
            .finish(role, &code.0, &peer)
            .map(PairingChannel)
            .map_err(js_err)
    }
}

#[wasm_bindgen]
pub struct PairingChannel(p::PairingChannel);

#[wasm_bindgen]
impl PairingChannel {
    pub fn sas(&self) -> String {
        self.0.sas().to_owned()
    }

    pub fn seal(&self, plaintext: &[u8]) -> Vec<u8> {
        self.0.seal(plaintext)
    }

    pub fn open(&self, envelope: &[u8]) -> Result<Vec<u8>, JsError> {
        self.0.open(envelope).map_err(js_err)
    }
}
