use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ubs_proto::{
    AccountKeys, ChangePassphraseRequest, DeleteAccountRequest, KdfParams, LoginRequest,
    NewPassphrase, PreloginRequest, PreloginResponse, PushMessage, RecoverFinishRequest,
    RecoverStartRequest, RecoverStartResponse, SessionResponse, SignupRequest,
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
        return Err(ApiError::bad_request(
            "login must be 3-254 printable characters",
        ));
    }
    Ok(login)
}

fn validate_kdf(kdf: &KdfParams) -> ApiResult<()> {
    ubs_crypto::KdfParams {
        m_cost: kdf.m_cost,
        t_cost: kdf.t_cost,
        p_cost: kdf.p_cost,
    }
    .validate()
    .map_err(|_| {
        ApiError::BadRequest(
            "weak_kdf",
            "KDF parameters are outside the allowed range".into(),
        )
    })
}

fn validate_new_passphrase(new: &NewPassphrase) -> ApiResult<()> {
    validate_kdf(&new.kdf)?;
    if new.salt.len() != SALT_LEN
        || new.auth_key.len() != AUTH_KEY_LEN
        || new.wrapped_ak.len() != WRAPPED_KEY_LEN
    {
        return Err(ApiError::bad_request(
            "salt, auth_key or wrapped key has the wrong length",
        ));
    }
    Ok(())
}

/// Returns the salt and KDF parameters needed to derive login keys.
///
/// Unknown logins get a deterministic fake salt with default parameters, so
/// this endpoint cannot be used to check whether an account exists.
#[utoipa::path(post, path = "/auth/prelogin", tag = "auth", request_body = PreloginRequest,
    responses((status = 200, body = PreloginResponse)))]
pub async fn prelogin(
    State(state): State<AppState>,
    Json(req): Json<PreloginRequest>,
) -> ApiResult<Json<PreloginResponse>> {
    let login = normalize_login(&req.login)?;
    let row: Option<(Vec<u8>, i32, i32, i32)> = sqlx::query_as(
        "SELECT kdf_salt, kdf_m_cost, kdf_t_cost, kdf_p_cost FROM accounts WHERE login = $1",
    )
    .bind(&login)
    .fetch_optional(&state.db)
    .await?;
    let response = match row {
        Some((salt, m, t, p)) => PreloginResponse {
            salt,
            kdf: KdfParams {
                m_cost: m as u32,
                t_cost: t as u32,
                p_cost: p as u32,
            },
        },
        None => {
            let d = ubs_crypto::KdfParams::default();
            PreloginResponse {
                salt: auth::fake_salt(&state.settings.server_secret, &login),
                kdf: KdfParams {
                    m_cost: d.m_cost,
                    t_cost: d.t_cost,
                    p_cost: d.p_cost,
                },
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
    match state.settings.registration {
        Registration::Closed => return Err(ApiError::RegistrationClosed),
        // Verified against the invites table below, before the account is touched,
        // so a bad invite can't be used to probe which logins exist.
        Registration::Invite if req.invite.as_deref().is_none_or(str::is_empty) => {
            return Err(ApiError::InvalidInvite);
        }
        _ => {}
    }
    let login = normalize_login(&req.login)?;
    validate_kdf(&req.kdf)?;
    if req.salt.len() != SALT_LEN
        || req.auth_key.len() != AUTH_KEY_LEN
        || req.wrapped_ak.len() != WRAPPED_KEY_LEN
        || req.wrapped_ak_recovery.len() != WRAPPED_KEY_LEN
        || req.recovery_auth_key.len() != AUTH_KEY_LEN
    {
        return Err(ApiError::bad_request(
            "salt, auth keys or wrapped keys have the wrong length",
        ));
    }

    let account_id = Uuid::new_v4();
    let invite_hash = match (&state.settings.registration, req.invite.as_deref()) {
        (Registration::Invite, code) => Some(crate::admin::invite_hash(
            code.ok_or(ApiError::InvalidInvite)?,
        )),
        _ => None,
    };
    // An invalid invite must cost nothing and answer the same whether or not the
    // login exists, so look before hashing. This read takes no lock; the claim
    // below does.
    if let Some(hash) = &invite_hash
        && !invite_is_open(&state.db, hash).await?
    {
        return Err(ApiError::InvalidInvite);
    }
    // Hash before taking a connection, so neither the pool slot nor the invite
    // row lock is held while argon2 runs.
    let (auth_hash, recovery_auth_hash) = tokio::try_join!(
        auth::hash_auth_key(req.auth_key),
        auth::hash_auth_key(req.recovery_auth_key)
    )?;
    let mut tx = state.db.begin().await?;
    if let Some(hash) = &invite_hash {
        // Claim it: a concurrent signup with the same code waits here, then sees it used.
        let claimed: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT code_hash FROM invites WHERE code_hash = $1 AND used_at IS NULL AND expires_at > now() FOR UPDATE",
        )
        .bind(hash)
        .fetch_optional(&mut *tx)
        .await?;
        claimed.ok_or(ApiError::InvalidInvite)?;
    }
    let inserted = sqlx::query(
        "INSERT INTO accounts (id, login, auth_hash, kdf_salt, kdf_m_cost, kdf_t_cost, kdf_p_cost, wrapped_ak,
                               wrapped_ak_recovery, recovery_auth_hash)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) ON CONFLICT (login) DO NOTHING",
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
    .bind(recovery_auth_hash)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(ApiError::Conflict(
            "login_taken",
            "an account with this login already exists".into(),
        ));
    }
    if let Some(hash) = invite_hash {
        sqlx::query("UPDATE invites SET used_by = $2, used_at = now() WHERE code_hash = $1")
            .bind(hash)
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
    }
    let session = create_device(
        &mut tx,
        state.settings.limits.max_devices_per_account,
        account_id,
        req.wrapped_ak,
    )
    .await?;
    tx.commit().await?;
    crate::metrics::Metrics::inc(&state.metrics.signups, 1);
    Ok((StatusCode::CREATED, Json(session)))
}

/// Whether an invite exists, is unused and has not expired. Takes no lock.
async fn invite_is_open(db: &sqlx::PgPool, hash: &[u8]) -> ApiResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM invites WHERE code_hash = $1 AND used_at IS NULL AND expires_at > now())",
    )
    .bind(hash)
    .fetch_one(db)
    .await?)
}

/// Verifies the auth key and registers the calling device.
#[utoipa::path(post, path = "/auth/login", tag = "auth", request_body = LoginRequest, responses(
    (status = 200, body = SessionResponse),
    (status = 401, body = ErrorBody, description = "Unknown login or wrong passphrase"),
))]
pub async fn login(
    State(state): State<AppState>,
    Json(req): Json<LoginRequest>,
) -> ApiResult<Json<SessionResponse>> {
    let login = normalize_login(&req.login)?;
    if req.auth_key.len() != AUTH_KEY_LEN {
        return Err(ApiError::bad_request("auth_key has the wrong length"));
    }
    let throttle_key = format!("login:{login}");
    state.limits.logins.check(&throttle_key)?;
    let row: Option<(Uuid, String, Vec<u8>)> =
        sqlx::query_as("SELECT id, auth_hash, wrapped_ak FROM accounts WHERE login = $1")
            .bind(&login)
            .fetch_optional(&state.db)
            .await?;
    let (stored_hash, account) = match row {
        Some((id, hash, wrapped_ak)) => (Some(hash), Some((id, wrapped_ak))),
        None => (None, None),
    };
    let verified_hash = stored_hash.clone();
    if !auth::verify_auth_key(req.auth_key, stored_hash).await? {
        return Err(ApiError::InvalidCredentials);
    }
    state.limits.logins.succeeded(&throttle_key);
    let (account_id, wrapped_ak) = account.ok_or(ApiError::InvalidCredentials)?;
    let mut tx = state.db.begin().await?;
    // The hash was checked without a lock. If a passphrase change or recovery
    // committed since, this login used the old passphrase: refuse it rather
    // than add a device that outlives the revocation, holding the old key.
    lock_account(&mut tx, account_id).await?;
    let current: Option<String> =
        sqlx::query_scalar("SELECT auth_hash FROM accounts WHERE id = $1")
            .bind(account_id)
            .fetch_optional(&mut *tx)
            .await?;
    if current != verified_hash {
        return Err(ApiError::InvalidCredentials);
    }
    let session = create_device(
        &mut tx,
        state.settings.limits.max_devices_per_account,
        account_id,
        wrapped_ak,
    )
    .await?;
    tx.commit().await?;
    Ok(Json(session))
}

/// Permanently deletes the account and all of its data. Needs the current
/// auth key as well as a device token.
#[utoipa::path(delete, path = "/accounts", tag = "auth", security(("device_token" = [])),
    request_body = DeleteAccountRequest,
    responses((status = 204), (status = 401, body = ErrorBody, description = "Wrong passphrase")))]
pub async fn delete_account(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Json(req): Json<DeleteAccountRequest>,
) -> ApiResult<StatusCode> {
    verify_current(&state, auth.account_id, req.auth_key).await?;
    let mut tx = state.db.begin().await?;
    // Devices, commands, collections and (through collections) records cascade.
    sqlx::query("DELETE FROM accounts WHERE id = $1")
        .bind(auth.account_id)
        .execute(&mut *tx)
        .await?;
    push::notify(
        &mut tx,
        &Event::to_account(auth.account_id, PushMessage::DeviceRevoked),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The account's current key material. Devices refresh their local copy so
/// offline unlock follows passphrase changes made elsewhere.
#[utoipa::path(get, path = "/accounts/me", tag = "auth", security(("device_token" = [])),
    responses((status = 200, body = AccountKeys)))]
pub async fn me(State(state): State<AppState>, auth: DeviceAuth) -> ApiResult<Json<AccountKeys>> {
    account_keys(&state.db, auth.account_id).await.map(Json)
}

/// Storage used by the account and its quota.
#[utoipa::path(get, path = "/accounts/usage", tag = "auth", security(("device_token" = [])),
    responses((status = 200, body = ubs_proto::AccountUsage)))]
pub async fn usage(
    State(state): State<AppState>,
    auth: DeviceAuth,
) -> ApiResult<Json<ubs_proto::AccountUsage>> {
    let (used_bytes, quota): (i64, Option<i64>) =
        sqlx::query_as("SELECT used_bytes, quota_bytes FROM accounts WHERE id = $1")
            .bind(auth.account_id)
            .fetch_one(&state.db)
            .await?;
    Ok(Json(ubs_proto::AccountUsage {
        used_bytes,
        quota_bytes: quota.unwrap_or(state.settings.limits.default_quota_bytes),
    }))
}

pub(crate) async fn account_keys(
    db: impl sqlx::PgExecutor<'_>,
    account_id: Uuid,
) -> ApiResult<AccountKeys> {
    let (login, salt, m, t, p, wrapped_ak): (String, Vec<u8>, i32, i32, i32, Vec<u8>) = sqlx::query_as(
        "SELECT login, kdf_salt, kdf_m_cost, kdf_t_cost, kdf_p_cost, wrapped_ak FROM accounts WHERE id = $1",
    )
    .bind(account_id)
    .fetch_one(db)
    .await?;
    Ok(AccountKeys {
        login,
        salt,
        kdf: KdfParams {
            m_cost: m as u32,
            t_cost: t as u32,
            p_cost: p as u32,
        },
        wrapped_ak,
    })
}

/// Checks the account's current auth key, counting failures against the
/// account so a stolen device token can't be used to guess the passphrase.
async fn verify_current(state: &AppState, account_id: Uuid, auth_key: Vec<u8>) -> ApiResult<()> {
    if auth_key.len() != AUTH_KEY_LEN {
        return Err(ApiError::bad_request("auth_key has the wrong length"));
    }
    let throttle_key = format!("account:{account_id}");
    state.limits.logins.check(&throttle_key)?;
    let stored: String = sqlx::query_scalar("SELECT auth_hash FROM accounts WHERE id = $1")
        .bind(account_id)
        .fetch_one(&state.db)
        .await?;
    if !auth::verify_auth_key(auth_key, Some(stored)).await? {
        return Err(ApiError::InvalidCredentials);
    }
    state.limits.logins.succeeded(&throttle_key);
    Ok(())
}

/// Changes the passphrase. Requires the current auth key as well as a device
/// token, so a stolen token alone cannot lock the owner out. With
/// `revoke_other_devices`, every other device is signed out.
#[utoipa::path(post, path = "/accounts/passphrase", tag = "auth", security(("device_token" = [])),
    request_body = ChangePassphraseRequest,
    responses((status = 204), (status = 401, body = ErrorBody, description = "Wrong current passphrase")))]
pub async fn change_passphrase(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Json(req): Json<ChangePassphraseRequest>,
) -> ApiResult<StatusCode> {
    validate_new_passphrase(&req.new)?;
    verify_current(&state, auth.account_id, req.current_auth_key).await?;
    let auth_hash = auth::hash_auth_key(req.new.auth_key.clone()).await?;
    let mut tx = state.db.begin().await?;
    set_passphrase(&mut tx, auth.account_id, &auth_hash, &req.new).await?;
    if req.revoke_other_devices {
        revoke_devices(&mut tx, auth.account_id, Some(auth.device_id)).await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_passphrase(
    conn: &mut sqlx::PgConnection,
    account_id: Uuid,
    auth_hash: &str,
    new: &NewPassphrase,
) -> ApiResult<()> {
    sqlx::query(
        "UPDATE accounts SET auth_hash = $2, kdf_salt = $3, kdf_m_cost = $4, kdf_t_cost = $5, kdf_p_cost = $6,
                             wrapped_ak = $7
         WHERE id = $1",
    )
    .bind(account_id)
    .bind(auth_hash)
    .bind(&new.salt)
    .bind(new.kdf.m_cost as i32)
    .bind(new.kdf.t_cost as i32)
    .bind(new.kdf.p_cost as i32)
    .bind(&new.wrapped_ak)
    .execute(conn)
    .await?;
    Ok(())
}

/// Takes the account row lock that serialises device changes, uploads and purges.
///
/// `FOR NO KEY UPDATE` still excludes the other writers, but unlike `FOR UPDATE`
/// it does not conflict with the `FOR KEY SHARE` lock a foreign-key check takes.
/// With `FOR UPDATE`, revoking a device while another device was sending it a
/// command deadlocked: the sender held the device row and needed the account's
/// key-share lock, the revoker held the account and needed the device row.
pub(crate) async fn lock_account(conn: &mut sqlx::PgConnection, account_id: Uuid) -> ApiResult<()> {
    sqlx::query("SELECT 1 FROM accounts WHERE id = $1 FOR NO KEY UPDATE")
        .bind(account_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Revokes every device of the account except `keep`, disconnecting their push channels.
async fn revoke_devices(
    conn: &mut sqlx::PgConnection,
    account_id: Uuid,
    keep: Option<Uuid>,
) -> ApiResult<()> {
    let revoked: Vec<Uuid> = sqlx::query_scalar(
        "DELETE FROM devices WHERE account_id = $1 AND id IS DISTINCT FROM $2 RETURNING id",
    )
    .bind(account_id)
    .bind(keep)
    .fetch_all(&mut *conn)
    .await?;
    // Commands outlive their sender's revocation by design, but not a revoked
    // device's: whoever held a stolen token could otherwise leave links behind.
    sqlx::query("DELETE FROM commands WHERE account_id = $1 AND sender_device = ANY($2)")
        .bind(account_id)
        .bind(&revoked)
        .execute(&mut *conn)
        .await?;
    for device in revoked {
        let event = Event {
            account: account_id,
            target: Some(device),
            exclude: None,
            message: PushMessage::DeviceRevoked,
        };
        push::notify(conn, &event).await?;
    }
    Ok(())
}

/// Checks a recovery auth key; unknown logins take as long and fail the same way.
async fn verify_recovery(
    state: &AppState,
    login: &str,
    key: Vec<u8>,
) -> ApiResult<(Uuid, Vec<u8>)> {
    if key.len() != AUTH_KEY_LEN {
        return Err(ApiError::bad_request(
            "recovery auth key has the wrong length",
        ));
    }
    let throttle_key = format!("recover:{login}");
    state.limits.logins.check(&throttle_key)?;
    let row: Option<(Uuid, Option<String>, Vec<u8>)> = sqlx::query_as(
        "SELECT id, recovery_auth_hash, wrapped_ak_recovery FROM accounts WHERE login = $1",
    )
    .bind(login)
    .fetch_optional(&state.db)
    .await?;
    let stored = row.as_ref().and_then(|(_, hash, _)| hash.clone());
    if !auth::verify_auth_key(key, stored).await? {
        return Err(ApiError::InvalidCredentials);
    }
    state.limits.logins.succeeded(&throttle_key);
    let (id, _, wrapped) = row.ok_or(ApiError::InvalidCredentials)?;
    Ok((id, wrapped))
}

/// Recovery, step 1: proves the recovery key and returns the account key wrapped by it.
#[utoipa::path(post, path = "/auth/recover/start", tag = "auth", request_body = RecoverStartRequest, responses(
    (status = 200, body = RecoverStartResponse),
    (status = 401, body = ErrorBody, description = "Unknown login or wrong recovery key"),
))]
pub async fn recover_start(
    State(state): State<AppState>,
    Json(req): Json<RecoverStartRequest>,
) -> ApiResult<Json<RecoverStartResponse>> {
    let login = normalize_login(&req.login)?;
    let (_, wrapped_ak_recovery) = verify_recovery(&state, &login, req.recovery_auth_key).await?;
    Ok(Json(RecoverStartResponse {
        wrapped_ak_recovery,
    }))
}

/// Recovery, step 2: sets a new passphrase, signs out every other device and
/// registers the calling device. Recovery is the break-glass path, so it
/// assumes the old sessions may be in the wrong hands.
#[utoipa::path(post, path = "/auth/recover/finish", tag = "auth", request_body = RecoverFinishRequest, responses(
    (status = 200, body = SessionResponse),
    (status = 401, body = ErrorBody, description = "Unknown login or wrong recovery key"),
))]
pub async fn recover_finish(
    State(state): State<AppState>,
    Json(req): Json<RecoverFinishRequest>,
) -> ApiResult<Json<SessionResponse>> {
    let login = normalize_login(&req.login)?;
    validate_new_passphrase(&req.new)?;
    let (account_id, _) = verify_recovery(&state, &login, req.recovery_auth_key).await?;
    let wrapped_ak = req.new.wrapped_ak.clone();
    let auth_hash = auth::hash_auth_key(req.new.auth_key.clone()).await?;
    let mut tx = state.db.begin().await?;
    set_passphrase(&mut tx, account_id, &auth_hash, &req.new).await?;
    revoke_devices(&mut tx, account_id, None).await?;
    let session = create_device(
        &mut tx,
        state.settings.limits.max_devices_per_account,
        account_id,
        wrapped_ak,
    )
    .await?;
    tx.commit().await?;
    Ok(Json(session))
}

/// Registers a device with a token the server makes (sign-up, login, recovery).
pub(crate) async fn create_device(
    tx: &mut sqlx::PgConnection,
    max_devices: i64,
    account_id: Uuid,
    wrapped_ak: Vec<u8>,
) -> ApiResult<SessionResponse> {
    let (token, token_hash) = auth::new_device_token();
    let device_id = insert_device(tx, max_devices, account_id, &token_hash).await?;
    Ok(SessionResponse {
        account_id: account_id.to_string(),
        device_id: device_id.to_string(),
        device_token: token,
        wrapped_ak,
    })
}

/// Registers a device whose token hash is already known (pairing: the new device
/// made its own token). The device starts unnamed; it sets its own name later.
pub(crate) async fn insert_device(
    tx: &mut sqlx::PgConnection,
    max_devices: i64,
    account_id: Uuid,
    token_hash: &[u8],
) -> ApiResult<Uuid> {
    // The account lock orders this against revocation and recovery, so a device
    // can't be added after they have swept the account's devices.
    lock_account(tx, account_id).await?;
    let devices: i64 = sqlx::query_scalar("SELECT count(*) FROM devices WHERE account_id = $1")
        .bind(account_id)
        .fetch_one(&mut *tx)
        .await?;
    if devices >= max_devices {
        return Err(ApiError::Conflict(
            "too_many_devices",
            "this account has too many devices; remove some first".into(),
        ));
    }
    // Random, not time-ordered: a UUIDv7 would put the creation time in the ID.
    let device_id = Uuid::new_v4();
    sqlx::query("INSERT INTO devices (id, account_id, token_hash) VALUES ($1, $2, $3)")
        .bind(device_id)
        .bind(account_id)
        .bind(token_hash)
        .execute(&mut *tx)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(db) if db.is_unique_violation() => {
                ApiError::Conflict("token_in_use", "this device token is already in use".into())
            }
            e => e.into(),
        })?;
    Ok(device_id)
}
