//! Records and send-tab commands (CBOR).

use serde::{Deserialize, Serialize};

use crate::Timestamp;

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

/// The part of the state that rarely changes, and takes the most room.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Identity {
    pub account: crate::AccountKeys,
    pub devices: Vec<crate::Device>,
}

/// Query of `GET /v1/state`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams))]
pub struct StateQuery {
    /// The `identity_tag` of the last state the caller took over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known: Option<String>,
}

/// Combined state snapshot returned by `GET /v1/state` (CBOR).
/// Everything a full sync asks before it moves records, in one request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StateResponse {
    pub collections: Vec<CollectionInfo>,
    /// Left out if the caller named its [`Self::identity_tag`] as the one it knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    /// Names the current identity, whatever [`Device::last_seen`](crate::Device::last_seen) says.
    pub identity_tag: String,
    pub epoch: String,
    /// Commands waiting for the calling device, oldest first, as `GET /v1/commands` lists them.
    pub commands: Vec<Command>,
    pub usage: crate::AccountUsage,
}

/// Records for one collection, in an upload to several (`POST /v1/collections`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CollectionUpload {
    pub collection: String,
    /// As the `X-If-Unmodified-Since` header of an upload to one collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<Timestamp>,
    pub records: Vec<RecordUpload>,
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
