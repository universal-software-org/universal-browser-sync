//! Universal Browser Sync server.
//!
//! The server is a blind store: it authenticates devices and keeps encrypted
//! records in order, but cannot read them. All merging happens on clients.

pub mod admin;
pub mod admin_api;
pub mod auth;
pub mod backup;
pub mod bus;
pub mod cbor;
pub mod config;
pub mod disk;
pub mod error;
pub mod limits;
pub mod maintenance;
pub mod metrics;
pub mod metrics_view;
pub mod push;
pub mod routes;
pub mod serve;
pub mod store;
pub mod store_serve;
pub mod version;

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::routing::get;
use axum::{Router, middleware};
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;
use utoipa::OpenApi;
use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};

use crate::store::OpsStore;

pub use config::Settings;
pub use serve::serve;
pub use store::Store;

pub use ubs_store_proto::rules::RECORD_OVERHEAD_BYTES;

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub bus: bus::Bus,
    pub settings: Arc<Settings>,
    pub hub: Arc<push::Hub>,
    pub limits: Arc<limits::RateLimits>,
    pub metrics: Arc<metrics::Metrics>,
}

impl AppState {
    pub fn new(store: Store, settings: Settings) -> Self {
        let hub = Arc::new(push::Hub::default());
        let bus = bus::Bus::start(&hub, &store);
        let limits = limits::RateLimits::new(
            settings.limits.auth_requests_per_minute,
            settings.limits.requests_per_minute,
            settings.limits.file_chunk_requests_per_minute,
            settings.limits.file_mib_per_sec,
            settings.limits.max_unauthenticated_push_per_address,
        );
        AppState {
            store,
            bus,
            settings: Arc::new(settings),
            hub,
            limits,
            metrics: Default::default(),
        }
    }
}

impl AppState {
    /// Hands a committed write's events to the bus and returns its result.
    pub async fn publish<T>(&self, committed: store::Committed<T>) -> T {
        self.bus.publish(committed.events).await;
        committed.value
    }
}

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

/// OpenAPI 3.1 requires every response to have a description, and utoipa
/// leaves it out when a route gives none: fill in the status's reason phrase.
fn describe_responses(openapi: &mut utoipa::openapi::OpenApi) {
    use utoipa::openapi::RefOr;
    for item in openapi.paths.paths.values_mut() {
        let operations = [
            &mut item.get,
            &mut item.put,
            &mut item.post,
            &mut item.delete,
            &mut item.patch,
        ];
        for operation in operations.into_iter().flatten() {
            for (status, response) in &mut operation.responses.responses {
                if let RefOr::T(response) = response
                    && response.description.is_empty()
                {
                    response.description = status
                        .parse::<u16>()
                        .ok()
                        .and_then(|code| axum::http::StatusCode::from_u16(code).ok())
                        .and_then(|code| code.canonical_reason())
                        .unwrap_or("Response")
                        .to_owned();
                }
            }
        }
    }
}

/// Builds the router and the OpenAPI document describing it.
pub fn app(state: AppState) -> (Router, utoipa::openapi::OpenApi) {
    let (router, mut openapi) = utoipa_axum::router::OpenApiRouter::with_openapi(ApiDoc::openapi())
        .nest("/v1", routes::v1())
        .split_for_parts();
    describe_responses(&mut openapi);
    let router = router
        .route("/healthz", get(healthz))
        .route("/pair", get(pair_help))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            body_idle_timeout,
        ))
        .layer(middleware::from_fn(version::check_client))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            limits::rate_limit,
        ));
    let router = if state.settings.metrics {
        router.layer(middleware::from_fn_with_state(
            state.clone(),
            metrics::track,
        ))
    } else {
        router
    };
    let router = router
        .layer(DefaultBodyLimit::max(
            state.settings.limits.max_request_bytes,
        ))
        // Responses carry tokens and wrapped keys: keep them out of browser
        // and proxy caches.
        .layer(SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state);
    (router, openapi)
}

/// Cuts off a request body that stops sending (`Limits::request_body_idle_timeout`);
/// handlers reading it then fail instead of waiting forever.
async fn body_idle_timeout(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    let idle = state.settings.limits.request_body_idle_timeout;
    let req =
        req.map(|body| axum::body::Body::new(tower_http::timeout::TimeoutBody::new(idle, body)));
    next.run(req).await
}

/// Router for the metrics listener (`UBS_METRICS_BIND`).
pub fn metrics_app(state: AppState) -> Router {
    Router::new()
        .route("/metrics", get(metrics::render))
        .with_state(state)
}

/// Liveness and database reachability, for load balancers and orchestrators.
/// Pairing links point here (`/pair#CODE`). The code after `#` never reaches the
/// server; this page only tells someone who opened the link in a plain browser
/// where to use it.
async fn pair_help() -> impl axum::response::IntoResponse {
    // The only HTML the server serves: no scripts, and never inside a frame.
    let csp = (
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
    );
    (
        [csp],
        axum::response::Html(concat!(
            "<!doctype html><meta charset=utf-8>",
            "<meta name=viewport content=\"width=device-width,initial-scale=1\">",
            "<title>Pair a device</title>",
            "<body style=\"font:16px/1.5 system-ui,sans-serif;max-width:32rem;margin:2rem auto;padding:0 1rem\">",
            "<h1>Pair a device</h1>",
            "<p>This code adds a browser to a Universal Browser Sync account. ",
            "In the browser you want to add, open the extension's settings, choose ",
            "<b>Pair with a device</b> and scan the code again from there.</p>",
            "<p>If you didn't expect to see this, close the page.</p>"
        )),
    )
}

async fn healthz(State(state): State<AppState>) -> (StatusCode, &'static str) {
    if state.store.ping().await {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "database unavailable")
    }
}

pub fn openapi() -> utoipa::openapi::OpenApi {
    let mut openapi =
        utoipa_axum::router::OpenApiRouter::<AppState>::with_openapi(ApiDoc::openapi())
            .nest("/v1", routes::v1())
            .split_for_parts()
            .1;
    describe_responses(&mut openapi);
    openapi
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

    #[test]
    fn every_response_has_a_description() {
        // Required by OpenAPI 3.1; strict validators reject the document without it.
        let doc = super::openapi();
        for (path, item) in &doc.paths.paths {
            let ops = [&item.get, &item.post, &item.put, &item.patch, &item.delete];
            for op in ops.into_iter().flatten() {
                for (status, response) in &op.responses.responses {
                    if let utoipa::openapi::RefOr::T(response) = response {
                        assert!(
                            !response.description.is_empty(),
                            "{path} {status} has no description"
                        );
                    }
                }
            }
        }
        let json = doc.to_json().unwrap();
        assert!(json.contains(r#""204":{"description":"No Content"}"#));
    }
}
