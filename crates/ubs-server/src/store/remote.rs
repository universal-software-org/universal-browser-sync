//! A storage service in another process, reached over [`ubs_store_proto::wire`].
//!
//! It holds no state: any number of servers can share one service, and an
//! account's data is wherever the service keeps it. Each call is one HTTP
//! request; the trait implementations are in `methods.rs`.

use serde_bytes::ByteBuf;
use ubs_proto::{NewPassphrase, RecordOrder, RecordUpload};
use ubs_store_proto::client::{CallError, StoreClient};
use ubs_store_proto::wire::{self, Method};
use ubs_store_proto::{
    AccountExport, BlobLimits, CommandLimits, Committed, DefaultLimits, LimitsChange, NewBlob,
};
use uuid::Uuid;

use super::{NewAccount, Upload};
use crate::error::{ApiError, ApiResult};

#[derive(Clone)]
pub struct RemoteStore {
    client: StoreClient,
}

impl RemoteStore {
    /// The service at `url`, authenticated with `token`. This server names
    /// itself with a new replica ID, so it skips its own writes' events on the
    /// shared stream.
    pub fn new(url: &str, token: &str) -> Self {
        RemoteStore {
            client: StoreClient::new(url, token, Uuid::new_v4()),
        }
    }

    pub fn client(&self) -> &StoreClient {
        &self.client
    }

    pub(super) async fn call<M: Method>(&self, method: &M) -> ApiResult<Committed<M::Output>> {
        match self.client.call(method).await {
            Ok(reply) => reply.map_err(ApiError::from),
            // Clients retry a busy server; the service may be restarting.
            Err(CallError::Unreachable(e)) => {
                tracing::warn!(method = M::NAME, error = %e, "storage service unreachable");
                Err(ApiError::Busy)
            }
            Err(e) => Err(ApiError::Internal(anyhow::anyhow!("{}: {e}", M::NAME))),
        }
    }
}

/// How a storage method's argument travels: owned on the wire, then borrowed
/// from the decoded request where the method is served.
pub(super) trait Wire<'a>: Sized {
    type Owned;
    fn to_wire(self) -> Self::Owned;
    fn from_wire(owned: &'a mut Self::Owned) -> Self;
}

macro_rules! copied {
    ($($ty:ty),*) => {$(
        impl Wire<'_> for $ty {
            type Owned = $ty;
            fn to_wire(self) -> $ty {
                self
            }
            fn from_wire(owned: &mut $ty) -> $ty {
                *owned
            }
        }
    )*};
}

copied!(
    Uuid,
    i64,
    u32,
    bool,
    Option<i64>,
    RecordOrder,
    CommandLimits,
    BlobLimits
);

impl<'a> Wire<'a> for &'a NewBlob {
    type Owned = NewBlob;
    fn to_wire(self) -> NewBlob {
        self.clone()
    }
    fn from_wire(owned: &'a mut NewBlob) -> Self {
        owned
    }
}

impl<'a> Wire<'a> for &'a DefaultLimits {
    type Owned = DefaultLimits;
    fn to_wire(self) -> DefaultLimits {
        self.clone()
    }
    fn from_wire(owned: &'a mut DefaultLimits) -> Self {
        owned
    }
}

impl<'a> Wire<'a> for &'a str {
    type Owned = String;
    fn to_wire(self) -> String {
        self.to_owned()
    }
    fn from_wire(owned: &'a mut String) -> Self {
        owned
    }
}

impl<'a> Wire<'a> for Option<&'a str> {
    type Owned = Option<String>;
    fn to_wire(self) -> Option<String> {
        self.map(str::to_owned)
    }
    fn from_wire(owned: &'a mut Option<String>) -> Self {
        owned.as_deref()
    }
}

impl<'a> Wire<'a> for &'a [u8] {
    type Owned = Vec<u8>;
    fn to_wire(self) -> Vec<u8> {
        self.to_vec()
    }
    fn from_wire(owned: &'a mut Vec<u8>) -> Self {
        owned
    }
}

impl<'a> Wire<'a> for Option<&'a [u8]> {
    type Owned = Option<ByteBuf>;
    fn to_wire(self) -> Option<ByteBuf> {
        self.map(ByteBuf::from)
    }
    fn from_wire(owned: &'a mut Option<ByteBuf>) -> Self {
        owned.as_deref().map(|b| &b[..])
    }
}

impl<'a> Wire<'a> for &'a NewPassphrase {
    type Owned = NewPassphrase;
    fn to_wire(self) -> NewPassphrase {
        self.clone()
    }
    fn from_wire(owned: &'a mut NewPassphrase) -> Self {
        owned
    }
}

impl<'a> Wire<'a> for &'a AccountExport {
    type Owned = AccountExport;
    fn to_wire(self) -> AccountExport {
        self.clone()
    }
    fn from_wire(owned: &'a mut AccountExport) -> Self {
        owned
    }
}

impl<'a> Wire<'a> for &'a LimitsChange {
    type Owned = LimitsChange;
    fn to_wire(self) -> LimitsChange {
        self.clone()
    }
    fn from_wire(owned: &'a mut LimitsChange) -> Self {
        owned
    }
}

impl Wire<'_> for Vec<RecordUpload> {
    type Owned = Vec<RecordUpload>;
    fn to_wire(self) -> Self {
        self
    }
    fn from_wire(owned: &mut Vec<RecordUpload>) -> Self {
        std::mem::take(owned)
    }
}

impl<'a> Wire<'a> for NewAccount<'a> {
    type Owned = wire::NewAccount;
    fn to_wire(self) -> wire::NewAccount {
        wire::NewAccount {
            id: self.id,
            login: self.login.to_owned(),
            auth_hash: self.auth_hash,
            recovery_auth_hash: self.recovery_auth_hash,
            salt: self.salt.to_vec(),
            kdf: self.kdf.clone(),
            wrapped_ak: self.wrapped_ak.to_vec(),
            wrapped_ak_recovery: self.wrapped_ak_recovery.to_vec(),
        }
    }
    fn from_wire(owned: &'a mut wire::NewAccount) -> Self {
        let auth_hash = std::mem::take(&mut owned.auth_hash);
        let recovery_auth_hash = std::mem::take(&mut owned.recovery_auth_hash);
        let owned: &'a wire::NewAccount = owned;
        NewAccount {
            id: owned.id,
            login: &owned.login,
            auth_hash,
            recovery_auth_hash,
            salt: &owned.salt,
            kdf: &owned.kdf,
            wrapped_ak: &owned.wrapped_ak,
            wrapped_ak_recovery: &owned.wrapped_ak_recovery,
        }
    }
}

impl<'a> Wire<'a> for Upload<'a> {
    type Owned = wire::Upload;
    fn to_wire(self) -> wire::Upload {
        wire::Upload {
            account_id: self.account_id,
            device_id: self.device_id,
            collection: self.collection.to_owned(),
            if_unmodified_since: self.if_unmodified_since,
            defaults: DefaultLimits::clone(self.defaults),
        }
    }
    fn from_wire(owned: &'a mut wire::Upload) -> Self {
        Upload {
            account_id: owned.account_id,
            device_id: owned.device_id,
            collection: &owned.collection,
            if_unmodified_since: owned.if_unmodified_since,
            defaults: &owned.defaults,
        }
    }
}
