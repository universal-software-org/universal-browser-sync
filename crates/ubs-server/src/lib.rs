//! Universal Browser Sync server.
//!
//! The server is a blind store: it authenticates devices and keeps encrypted
//! records in order, but cannot read them. All merging happens on clients.

pub mod admin;
pub mod auth;
pub mod cbor;
pub mod config;
pub mod error;
pub mod limits;
pub mod maintenance;
pub mod metrics;
pub mod push;
pub mod routes;
pub mod version;

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Router, middleware};
use sqlx::PgPool;
use tower_http::trace::TraceLayer;
use utoipa::OpenApi;
use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};

pub use config::Settings;

/// Storage charged per record on top of its payload, for the row and its ID.
/// Without it, empty tombstones would be free and could fill the database.
/// Migration 0005 hard-codes the same number.
pub const RECORD_OVERHEAD_BYTES: i64 = 128;

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub settings: Arc<Settings>,
    pub hub: Arc<push::Hub>,
    pub limits: Arc<limits::RateLimits>,
    pub metrics: Arc<metrics::Metrics>,
}

impl AppState {
    /// Also starts this replica's push listener.
    pub fn new(db: PgPool, settings: Settings) -> Self {
        let hub = push::Hub::start(db.clone());
        let limits = limits::RateLimits::new(
            settings.limits.auth_requests_per_minute,
            settings.limits.requests_per_minute,
            settings.limits.login_failures_per_minute,
        );
        AppState {
            db,
            settings: Arc::new(settings),
            hub,
            limits,
            metrics: Default::default(),
        }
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
            .add_security_scheme(
                "device_token",
                SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
            );
    }
}

/// Builds the router and the OpenAPI document describing it.
pub fn app(state: AppState) -> (Router, utoipa::openapi::OpenApi) {
    let (router, openapi) = utoipa_axum::router::OpenApiRouter::with_openapi(ApiDoc::openapi())
        .nest("/v1", routes::v1())
        .split_for_parts();
    let router = router
        .route("/healthz", get(healthz))
        .layer(middleware::from_fn(version::check_client))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            limits::rate_limit,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            metrics::track,
        ))
        .layer(DefaultBodyLimit::max(
            state.settings.limits.max_request_bytes,
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state);
    (router, openapi)
}

/// Router for the metrics listener (`UBS_METRICS_BIND`).
pub fn metrics_app(state: AppState) -> Router {
    Router::new()
        .route("/metrics", get(metrics::render))
        .with_state(state)
}

/// Liveness and database reachability, for load balancers and orchestrators.
async fn healthz(State(state): State<AppState>) -> (StatusCode, &'static str) {
    match sqlx::query("SELECT 1").execute(&state.db).await {
        Ok(_) => (StatusCode::OK, "ok"),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "database unavailable"),
    }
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
