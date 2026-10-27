//! Black-box tests for a storage service: anything that serves
//! [`ubs_store_proto::wire`] must pass them before it carries accounts.
//!
//! They talk to the service only through the protocol, and each makes its own
//! accounts under random logins, so they can run against a service that holds
//! other data. Run them with `ubs-store-conformance <url> <token>`, or call
//! [`run`] from a test.

use std::time::Duration;

use tokio::sync::mpsc;
use ubs_proto::{KdfParams, PushMessage, RecordOrder, RecordUpload};
use ubs_store_proto::client::StoreClient;
use ubs_store_proto::wire::{Method, Published, call};
use ubs_store_proto::{
    AccountLimits, BlobLimits, CommandLimits, Committed, DefaultLimits, Event, LimitChange,
    LimitsChange, NewAccount, NewBlob, StoreError, Upload, rules,
};
use uuid::Uuid;

/// One check and how it went.
#[derive(Debug)]
pub struct Check {
    pub name: &'static str,
    pub outcome: Result<(), String>,
}

/// Runs every check against the service at `url`.
pub async fn run(url: &str, token: &str) -> Vec<Check> {
    let t = Tester {
        store: StoreClient::new(url, token, Uuid::new_v4()),
    };
    let mut checks = Vec::new();
    macro_rules! check {
        ($($name:literal => $f:ident,)*) => {$(
            checks.push(Check { name: $name, outcome: $f(&t).await });
        )*};
    }
    check! {
        "a wrong token is refused" => wrong_token,
        "accounts sign up once per login" => signup,
        "tokens find their devices until revoked" => tokens,
        "timestamps only go up" => monotonic,
        "a stale precondition fails the upload" => precondition,
        "quotas stop growth, not shrinking" => quotas,
        "denied collections only shrink; retention cuts TTLs" => account_limits,
        "deletions stay as tombstones" => tombstones,
        "commands queue, list and acknowledge" => commands,
        "files upload in chunks, reach only their target and count against the quota" => files,
        "forgetting a device gives back the storage of its files" => files_of_revoked_devices,
        "exports import back exactly, frozen" => export_import,
        "a frozen account refuses writes, not reads" => frozen,
        "moved accounts send their tokens on" => moved,
        "attempts count per key until given back" => throttles,
        "events reach every follower, tagged with the writer" => events,
    }
    checks
}

struct Tester {
    store: StoreClient,
}

type Outcome = Result<(), String>;

macro_rules! ensure {
    ($cond:expr, $($msg:tt)+) => {
        if !$cond {
            return Err(format!($($msg)+));
        }
    };
}

/// What a method answered; the tests look at events instead of publishing them.
struct Done<T> {
    value: T,
    events: Vec<Event>,
}

/// A new account: its login, ID, first device and that device's token hash.
struct Account {
    login: String,
    id: Uuid,
    device: Uuid,
    token_hash: Vec<u8>,
}

const AUTH_HASH: &str = "$argon2id$conformance";
const MAX_DEVICES: i64 = 10;
const NO_QUOTA: i64 = 1 << 40;
const RETENTION_DAYS: u32 = 90;
const MAX_FILE_BYTES: i64 = 4 << 20;

/// The server's defaults the tests upload under: no quota to speak of,
/// nothing denied, records kept at most [`RETENTION_DAYS`], and files up to
/// [`MAX_FILE_BYTES`].
fn defaults() -> DefaultLimits {
    DefaultLimits {
        quota_bytes: NO_QUOTA,
        denied_collections: vec![],
        retention_days: RETENTION_DAYS,
        max_file_bytes: MAX_FILE_BYTES,
    }
}

fn blob_limits() -> BlobLimits {
    BlobLimits {
        upload_ttl_secs: 3600,
        max_upload_secs: 2 * 3600,
        ttl_secs: 3600,
    }
}

/// A sealed chunk of the right length for chunk `index` of a `size`-byte file.
fn chunk(size: u64, index: u32, fill: u8) -> Vec<u8> {
    let len = ubs_proto::sealed_chunk_len(size, index.into()).expect("a chunk of the file");
    vec![fill; len as usize]
}

fn token_hash() -> Vec<u8> {
    [Uuid::new_v4().into_bytes(), Uuid::new_v4().into_bytes()].concat()
}

fn record(id: &str, len: usize) -> RecordUpload {
    RecordUpload {
        id: id.into(),
        schema: 1,
        deleted: false,
        payload: vec![7; len],
        ttl_secs: None,
    }
}

fn limits() -> CommandLimits {
    CommandLimits {
        max_pending_commands: 10,
        max_pending_command_bytes: 1 << 20,
        command_ttl_secs: 3600,
    }
}

impl Tester {
    /// Runs a method; a reply that isn't one is a failed check.
    async fn call<M: Method>(
        &self,
        method: M,
    ) -> Result<Result<Committed<M::Output>, StoreError>, String> {
        self.store
            .call(&method)
            .await
            .map_err(|e| format!("{}: {e}", M::NAME))
    }

    /// Runs a method that must succeed.
    async fn ok<M: Method>(&self, method: M) -> Result<Done<M::Output>, String> {
        self.call(method)
            .await?
            .map(|c| Done {
                value: c.value,
                events: c.events,
            })
            .map_err(|e| format!("{}: unexpected {e:?}", M::NAME))
    }

    /// Runs a method that must fail with `want`.
    async fn fails<M: Method>(&self, method: M, want: StoreError) -> Outcome
    where
        M::Output: std::fmt::Debug,
    {
        match self.call(method).await? {
            Err(e) if e == want => Ok(()),
            other => Err(format!("{}: wanted {want:?}, got {other:?}", M::NAME)),
        }
    }

    async fn signup(&self) -> Result<Account, String> {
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

    async fn upload(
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
    async fn put(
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

    async fn read(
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

fn new_account(id: Uuid, login: &str) -> NewAccount {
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

async fn wrong_token(t: &Tester) -> Outcome {
    let stranger = StoreClient::new(t.store.base(), "not-the-token", Uuid::new_v4());
    match stranger.call(&call::Ping {}).await {
        Err(ubs_store_proto::client::CallError::Refused { status, .. })
            if status.as_u16() == 401 =>
        {
            Ok(())
        }
        other => Err(format!("wanted 401, got {other:?}")),
    }
}

async fn signup(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    let pre = t
        .ok(call::Prelogin {
            login: a.login.clone(),
        })
        .await?
        .value;
    ensure!(
        pre.as_ref().is_some_and(|(salt, _)| salt == &vec![1; 16]),
        "prelogin answered {pre:?}"
    );
    let row = t
        .ok(call::LoginLookup {
            login: a.login.clone(),
        })
        .await?
        .value;
    ensure!(
        row.is_some_and(|r| r.account_id == a.id && r.auth_hash == AUTH_HASH),
        "login lookup missed the account"
    );
    let again = t
        .call(call::Signup {
            account: new_account(Uuid::new_v4(), &a.login),
            invite: None,
            token_hash: token_hash(),
            max_devices: MAX_DEVICES,
        })
        .await?;
    ensure!(
        is_conflict(&again, "login_taken"),
        "signing up twice got {again:?}"
    );
    let missing = t
        .ok(call::Prelogin {
            login: format!("{}x", a.login),
        })
        .await?
        .value;
    ensure!(missing.is_none(), "an unknown login has a salt");
    Ok(())
}

/// Conflicts carry a message of the backend's own: compare codes only.
fn is_conflict<T>(reply: &Result<T, StoreError>, want: &str) -> bool {
    matches!(reply, Err(StoreError::Conflict { code, .. }) if code == want)
}

async fn tokens(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    let auth = t
        .ok(call::Authenticate {
            token_hash: a.token_hash.clone(),
        })
        .await?
        .value;
    ensure!(
        auth.account_id == a.id && auth.device_id == a.device,
        "token found {auth:?}"
    );
    ensure!(
        t.ok(call::TokenInUse {
            token_hash: a.token_hash.clone()
        })
        .await?
        .value,
        "token not in use"
    );
    let second_hash = token_hash();
    let second = t
        .ok(call::LoginAddDevice {
            account_id: a.id,
            verified_hash: AUTH_HASH.into(),
            token_hash: second_hash.clone(),
            max_devices: MAX_DEVICES,
        })
        .await?
        .value;
    let listed = t
        .ok(call::ListDevices {
            account_id: a.id,
            current: a.device,
        })
        .await?
        .value;
    ensure!(listed.len() == 2, "listed {} devices", listed.len());
    let revoked = t
        .ok(call::RevokeDevice {
            account_id: a.id,
            device_id: second,
        })
        .await?;
    ensure!(
        revoked
            .events
            .iter()
            .any(|e| e.target == Some(second) && e.message == PushMessage::DeviceRevoked),
        "revoking produced {:?}",
        revoked.events
    );
    t.fails(
        call::Authenticate {
            token_hash: second_hash,
        },
        StoreError::Unauthorized,
    )
    .await?;
    t.fails(
        call::LoginAddDevice {
            account_id: a.id,
            verified_hash: "a passphrase changed since".into(),
            token_hash: token_hash(),
            max_devices: MAX_DEVICES,
        },
        StoreError::InvalidCredentials,
    )
    .await
}

async fn monotonic(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    let mut last = 0;
    for i in 0..5 {
        let written = t
            .upload(&a, "tabs", vec![record(&format!("r{i}"), 10)], None)
            .await?
            .map_err(|e| format!("{e:?}"))?;
        ensure!(
            written.value > last,
            "upload {i} got {} after {last}",
            written.value
        );
        ensure!(
            written
                .events
                .iter()
                .any(|e| e.account == a.id && e.exclude == Some(a.device)),
            "an upload produced {:?}",
            written.events
        );
        last = written.value;
    }
    let read = t.read(&a, "tabs", 0).await?;
    ensure!(
        read.records.len() == 5 && read.last_modified == last,
        "read {} records, last {}",
        read.records.len(),
        read.last_modified
    );
    let mut stamps: Vec<i64> = read.records.iter().map(|r| r.modified).collect();
    let sorted = stamps.windows(2).all(|w| w[0] < w[1]);
    ensure!(sorted, "records out of order: {stamps:?}");
    stamps.dedup();
    ensure!(stamps.len() == 5, "timestamps reused");
    let after = t.read(&a, "tabs", read.records[2].modified).await?;
    ensure!(
        after.records.len() == 2,
        "reading after a cursor gave {}",
        after.records.len()
    );
    Ok(())
}

async fn precondition(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    let first = t
        .put(&a, "bookmarks", vec![record("a", 10)], Some(0))
        .await?;
    t.put(&a, "bookmarks", vec![record("b", 10)], Some(first))
        .await?;
    match t
        .upload(&a, "bookmarks", vec![record("c", 10)], Some(first))
        .await?
    {
        Err(StoreError::PreconditionFailed) => Ok(()),
        other => Err(format!("a stale upload got {other:?}")),
    }
}

async fn quotas(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    ensure!(
        t.ok(call::SetLimits {
            login: a.login.clone(),
            change: LimitsChange {
                quota_bytes: LimitChange::Set(2_000),
                ..Default::default()
            },
        })
        .await?
        .value,
        "no account to set a quota on"
    );
    t.put(&a, "history", vec![record("a", 1_000)], None).await?;
    match t
        .upload(&a, "history", vec![record("b", 1_000)], None)
        .await?
    {
        Err(StoreError::QuotaExceeded) => {}
        other => return Err(format!("growing past the quota got {other:?}")),
    }
    // Replacing with something smaller is always allowed.
    t.put(&a, "history", vec![record("a", 10)], None).await?;
    let (used, limits) = t.ok(call::Usage { account_id: a.id }).await?.value;
    ensure!(
        limits.quota_bytes == Some(2_000) && used > 10 && used < 1_000,
        "usage {used} of {limits:?}"
    );
    Ok(())
}

async fn account_limits(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    ensure!(
        !t.ok(call::SetLimits {
            login: "nobody@example.com".into(),
            change: LimitsChange::default(),
        })
        .await?
        .value,
        "set limits on an account that doesn't exist"
    );
    t.put(&a, "history", vec![record("old", 100)], None).await?;
    let set = |change| call::SetLimits {
        login: a.login.clone(),
        change,
    };
    t.ok(set(LimitsChange {
        denied_collections: LimitChange::Set(vec!["history".into()]),
        retention_days: LimitChange::Set(1),
        ..Default::default()
    }))
    .await?;
    match t
        .upload(&a, "history", vec![record("new", 10)], None)
        .await?
    {
        Err(StoreError::CollectionDenied) => {}
        other => return Err(format!("growing a denied collection got {other:?}")),
    }
    // What it holds can still be deleted, and other collections still grow.
    let mut tombstone = record("old", 0);
    tombstone.deleted = true;
    t.put(&a, "history", vec![tombstone], None).await?;
    let mut tabs = record("t", 10);
    tabs.ttl_secs = Some(30 * 86_400);
    t.put(&a, "tabs", vec![tabs], None).await?;
    let export = t
        .ok(call::ExportAccount {
            login: a.login.clone(),
        })
        .await?
        .value
        .ok_or("nothing exported")?;
    let t_record = export
        .records
        .iter()
        .find(|r| r.id == "t")
        .ok_or("tabs record missing")?;
    let kept = t_record.ttl_expires.ok_or("TTL dropped")? - t_record.modified;
    ensure!(
        (0..=86_400_000).contains(&kept),
        "a 30-day TTL under 1-day retention expires after {kept} ms"
    );
    let (_, limits) = t.ok(call::Usage { account_id: a.id }).await?.value;
    ensure!(
        limits
            == AccountLimits {
                quota_bytes: None,
                denied_collections: Some(vec!["history".into()]),
                retention_days: Some(1),
                max_file_bytes: None,
            },
        "limits read back as {limits:?}"
    );
    // Keep leaves a limit alone; Default goes back to the server's.
    t.ok(set(LimitsChange {
        denied_collections: LimitChange::Default,
        ..Default::default()
    }))
    .await?;
    let (_, limits) = t.ok(call::Usage { account_id: a.id }).await?.value;
    ensure!(
        limits.denied_collections.is_none() && limits.retention_days == Some(1),
        "after resetting one limit: {limits:?}"
    );
    t.put(&a, "history", vec![record("new", 10)], None).await?;
    Ok(())
}

async fn tombstones(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    t.put(&a, "tabs", vec![record("gone", 50)], None).await?;
    let mut tombstone = record("gone", 0);
    tombstone.deleted = true;
    t.put(&a, "tabs", vec![tombstone], None).await?;
    let read = t.read(&a, "tabs", 0).await?;
    ensure!(
        read.records.len() == 1 && read.records[0].deleted && read.records[0].payload.is_empty(),
        "read {:?}",
        read.records
    );
    let deleted = t
        .ok(call::DeleteCollection {
            account_id: a.id,
            device_id: a.device,
            collection: "tabs".into(),
        })
        .await?;
    ensure!(
        !deleted.events.is_empty(),
        "deleting a collection told no device"
    );
    ensure!(
        t.read(&a, "tabs", 0).await?.records.is_empty(),
        "the collection survived its deletion"
    );
    Ok(())
}

async fn commands(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    let target = t
        .ok(call::LoginAddDevice {
            account_id: a.id,
            verified_hash: AUTH_HASH.into(),
            token_hash: token_hash(),
            max_devices: MAX_DEVICES,
        })
        .await?
        .value;
    let sent = t
        .ok(call::SendCommand {
            account_id: a.id,
            sender: a.device,
            target,
            payload: vec![9; 40],
            limits: limits(),
        })
        .await?;
    ensure!(
        sent.events
            .iter()
            .any(|e| e.target == Some(target) && e.message == PushMessage::Command),
        "sending produced {:?}",
        sent.events
    );
    let listed = t
        .ok(call::ListCommands {
            device_id: target,
            limit: 10,
        })
        .await?
        .value;
    ensure!(
        listed.len() == 1 && listed[0].payload == vec![9; 40],
        "listed {listed:?}"
    );
    ensure!(
        t.ok(call::AckCommand {
            account_id: a.id,
            device_id: target,
            id: sent.value
        })
        .await?
        .value,
        "ack found nothing"
    );
    ensure!(
        !t.ok(call::AckCommand {
            account_id: a.id,
            device_id: target,
            id: sent.value
        })
        .await?
        .value,
        "acked twice"
    );
    t.fails(
        call::SendCommand {
            account_id: a.id,
            sender: a.device,
            target: Uuid::new_v4(),
            payload: vec![1],
            limits: limits(),
        },
        StoreError::NotFound,
    )
    .await
}

impl Tester {
    async fn add_device(&self, a: &Account) -> Result<Uuid, String> {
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

    async fn used(&self, a: &Account) -> Result<i64, String> {
        Ok(self.ok(call::Usage { account_id: a.id }).await?.value.0)
    }

    fn new_blob(a: &Account, target: Uuid, size: u64) -> call::CreateBlob {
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

    fn put_chunk(a: &Account, blob_id: Uuid, size: u64, index: u32) -> call::PutBlobChunk {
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

async fn files(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    let target = t.add_device(&a).await?;
    let size = ubs_proto::FILE_CHUNK_LEN + 10;
    let before = t.used(&a).await?;
    let blob = t.ok(Tester::new_blob(&a, target, size)).await?.value;
    let charged = t.used(&a).await? - before;
    ensure!(
        charged == rules::blob_cost(size),
        "a {size}-byte file charged {charged}"
    );
    let get = |device_id, index| call::GetBlobChunk {
        device_id,
        blob_id: blob,
        index,
    };
    ensure!(
        t.ok(get(target, 1)).await?.value.is_none(),
        "an unfinished blob could be read"
    );
    let mut short = Tester::put_chunk(&a, blob, size, 1);
    short.data.pop();
    match t.call(short).await? {
        Err(StoreError::BadRequest { .. }) => {}
        other => return Err(format!("a chunk of the wrong length got {other:?}")),
    }
    let mut past = Tester::put_chunk(&a, blob, size, 1);
    past.index = 2;
    match t.call(past).await? {
        Err(StoreError::BadRequest { .. }) => {}
        other => return Err(format!("a chunk past the end got {other:?}")),
    }
    // Out of order, and once retried: complete when every chunk is in.
    ensure!(
        !t.ok(Tester::put_chunk(&a, blob, size, 1)).await?.value,
        "complete after one of two chunks"
    );
    ensure!(
        !t.ok(Tester::put_chunk(&a, blob, size, 1)).await?.value,
        "complete after a retried chunk"
    );
    ensure!(
        t.ok(Tester::put_chunk(&a, blob, size, 0)).await?.value,
        "not complete after both chunks"
    );
    let again = t.call(Tester::put_chunk(&a, blob, size, 0)).await?;
    ensure!(
        is_conflict(&again, "blob_complete"),
        "a chunk after the last got {again:?}"
    );
    let read = t.ok(get(target, 1)).await?.value;
    ensure!(
        read.map(|b| b.into_vec()) == Some(chunk(size, 1, 1)),
        "the target read back something else"
    );
    ensure!(
        t.ok(get(a.device, 0)).await?.value.is_none(),
        "the sender could read its own blob"
    );
    ensure!(
        t.ok(call::DeleteBlob {
            account_id: a.id,
            device_id: target,
            blob_id: blob,
        })
        .await?
        .value,
        "the target couldn't delete the blob"
    );
    ensure!(
        t.used(&a).await? == before,
        "deleting the blob didn't give its storage back"
    );
    ensure!(
        t.ok(get(target, 0)).await?.value.is_none(),
        "a deleted blob could be read"
    );
    t.fails(
        Tester::new_blob(&a, Uuid::new_v4(), 10),
        StoreError::NotFound,
    )
    .await?;
    t.fails(
        Tester::new_blob(&a, target, MAX_FILE_BYTES as u64 + 1),
        StoreError::FileTooLarge,
    )
    .await?;
    let set = |change| call::SetLimits {
        login: a.login.clone(),
        change,
    };
    t.ok(set(LimitsChange {
        max_file_bytes: LimitChange::Set(0),
        ..Default::default()
    }))
    .await?;
    t.fails(Tester::new_blob(&a, target, 1), StoreError::FileTooLarge)
        .await?;
    t.ok(set(LimitsChange {
        max_file_bytes: LimitChange::Default,
        quota_bytes: LimitChange::Set(before + 1000),
        ..Default::default()
    }))
    .await?;
    t.fails(
        Tester::new_blob(&a, target, 2000),
        StoreError::QuotaExceeded,
    )
    .await
}

async fn files_of_revoked_devices(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    let target = t.add_device(&a).await?;
    let before = t.used(&a).await?;
    t.ok(Tester::new_blob(&a, target, 100)).await?;
    t.ok(Tester::new_blob(&a, target, 200)).await?;
    ensure!(t.used(&a).await? > before, "the files charged nothing");
    t.ok(call::RevokeDevice {
        account_id: a.id,
        device_id: target,
    })
    .await?;
    let after = t.used(&a).await?;
    ensure!(
        after == before,
        "after revoking the target, {after} bytes used, not {before}"
    );
    Ok(())
}

async fn export_import(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    t.ok(call::SetLimits {
        login: a.login.clone(),
        change: LimitsChange {
            quota_bytes: LimitChange::Set(1 << 30),
            denied_collections: LimitChange::Set(vec![]),
            retention_days: LimitChange::Set(365),
            max_file_bytes: LimitChange::Set(0),
        },
    })
    .await?;
    t.put(&a, "tabs", vec![record("x", 30), record("y", 40)], None)
        .await?;
    let export = t
        .ok(call::ExportAccount {
            login: a.login.clone(),
        })
        .await?
        .value
        .ok_or("nothing exported")?;
    ensure!(
        export.account.limits.retention_days == Some(365)
            && export.account.limits.max_file_bytes == Some(0),
        "exported limits {:?}",
        export.account.limits
    );
    ensure!(
        export.records.len() == 2 && export.devices.len() == 1,
        "exported {} records, {} devices",
        export.records.len(),
        export.devices.len()
    );
    ensure!(
        t.ok(call::DeleteAccountByLogin {
            login: a.login.clone()
        })
        .await?
        .value,
        "nothing to delete"
    );
    t.ok(call::ImportAccount {
        export: export.clone(),
    })
    .await?;
    let again = t
        .ok(call::ExportAccount {
            login: a.login.clone(),
        })
        .await?
        .value;
    ensure!(
        again.as_ref() == Some(&export),
        "the import exports differently"
    );
    let twice = t.call(call::ImportAccount { export }).await?;
    ensure!(
        is_conflict(&twice, "account_exists"),
        "importing twice got {twice:?}"
    );
    // It arrived frozen; thawed, its devices carry on with their tokens.
    match t.upload(&a, "tabs", vec![record("z", 1)], None).await? {
        Err(StoreError::AccountMoving) => {}
        other => return Err(format!("writing to a fresh import got {other:?}")),
    }
    ensure!(
        t.ok(call::SetFrozen {
            login: a.login.clone(),
            frozen: false
        })
        .await?
        .value,
        "nothing to thaw"
    );
    t.put(&a, "tabs", vec![record("z", 1)], None).await?;
    let auth = t
        .ok(call::Authenticate {
            token_hash: a.token_hash.clone(),
        })
        .await?
        .value;
    ensure!(auth.device_id == a.device, "the token found another device");
    Ok(())
}

async fn frozen(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    t.put(&a, "tabs", vec![record("x", 1)], None).await?;
    ensure!(
        t.ok(call::SetFrozen {
            login: a.login.clone(),
            frozen: true
        })
        .await?
        .value,
        "nothing to freeze"
    );
    match t.upload(&a, "tabs", vec![record("y", 1)], None).await? {
        Err(StoreError::AccountMoving) => {}
        other => return Err(format!("uploading while frozen got {other:?}")),
    }
    t.fails(
        call::RevokeDevice {
            account_id: a.id,
            device_id: a.device,
        },
        StoreError::AccountMoving,
    )
    .await?;
    ensure!(
        t.read(&a, "tabs", 0).await?.records.len() == 1,
        "reads stopped while frozen"
    );
    t.ok(call::Authenticate {
        token_hash: a.token_hash.clone(),
    })
    .await?;
    Ok(())
}

async fn moved(t: &Tester) -> Outcome {
    let a = t.signup().await?;
    let unfrozen = t
        .call(call::MarkMoved {
            login: a.login.clone(),
            cell: "c9".into(),
        })
        .await?;
    ensure!(
        is_conflict(&unfrozen, "not_frozen"),
        "moving an unfrozen account got {unfrozen:?}"
    );
    t.ok(call::SetFrozen {
        login: a.login.clone(),
        frozen: true,
    })
    .await?;
    let marked = t
        .ok(call::MarkMoved {
            login: a.login.clone(),
            cell: "c9".into(),
        })
        .await?;
    ensure!(marked.value, "nothing to mark moved");
    ensure!(
        marked
            .events
            .iter()
            .any(|e| e.account == a.id
                && e.message == PushMessage::AccountMoved { cell: "c9".into() }),
        "marking moved produced {:?}",
        marked.events
    );
    t.fails(
        call::Authenticate {
            token_hash: a.token_hash.clone(),
        },
        StoreError::AccountMoved("c9".into()),
    )
    .await?;
    let moved_to = t
        .ok(call::MovedTo {
            token_hash: a.token_hash.clone(),
        })
        .await?
        .value;
    ensure!(
        moved_to.as_deref() == Some("c9"),
        "moved_to answered {moved_to:?}"
    );
    ensure!(
        t.ok(call::Prelogin { login: a.login })
            .await?
            .value
            .is_none(),
        "the account is still here"
    );
    Ok(())
}

async fn throttles(t: &Tester) -> Outcome {
    // Fresh keys, so a rerun against a long-lived store starts from zero.
    let key = format!("conformance:{}", Uuid::new_v4());
    let other = format!("conformance:{}", Uuid::new_v4());
    let take = |key: &str| {
        t.ok(call::ThrottleTake {
            key: key.to_owned(),
            max: 3,
        })
    };
    for n in 1..=3 {
        ensure!(take(&key).await?.value, "attempt {n} of 3 was refused");
    }
    ensure!(!take(&key).await?.value, "a fourth attempt was let through");
    ensure!(take(&other).await?.value, "another key was refused");
    // Giving one back frees exactly one attempt.
    t.ok(call::ThrottleGiveBack { key: key.clone() }).await?;
    ensure!(
        take(&key).await?.value,
        "a given-back attempt was not freed"
    );
    ensure!(
        !take(&key).await?.value,
        "giving back freed more than one attempt"
    );
    Ok(())
}

async fn events(t: &Tester) -> Outcome {
    let follower = StoreClient::new(t.store.base(), t.store.token(), Uuid::new_v4());
    let (tx, mut rx) = mpsc::unbounded_channel::<Published>();
    let following = tokio::spawn(async move {
        let _ = follower.follow_events(|p| drop(tx.send(p))).await;
    });
    let a = t.signup().await?;
    let mut outcome = Err("no events arrived".to_owned());
    // The follower connects at its own pace: write until it hears one.
    'writes: for i in 0..40 {
        t.put(&a, "tabs", vec![record(&format!("e{i}"), 1)], None)
            .await?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
        while let Ok(Some(p)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            if p.events.iter().any(|e| e.account == a.id) {
                outcome = if p.origin == Some(t.store.replica()) {
                    Ok(())
                } else {
                    Err(format!("events came from {:?}, not the writer", p.origin))
                };
                break 'writes;
            }
        }
    }
    following.abort();
    outcome
}
