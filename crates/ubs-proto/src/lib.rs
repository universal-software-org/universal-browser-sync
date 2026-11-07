//! Wire types for the `/v1` API.
//!
//! Control endpoints speak JSON, where binary fields are base64 (see [`b64`]).
//! Record and command bodies speak CBOR, where the same `Vec<u8>` fields travel
//! as raw byte strings.

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

pub mod cell;

/// The form a login is stored and looked up in: lowercased, NFKC-normalized and
/// trimmed, so `Ann@Example.com ` and `ann@example.com` are one account, and so
/// are a name typed composed (`é`) or decomposed (`e` + accent). Anything that
/// routes by login (a router in front of several cells) must agree, and so must
/// the extension's copy of this rule.
pub fn normalize_login(login: &str) -> String {
    login
        .to_lowercase()
        .nfkc()
        .collect::<String>()
        .trim()
        .to_owned()
}

pub mod collections {
    pub const BOOKMARKS: &str = "bookmarks";
    pub const HISTORY: &str = "history";
    pub const TABS: &str = "tabs";
    pub const ALL: [&str; 3] = [BOOKMARKS, HISTORY, TABS];
}

/// Milliseconds since the Unix epoch, assigned by the server. Server timestamps
/// are monotonic per account, so they double as sync cursors.
pub type Timestamp = i64;

// ---- accounts & auth (JSON) ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct KdfParams {
    /// Which KDF, such as `argon2id`. Clients know the names; the server only
    /// checks that it's one they know.
    pub alg: String,
    pub m_cost: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PreloginRequest {
    pub login: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PreloginResponse {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub salt: Vec<u8>,
    pub kdf: KdfParams,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SignupRequest {
    pub login: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub salt: Vec<u8>,
    pub kdf: KdfParams,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub auth_key: Vec<u8>,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak: Vec<u8>,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak_recovery: Vec<u8>,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub recovery_auth_key: Vec<u8>,
    pub invite: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LoginRequest {
    pub login: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub auth_key: Vec<u8>,
}

/// Returned by signup and login: everything a device needs to unlock and sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionResponse {
    pub account_id: String,
    pub device_id: String,
    pub device_token: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak: Vec<u8>,
}

/// The account's key material, so devices can follow passphrase changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountKeys {
    pub login: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub salt: Vec<u8>,
    pub kdf: KdfParams,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountUsage {
    pub used_bytes: i64,
    pub quota_bytes: i64,
    /// Collections this account may not grow: uploads that would are refused
    /// with `403 collection_denied`. What they hold can still be read and deleted.
    pub denied_collections: Vec<String>,
    /// The longest the server keeps a record, in days: longer TTLs are cut to it.
    pub retention_days: u32,
    /// The largest file a device may send; 0 when this account can't send files.
    pub max_file_bytes: i64,
}

/// New passphrase material: replaces the salt, KDF parameters, auth key and
/// the passphrase-wrapped account key. The recovery wrap is unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NewPassphrase {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub salt: Vec<u8>,
    pub kdf: KdfParams,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub auth_key: Vec<u8>,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ChangePassphraseRequest {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub current_auth_key: Vec<u8>,
    pub new: NewPassphrase,
    /// Sign out every other device, e.g. after a suspected compromise.
    #[serde(default)]
    pub revoke_other_devices: bool,
}

/// Deleting an account needs the passphrase as well as a device token, so a
/// stolen token alone cannot destroy the account.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DeleteAccountRequest {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub auth_key: Vec<u8>,
}

/// Step 1 of recovery: prove the recovery key, receive the account key wrapped by it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecoverStartRequest {
    pub login: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub recovery_auth_key: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecoverStartResponse {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak_recovery: Vec<u8>,
}

/// Step 2 of recovery: set a new passphrase and register this device.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecoverFinishRequest {
    pub login: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub recovery_auth_key: Vec<u8>,
    pub new: NewPassphrase,
}

// ---- device pairing (JSON) ----
//
// The signed-in device offers, the new device joins (as Firefox does: the
// signed-in device shows the code, the new one scans it).
//
// 1. Existing device: POST /pairing with its details sealed under the code
//    secret and the hash of the code's join token. It shows the code
//    `CHANNEL.SECRET`; the server never sees the secret.
// 2. New device: POST /pairing/{id}/join (X-Pairing-Join: join token) with the
//    hash of its public key (a commitment), its sealed details and the hash of a
//    device token it made.
// 2b. Existing device, polling GET /pairing/{id}, sees the commitment and only
//    then POST /pairing/{id}/respond with its public key. The new device sees it
//    in GET /pairing/{id}/result (X-Pairing-Token) and only then POST
//    /pairing/{id}/reveal with its own key, which the existing device checks
//    against the commitment. Each key is fixed before the other is known, so a
//    relay that substitutes keys cannot tune them to make the short codes agree,
//    even if it learned the code's secret.
// 3. The new device shows the short code; the user types it on the existing
//    device, which polls GET /pairing/{id} to see the joiner.
// 4. Existing device: POST /pairing/{id}/complete with the account key sealed
//    to the new device; the server registers the new device.
// 5. New device: GET /pairing/{id}/result (X-Pairing-Token: its device token)
//    receives the sealed key and its session. The channel is then deleted.

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingOffer {
    /// The existing device's login, name and browser, sealed under the code's secret.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub meta: Vec<u8>,
    /// SHA-256 of the code's join token, which a joiner must present.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub join_hash: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingOffered {
    pub channel_id: String,
    pub expires: Timestamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingJoin {
    /// SHA-256 of the new device's public key. It commits to the key before it has seen the
    /// offering device's, and reveals it afterwards (`PairingReveal`), so a relay that
    /// substitutes keys cannot tune them to make the short codes agree.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub public_key_hash: Vec<u8>,
    /// SHA-256 of the device token the new device made for itself. The server
    /// never sees the token until the device uses it.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub token_hash: Vec<u8>,
    /// The new device's name and browser, sealed under the code's secret.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub meta: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingJoined {
    /// The existing device's sealed details, from its offer.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub existing_meta: Vec<u8>,
}

/// What the existing device sees while it waits for a joiner.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingStatus {
    /// What the joining device committed to; the key it reveals must hash to this.
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub new_public_key_hash: Option<Vec<u8>>,
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub new_public_key: Option<Vec<u8>>,
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub new_meta: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingRespond {
    /// The offering device's public key, sent only once a joiner has committed to its own.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub public_key: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingReveal {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub public_key: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingComplete {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub sealed: Vec<u8>,
}

/// What the new device sees while it waits for approval; all set once approved.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingResult {
    /// The offering device's public key, once it has answered the joiner's commitment.
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub existing_public_key: Option<Vec<u8>>,
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub sealed: Option<Vec<u8>>,
    pub session: Option<PairedSession>,
    pub keys: Option<AccountKeys>,
}

/// What a newly paired device is told. It made its own token, so none is returned.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairedSession {
    pub account_id: String,
    pub device_id: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak: Vec<u8>,
}

// ---- devices (JSON) ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Browser {
    Firefox,
    Chrome,
    Other,
}

/// A device's name and browser, and whether it accepts files. Only ever stored
/// sealed under the account key; the server holds an opaque blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceMeta {
    pub name: String,
    pub browser: Browser,
    /// The device lets the account's other devices send it files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files: bool,
}

/// What a signed-in device offering a pairing tells the joining device: its own
/// details and the account's login. Sealed under the pairing code's secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingOfferMeta {
    pub login: String,
    #[serde(flatten)]
    pub device: DeviceMeta,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Device {
    pub id: String,
    /// The device's `DeviceMeta`, sealed under the account key. Absent until the
    /// device has set it.
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub meta: Option<Vec<u8>>,
    pub last_seen: Timestamp,
    pub current: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SetDeviceMeta {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub meta: Vec<u8>,
}

// ---- records (CBOR) ----

/// A stored record as returned by the server. `payload` is an encrypted
/// envelope, empty for tombstones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Record {
    pub id: String,
    pub modified: Timestamp,
    pub schema: u16,
    pub deleted: bool,
    #[serde(with = "serde_bytes")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Binary))]
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecordUpload {
    pub id: String,
    pub schema: u16,
    pub deleted: bool,
    #[serde(with = "serde_bytes")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Binary))]
    pub payload: Vec<u8>,
    /// Seconds until the server may purge the record; `None` keeps it forever.
    pub ttl_secs: Option<u32>,
}

/// Records are paged in `(modified, id)` order using a keyset cursor. A record
/// updated while a client is paging moves to the end and is still returned,
/// whereas offset paging would shift every later row and skip one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecordPage {
    pub records: Vec<Record>,
    /// The collection's last-modified time. Use this, not the newest record seen,
    /// as the `X-If-Unmodified-Since` baseline: expired records are hidden, so
    /// the two can differ.
    pub last_modified: Timestamp,
    /// The newest tombstone the server has purged. A client that has not read
    /// the collection up to this time may have missed deletions, and should
    /// re-read it from the start and treat every record it knows of but no
    /// longer sees as deleted.
    pub tombstones_purged_until: Timestamp,
    /// Changes whenever the server is restored from a backup.
    pub epoch: String,
    /// The collection's last-modified time when the current epoch began. A
    /// client that read past it under an earlier epoch holds writes the restore
    /// lost: it should upload everything it has again, after re-reading the
    /// collection from the start without treating missing records as deleted.
    pub restored_until: Timestamp,
    /// Pass back as the `since`/`after_id` query parameters to fetch the next page; `None` when done.
    pub next: Option<PageCursor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PageCursor {
    pub since: Timestamp,
    pub after_id: String,
}

/// Query parameters for `GET /v1/collections/{name}`.
///
/// Oldest first (the default): without `after_id`, returns records with
/// `modified > since`; with it, records with `(modified, id) > (since, after_id)`,
/// i.e. the page after a cursor.
///
/// Newest first (`order=desc`): starts at the newest record when `since` is 0
/// and `after_id` is absent; otherwise returns records with
/// `(modified, id) < (since, after_id)`, the page after a cursor going back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[cfg_attr(feature = "openapi", into_params(parameter_in = Query))]
pub struct RecordQuery {
    #[serde(default)]
    pub since: Timestamp,
    pub after_id: Option<String>,
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", param(inline))]
    pub order: Option<RecordOrder>,
}

/// Paging direction for `GET /v1/collections/{name}`, by `(modified, id)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum RecordOrder {
    /// Oldest first: what syncing clients follow.
    #[default]
    Asc,
    /// Newest first: for browsing a collection without downloading all of it.
    Desc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CollectionInfo {
    pub name: String,
    pub last_modified: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UploadResult {
    /// New last-modified time of the collection, and the `modified` of the last
    /// uploaded record; the others got the timestamps just before it, in order.
    pub modified: Timestamp,
}

// ---- send tab (CBOR) ----

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CommandUpload {
    #[serde(with = "serde_bytes")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Binary))]
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Command {
    pub id: String,
    pub sender_device: String,
    pub created: Timestamp,
    #[serde(with = "serde_bytes")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Binary))]
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CommandCreated {
    pub id: String,
}

/// WebSocket close codes the push endpoint ends a connection with (the private range, 4000-4999). The extension mirrors the ones it acts
/// on (`extension/src/background/push.ts`); `docs/protocol.md` lists them all.
pub mod close_code {
    pub const UNAUTHORIZED: u16 = 4401;
    pub const REVOKED: u16 = 4403;
    /// The account moved to another cell; the close reason is the cell.
    pub const MOVED: u16 = 4421;
    pub const TOO_MANY: u16 = 4429;
}

// ---- files ----
//
// A file goes up in chunks of `FILE_CHUNK_LEN` plaintext bytes, each sealed on its own
// (`ubs_crypto::FileKey`), as `application/octet-stream`. The server knows each chunk's sealed
// length from the file's size, and refuses any other.

/// Plaintext bytes per chunk and how many chunks a file takes: owned by `ubs-crypto`, which does the sealing.
pub use ubs_crypto::{FILE_CHUNK_LEN, file_chunk_count};
/// What sealing adds to a chunk: version byte, 24-byte nonce, 16-byte tag.
pub const FILE_CHUNK_OVERHEAD: u64 = ubs_crypto::ENVELOPE_OVERHEAD as u64;

/// The sealed length of chunk `index` of a file of `size` bytes, or `None` past the end.
pub fn sealed_chunk_len(size: u64, index: u64) -> Option<u64> {
    let chunks = file_chunk_count(size);
    if index >= chunks {
        return None;
    }
    let plain = if index + 1 < chunks {
        FILE_CHUNK_LEN
    } else {
        size - index * FILE_CHUNK_LEN
    };
    Some(plain + FILE_CHUNK_OVERHEAD)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BlobCreate {
    /// The file's plaintext size in bytes.
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BlobCreated {
    pub id: String,
    /// How many chunks to upload, numbered from 0.
    pub chunks: u64,
}

// ---- push (JSON over WebSocket at /v1/ws) ----
//
// The client authenticates with its first message ([`ClientMessage::Auth`]);
// browsers cannot set headers on a WebSocket, and a token in the URL would end
// up in access logs. Push messages carry no data, only "go fetch".

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Auth {
        token: String,
    },
    /// Keeps the connection (and a Chrome MV3 service worker) alive; answered with `Pong`.
    Ping,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PushMessage {
    /// Authentication succeeded; events follow.
    Ready,
    /// Another device changed these collections. An empty list means "anything
    /// may have changed" (e.g. events were dropped), so sync everything.
    Changed {
        collections: Vec<String>,
    },
    /// A command is waiting at `GET /v1/commands`.
    Command,
    /// This device was revoked; the server closes the connection next.
    DeviceRevoked,
    /// The account moved to another cell; the server closes the connection
    /// next (4421). Put the cell in front of the token's secret and reconnect.
    AccountMoved {
        cell: String,
    },
    Pong,
}

/// Standard base64 for binary fields in JSON bodies.
pub mod b64 {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        STANDARD.decode(s).map_err(serde::de::Error::custom)
    }
}

/// Optional base64 fields in JSON bodies.
pub mod b64_opt {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        match bytes {
            Some(b) => s.serialize_some(&STANDARD.encode(b)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|s| STANDARD.decode(s).map_err(serde::de::Error::custom))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_binary_fields_are_base64() {
        let r = PreloginResponse {
            salt: vec![0, 1, 2, 255],
            kdf: KdfParams {
                alg: "argon2id".into(),
                m_cost: 1,
                t_cost: 2,
                p_cost: 3,
            },
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains(r#""salt":"AAEC/w==""#), "{json}");
        let back: PreloginResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back.salt, r.salt);
    }

    #[test]
    fn push_message_is_tagged() {
        let json = serde_json::to_string(&PushMessage::Changed {
            collections: vec!["tabs".into()],
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"changed","collections":["tabs"]}"#);
    }

    #[test]
    fn logins_are_one_account_however_typed() {
        assert_eq!(normalize_login(" Ann@Example.com "), "ann@example.com");
        // Composed and decomposed é, upper and lower case.
        let composed = normalize_login("Jos\u{e9}");
        assert_eq!(composed, "jos\u{e9}");
        assert_eq!(normalize_login("JOSE\u{301}"), composed);
        // Full-width letters fold to ASCII.
        assert_eq!(normalize_login("\u{ff21}nn"), "ann");
    }
}
