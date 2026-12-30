//! The wire protocol between a sync server and a storage backend in another
//! process.
//!
//! Every storage operation is a [`Method`]: a request struct in [`call`],
//! sent as CBOR in the body of `POST /store/v1/{NAME}` with
//! `Authorization: Bearer <token>`. The answer is always `200` with a CBOR
//! [`Reply`]: the operation's result and the push events its write produced,
//! or the [`StoreError`] it failed with. Any other status is the transport's
//! (`401` for a wrong token, `404` for an unknown method, `400` for a body
//! that doesn't decode).
//!
//! A server names itself with `X-Store-Replica: <uuid>`. Every committed
//! write's events go out on `GET /store/v1/events` to every server, tagged
//! with the replica that wrote them: it delivered them already, from the
//! reply, and skips them. The stream is [frames](encode_frame) of
//! [`Published`], with an empty frame as a keepalive at least every
//! [`KEEPALIVE_SECS`].

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ubs_proto::{CollectionUpload, KdfParams, PushMessage};
use uuid::Uuid;

use crate::AccountExport;

/// The header naming the server that sends a request.
pub const REPLICA_HEADER: &str = "X-Store-Replica";

/// The most seconds between frames on the event stream.
pub const KEEPALIVE_SECS: u64 = 15;

/// A storage operation.
pub trait Method: Serialize + DeserializeOwned + Send + 'static {
    /// Its path segment, `POST /store/v1/{NAME}`.
    const NAME: &'static str;
    type Output: Serialize + DeserializeOwned + Send + 'static;
}

/// What a method answers.
pub type Reply<T> = Result<Committed<T>, StoreError>;

/// The result of a committed write and the events it produced. Reads produce none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[must_use = "events must be published"]
pub struct Committed<T> {
    pub value: T,
    pub events: Vec<Event>,
}

impl<T> Committed<T> {
    /// A result with no events.
    pub fn quiet(value: T) -> Self {
        Committed {
            value,
            events: vec![],
        }
    }
}

/// A push message for some of an account's devices.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub account: Uuid,
    /// Only this device should receive it.
    pub target: Option<Uuid>,
    /// Every device except this one (typically the writer) should receive it.
    pub exclude: Option<Uuid>,
    pub message: PushMessage,
    /// Goes to devices that take binary messages in place of `message`, with the news itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<ubs_proto::TunnelMessage>,
}

impl Event {
    pub fn to_account(account: Uuid, message: PushMessage) -> Self {
        Event {
            account,
            target: None,
            exclude: None,
            message,
            detail: None,
        }
    }

    pub fn is_for(&self, device: Uuid) -> bool {
        self.target.is_none_or(|t| t == device) && self.exclude != Some(device)
    }
}

/// Events on the stream, from one committed write.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Published {
    /// The replica whose request wrote them, if it named itself.
    pub origin: Option<Uuid>,
    pub events: Vec<Event>,
}

/// A frame on the event stream: a 4-byte big-endian length, then that many
/// bytes of CBOR. Zero length is a keepalive.
pub fn encode_frame(published: &Published) -> Vec<u8> {
    let mut buf = vec![0; 4];
    ciborium::into_writer(published, &mut buf).expect("CBOR into a Vec");
    let len = u32::try_from(buf.len() - 4).expect("frame under 4 GiB");
    buf[..4].copy_from_slice(&len.to_be_bytes());
    buf
}

/// Payload length of the first whole frame in `buf`, or `None` until one has arrived.
fn frame_len(buf: &[u8]) -> Option<usize> {
    let len = u32::from_be_bytes(buf.get(..4)?.try_into().ok()?) as usize;
    (buf.len() - 4 >= len).then_some(len)
}

/// Takes the first whole frame off `buf`: `None` until one has arrived,
/// `Some(None)` for a keepalive.
pub fn decode_frame(buf: &mut Vec<u8>) -> Option<Result<Option<Published>, String>> {
    let len = frame_len(buf)?;
    let result = if len == 0 {
        Ok(None)
    } else {
        ciborium::from_reader(&buf[4..4 + len])
            .map(Some)
            .map_err(|e| e.to_string())
    };
    buf.drain(..4 + len);
    Some(result)
}

/// Why a storage operation failed. A backend answers with these, never with
/// its own database's errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum StoreError {
    #[error("{message}")]
    BadRequest { code: String, message: String },
    /// No device has this token.
    #[error("missing or invalid device token")]
    Unauthorized,
    #[error("invalid login or passphrase")]
    InvalidCredentials,
    #[error("a valid invite code is required to sign up on this server")]
    InvalidInvite,
    #[error("storage quota exceeded")]
    QuotaExceeded,
    /// The account's limits don't let this collection grow.
    #[error("this account can't store more in this collection")]
    CollectionDenied,
    /// Over the account's `max_file_bytes`, which may be 0.
    #[error("this file is larger than the account allows")]
    FileTooLarge,
    /// Contention: the caller should retry shortly.
    #[error("storage is busy; retry shortly")]
    Busy,
    /// The backend's disk is too full to take more data.
    #[error("storage is out of space")]
    Full,
    #[error("this account is moving to another server; retry shortly")]
    AccountMoving,
    #[error("this account has moved to cell {0}")]
    AccountMoved(String),
    #[error("not found")]
    NotFound,
    /// `code` is one of [`CONFLICT_CODES`].
    #[error("{message}")]
    Conflict { code: String, message: String },
    #[error("collection was modified since the given timestamp")]
    PreconditionFailed,
    /// This backend can't do that (a backup to a local path, say).
    #[error("{0}")]
    Unsupported(String),
    /// The backend's fault, described for its own logs.
    #[error("internal storage error: {0}")]
    Internal(String),
}

impl StoreError {
    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        StoreError::Conflict {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// The codes of [`StoreError::Conflict`], which clients see as `409 {"error": code}`.
pub const CONFLICT_CODES: &[&str] = &[
    "login_taken",
    "too_many_devices",
    "token_in_use",
    "too_many_commands",
    "too_many_collections",
    "already_joined",
    "account_exists",
    "not_frozen",
    "blob_complete",
];

/// A new account, at sign-up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewAccount {
    pub id: Uuid,
    pub login: String,
    pub auth_hash: String,
    pub recovery_auth_hash: String,
    #[serde(with = "serde_bytes")]
    pub salt: Vec<u8>,
    pub kdf: KdfParams,
    #[serde(with = "serde_bytes")]
    pub wrapped_ak: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub wrapped_ak_recovery: Vec<u8>,
}

/// An account's own limits. Each `None` is the server's default for it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountLimits {
    pub quota_bytes: Option<i64>,
    /// Collections that may only shrink: writes that would grow them are refused.
    pub denied_collections: Option<Vec<String>>,
    /// The longest a record may be kept, in days.
    pub retention_days: Option<u32>,
    /// The largest file a device may send; 0 turns sending files off.
    #[serde(default)]
    pub max_file_bytes: Option<i64>,
}

/// The limits of accounts that have none of their own, which is also what an account's limits come to once its own are applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultLimits {
    pub quota_bytes: i64,
    pub denied_collections: Vec<String>,
    pub retention_days: u32,
    pub max_file_bytes: i64,
}

/// What to do with one of an account's limits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LimitChange<T> {
    #[default]
    Keep,
    /// Go back to the server's default.
    Default,
    Set(T),
}

impl<T> LimitChange<T> {
    /// Applies the change to the account's current value.
    pub fn apply(self, current: Option<T>) -> Option<T> {
        match self {
            LimitChange::Keep => current,
            LimitChange::Default => None,
            LimitChange::Set(v) => Some(v),
        }
    }
}

/// A change to an account's limits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitsChange {
    pub quota_bytes: LimitChange<i64>,
    pub denied_collections: LimitChange<Vec<String>>,
    pub retention_days: LimitChange<u32>,
    #[serde(default)]
    pub max_file_bytes: LimitChange<i64>,
}

/// How many commands may wait for a device, and for how long.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandLimits {
    pub max_pending_commands: i64,
    pub max_pending_command_bytes: i64,
    pub command_ttl_secs: u32,
}

/// The authenticated device behind a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceAuth {
    pub account_id: Uuid,
    pub device_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginRow {
    pub account_id: Uuid,
    pub auth_hash: String,
    #[serde(with = "serde_bytes")]
    pub wrapped_ak: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryRow {
    pub account_id: Uuid,
    pub recovery_auth_hash: String,
    #[serde(with = "serde_bytes")]
    pub wrapped_ak_recovery: Vec<u8>,
}

/// A page of a collection and its timestamps, from one snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordRead {
    pub last_modified: i64,
    pub tombstones_purged_until: i64,
    pub restored_until: i64,
    pub epoch: String,
    pub records: Vec<ubs_proto::Record>,
    /// True when the page stopped early due to the byte budget (`max_bytes`).
    #[serde(default)]
    pub has_more: bool,
}

/// How long a file waits on the server, unfinished and finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobLimits {
    /// A blob still uploading expires this long after it was created or its
    /// latest chunk arrived, so a slow upload that keeps going isn't cut off...
    pub upload_ttl_secs: u32,
    /// ...but at most this long after it was created.
    pub max_upload_secs: u32,
    /// A complete blob expires this long after its last chunk arrived.
    pub ttl_secs: u32,
}

/// A file a device is sending, from its first chunk until the target deletes it or it expires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewBlob {
    pub account_id: Uuid,
    pub sender: Uuid,
    pub target: Uuid,
    /// Plaintext bytes; the chunks' sealed lengths follow from it.
    pub size: u64,
}

impl NewBlob {
    /// How many chunks the file is sent in: what the store records and what the creator is told.
    pub fn chunks(&self) -> u64 {
        ubs_proto::file_chunk_count(self.size)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeReport {
    pub records: u64,
    pub commands: u64,
    pub pairing_channels: u64,
    #[serde(default)]
    pub blobs: u64,
}

impl PurgeReport {
    /// How many kinds [`counts`](Self::counts) lists.
    pub const KINDS: usize = 4;

    /// Each count with the name it goes by in metrics (`blobs` are `files`, as users know them).
    pub fn counts(&self) -> [(&'static str, u64); Self::KINDS] {
        [
            ("records", self.records),
            ("commands", self.commands),
            ("pairing_channels", self.pairing_channels),
            ("files", self.blobs),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub login: String,
    pub devices: i64,
    pub used_bytes: i64,
    pub limits: AccountLimits,
    pub created: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub accounts: i64,
    pub devices: i64,
    pub stored_bytes: i64,
}

macro_rules! methods {
    ($(
        $(#[doc = $doc:literal])*
        $name:ident = $path:literal {
            $( $(#[$attr:meta])* $field:ident: $ty:ty ),* $(,)?
        } -> $out:ty;
    )*) => {
        $(
            $(#[doc = $doc])*
            #[derive(Debug, Clone, Serialize, Deserialize)]
            pub struct $name {
                $( $(#[$attr])* pub $field: $ty, )*
            }

            impl Method for $name {
                const NAME: &'static str = $path;
                type Output = $out;
            }
        )*

        /// Every method's name.
        pub const METHODS: &[&str] = &[$($path),*];
    };
}

/// One request per storage operation. Each is one transaction in the backend;
/// the documentation of ubs-server's storage traits says what each does.
pub mod call {
    use super::*;

    methods! {
        // ---- accounts ----
        /// Salt and KDF parameters of the account with this login.
        Prelogin = "prelogin" { login: String } -> Option<(Vec<u8>, KdfParams)>;
        /// Whether an invite exists, is unused and has not expired.
        InviteIsOpen = "invite_is_open" {
            #[serde(with = "serde_bytes")] code_hash: Vec<u8>,
        } -> bool;
        /// Creates the account, claiming `invite` if given, and registers its
        /// first device. Answers the device ID.
        Signup = "signup" {
            account: NewAccount,
            invite: Option<serde_bytes::ByteBuf>,
            #[serde(with = "serde_bytes")] token_hash: Vec<u8>,
        } -> Uuid;
        LoginLookup = "login_lookup" { login: String } -> Option<LoginRow>;
        /// Registers a device for a login whose `verified_hash` was checked
        /// without a lock; fails if the passphrase changed since.
        LoginAddDevice = "login_add_device" {
            account_id: Uuid,
            verified_hash: String,
            #[serde(with = "serde_bytes")] token_hash: Vec<u8>,
        } -> Uuid;
        DeleteAccount = "delete_account" {
            account_id: Uuid,
            device_id: Uuid,
            verified_hash: String,
        } -> ();
        AccountKeys = "account_keys" { account_id: Uuid } -> ubs_proto::AccountKeys;
        /// Used bytes and the limits the account has, its own on top of the store's defaults.
        Usage = "usage" { account_id: Uuid } -> (i64, DefaultLimits);
        AuthHash = "auth_hash" { account_id: Uuid } -> String;
        /// With `revoke_others`, revokes every device but `current`.
        ChangePassphrase = "change_passphrase" {
            account_id: Uuid,
            verified_hash: String,
            auth_hash: String,
            new: ubs_proto::NewPassphrase,
            current: Uuid,
            revoke_others: bool,
        } -> ();
        RecoveryLookup = "recovery_lookup" { login: String } -> Option<RecoveryRow>;
        /// Sets a new passphrase, revokes every device and registers a new one.
        Recover = "recover" {
            account_id: Uuid,
            auth_hash: String,
            new: ubs_proto::NewPassphrase,
            #[serde(with = "serde_bytes")] token_hash: Vec<u8>,
        } -> Uuid;

        // ---- devices ----
        /// Resolves a token hash to its device. `AccountMoved` if the device's
        /// account moved to another cell.
        Authenticate = "authenticate" {
            #[serde(with = "serde_bytes")] token_hash: Vec<u8>,
        } -> DeviceAuth;
        /// The cell a token's account moved to, if it moved away from here.
        MovedTo = "moved_to" {
            #[serde(with = "serde_bytes")] token_hash: Vec<u8>,
        } -> Option<String>;
        ListDevices = "list_devices" { account_id: Uuid, current: Uuid } -> Vec<ubs_proto::Device>;
        SetDeviceMeta = "set_device_meta" {
            account_id: Uuid,
            caller: Uuid,
            device_id: Uuid,
            #[serde(with = "serde_bytes")] meta: Vec<u8>,
        } -> bool;
        RevokeDevice = "revoke_device" { account_id: Uuid, device_id: Uuid } -> ();
        DeviceExists = "device_exists" { device_id: Uuid } -> bool;
        TokenInUse = "token_in_use" {
            #[serde(with = "serde_bytes")] token_hash: Vec<u8>,
        } -> bool;

        // ---- records ----
        ListCollections = "list_collections" { account_id: Uuid } -> Vec<ubs_proto::CollectionInfo>;
        /// The collection's timestamps and up to `fetch` records after the
        /// cursor in `order`, from one snapshot, stopping early past `max_bytes`
        /// (after at least one record).
        ReadRecords = "read_records" {
            account_id: Uuid,
            collection: String,
            since: i64,
            after_id: Option<String>,
            order: ubs_proto::RecordOrder,
            fetch: i64,
            max_bytes: i64,
        } -> RecordRead;
        /// Upserts the batch under one new timestamp, which it answers.
        UploadRecords = "upload_records" { account_id: Uuid, device_id: Uuid, uploads: Vec<CollectionUpload> } -> Vec<i64>;
        DeleteCollection = "delete_collection" {
            account_id: Uuid,
            device_id: Uuid,
            collection: String,
        } -> ();

        // ---- commands ----
        /// Queues a command for `target`; `NotFound` if it isn't the account's device.
        SendCommand = "send_command" {
            account_id: Uuid,
            sender: Uuid,
            target: Uuid,
            #[serde(with = "serde_bytes")] payload: Vec<u8>,
        } -> Uuid;
        ListCommands = "list_commands" { device_id: Uuid } -> Vec<ubs_proto::Command>;
        AckCommand = "ack_command" { account_id: Uuid, device_id: Uuid, id: Uuid } -> bool;

        // ---- files ----
        /// Reserves storage for a file to `target`, charged to the account's quota.
        CreateBlob = "create_blob" { blob: NewBlob } -> Uuid;
        /// Stores chunk `index` of the sender's unfinished blob; answers whether the blob is now complete.
        PutBlobChunk = "put_blob_chunk" {
            account_id: Uuid,
            sender: Uuid,
            blob_id: Uuid,
            index: u32,
            #[serde(with = "serde_bytes")] data: Vec<u8>,
        } -> bool;
        /// Chunk `index` of a complete blob sent to `device_id`.
        GetBlobChunk = "get_blob_chunk" { device_id: Uuid, blob_id: Uuid, index: u32 } -> Option<serde_bytes::ByteBuf>;
        /// Deletes a blob its sender or target is done with, freeing its storage.
        DeleteBlob = "delete_blob" { account_id: Uuid, device_id: Uuid, blob_id: Uuid } -> bool;

        // ---- pairing ----
        /// Opens a channel; answers its expiry in unix milliseconds.
        OfferPairing = "offer_pairing" {
            id: String,
            account_id: Uuid,
            device_id: Uuid,
            #[serde(with = "serde_bytes")] join_hash: Vec<u8>,
            #[serde(with = "serde_bytes")] meta: Vec<u8>,
            ttl_secs: i64,
        } -> i64;
        JoinPairing = "join_pairing" {
            id: String,
            #[serde(with = "serde_bytes")] join_hash: Vec<u8>,
            #[serde(with = "serde_bytes")] public_key_hash: Vec<u8>,
            #[serde(with = "serde_bytes")] token_hash: Vec<u8>,
            #[serde(with = "serde_bytes")] meta: Vec<u8>,
        } -> ubs_proto::PairingJoined;
        /// Stores the new device's public key; false unless it matches the committed hash.
        RevealPairing = "reveal_pairing" {
            id: String,
            #[serde(with = "serde_bytes")] token_hash: Vec<u8>,
            #[serde(with = "serde_bytes")] public_key: Vec<u8>,
        } -> bool;
        /// Stores the offering device's public key once a joiner has committed to its own.
        RespondPairing = "respond_pairing" {
            id: String,
            device_id: Uuid,
            #[serde(with = "serde_bytes")] public_key: Vec<u8>,
        } -> bool;
        PairingStatus = "pairing_status" { id: String, device_id: Uuid } -> Option<ubs_proto::PairingStatus>;
        CompletePairing = "complete_pairing" {
            id: String,
            account_id: Uuid,
            approver: Uuid,
            #[serde(with = "serde_bytes")] sealed: Vec<u8>,
            replaces: Option<Uuid>,
        } -> ();
        CancelPairing = "cancel_pairing" { id: String, device_id: Uuid } -> bool;
        PairingResult = "pairing_result" {
            id: String,
            #[serde(with = "serde_bytes")] token_hash: Vec<u8>,
        } -> Option<ubs_proto::PairingResult>;

        // ---- operations ----
        /// Whether the database answers.
        Ping = "ping" {} -> bool;
        Totals = "totals" {} -> super::Totals;
        /// Deletes expired records, commands, files, pairing channels and invites, and
        /// old tombstones, and forgets throttle windows that have passed.
        Purge = "purge" {} -> PurgeReport;
        InsertInvite = "insert_invite" {
            #[serde(with = "serde_bytes")] code_hash: Vec<u8>,
            days: u32,
        } -> ();
        SetLimits = "set_limits" { login: String, change: LimitsChange } -> bool;
        ListAccounts = "list_accounts" {} -> Vec<AccountSummary>;
        DeleteAccountByLogin = "delete_account_by_login" { login: String } -> bool;
        /// Gives every account a new sync epoch if the database was restored
        /// (or is new); with `restored`, regardless.
        StartSyncEpoch = "start_sync_epoch" { restored: bool } -> bool;
        StartAccountEpoch = "start_account_epoch" { login: String } -> bool;

        // ---- throttles (see `throttle::Throttle`) ----
        /// Reserves an attempt under `key`; false once `max` are used this minute.
        ThrottleTake = "throttle_take" { key: String, max: u32 } -> bool;
        /// Returns an attempt that succeeded, so only failures count against `key`.
        ThrottleGiveBack = "throttle_give_back" { key: String } -> ();

        // ---- moving accounts ----
        SetFrozen = "set_frozen" { login: String, frozen: bool } -> bool;
        ExportAccount = "export_account" { login: String } -> Option<AccountExport>;
        /// Adds an exported account, frozen.
        ImportAccount = "import_account" { export: AccountExport } -> ();
        /// Deletes the frozen account and remembers where its tokens went.
        MarkMoved = "mark_moved" { login: String, cell: String } -> bool;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_names_are_unique_paths() {
        let mut names = call::METHODS.to_vec();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), call::METHODS.len());
        assert!(
            call::METHODS
                .iter()
                .all(|n| n.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
        );
    }

    #[test]
    fn frames_carry_events_and_keepalives() {
        let published = Published {
            origin: Some(Uuid::nil()),
            events: vec![Event::to_account(Uuid::nil(), PushMessage::Ready)],
        };
        let mut buf = encode_frame(&published);
        buf.extend([0, 0, 0, 0]);
        let whole = buf.clone();
        // Arriving a byte at a time, nothing decodes early.
        let mut partial = vec![];
        for b in &whole[..whole.len() - 5] {
            assert!(decode_frame(&mut partial).is_none());
            partial.push(*b);
        }
        assert_eq!(decode_frame(&mut buf), Some(Ok(Some(published))));
        assert_eq!(decode_frame(&mut buf), Some(Ok(None)));
        assert_eq!(decode_frame(&mut buf), None);
    }

    #[test]
    fn replies_round_trip() {
        let reply: Reply<Option<(Vec<u8>, KdfParams)>> = Err(StoreError::AccountMoved("c4".into()));
        let mut bytes = vec![];
        ciborium::into_writer(&reply, &mut bytes).unwrap();
        let back: Reply<Option<(Vec<u8>, KdfParams)>> =
            ciborium::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(back.unwrap_err(), StoreError::AccountMoved("c4".into()));
    }

    proptest::proptest! {
        /// Bytes from the stream in any chunking never panic or loop, and each call
        /// either takes a frame off the front or leaves the buffer alone.
        #[test]
        fn stream_garbage_never_panics(bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..400)) {
            let mut buf = bytes;
            for _ in 0..500 {
                let before = buf.len();
                match decode_frame(&mut buf) {
                    None => { proptest::prop_assert_eq!(buf.len(), before); break; }
                    Some(_) => proptest::prop_assert!(buf.len() < before),
                }
            }
        }

        /// A frame claiming a huge length waits for its bytes without allocating them.
        #[test]
        fn claimed_lengths_are_not_allocated(len in 1u32.., tail in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..32)) {
            let mut buf = len.to_be_bytes().to_vec();
            buf.extend(&tail);
            if (tail.len() as u64) < u64::from(len) {
                proptest::prop_assert!(decode_frame(&mut buf).is_none());
            }
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_frame_len() {
        let raw: [u8; 8] = kani::any();
        let buf_len: usize = kani::any();
        kani::assume(buf_len <= raw.len());
        let buf = &raw[..buf_len];

        match frame_len(buf) {
            None => {
                if buf_len >= 4 {
                    let claimed = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
                    assert!(buf_len - 4 < claimed);
                }
            }
            Some(len) => {
                assert!(buf_len >= 4);
                let claimed = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
                assert_eq!(len, claimed);
                assert!(4 + len <= buf_len);
                // Slicing the payload and draining the frame are always in bounds.
                let _ = &buf[4..4 + len];
            }
        }
    }

    #[kani::proof]
    fn verify_event_is_for() {
        let target: Option<u128> = kani::any();
        let exclude: Option<u128> = kani::any();
        let device: u128 = kani::any();

        let event = Event {
            account: Uuid::nil(),
            target: target.map(Uuid::from_u128),
            exclude: exclude.map(Uuid::from_u128),
            message: PushMessage::Ready,
            detail: None,
        };
        let d = Uuid::from_u128(device);
        let delivered = event.is_for(d);

        if exclude == Some(device) {
            assert!(!delivered);
        } else if let Some(t) = target {
            assert_eq!(delivered, t == device);
        } else {
            assert!(delivered);
        }
    }
}
