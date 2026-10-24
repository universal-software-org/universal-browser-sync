//! The admin API (`UBS_ADMIN_BIND`): what a router in front of several cells
//! needs to move accounts between them. Keep it private, like metrics; every
//! request needs `Authorization: Bearer <UBS_ADMIN_TOKEN>`.
//!
//! Moving an account from cell A to cell B:
//! 1. `PUT  A/admin/v1/accounts/{login}/frozen {"frozen": true}`
//! 2. `GET  A/admin/v1/accounts/{login}/export` (CBOR), then
//!    `POST B/admin/v1/accounts/import` with it; it arrives frozen
//! 3. send the account's requests to B
//! 4. `POST A/admin/v1/accounts/{login}/moved {"cell": "<B>"}`
//! 5. `PUT  B/admin/v1/accounts/{login}/frozen {"frozen": false}`

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ubs_store_proto::AccountExport;

use crate::AppState;
use crate::cbor::Cbor;
use crate::error::{ApiError, ApiResult};
use crate::store::{MoveStore, OpsStore};

/// The fewest characters accepted in `UBS_ADMIN_TOKEN`.
pub const MIN_TOKEN_LEN: usize = 32;

/// An export holds an account's whole quota, and then some.
const MAX_IMPORT_BYTES: usize = 1 << 30;

#[derive(Clone)]
struct Admin {
    state: AppState,
    /// SHA-256 of the token: comparing digests leaks nothing about the token
    /// through timing.
    token_hash: Arc<[u8; 32]>,
}

#[derive(Serialize)]
struct AccountRow {
    login: String,
    devices: i64,
    used_bytes: i64,
}

#[derive(Deserialize)]
struct Frozen {
    frozen: bool,
}

#[derive(Deserialize)]
struct Moved {
    cell: String,
}

/// Router for the admin listener.
pub fn admin_app(state: AppState, token: &str) -> Router {
    let admin = Admin {
        state,
        token_hash: Arc::new(Sha256::digest(token.as_bytes()).into()),
    };
    Router::new()
        .route("/admin/v1/accounts", get(list))
        .route("/admin/v1/accounts/import", post(import))
        .route("/admin/v1/accounts/{login}", axum::routing::delete(delete))
        .route("/admin/v1/accounts/{login}/export", get(export))
        .route("/admin/v1/accounts/{login}/frozen", put(freeze))
        .route("/admin/v1/accounts/{login}/moved", post(moved))
        .layer(middleware::from_fn_with_state(admin.clone(), require_token))
        .layer(DefaultBodyLimit::max(MAX_IMPORT_BYTES))
        .with_state(admin)
}

async fn require_token(State(admin): State<Admin>, req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| <[u8; 32]>::from(Sha256::digest(t.as_bytes())));
    if given.as_ref() != Some(&*admin.token_hash) {
        return ApiError::Unauthorized.into_response();
    }
    next.run(req).await
}

fn normalize(login: &str) -> String {
    ubs_proto::normalize_login(login)
}

async fn list(State(admin): State<Admin>) -> ApiResult<Json<Vec<AccountRow>>> {
    let rows = admin.state.store.list_accounts().await?;
    Ok(Json(
        rows.into_iter()
            .map(|a| AccountRow {
                login: a.login,
                devices: a.devices,
                used_bytes: a.used_bytes,
            })
            .collect(),
    ))
}

async fn export(
    State(admin): State<Admin>,
    Path(login): Path<String>,
) -> ApiResult<Cbor<AccountExport>> {
    admin
        .state
        .store
        .export_account(&normalize(&login))
        .await?
        .map(Cbor)
        .ok_or(ApiError::NotFound)
}

async fn import(
    State(admin): State<Admin>,
    Cbor(export): Cbor<AccountExport>,
) -> ApiResult<StatusCode> {
    admin.state.store.import_account(&export).await?;
    Ok(StatusCode::CREATED)
}

/// Undoes an import that went wrong partway through a move.
async fn delete(State(admin): State<Admin>, Path(login): Path<String>) -> ApiResult<StatusCode> {
    if admin
        .state
        .store
        .delete_account_by_login(&normalize(&login))
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

async fn freeze(
    State(admin): State<Admin>,
    Path(login): Path<String>,
    Json(req): Json<Frozen>,
) -> ApiResult<StatusCode> {
    if admin
        .state
        .store
        .set_frozen(&normalize(&login), req.frozen)
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

async fn moved(
    State(admin): State<Admin>,
    Path(login): Path<String>,
    Json(req): Json<Moved>,
) -> ApiResult<StatusCode> {
    if !ubs_proto::cell::is_valid(&req.cell) {
        return Err(ApiError::bad_request("cell must be c1 to c1023"));
    }
    let committed = admin
        .state
        .store
        .mark_moved(&normalize(&login), &req.cell)
        .await?;
    if admin.state.publish(committed).await {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}
