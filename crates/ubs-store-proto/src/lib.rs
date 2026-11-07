//! The storage protocol of Universal Browser Sync: what a storage backend
//! holds, the rules every backend applies the same way, and how a sync server
//! reaches a backend in another process.
//!
//! - [`export`]: an account as one value, for moving it between backends.
//! - [`rules`]: timestamps and quotas.
//! - [`throttle`]: the attempt counter servers sharing a store count together.
//! - [`wire`]: one request per storage operation, sent as CBOR to
//!   `POST /store/v1/{name}`, and the stream of push events at
//!   `GET /store/v1/events`.
//! - `client` (feature `client`): a client for the wire protocol.
//!
//! Each storage operation is one transaction in the backend. A sync server
//! with a remote backend is stateless, so any number of them can share one.

pub mod export;
pub mod rules;
pub mod throttle;
pub mod wire;

#[cfg(feature = "client")]
pub mod client;

pub use export::{Account, AccountExport, Collection, Command, Device, EXPORT_FORMAT, Record};
pub use wire::{
    AccountLimits, AccountSummary, BlobLimits, CommandLimits, Committed, DefaultLimits, DeviceAuth,
    Event, LimitChange, LimitsChange, LoginRow, NewAccount, NewBlob, PurgeReport, RecordRead,
    RecoveryRow, StoreError, Totals, Upload,
};
