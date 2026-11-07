//! What the checks share: the tester, the account and limits they start from, and the helpers that wrap each store call.

use ubs_proto::{KdfParams, RecordOrder, RecordUpload};
use ubs_store_proto::client::StoreClient;
use ubs_store_proto::wire::{Method, call};
use ubs_store_proto::{
    BlobLimits, CommandLimits, Committed, DefaultLimits, Event, NewAccount, NewBlob, StoreError,
    Upload,
};
use uuid::Uuid;

pub(crate) struct Tester {
    pub(crate) store: StoreClient,
}

pub(crate) type Outcome = Result<(), String>;

macro_rules! ensure {
    ($cond:expr, $($msg:tt)+) => {
        if !$cond {
            return Err(format!($($msg)+));
        }
    };
}

pub(crate) use ensure;

/// What a method answered; the tests look at events instead of publishing them.
pub(crate) struct Done<T> {
    pub(crate) value: T,
    pub(crate) events: Vec<Event>,
}

/// A new account: its login, ID, first device and that device's token hash.
pub(crate) struct Account {
    pub(crate) login: String,
    pub(crate) id: Uuid,
    pub(crate) device: Uuid,
    pub(crate) token_hash: Vec<u8>,
}

pub(crate) const AUTH_HASH: &str = "$argon2id$conformance";
pub(crate) const MAX_DEVICES: i64 = 10;
pub(crate) const NO_QUOTA: i64 = 1 << 40;
pub(crate) const RETENTION_DAYS: u32 = 90;
pub(crate) const MAX_FILE_BYTES: i64 = 4 << 20;

/// The server's defaults the tests upload under: no quota to speak of,
/// nothing denied, records kept at most [`RETENTION_DAYS`], and files up to
/// [`MAX_FILE_BYTES`].
pub(crate) fn defaults() -> DefaultLimits {
    DefaultLimits {
        quota_bytes: NO_QUOTA,
        denied_collections: vec![],
        retention_days: RETENTION_DAYS,
        max_file_bytes: MAX_FILE_BYTES,
    }
}

pub(crate) fn blob_limits() -> BlobLimits {
    BlobLimits {
        upload_ttl_secs: 3600,
        max_upload_secs: 2 * 3600,
        ttl_secs: 3600,
    }
}

/// A sealed chunk of the right length for chunk `index` of a `size`-byte file.
pub(crate) fn chunk(size: u64, index: u32, fill: u8) -> Vec<u8> {
    let len = ubs_proto::sealed_chunk_len(size, index.into()).expect("a chunk of the file");
    vec![fill; len as usize]
}

pub(crate) fn token_hash() -> Vec<u8> {
    [Uuid::new_v4().into_bytes(), Uuid::new_v4().into_bytes()].concat()
}

pub(crate) fn record(id: &str, len: usize) -> RecordUpload {
    RecordUpload {
        id: id.into(),
        schema: 1,
        deleted: false,
        payload: vec![7; len],
        ttl_secs: None,
    }
}

pub(crate) fn limits() -> CommandLimits {
    CommandLimits {
        max_pending_commands: 10,
        max_pending_command_bytes: 1 << 20,
        command_ttl_secs: 3600,
    }
}

impl Tester {
    /// Runs a method; a reply that isn't one is a failed check.
    pub(crate) async fn call<M: Method>(
        &self,
        method: M,
    ) -> Result<Result<Committed<M::Output>, StoreError>, String> {
        self.store
            .call(&method)
            .await
            .map_err(|e| format!("{}: {e}", M::NAME))
    }

    /// Runs a method that must succeed.
    pub(crate) async fn ok<M: Method>(&self, method: M) -> Result<Done<M::Output>, String> {
        self.call(method)
            .await?
            .map(|c| Done {
                value: c.value,
                events: c.events,
            })
            .map_err(|e| format!("{}: unexpected {e:?}", M::NAME))
    }

    /// Runs a method that must fail with `want`.
    pub(crate) async fn fails<M: Method>(&self, method: M, want: StoreError) -> Outcome
    where
        M::Output: std::fmt::Debug,
    {
        match self.call(method).await? {
            Err(e) if e == want => Ok(()),
            other => Err(format!("{}: wanted {want:?}, got {other:?}", M::NAME)),
        }
    }

    pub(crate) async fn signup(&self) -> Result<Account, String> {
        let login = format!("conformance-{}@example.com", Uuid::new_v4());
        let id = Uuid::new_v4();
        let token_hash = token_hash();
        let device = self
            .ok(call::Signup {
                account: new_account(id, &login),
                invite: None,
                token_hash: token_hash.clone(),
                max_devices: MAX_DEVICES,
            })
            .await?
            .value;
        Ok(Account {
            login,
            id,
            device,
            token_hash,
        })
    }

    pub(crate) async fn upload(
        &self,
        a: &Account,
        collection: &str,
        batch: Vec<RecordUpload>,
        since: Option<i64>,
    ) -> Result<Result<Committed<i64>, StoreError>, String> {
        self.call(call::UploadRecords {
            upload: Upload {
                account_id: a.id,
                device_id: a.device,
                collection: collection.into(),
                if_unmodified_since: since,
                defaults: defaults(),
            },
            batch,
        })
        .await
    }

    /// An upload that must succeed; answers its timestamp.
    pub(crate) async fn put(
        &self,
        a: &Account,
        collection: &str,
        batch: Vec<RecordUpload>,
        since: Option<i64>,
    ) -> Result<i64, String> {
        self.upload(a, collection, batch, since)
            .await?
            .map(|c| c.value)
            .map_err(|e| format!("upload: unexpected {e:?}"))
    }

    pub(crate) async fn read(
        &self,
        a: &Account,
        collection: &str,
        since: i64,
    ) -> Result<ubs_store_proto::RecordRead, String> {
        Ok(self
            .ok(call::ReadRecords {
                account_id: a.id,
                collection: collection.into(),
                since,
                after_id: None,
                order: RecordOrder::Asc,
                fetch: 100,
            })
            .await?
            .value)
    }
}

pub(crate) fn new_account(id: Uuid, login: &str) -> NewAccount {
    NewAccount {
        id,
        login: login.into(),
        auth_hash: AUTH_HASH.into(),
        recovery_auth_hash: AUTH_HASH.into(),
        salt: vec![1; 16],
        kdf: KdfParams {
            alg: "argon2id".into(),
            m_cost: 19 * 1024,
            t_cost: 2,
            p_cost: 1,
        },
        wrapped_ak: vec![2; 72],
        wrapped_ak_recovery: vec![3; 72],
    }
}

impl Tester {
    pub(crate) async fn add_device(&self, a: &Account) -> Result<Uuid, String> {
        Ok(self
            .ok(call::LoginAddDevice {
                account_id: a.id,
                verified_hash: AUTH_HASH.into(),
                token_hash: token_hash(),
                max_devices: MAX_DEVICES,
            })
            .await?
            .value)
    }

    pub(crate) async fn used(&self, a: &Account) -> Result<i64, String> {
        Ok(self.ok(call::Usage { account_id: a.id }).await?.value.0)
    }

    pub(crate) fn new_blob(a: &Account, target: Uuid, size: u64) -> call::CreateBlob {
        call::CreateBlob {
            blob: NewBlob {
                account_id: a.id,
                sender: a.device,
                target,
                size,
            },
            defaults: defaults(),
            limits: blob_limits(),
        }
    }

    pub(crate) fn put_chunk(
        a: &Account,
        blob_id: Uuid,
        size: u64,
        index: u32,
    ) -> call::PutBlobChunk {
        call::PutBlobChunk {
            account_id: a.id,
            sender: a.device,
            blob_id,
            index,
            data: chunk(size, index, index as u8),
            limits: blob_limits(),
        }
    }
}
