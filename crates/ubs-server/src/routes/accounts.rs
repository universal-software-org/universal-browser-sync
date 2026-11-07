use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ubs_proto::{
    AccountKeys, ChangePassphraseRequest, DeleteAccountRequest, KdfParams, LoginRequest,
    NewPassphrase, PreloginRequest, PreloginResponse, RecoverFinishRequest, RecoverStartRequest,
    RecoverStartResponse, SessionResponse, SignupRequest,
};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{self, DeviceAuth};
use crate::config::Registration;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::limits::{self, Guess};
use crate::password;
use crate::store::{AccountStore, LoginRow, NewAccount, RecoveryRow};

/// Wrong invite codes are counted together, whatever login they came with.
const INVITE_THROTTLE_KEY: &str = "invite";
const SALT_LEN: usize = 16;
const AUTH_KEY_LEN: usize = 32;
/// A wrapped or sealed account key is opaque here, sized by whatever cipher
/// clients use (73 bytes today: version, 24-byte nonce, 32-byte key, 16-byte
/// tag). The bounds only refuse what can't be one.
pub(crate) const WRAPPED_KEY_LEN: std::ops::RangeInclusive<usize> = 32..=1024;

/// Logins are case-insensitive and trimmed.
fn normalize_login(login: &str) -> ApiResult<String> {
    let login = ubs_proto::normalize_login(login);
    if !(3..=254).contains(&login.chars().count()) || login.chars().any(char::is_control) {
        return Err(ApiError::bad_request(
            "login must be 3-254 printable characters",
        ));
    }
    Ok(login)
}

fn validate_kdf(kdf: &KdfParams) -> ApiResult<()> {
    let alg = ubs_crypto::KdfAlg::parse(&kdf.alg)
        .map_err(|_| ApiError::BadRequest("unsupported_kdf", "unknown KDF algorithm".into()))?;
    ubs_crypto::KdfParams {
        alg,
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
        || !WRAPPED_KEY_LEN.contains(&new.wrapped_ak.len())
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
    let response = match state.store.prelogin(&login).await? {
        Some((salt, kdf)) => PreloginResponse { salt, kdf },
        None => {
            let d = ubs_crypto::KdfParams::default();
            PreloginResponse {
                salt: password::fake_salt(&state.settings.server_secret, &login),
                kdf: KdfParams {
                    alg: d.alg.as_str().into(),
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
        || !WRAPPED_KEY_LEN.contains(&req.wrapped_ak.len())
        || !WRAPPED_KEY_LEN.contains(&req.wrapped_ak_recovery.len())
        || req.recovery_auth_key.len() != AUTH_KEY_LEN
    {
        return Err(ApiError::bad_request(
            "salt, auth keys or wrapped keys have the wrong length",
        ));
    }

    let account_id = Uuid::new_v4();
    let invite_hash = match (&state.settings.registration, req.invite.as_deref()) {
        (Registration::Invite, code) => {
            let code = code.ok_or(ApiError::InvalidInvite)?;
            // Every attempt counts against the cap shared by every server until
            // the code proves valid, so short codes can't be guessed from many addresses.
            limits::take_attempt(&state, Guess::Invite, INVITE_THROTTLE_KEY).await?;
            Some(crate::admin::invite_hash(
                &state.settings.server_secret,
                code,
            ))
        }
        _ => None,
    };
    // A configured permanent code is reusable and never claimed; any other code
    // must be an open single-use invite.
    let permanent = invite_hash
        .is_some_and(|h| crate::admin::is_permanent_invite(&state.settings.invite_codes, &h));
    let single_use = invite_hash.filter(|_| !permanent);
    // An invalid invite must cost nothing and answer the same whether or not the
    // login exists, so look before hashing. This read takes no lock; the claim
    // below does.
    let open = match &single_use {
        Some(hash) => state.store.invite_is_open(hash).await,
        None => Ok(true),
    };
    if invite_hash.is_some() {
        limits::settle_attempt(&state.store, INVITE_THROTTLE_KEY, matches!(open, Ok(false))).await;
    }
    if !open? {
        return Err(ApiError::InvalidInvite);
    }
    // Hash before taking a connection, so neither the pool slot nor the invite
    // row lock is held while argon2 runs.
    let (auth_hash, recovery_auth_hash) = tokio::try_join!(
        password::hash_auth_key(req.auth_key),
        password::hash_auth_key(req.recovery_auth_key)
    )?;
    let (token, token_hash) = auth::new_device_token(&state.settings.cell);
    let account = NewAccount {
        id: account_id,
        login: &login,
        auth_hash,
        recovery_auth_hash,
        salt: &req.salt,
        kdf: &req.kdf,
        wrapped_ak: &req.wrapped_ak,
        wrapped_ak_recovery: &req.wrapped_ak_recovery,
    };
    let device_id = state
        .store
        .signup(
            account,
            single_use.as_ref().map(|h| h.as_slice()),
            &token_hash,
            state.settings.limits.max_devices_per_account,
        )
        .await?;
    let session = session(account_id, device_id, token, req.wrapped_ak);
    if permanent {
        // A shared code can't say who used it, so leave a trail of what it let in.
        tracing::info!(account = %account_id, "account created with a permanent invite code");
    }
    crate::metrics::Metrics::inc(&state.metrics.signups, 1);
    Ok((StatusCode::CREATED, Json(session)))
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
    limits::take_attempt(&state, Guess::Login, &throttle_key).await?;
    let checked = async {
        let row = state.store.login_lookup(&login).await?;
        let stored_hash = row.as_ref().map(|r| r.auth_hash.clone());
        Ok::<_, ApiError>((
            password::verify_auth_key(req.auth_key, stored_hash).await?,
            row,
        ))
    }
    .await;
    limits::settle_attempt(
        &state.store,
        &throttle_key,
        matches!(checked, Ok((false, _))),
    )
    .await;
    let (verified, row) = checked?;
    if !verified {
        return Err(ApiError::InvalidCredentials);
    }
    let LoginRow {
        account_id,
        auth_hash,
        wrapped_ak,
    } = row.ok_or(ApiError::InvalidCredentials)?;
    let (token, token_hash) = auth::new_device_token(&state.settings.cell);
    let device_id = state
        .store
        .login_add_device(
            account_id,
            &auth_hash,
            &token_hash,
            state.settings.limits.max_devices_per_account,
        )
        .await?;
    Ok(Json(session(account_id, device_id, token, wrapped_ak)))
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
    let committed = state.store.delete_account(auth.account_id).await?;
    state.publish(committed).await;
    Ok(StatusCode::NO_CONTENT)
}

/// The account's current key material. Devices refresh their local copy so
/// offline unlock follows passphrase changes made elsewhere.
#[utoipa::path(get, path = "/accounts/me", tag = "auth", security(("device_token" = [])),
    responses((status = 200, body = AccountKeys)))]
pub async fn me(State(state): State<AppState>, auth: DeviceAuth) -> ApiResult<Json<AccountKeys>> {
    state.store.account_keys(auth.account_id).await.map(Json)
}

/// Storage used by the account, and its limits.
#[utoipa::path(get, path = "/accounts/usage", tag = "auth", security(("device_token" = [])),
    responses((status = 200, body = ubs_proto::AccountUsage)))]
pub async fn usage(
    State(state): State<AppState>,
    auth: DeviceAuth,
) -> ApiResult<Json<ubs_proto::AccountUsage>> {
    let (used_bytes, limits) = state.store.usage(auth.account_id).await?;
    let defaults = &state.settings.limits.account_defaults;
    Ok(Json(ubs_proto::AccountUsage {
        used_bytes,
        quota_bytes: limits.quota_bytes(defaults),
        denied_collections: limits.denied_collections(defaults).to_vec(),
        retention_days: limits.retention_days(defaults),
        max_file_bytes: limits.max_file_bytes(defaults),
    }))
}

/// Checks the account's current auth key, counting failures against the
/// account so a stolen device token can't be used to guess the passphrase.
async fn verify_current(state: &AppState, account_id: Uuid, auth_key: Vec<u8>) -> ApiResult<()> {
    if auth_key.len() != AUTH_KEY_LEN {
        return Err(ApiError::bad_request("auth_key has the wrong length"));
    }
    let throttle_key = format!("account:{account_id}");
    limits::take_attempt(state, Guess::Passphrase, &throttle_key).await?;
    let checked = async {
        let stored = state.store.auth_hash(account_id).await?;
        password::verify_auth_key(auth_key, Some(stored)).await
    }
    .await;
    limits::settle_attempt(&state.store, &throttle_key, matches!(checked, Ok(false))).await;
    if !checked? {
        return Err(ApiError::InvalidCredentials);
    }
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
    let auth_hash = password::hash_auth_key(req.new.auth_key.clone()).await?;
    let committed = state
        .store
        .change_passphrase(
            auth.account_id,
            &auth_hash,
            &req.new,
            auth.device_id,
            req.revoke_other_devices,
        )
        .await?;
    state.publish(committed).await;
    Ok(StatusCode::NO_CONTENT)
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
    limits::take_attempt(state, Guess::Recovery, &throttle_key).await?;
    let checked = async {
        let row = state.store.recovery_lookup(login).await?;
        let stored = row.as_ref().map(|r| r.recovery_auth_hash.clone());
        Ok::<_, ApiError>((password::verify_auth_key(key, stored).await?, row))
    }
    .await;
    limits::settle_attempt(
        &state.store,
        &throttle_key,
        matches!(checked, Ok((false, _))),
    )
    .await;
    let (verified, row) = checked?;
    if !verified {
        return Err(ApiError::InvalidCredentials);
    }
    let RecoveryRow {
        account_id,
        wrapped_ak_recovery,
        ..
    } = row.ok_or(ApiError::InvalidCredentials)?;
    Ok((account_id, wrapped_ak_recovery))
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
    let auth_hash = password::hash_auth_key(req.new.auth_key.clone()).await?;
    let (token, token_hash) = auth::new_device_token(&state.settings.cell);
    let committed = state
        .store
        .recover(
            account_id,
            &auth_hash,
            &req.new,
            &token_hash,
            state.settings.limits.max_devices_per_account,
        )
        .await?;
    let device_id = state.publish(committed).await;
    Ok(Json(session(account_id, device_id, token, wrapped_ak)))
}

fn session(
    account_id: Uuid,
    device_id: Uuid,
    token: String,
    wrapped_ak: Vec<u8>,
) -> SessionResponse {
    SessionResponse {
        account_id: account_id.to_string(),
        device_id: device_id.to_string(),
        device_token: token,
        wrapped_ak,
    }
}
