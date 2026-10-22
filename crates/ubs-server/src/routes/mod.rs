mod accounts;
mod devices;
mod records;

use std::time::{SystemTime, UNIX_EPOCH};

use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::AppState;

pub fn v1() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(accounts::prelogin))
        .routes(routes!(accounts::signup, accounts::delete_account))
        .routes(routes!(accounts::login))
        .routes(routes!(devices::list))
        .routes(routes!(devices::rename, devices::revoke))
        .routes(routes!(records::list_collections))
        .routes(routes!(records::get_records, records::upload_records, records::delete_collection))
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("clock after 1970").as_millis() as i64
}
