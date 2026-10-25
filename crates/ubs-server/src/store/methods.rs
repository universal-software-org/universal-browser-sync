//! Every storage method, listed once. From the list come:
//! - [`Store`]'s implementation of each trait, forwarding to its backend;
//! - [`RemoteStore`]'s, sending each call as its [`call`] request;
//! - [`serve_methods`], which serves each request from a [`Store`].
//!
//! `read` methods return their value, `write` methods a [`Committed`] value
//! with the events their write produced.

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::post;
use ubs_proto::{
    AccountKeys, CollectionInfo, Command, Device, KdfParams, NewPassphrase, PairingJoined,
    PairingResult, PairingStatus, RecordOrder, RecordUpload,
};
use ubs_store_proto::AccountExport;
use ubs_store_proto::wire::{Method, call};
use uuid::Uuid;

use super::remote::Wire;
use super::*;
use crate::auth::DeviceAuth;
use crate::error::ApiResult;
use crate::store_serve::Served;

macro_rules! methods {
    ($(
        $trait:ident {
            $( $kind:ident $method:ident = $call:ident ( $( $arg:ident: $ty:ty ),* ) -> $out:ty; )*
        }
    )*) => {
        $(
            impl $trait for Store {
                $(
                    async fn $method(&self, $($arg: $ty),*) -> methods!(@ret $kind $out) {
                        match self {
                            Store::Sqlite(s) => s.$method($($arg),*).await,
                            Store::Remote(s) => s.$method($($arg),*).await,
                        }
                    }
                )*
            }

            impl $trait for RemoteStore {
                $(
                    async fn $method(&self, $($arg: $ty),*) -> methods!(@ret $kind $out) {
                        let request = call::$call { $($arg: Wire::to_wire($arg)),* };
                        methods!(@remote $kind self.call(&request).await)
                    }
                )*
            }
        )*

        /// Serves every method from the [`Served`] store, at `POST /store/v1/{name}`.
        pub(crate) fn serve_methods(router: Router<Served>) -> Router<Served> {
            router
            $($(
                .route(
                    &format!("/store/v1/{}", <call::$call as Method>::NAME),
                    post(|State(served): State<Served>, headers: HeaderMap, body: Bytes| async move {
                        let call::$call { $(mut $arg),* } = match served.decode(&body) {
                            Ok(request) => request,
                            Err(rejected) => return rejected.into_response(),
                        };
                        let result = served
                            .store
                            .$method($(<$ty as Wire<'_>>::from_wire(&mut $arg)),*)
                            .await;
                        served.reply(&headers, methods!(@served $kind result)).await
                    }),
                )
            )*)*
        }
    };

    (@ret read $out:ty) => { ApiResult<$out> };
    (@ret write $out:ty) => { ApiResult<Committed<$out>> };
    (@ret ping $out:ty) => { $out };

    (@remote read $reply:expr) => { Ok($reply?.value) };
    (@remote write $reply:expr) => { $reply };
    (@remote ping $reply:expr) => { $reply.is_ok_and(|c| c.value) };

    (@served read $result:expr) => { $result.map(Committed::quiet) };
    (@served write $result:expr) => { $result };
    (@served ping $result:expr) => { Ok(Committed::quiet($result)) };
}

methods! {
    AccountStore {
        read prelogin = Prelogin(login: &str) -> Option<(Vec<u8>, KdfParams)>;
        read invite_is_open = InviteIsOpen(code_hash: &[u8]) -> bool;
        read signup = Signup(
            account: NewAccount<'_>,
            invite: Option<&[u8]>,
            token_hash: &[u8],
            max_devices: i64
        ) -> Uuid;
        read login_lookup = LoginLookup(login: &str) -> Option<LoginRow>;
        read login_add_device = LoginAddDevice(
            account_id: Uuid,
            verified_hash: &str,
            token_hash: &[u8],
            max_devices: i64
        ) -> Uuid;
        write delete_account = DeleteAccount(account_id: Uuid) -> ();
        read account_keys = AccountKeys(account_id: Uuid) -> AccountKeys;
        read usage = Usage(account_id: Uuid) -> (i64, AccountLimits);
        read auth_hash = AuthHash(account_id: Uuid) -> String;
        write change_passphrase = ChangePassphrase(
            account_id: Uuid,
            auth_hash: &str,
            new: &NewPassphrase,
            current: Uuid,
            revoke_others: bool
        ) -> ();
        read recovery_lookup = RecoveryLookup(login: &str) -> Option<RecoveryRow>;
        write recover = Recover(
            account_id: Uuid,
            auth_hash: &str,
            new: &NewPassphrase,
            token_hash: &[u8],
            max_devices: i64
        ) -> Uuid;
    }

    DeviceStore {
        read authenticate = Authenticate(token_hash: &[u8]) -> DeviceAuth;
        read moved_to = MovedTo(token_hash: &[u8]) -> Option<String>;
        read list_devices = ListDevices(account_id: Uuid, current: Uuid) -> Vec<Device>;
        read set_device_meta = SetDeviceMeta(account_id: Uuid, device_id: Uuid, meta: &[u8]) -> bool;
        write revoke_device = RevokeDevice(account_id: Uuid, device_id: Uuid) -> ();
        read device_exists = DeviceExists(device_id: Uuid) -> bool;
        read token_in_use = TokenInUse(token_hash: &[u8]) -> bool;
    }

    RecordStore {
        read list_collections = ListCollections(account_id: Uuid) -> Vec<CollectionInfo>;
        read read_records = ReadRecords(
            account_id: Uuid,
            collection: &str,
            since: i64,
            after_id: Option<&str>,
            order: RecordOrder,
            fetch: i64
        ) -> RecordRead;
        write upload_records = UploadRecords(upload: Upload<'_>, batch: Vec<RecordUpload>) -> i64;
        write delete_collection = DeleteCollection(
            account_id: Uuid,
            device_id: Uuid,
            collection: &str
        ) -> ();
    }

    CommandStore {
        write send_command = SendCommand(
            account_id: Uuid,
            sender: Uuid,
            target: Uuid,
            payload: &[u8],
            limits: CommandLimits
        ) -> Uuid;
        read list_commands = ListCommands(device_id: Uuid, limit: i64) -> Vec<Command>;
        read ack_command = AckCommand(account_id: Uuid, device_id: Uuid, id: Uuid) -> bool;
    }

    BlobStore {
        read create_blob = CreateBlob(
            blob: &NewBlob,
            defaults: &DefaultLimits,
            limits: BlobLimits
        ) -> Uuid;
        read put_blob_chunk = PutBlobChunk(
            account_id: Uuid,
            sender: Uuid,
            blob_id: Uuid,
            index: u32,
            data: &[u8],
            limits: BlobLimits
        ) -> bool;
        read get_blob_chunk = GetBlobChunk(device_id: Uuid, blob_id: Uuid, index: u32) -> Option<serde_bytes::ByteBuf>;
        read delete_blob = DeleteBlob(account_id: Uuid, device_id: Uuid, blob_id: Uuid) -> bool;
    }

    PairingStore {
        read offer_pairing = OfferPairing(
            id: &str,
            account_id: Uuid,
            device_id: Uuid,
            join_hash: &[u8],
            meta: &[u8],
            ttl_secs: i64
        ) -> i64;
        read join_pairing = JoinPairing(
            id: &str,
            join_hash: &[u8],
            public_key_hash: &[u8],
            token_hash: &[u8],
            meta: &[u8]
        ) -> PairingJoined;
        read reveal_pairing = RevealPairing(id: &str, token_hash: &[u8], public_key: &[u8]) -> bool;
        read respond_pairing = RespondPairing(id: &str, device_id: Uuid, public_key: &[u8]) -> bool;
        read pairing_status = PairingStatus(id: &str, device_id: Uuid) -> Option<PairingStatus>;
        read complete_pairing = CompletePairing(
            id: &str,
            account_id: Uuid,
            approver: Uuid,
            sealed: &[u8],
            max_devices: i64
        ) -> ();
        read cancel_pairing = CancelPairing(id: &str, device_id: Uuid) -> bool;
        read pairing_result = PairingResult(id: &str, token_hash: &[u8]) -> Option<PairingResult>;
    }

    OpsStore {
        ping ping = Ping() -> bool;
        read totals = Totals() -> Totals;
        read purge = Purge() -> PurgeReport;
        read insert_invite = InsertInvite(code_hash: &[u8], days: u32) -> ();
        read set_limits = SetLimits(login: &str, change: &LimitsChange) -> bool;
        read list_accounts = ListAccounts() -> Vec<AccountSummary>;
        read delete_account_by_login = DeleteAccountByLogin(login: &str) -> bool;
        read start_sync_epoch = StartSyncEpoch(restored: bool) -> bool;
        read start_account_epoch = StartAccountEpoch(login: &str) -> bool;
    }

    ThrottleStore {
        read throttle_take = ThrottleTake(key: &str, max: u32) -> bool;
        read throttle_give_back = ThrottleGiveBack(key: &str) -> ();
    }

    MoveStore {
        read set_frozen = SetFrozen(login: &str, frozen: bool) -> bool;
        read export_account = ExportAccount(login: &str) -> Option<AccountExport>;
        read import_account = ImportAccount(export: &AccountExport) -> ();
        write mark_moved = MarkMoved(login: &str, cell: &str) -> bool;
    }
}
