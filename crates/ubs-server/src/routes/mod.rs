mod accounts;
mod blobs;
mod commands;
mod devices;
mod misc;
mod pairing;
pub(crate) mod records;
mod validate;

use std::time::{SystemTime, UNIX_EPOCH};

use axum::routing::get;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

pub(crate) use misc::{healthz, pair_help};
pub(crate) use validate::validate_meta;
pub use validate::{validate_collection, validate_deniable};

use crate::config::Registration;
use crate::{AppState, push};

/// What a client needs to know about this server before it signs in.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct ServerInfo {
    /// Protocol generation; the `/v1` in every path.
    api: u32,
    /// This server's release version.
    server: &'static str,
    /// The oldest client version this server accepts.
    min_client: &'static str,
    /// Whether sign-up is open, needs an invite code, or is closed.
    registration: Registration,
}

/// Server version, the client versions it supports, and how sign-up works.
#[utoipa::path(get, path = "/info", tag = "meta", responses((status = 200, body = ServerInfo)))]
pub async fn info(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> axum::Json<ServerInfo> {
    axum::Json(ServerInfo {
        api: crate::version::API_VERSION,
        server: env!("CARGO_PKG_VERSION"),
        min_client: crate::version::MIN_CLIENT_VERSION,
        registration: state.settings.registration,
    })
}

/// Combined state snapshot: collections `last_modified`, account keys, devices,
/// sync epoch, waiting commands and usage in a single request.
#[utoipa::path(get, path = "/state", operation_id = "get_state", tag = "meta", params(ubs_proto::StateQuery), security(("device_token" = [])),
    responses((status = 200, body = ubs_proto::StateResponse, content_type = "application/cbor")))]
pub async fn state(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Query(query): axum::extract::Query<ubs_proto::StateQuery>,
    auth: crate::auth::DeviceAuth,
) -> crate::error::ApiResult<crate::cbor::Cbor<ubs_proto::StateResponse>> {
    state_of(&state, auth, query.known.as_deref())
        .await
        .map(crate::cbor::Cbor)
}

/// What [`state`] answers for a device.
pub(crate) async fn state_of(
    state: &AppState,
    auth: crate::auth::DeviceAuth,
    known: Option<&str>,
) -> crate::error::ApiResult<ubs_proto::StateResponse> {
    use crate::store::{AccountStore, CommandStore, DeviceStore, RecordStore};
    let (collections, account, devices, epoch_read, commands, usage) = tokio::try_join!(
        state.store.list_collections(auth.account_id),
        state.store.account_keys(auth.account_id),
        state.store.list_devices(auth.account_id, auth.device_id),
        state.store.read_records(
            auth.account_id,
            ubs_proto::collections::TABS,
            i64::MAX,
            None,
            ubs_proto::RecordOrder::Asc,
            1,
            i64::MAX,
        ),
        state.store.list_commands(auth.device_id),
        accounts::account_usage(state, auth.account_id),
    )?;
    let identity = ubs_proto::Identity { account, devices };
    let identity_tag = tag_of(&identity);
    Ok(ubs_proto::StateResponse {
        collections,
        identity: (known != Some(&identity_tag)).then_some(identity),
        identity_tag,
        epoch: epoch_read.epoch,
        commands,
        usage,
    })
}

/// Stays the same until something in `identity` other than `last_seen` changes.
fn tag_of(identity: &ubs_proto::Identity) -> String {
    use sha2::Digest;
    let mut same = identity.clone();
    for device in &mut same.devices {
        device.last_seen = 0;
    }
    let bytes = serde_json::to_vec(&same).expect("an identity serializes");
    let digest = sha2::Sha256::digest(bytes);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

pub fn v1() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(info))
        .routes(routes!(state))
        .routes(routes!(accounts::prelogin))
        .routes(routes!(accounts::signup, accounts::delete_account))
        .routes(routes!(accounts::login))
        .routes(routes!(accounts::me))
        .routes(routes!(accounts::usage))
        .routes(routes!(accounts::change_passphrase))
        .routes(routes!(accounts::recover_start))
        .routes(routes!(accounts::recover_finish))
        .routes(routes!(pairing::offer))
        .routes(routes!(pairing::status, pairing::cancel))
        .routes(routes!(pairing::join))
        .routes(routes!(pairing::respond))
        .routes(routes!(pairing::reveal))
        .routes(routes!(pairing::complete))
        .routes(routes!(pairing::result))
        .routes(routes!(devices::list))
        .routes(routes!(devices::set_meta, devices::revoke))
        .routes(routes!(
            records::list_collections,
            records::upload_collections
        ))
        .routes(routes!(
            records::get_records,
            records::upload_records,
            records::delete_collection
        ))
        .routes(routes!(commands::send))
        .routes(routes!(commands::list))
        .routes(routes!(commands::ack))
        .routes(routes!(blobs::create))
        .routes(routes!(blobs::put_chunk, blobs::get_chunk))
        .routes(routes!(blobs::delete))
        // WebSocket upgrade; not describable in OpenAPI.
        .route("/ws", get(push::ws))
}

/// A 400 unless `bytes` is exactly `len` long.
pub(crate) fn check_len(name: &str, bytes: &[u8], len: usize) -> crate::error::ApiResult<()> {
    if bytes.len() == len {
        Ok(())
    } else {
        Err(crate::error::ApiError::bad_request(format!(
            "{name} must be {len} bytes"
        )))
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after 1970")
        .as_millis() as i64
}
