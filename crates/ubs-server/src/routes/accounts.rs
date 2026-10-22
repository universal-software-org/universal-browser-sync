use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ubs_proto::{
    KdfParams, LoginRequest, NewDevice, PreloginRequest, PreloginResponse, PushMessage, SessionResponse, SignupRequest,
};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{self, DeviceAuth};
use crate::config::Registration;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::push::{self, Event};

const SALT_LEN: usize = 16;
const AUTH_KEY_LEN: usize = 32;
/// Envelope of a wrapped 32-byte key: version (1) + nonce (24) + key (32) + tag (16).
const WRAPPED_KEY_LEN: usize = 73;

/// Logins are case-insensitive and trimmed.
fn normalize_login(login: &str) -> ApiResult<String> {
    let login = login.trim().to_lowercase();
    if !(3..=254).contains(&login.chars().count()) || login.chars().any(char::is_control) {
        return Err(ApiError::bad_request("login must be 3-254 printable characters"));
    }
    Ok(login)
}

fn validate_kdf(kdf: &KdfParams) -> ApiResult<()> {
    ubs_crypto::KdfParams { m_cost: kdf.m_cost, t_cost: kdf.t_cost, p_cost: kdf.p_cost }
        .validate()
        .map_err(|_| ApiError::BadRequest("weak_kdf", "KDF parameters are outside the allowed range".into()))
}

fn validate_device(device: &NewDevice) -> ApiResult<()> {
    if !(1..=64).contains(&device.name.trim().chars().count()) {
        return Err(ApiError::bad_request("device name must be 1-64 characters"));
    }
    Ok(())
}

fn browser_str(device: &NewDevice) -> String {
    serde_json::to_value(device.browser).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// Returns the salt and KDF parameters needed to derive login keys.
///
/// Unknown logins get a deterministic fake salt with default parameters, so
/// this endpoint cannot be used to check whether an account exists.
#[utoipa::path(post, path = "/auth/prelogin", tag = "auth", request_body = PreloginRequest,
    responses((status = 200, body = PreloginResponse)))]
pub async fn prelogin(State(state): State<AppState>, Json(req): Json<PreloginRequest>) -> ApiResult<Json<PreloginResponse>> {
    let login = normalize_login(&req.login)?;
    let row: Option<(Vec<u8>, i32, i32, i32)> =
        sqlx::query_as("SELECT kdf_salt, kdf_m_cost, kdf_t_cost, kdf_p_cost FROM accounts WHERE login = $1")
            .bind(&login)
            .fetch_optional(&state.db)
            .await?;
    let response = match row {
        Some((salt, m, t, p)) => {
            PreloginResponse { salt, kdf: KdfParams { m_cost: m as u32, t_cost: t as u32, p_cost: p as u32 } }
        }
        None => {
            let d = ubs_crypto::KdfParams::default();
            PreloginResponse {
                salt: auth::fake_salt(&state.settings.server_secret, &login),
                kdf: KdfParams { m_cost: d.m_cost, t_cost: d.t_cost, p_cost: d.p_cost },
            }
        }
    };
    Ok(Json(response))
}

/// Creates an account and registers the calling device.
#[utoipa::path(post, path = "/accounts", tag = "auth", request_body = SignupRequest, responses(
    (status = 201, body = SessionResponse),
    (status = 403, body = ErrorBody, description = "Registration is closed"),
    (status = 409, body = ErrorBody, description = "Login is taken"),
))]
pub async fn signup(
    State(state): State<AppState>,
    Json(req): Json<SignupRequest>,
) -> ApiResult<(StatusCode, Json<SessionResponse>)> {
    if state.settings.registration == Registration::Closed {
        return Err(ApiError::RegistrationClosed);
    }
    let login = normalize_login(&req.login)?;
    validate_kdf(&req.kdf)?;
    validate_device(&req.device)?;
    if req.salt.len() != SALT_LEN
        || req.auth_key.len() != AUTH_KEY_LEN
        || req.wrapped_ak.len() != WRAPPED_KEY_LEN
        || req.wrapped_ak_recovery.len() != WRAPPED_KEY_LEN
    {
        return Err(ApiError::bad_request("salt, auth_key or wrapped keys have the wrong length"));
    }

    let auth_hash = auth::hash_auth_key(req.auth_key).await?;
    let account_id = Uuid::now_v7();
    let mut tx = state.db.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO accounts (id, login, auth_hash, kdf_salt, kdf_m_cost, kdf_t_cost, kdf_p_cost, wrapped_ak, wrapped_ak_recovery)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT (login) DO NOTHING",
    )
    .bind(account_id)
    .bind(&login)
    .bind(auth_hash)
    .bind(&req.salt)
    .bind(req.kdf.m_cost as i32)
    .bind(req.kdf.t_cost as i32)
    .bind(req.kdf.p_cost as i32)
    .bind(&req.wrapped_ak)
    .bind(&req.wrapped_ak_recovery)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(ApiError::Conflict("login_taken", "an account with this login already exists".into()));
    }
    let session = create_device(&mut tx, account_id, &req.device, req.wrapped_ak).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(session)))
}

/// Verifies the auth key and registers the calling device.
#[utoipa::path(post, path = "/auth/login", tag = "auth", request_body = LoginRequest, responses(
    (status = 200, body = SessionResponse),
    (status = 401, body = ErrorBody, description = "Unknown login or wrong passphrase"),
))]
pub async fn login(State(state): State<AppState>, Json(req): Json<LoginRequest>) -> ApiResult<Json<SessionResponse>> {
    let login = normalize_login(&req.login)?;
    validate_device(&req.device)?;
    let row: Option<(Uuid, String, Vec<u8>)> =
        sqlx::query_as("SELECT id, auth_hash, wrapped_ak FROM accounts WHERE login = $1")
            .bind(&login)
            .fetch_optional(&state.db)
            .await?;
    let (stored_hash, account) = match row {
        Some((id, hash, wrapped_ak)) => (Some(hash), Some((id, wrapped_ak))),
        None => (None, None),
    };
    if !auth::verify_auth_key(req.auth_key, stored_hash).await? {
        return Err(ApiError::InvalidCredentials);
    }
    let (account_id, wrapped_ak) = account.ok_or(ApiError::InvalidCredentials)?;
    let mut tx = state.db.begin().await?;
    let session = create_device(&mut tx, account_id, &req.device, wrapped_ak).await?;
    tx.commit().await?;
    Ok(Json(session))
}

/// Permanently deletes the account and all of its data.
#[utoipa::path(delete, path = "/accounts", tag = "auth", security(("device_token" = [])),
    responses((status = 204)))]
pub async fn delete_account(State(state): State<AppState>, auth: DeviceAuth) -> ApiResult<StatusCode> {
    let mut tx = state.db.begin().await?;
    // Devices, commands, collections and (through collections) records cascade.
    sqlx::query("DELETE FROM accounts WHERE id = $1").bind(auth.account_id).execute(&mut *tx).await?;
    push::notify(&mut tx, &Event::to_account(auth.account_id, PushMessage::DeviceRevoked)).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn create_device(
    tx: &mut sqlx::PgConnection,
    account_id: Uuid,
    device: &NewDevice,
    wrapped_ak: Vec<u8>,
) -> ApiResult<SessionResponse> {
    let device_id = Uuid::now_v7();
    let (token, token_hash) = auth::new_device_token();
    sqlx::query("INSERT INTO devices (id, account_id, name, browser, token_hash) VALUES ($1, $2, $3, $4, $5)")
        .bind(device_id)
        .bind(account_id)
        .bind(device.name.trim())
        .bind(browser_str(device))
        .bind(token_hash.as_slice())
        .execute(&mut *tx)
        .await?;
    Ok(SessionResponse {
        account_id: account_id.to_string(),
        device_id: device_id.to_string(),
        device_token: token,
        wrapped_ak,
    })
}
