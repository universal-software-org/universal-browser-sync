//! The storage seam. Handlers reach the database only through these traits.
//!
//! Each method is one use case and runs its whole transaction inside the
//! backend, so a backend can use its native locking and bulk statements and a
//! request costs the same round trips as hand-written SQL would.
//!
//! [`Store`] is one of two backends: SQLite in this process, or a storage
//! service elsewhere that speaks [`ubs_store_proto::wire`] (see
//! [`RemoteStore`]). Every method's signature is listed once, in `methods.rs`,
//! which forwards it to either backend and serves it for `store-serve`.
//!
//! Write methods return [`Committed`]: their result plus the push events the
//! write produced, for [`crate::bus::Bus`] to deliver once the transaction
//! has committed.

pub mod backup;
mod methods;
mod remote;
pub mod restore;
mod sqlite;

use std::path::Path;

use ubs_proto::{
    AccountKeys, CollectionInfo, CollectionUpload, Command, Device, KdfParams, NewPassphrase,
    PairingJoined, PairingResult, PairingStatus, RecordOrder,
};
use ubs_store_proto::{AccountExport, StoreError};
use uuid::Uuid;

pub(crate) use methods::serve_methods;
pub use remote::RemoteStore;
pub use sqlite::{
    DEFAULT_BLOB_LIMITS, DEFAULT_COMMAND_LIMITS, SqliteStore, default_account_limits, files_dir,
    lock_path, migrator,
};
pub use ubs_store_proto::rules;
pub use ubs_store_proto::{
    AccountLimits, AccountSummary, BlobLimits, CommandLimits, Committed, DefaultLimits,
    LimitChange, LimitsChange, LoginRow, NewBlob, PurgeReport, RecordRead, RecoveryRow, Totals,
};

use crate::auth::DeviceAuth;
use crate::error::ApiResult;

/// The storage backend.
#[derive(Clone)]
pub enum Store {
    Sqlite(SqliteStore),
    Remote(RemoteStore),
}

impl Store {
    /// Opens a SQLite database (see [`SqliteStore::connect`]).
    pub async fn connect(path: impl AsRef<Path>, readers: u32) -> anyhow::Result<Self> {
        SqliteStore::connect(path, readers).await.map(Store::Sqlite)
    }

    /// Opens a SQLite database for a server to serve from, holding its lock
    /// (see [`SqliteStore::connect_to_serve`]), keeping `keep_free` bytes of
    /// its disk free (see [`SqliteStore::keep_free`]) and compacting it first
    /// when that is worth it (see [`SqliteStore::compact_on_start`]). Admin
    /// commands, which may run beside a server, use [`Store::connect`].
    pub async fn open_to_serve(
        path: impl AsRef<Path>,
        readers: u32,
        keep_free: u64,
        defaults: DefaultLimits,
    ) -> anyhow::Result<Self> {
        let mut store = SqliteStore::connect_to_serve(path, readers).await?;
        store.keep_free(keep_free);
        store.set_default_limits(defaults);
        store.compact_on_start().await?;
        Ok(Store::Sqlite(store))
    }

    /// The SQLite backend, if this is one.
    pub fn sqlite(&self) -> Option<&SqliteStore> {
        match self {
            Store::Sqlite(s) => Some(s),
            Store::Remote(_) => None,
        }
    }

    /// A consistent copy of the database, for SQLite only: a storage service
    /// backs itself up.
    pub async fn backup_to(&self, path: &Path) -> ApiResult<()> {
        match self {
            Store::Sqlite(s) => s.backup_to(path).await,
            Store::Remote(_) => Err(StoreError::Unsupported(
                "a remote store backs itself up; UBS_BACKUP_DIR needs UBS_STORE=sqlite".into(),
            )
            .into()),
        }
    }

    /// Closes every connection, as tests do to simulate a lost database.
    #[doc(hidden)]
    pub async fn close(&self) {
        if let Store::Sqlite(s) = self {
            s.close().await;
        }
    }
}

/// An account to create at sign-up.
pub struct NewAccount<'a> {
    pub id: Uuid,
    pub login: &'a str,
    pub auth_hash: String,
    pub recovery_auth_hash: String,
    pub salt: &'a [u8],
    pub kdf: &'a KdfParams,
    pub wrapped_ak: &'a [u8],
    pub wrapped_ak_recovery: &'a [u8],
}

pub trait AccountStore {
    /// Salt and KDF parameters of the account with this login.
    fn prelogin(
        &self,
        login: &str,
    ) -> impl Future<Output = ApiResult<Option<(Vec<u8>, KdfParams)>>> + Send;
    /// Whether an invite exists, is unused and has not expired. Takes no lock.
    fn invite_is_open(&self, code_hash: &[u8]) -> impl Future<Output = ApiResult<bool>> + Send;
    /// Creates the account, claiming `invite` if given, and registers its
    /// first device. Returns the device ID.
    fn signup(
        &self,
        account: NewAccount<'_>,
        invite: Option<&[u8]>,
        token_hash: &[u8],
    ) -> impl Future<Output = ApiResult<Uuid>> + Send;
    fn login_lookup(&self, login: &str)
    -> impl Future<Output = ApiResult<Option<LoginRow>>> + Send;
    /// Registers a device for a login whose `verified_hash` was checked
    /// without a lock; fails if the passphrase changed since.
    fn login_add_device(
        &self,
        account_id: Uuid,
        verified_hash: &str,
        token_hash: &[u8],
    ) -> impl Future<Output = ApiResult<Uuid>> + Send;
    fn delete_account(
        &self,
        account_id: Uuid,
        device_id: Uuid,
        verified_hash: &str,
    ) -> impl Future<Output = ApiResult<Committed<()>>> + Send;
    fn account_keys(&self, account_id: Uuid)
    -> impl Future<Output = ApiResult<AccountKeys>> + Send;
    /// Used bytes and the limits the account has, its own on top of the store's defaults.
    fn usage(
        &self,
        account_id: Uuid,
    ) -> impl Future<Output = ApiResult<(i64, DefaultLimits)>> + Send;
    fn auth_hash(&self, account_id: Uuid) -> impl Future<Output = ApiResult<String>> + Send;
    /// Sets a new passphrase; with `revoke_others`, revokes every device but `current`.
    fn change_passphrase(
        &self,
        account_id: Uuid,
        verified_hash: &str,
        auth_hash: &str,
        new: &NewPassphrase,
        current: Uuid,
        revoke_others: bool,
    ) -> impl Future<Output = ApiResult<Committed<()>>> + Send;
    fn recovery_lookup(
        &self,
        login: &str,
    ) -> impl Future<Output = ApiResult<Option<RecoveryRow>>> + Send;
    /// Sets a new passphrase, revokes every device and registers a new one.
    fn recover(
        &self,
        account_id: Uuid,
        auth_hash: &str,
        new: &NewPassphrase,
        token_hash: &[u8],
    ) -> impl Future<Output = ApiResult<Committed<Uuid>>> + Send;
}

pub trait DeviceStore {
    /// Resolves a token hash to its device, refreshing `last_seen` when stale.
    /// `AccountMoved` if the device's account moved to another cell.
    fn authenticate(&self, token_hash: &[u8])
    -> impl Future<Output = ApiResult<DeviceAuth>> + Send;
    /// The cell a token's account moved to, if it moved away from here.
    fn moved_to(&self, token_hash: &[u8])
    -> impl Future<Output = ApiResult<Option<String>>> + Send;
    fn list_devices(
        &self,
        account_id: Uuid,
        current: Uuid,
    ) -> impl Future<Output = ApiResult<Vec<Device>>> + Send;
    /// False if the account has no such device.
    fn set_device_meta(
        &self,
        account_id: Uuid,
        caller: Uuid,
        device_id: Uuid,
        meta: &[u8],
    ) -> impl Future<Output = ApiResult<bool>> + Send;
    /// Revokes the device and the commands it sent; `NotFound` if it isn't the account's.
    fn revoke_device(
        &self,
        account_id: Uuid,
        device_id: Uuid,
    ) -> impl Future<Output = ApiResult<Committed<()>>> + Send;
    fn device_exists(&self, device_id: Uuid) -> impl Future<Output = ApiResult<bool>> + Send;
    fn token_in_use(&self, token_hash: &[u8]) -> impl Future<Output = ApiResult<bool>> + Send;
}

pub trait RecordStore {
    fn list_collections(
        &self,
        account_id: Uuid,
    ) -> impl Future<Output = ApiResult<Vec<CollectionInfo>>> + Send;
    /// The collection's timestamps and up to `fetch` records after the cursor
    /// in `order` (see [`ubs_proto::RecordQuery`]), read from one snapshot,
    /// stopping early once `max_bytes` of records have been read (after at least one).
    #[allow(clippy::too_many_arguments)]
    fn read_records(
        &self,
        account_id: Uuid,
        collection: &str,
        since: i64,
        after_id: Option<&str>,
        order: RecordOrder,
        fetch: i64,
        max_bytes: i64,
    ) -> impl Future<Output = ApiResult<RecordRead>> + Send;
    /// Upserts the records of every upload, or of none if any is refused. Returns each
    /// collection's new timestamp.
    fn upload_records(
        &self,
        account_id: Uuid,
        device_id: Uuid,
        uploads: Vec<CollectionUpload>,
    ) -> impl Future<Output = ApiResult<Committed<Vec<i64>>>> + Send;
    fn delete_collection(
        &self,
        account_id: Uuid,
        device_id: Uuid,
        collection: &str,
    ) -> impl Future<Output = ApiResult<Committed<()>>> + Send;
}

pub trait CommandStore {
    /// Queues a command for `target`; `NotFound` if it isn't the account's device.
    fn send_command(
        &self,
        account_id: Uuid,
        sender: Uuid,
        target: Uuid,
        payload: &[u8],
    ) -> impl Future<Output = ApiResult<Committed<Uuid>>> + Send;
    fn list_commands(
        &self,
        device_id: Uuid,
    ) -> impl Future<Output = ApiResult<Vec<Command>>> + Send;
    /// False if the device has no such command.
    fn ack_command(
        &self,
        account_id: Uuid,
        device_id: Uuid,
        id: Uuid,
    ) -> impl Future<Output = ApiResult<bool>> + Send;
}

/// Files on their way from one device to another, stored as sealed chunks.
pub trait BlobStore {
    /// Reserves storage for a file to `blob.target`, charged to the account's quota.
    /// `NotFound` if the target isn't the account's device; `FileTooLarge` over the account's
    /// `max_file_bytes`.
    fn create_blob(&self, blob: &NewBlob) -> impl Future<Output = ApiResult<Uuid>> + Send;
    /// Stores chunk `index` of the sender's unfinished blob. True once every chunk has arrived;
    /// then the blob can be read, and expires after the store's blob `ttl_secs`.
    fn put_blob_chunk(
        &self,
        account_id: Uuid,
        sender: Uuid,
        blob_id: Uuid,
        index: u32,
        data: &[u8],
    ) -> impl Future<Output = ApiResult<bool>> + Send;
    /// Chunk `index` of a complete, unexpired blob sent to `device_id`.
    fn get_blob_chunk(
        &self,
        device_id: Uuid,
        blob_id: Uuid,
        index: u32,
    ) -> impl Future<Output = ApiResult<Option<serde_bytes::ByteBuf>>> + Send;
    /// Deletes a blob sent by or to `device_id`, giving its storage back. False if there is none.
    fn delete_blob(
        &self,
        account_id: Uuid,
        device_id: Uuid,
        blob_id: Uuid,
    ) -> impl Future<Output = ApiResult<bool>> + Send;
}

pub trait PairingStore {
    /// Opens a channel offered by a signed-in device; returns its expiry in unix milliseconds.
    fn offer_pairing(
        &self,
        id: &str,
        account_id: Uuid,
        device_id: Uuid,
        join_hash: &[u8],
        meta: &[u8],
        ttl_secs: i64,
    ) -> impl Future<Output = ApiResult<i64>> + Send;
    /// Binds a new device to the channel. Not found if the channel is unknown or
    /// expired or the join hash is wrong; a conflict if another device joined first.
    fn join_pairing(
        &self,
        id: &str,
        join_hash: &[u8],
        public_key_hash: &[u8],
        token_hash: &[u8],
        meta: &[u8],
    ) -> impl Future<Output = ApiResult<PairingJoined>> + Send;
    /// Stores the joined device's public key if it hashes to what it committed to at joining.
    fn reveal_pairing(
        &self,
        id: &str,
        token_hash: &[u8],
        public_key: &[u8],
    ) -> impl Future<Output = ApiResult<bool>> + Send;
    /// Stores the offering device's public key, if a joiner has committed to its own and none
    /// was stored yet.
    fn respond_pairing(
        &self,
        id: &str,
        device_id: Uuid,
        public_key: &[u8],
    ) -> impl Future<Output = ApiResult<bool>> + Send;
    /// What the offering device sees; `None` if the channel is unknown, expired or not its own.
    fn pairing_status(
        &self,
        id: &str,
        device_id: Uuid,
    ) -> impl Future<Output = ApiResult<Option<PairingStatus>>> + Send;
    /// Stores the sealed key and registers the new device. `replaces` is revoked in the same
    /// write, so it frees its place under the device cap.
    fn complete_pairing(
        &self,
        id: &str,
        account_id: Uuid,
        approver: Uuid,
        sealed: &[u8],
        replaces: Option<Uuid>,
    ) -> impl Future<Output = ApiResult<Committed<()>>> + Send;
    /// Deletes a channel its offering device gives up on; false if there was none.
    fn cancel_pairing(
        &self,
        id: &str,
        device_id: Uuid,
    ) -> impl Future<Output = ApiResult<bool>> + Send;
    /// What the new device sees; once approved, hands it out and deletes the
    /// channel. `None` if the channel is unknown or expired or the token is wrong.
    fn pairing_result(
        &self,
        id: &str,
        token_hash: &[u8],
    ) -> impl Future<Output = ApiResult<Option<PairingResult>>> + Send;
}

pub trait OpsStore {
    /// Whether the database answers.
    fn ping(&self) -> impl Future<Output = bool> + Send;
    fn totals(&self) -> impl Future<Output = ApiResult<Totals>> + Send;
    /// Deletes expired records, commands, files, pairing channels and invites, and old tombstones.
    fn purge(&self) -> impl Future<Output = ApiResult<PurgeReport>> + Send;
    fn insert_invite(
        &self,
        code_hash: &[u8],
        days: u32,
    ) -> impl Future<Output = ApiResult<()>> + Send;
    /// False if no account has this login.
    fn set_limits(
        &self,
        login: &str,
        change: &LimitsChange,
    ) -> impl Future<Output = ApiResult<bool>> + Send;
    fn list_accounts(&self) -> impl Future<Output = ApiResult<Vec<AccountSummary>>> + Send;
    /// False if no account has this login.
    fn delete_account_by_login(&self, login: &str) -> impl Future<Output = ApiResult<bool>> + Send;
    /// Gives every account a new sync epoch if the database was restored from
    /// one of its own backups (or is new); with `restored`, regardless. True
    /// if it did.
    fn start_sync_epoch(&self, restored: bool) -> impl Future<Output = ApiResult<bool>> + Send;
    /// Gives one account a new sync epoch, after restoring only that account.
    /// False if no account has this login.
    fn start_account_epoch(&self, login: &str) -> impl Future<Output = ApiResult<bool>> + Send;
}

/// Moving an account to another cell: freeze it, copy it with
/// `export_account` and `import_account`, then `mark_moved` here.
pub trait MoveStore {
    /// While frozen, writes to the account fail with `AccountMoving`. False
    /// if no account has this login.
    fn set_frozen(&self, login: &str, frozen: bool)
    -> impl Future<Output = ApiResult<bool>> + Send;
    /// Everything the account holds, or `None` if no account has this login.
    fn export_account(
        &self,
        login: &str,
    ) -> impl Future<Output = ApiResult<Option<AccountExport>>> + Send;
    /// Adds an exported account, frozen. `Conflict` if its login or ID is
    /// already here.
    fn import_account(&self, export: &AccountExport) -> impl Future<Output = ApiResult<()>> + Send;
    /// After the account was imported into `cell`: deletes it here and
    /// remembers where its devices' tokens went. Refused unless the account is
    /// frozen. False if no account has this login.
    fn mark_moved(
        &self,
        login: &str,
        cell: &str,
    ) -> impl Future<Output = ApiResult<Committed<bool>>> + Send;
}

/// Attempt counters shared by every server on the store (see
/// [`throttle::Throttle`]): failed logins per login, wrong invite codes overall.
pub trait ThrottleStore {
    /// Reserves an attempt under `key`; false once `max` are used this minute.
    fn throttle_take(&self, key: &str, max: u32) -> impl Future<Output = ApiResult<bool>> + Send;
    /// Returns an attempt that succeeded, so only failures count against `key`.
    fn throttle_give_back(&self, key: &str) -> impl Future<Output = ApiResult<()>> + Send;
}

/// Declares `Backend` and its blanket impl from one list of store traits, so adding a trait is a one-line change.
macro_rules! backend {
    ($($store:ident),+ $(,)?) => {
        /// Everything a storage backend provides.
        pub trait Backend: $($store +)+ Clone + Send + Sync + 'static {}

        impl<T> Backend for T where T: $($store +)+ Clone + Send + Sync + 'static {}
    };
}

backend!(
    AccountStore,
    DeviceStore,
    RecordStore,
    CommandStore,
    BlobStore,
    PairingStore,
    OpsStore,
    MoveStore,
    ThrottleStore,
);

const _: fn() = {
    fn assert_backend<B: Backend>() {}
    assert_backend::<Store>
};
