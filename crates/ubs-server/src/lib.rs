//! Universal Browser Sync server.
//!
//! The server is a blind store: it authenticates devices and keeps encrypted
//! records in order, but cannot read them. All merging happens on clients.

pub mod auth;
pub mod cbor;
pub mod config;
pub mod error;
pub mod push;
pub mod routes;

use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use sqlx::PgPool;
use tower_http::trace::TraceLayer;
use utoipa::OpenApi;
use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};

pub use config::Settings;

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub settings: Arc<Settings>,
    pub hub: Arc<push::Hub>,
}

impl AppState {
    /// Also starts this replica's push listener.
    pub fn new(db: PgPool, settings: Settings) -> Self {
        let hub = push::Hub::start(db.clone());
        AppState { db, settings: Arc::new(settings), hub }
    }
}

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

#[derive(OpenApi)]
#[openapi(
    info(title = "Universal Browser Sync", description = "End-to-end encrypted browser sync API"),
    modifiers(&BearerAuth)
)]
struct ApiDoc;

struct BearerAuth;

impl utoipa::Modify for BearerAuth {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        openapi
            .components
            .get_or_insert_with(Default::default)
            .add_security_scheme("device_token", SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)));
    }
}

/// Builds the router and the OpenAPI document describing it.
pub fn app(state: AppState) -> (Router, utoipa::openapi::OpenApi) {
    let (router, openapi) = utoipa_axum::router::OpenApiRouter::with_openapi(ApiDoc::openapi())
        .nest("/v1", routes::v1())
        .split_for_parts();
    let router = router
        .layer(DefaultBodyLimit::max(state.settings.limits.max_request_bytes))
        .layer(TraceLayer::new_for_http())
        .with_state(state);
    (router, openapi)
}

pub fn openapi() -> utoipa::openapi::OpenApi {
    utoipa_axum::router::OpenApiRouter::<AppState>::with_openapi(ApiDoc::openapi())
        .nest("/v1", routes::v1())
        .split_for_parts()
        .1
}

#[cfg(test)]
mod tests {
    #[test]
    fn openapi_operation_ids_are_unique() {
        // Generated clients key operations by ID; a duplicate silently gives
        // one endpoint another's types.
        let doc = super::openapi();
        let mut seen = std::collections::HashMap::new();
        for (path, item) in &doc.paths.paths {
            let ops = [&item.get, &item.post, &item.put, &item.patch, &item.delete];
            for op in ops.into_iter().flatten() {
                let id = op.operation_id.clone().expect("every operation has an ID");
                if let Some(other) = seen.insert(id.clone(), path.clone()) {
                    panic!("operation ID {id:?} used by both {other} and {path}");
                }
            }
        }
    }
}
