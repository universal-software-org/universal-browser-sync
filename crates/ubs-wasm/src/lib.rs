//! JavaScript bindings for `ubs-crypto`, built with `wasm-pack --target web`.
//!
//! Secrets stay inside WASM-owned handles. The account key is only exported as
//! bytes through [`AccountKey::to_bytes`], which the extension uses to keep it
//! in `storage.session` while unlocked.

use ubs_crypto as c;
use ubs_crypto::pairing as p;
use ubs_crypto::queue as q;
use wasm_bindgen::prelude::*;

fn js_err(e: c::Error) -> JsError {
    JsError::new(&e.to_string())
}

#[wasm_bindgen(js_name = generateSalt)]
pub fn generate_salt() -> Vec<u8> {
    c::generate_salt().to_vec()
}

fn kdf_params(alg: &str, m_cost: u32, t_cost: u32, p_cost: u32) -> Result<c::KdfParams, JsError> {
    Ok(c::KdfParams {
        alg: c::KdfAlg::parse(alg).map_err(js_err)?,
        m_cost,
        t_cost,
        p_cost,
    })
}

/// Returns `undefined` when the parameters are acceptable, or throws.
#[wasm_bindgen(js_name = validateKdfParams)]
pub fn validate_kdf_params(
    alg: &str,
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
) -> Result<(), JsError> {
    kdf_params(alg, m_cost, t_cost, p_cost)?
        .validate()
        .map_err(js_err)
}

/// Like `validateKdfParams`, for parameters a server returned at login: also
/// rejects anything weaker than the defaults clients create accounts with.
#[wasm_bindgen(js_name = validateLoginKdfParams)]
pub fn validate_login_kdf_params(
    alg: &str,
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
) -> Result<(), JsError> {
    kdf_params(alg, m_cost, t_cost, p_cost)?
        .validate_for_login()
        .map_err(js_err)
}

/// The algorithm new accounts and passphrases use; [`default_kdf_params`] gives its costs.
#[wasm_bindgen(js_name = defaultKdfAlg)]
pub fn default_kdf_alg() -> String {
    c::KdfParams::default().alg.as_str().into()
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
        alg: &str,
        m_cost: u32,
        t_cost: u32,
        p_cost: u32,
    ) -> Result<LoginKeys, JsError> {
        c::derive_login_keys(passphrase, salt, &kdf_params(alg, m_cost, t_cost, p_cost)?)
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

/// The key of one file sent to a device; see `ubs_crypto::FileKey`.
#[wasm_bindgen]
pub struct FileKey(c::FileKey);

#[wasm_bindgen]
impl FileKey {
    pub fn generate() -> FileKey {
        FileKey(c::FileKey::generate())
    }

    #[wasm_bindgen(js_name = fromBytes)]
    pub fn from_bytes(bytes: &[u8]) -> Result<FileKey, JsError> {
        c::FileKey::from_slice(bytes).map(FileKey).map_err(js_err)
    }

    #[wasm_bindgen(js_name = toBytes)]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.0.as_bytes().to_vec()
    }

    #[wasm_bindgen(js_name = sealChunk)]
    pub fn seal_chunk(&self, blob_id: &str, index: u32, last: bool, plaintext: &[u8]) -> Vec<u8> {
        self.0.seal_chunk(blob_id, index, last, plaintext)
    }

    #[wasm_bindgen(js_name = openChunk)]
    pub fn open_chunk(
        &self,
        blob_id: &str,
        index: u32,
        last: bool,
        envelope: &[u8],
    ) -> Result<Vec<u8>, JsError> {
        self.0
            .open_chunk(blob_id, index, last, envelope)
            .map_err(js_err)
    }
}

/// Plaintext bytes per file chunk.
#[wasm_bindgen(js_name = fileChunkLen)]
pub fn file_chunk_len() -> u32 {
    c::FILE_CHUNK_LEN as u32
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

    /// A fresh secret for an offer; [`assign`](Self::assign) the server's channel ID once known.
    pub fn generate() -> PairingCode {
        PairingCode(p::PairingCode::generate())
    }

    pub fn assign(&mut self, channel_id: &str) -> Result<(), JsError> {
        self.0.assign(channel_id).map_err(js_err)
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

    /// What the new device presents to join; the existing device registers its SHA-256.
    #[wasm_bindgen(js_name = joinToken)]
    pub fn join_token(&self) -> String {
        self.0.join_token()
    }

    /// Seals what one side tells the other about itself, under a key from this
    /// code's secret. `is_new_device` names the side that seals.
    #[wasm_bindgen(js_name = sealDeviceInfo)]
    pub fn seal_device_info(&self, is_new_device: bool, plaintext: &[u8]) -> Vec<u8> {
        self.0.seal_device_info(role(is_new_device), plaintext)
    }

    /// `is_new_device` names the side that sealed it.
    #[wasm_bindgen(js_name = openDeviceInfo)]
    pub fn open_device_info(
        &self,
        is_new_device: bool,
        envelope: &[u8],
    ) -> Result<Vec<u8>, JsError> {
        self.0
            .open_device_info(role(is_new_device), envelope)
            .map_err(js_err)
    }
}

fn role(is_new_device: bool) -> p::Role {
    if is_new_device {
        p::Role::NewDevice
    } else {
        p::Role::ExistingDevice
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
        self.0
            .finish(role(is_new_device), &code.0, peer_public)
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

#[wasm_bindgen]
pub struct QueueKeypair(q::QueueKeypair);

#[wasm_bindgen]
impl QueueKeypair {
    pub fn generate() -> QueueKeypair {
        QueueKeypair(q::QueueKeypair::generate())
    }

    #[wasm_bindgen(js_name = publicKey)]
    pub fn public_key(&self) -> Vec<u8> {
        self.0.public_bytes().to_vec()
    }

    #[wasm_bindgen(js_name = privateKey)]
    pub fn private_key(&self) -> Vec<u8> {
        self.0.private_bytes().to_vec()
    }
}

#[wasm_bindgen]
pub struct QueueSealer(q::QueueSealer);

#[wasm_bindgen]
impl QueueSealer {
    pub fn start(recipient_public: &[u8]) -> Result<QueueSealer, JsError> {
        q::QueueSealer::start(recipient_public)
            .map(QueueSealer)
            .map_err(js_err)
    }

    pub fn encap(&self) -> Vec<u8> {
        self.0.encap().to_vec()
    }

    pub fn seal(&self, plaintext: &[u8]) -> Vec<u8> {
        self.0.seal(plaintext)
    }
}

#[wasm_bindgen]
pub struct QueueOpener(q::QueueOpener);

#[wasm_bindgen]
impl QueueOpener {
    #[wasm_bindgen(js_name = fromPrivateKey)]
    pub fn from_private_key(private_bytes: &[u8]) -> Result<QueueOpener, JsError> {
        q::QueueOpener::from_private_key(private_bytes)
            .map(QueueOpener)
            .map_err(js_err)
    }

    pub fn open(&mut self, encap: &[u8], envelope: &[u8]) -> Result<Vec<u8>, JsError> {
        self.0.open(encap, envelope).map_err(js_err)
    }
}

// Cells (see `ubs_proto::cell`): the extension asks the same code the server runs, so the two cannot disagree.

/// Whether `cell` is `c1` to `c1023`.
#[wasm_bindgen(js_name = isCell)]
pub fn is_cell(cell: &str) -> bool {
    ubs_proto::cell::is_valid(cell)
}

/// A device token's `[cell, secret]`, or nothing if it has no cell.
#[wasm_bindgen(js_name = splitToken)]
pub fn split_token(token: &str) -> Option<Vec<String>> {
    ubs_proto::cell::split_token(token)
        .map(|(cell, secret)| vec![cell.to_owned(), secret.to_owned()])
}

/// The cell that made a pairing channel ID.
#[wasm_bindgen(js_name = channelCell)]
pub fn channel_cell(channel_id: &str) -> Option<String> {
    ubs_proto::cell::channel_cell(channel_id)
}

/// A device token: the cell, a dot, and the secret.
#[wasm_bindgen(js_name = joinToken)]
pub fn join_token(cell: &str, secret: &str) -> String {
    ubs_proto::cell::token(cell, secret)
}

/// The server and code of a pairing link: `[server, code]`, or `[code]` for a bare code. Throws if it looks like a link but is not one.
#[wasm_bindgen(js_name = parsePairingLink)]
pub fn parse_pairing_link(input: &str) -> Result<Vec<String>, JsError> {
    match ubs_proto::pairing::parse_pairing_link(input) {
        Ok((Some(server), code)) => Ok(vec![server.to_owned(), code.to_owned()]),
        Ok((None, code)) => Ok(vec![code.to_owned()]),
        Err(_) => Err(JsError::new("That is not a pairing link")),
    }
}

/// `<server>/pair#<code>`.
#[wasm_bindgen(js_name = pairingLink)]
pub fn pairing_link(server: &str, code: &str) -> String {
    ubs_proto::pairing::pairing_link(server, code)
}
