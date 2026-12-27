//! Universal Browser Sync server.
//!
//! The server is a blind store: it authenticates devices and keeps encrypted
//! records in order, but cannot read them. All merging happens on clients.

pub mod admin;
pub mod admin_api;
pub mod auth;
pub mod bus;
pub mod cbor;
pub mod config;
pub mod disk;
pub mod error;
pub mod limits;
pub mod maintenance;
pub mod metrics;
pub mod metrics_view;
pub mod password;
pub mod periodic;
pub mod private_file;
pub mod push;
pub mod routes;
pub mod serve;
pub mod store;
pub mod store_serve;
pub mod tunnel;
pub mod version;

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderValue, header};
use axum::routing::get;
use axum::{Router, middleware};
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;
use utoipa::OpenApi;
use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};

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
        let limits = limits::RateLimits::new(&settings.limits);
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

/// The versioned API's routes and the OpenAPI document describing them, built in one place.
fn api() -> (Router<AppState>, utoipa::openapi::OpenApi) {
    let (router, mut openapi) = utoipa_axum::router::OpenApiRouter::with_openapi(ApiDoc::openapi())
        .nest("/v1", routes::v1())
        .split_for_parts();
    describe_responses(&mut openapi);
    (router, openapi)
}

/// Builds the router and the OpenAPI document describing it.
pub fn app(state: AppState) -> (Router, utoipa::openapi::OpenApi) {
    let (router, openapi) = api();
    let router = router
        .route("/healthz", get(routes::healthz))
        .route("/pair", get(routes::pair_help));
    let router = middleware_stack(router, state);
    // The push channel sends the requests it carries through the same router.
    let tunnel = axum::Extension(tunnel::Tunnel(router.clone()));
    (router.layer(tunnel), openapi)
}

/// The layers every request passes through, outermost last: the rate limit sees a request first, then the client-version check, the idle
/// body timeout, and (when enabled) the metrics, and the body size limit and response headers come last. The order matters.
fn middleware_stack(router: Router<AppState>, state: AppState) -> Router {
    let router = router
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
    router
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
        .with_state(state)
}

/// Cuts off a request body that stops sending (`Limits::request_body_idle_timeout`)
/// or trickles past a total deadline (4× the idle timeout).
async fn body_idle_timeout(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    let idle = state.settings.limits.request_body_idle_timeout;
    let total = idle.saturating_mul(4);
    let req = req.map(|body| {
        let idle_bounded = tower_http::timeout::TimeoutBody::new(idle, body);
        axum::body::Body::new(DeadlineBody::new(total, idle_bounded))
    });
    next.run(req).await
}

struct DeadlineBody<B> {
    inner: std::pin::Pin<Box<B>>,
    sleep: std::pin::Pin<Box<tokio::time::Sleep>>,
}

impl<B> DeadlineBody<B> {
    fn new(limit: std::time::Duration, inner: B) -> Self {
        Self {
            inner: Box::pin(inner),
            sleep: Box::pin(tokio::time::sleep(limit)),
        }
    }
}

impl<B> hyper::body::Body for DeadlineBody<B>
where
    B: hyper::body::Body<Error = Box<dyn std::error::Error + Send + Sync>>,
{
    type Data = B::Data;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        if self.sleep.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(Some(Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "request body deadline exceeded",
            )))));
        }
        self.inner.as_mut().poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Router for the metrics listener (`UBS_METRICS_BIND`).
pub fn metrics_app(state: AppState) -> Router {
    Router::new()
        .route("/metrics", get(metrics::render))
        .with_state(state)
}

/// The OpenAPI document alone, for `openapi` on the command line and the client generator.
pub fn openapi() -> utoipa::openapi::OpenApi {
    api().1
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
