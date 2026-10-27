mod accounts;
mod blobs;
mod commands;
mod devices;
mod pairing;
mod records;

use std::time::{SystemTime, UNIX_EPOCH};

use axum::routing::get;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

pub use records::{validate_collection, validate_deniable};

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

pub fn v1() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(info))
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
        .routes(routes!(records::list_collections))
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

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after 1970")
        .as_millis() as i64
}
