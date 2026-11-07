use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use ubs_store_proto::StoreError;
use ubs_store_proto::wire::CONFLICT_CODES;

/// Error body for every non-2xx response: a stable machine-readable `error`
/// code plus a human-readable `message`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ErrorBody {
    pub error: &'static str,
    pub message: String,
    /// With `account_moved`: the cell the account is on now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell: Option<String>,
}

/// What a request can fail with. The errors a storage operation can also fail with are [`StoreError`]s in `Store` (never its
/// `BadRequest`, `Conflict`, `Unsupported` or `Internal`, which have API forms of their own below), so the two do not keep parallel lists.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error(transparent)]
    Store(StoreError),
    #[error("{1}")]
    BadRequest(&'static str, String),
    #[error("registration is closed on this server")]
    RegistrationClosed,
    #[error("too many requests; slow down")]
    RateLimited,
    /// A guessing cap (per login, per account, or on invite codes) is used up
    /// for this minute, whatever address the attempts came from.
    #[error("too many attempts; try again in a minute")]
    TooManyAttempts,
    #[error("{0}")]
    ClientTooOld(String),
    #[error("{1}")]
    Conflict(&'static str, String),
    #[error("{0}")]
    PayloadTooLarge(String),
    #[error("expected Content-Type: application/cbor")]
    UnsupportedMediaType,
    #[error("expected Content-Type: application/octet-stream")]
    ExpectedOctetStream,
    #[error("internal server error")]
    Internal(#[from] anyhow::Error),
}

impl ApiError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        ApiError::BadRequest("bad_request", message.into())
    }

    /// Seconds a client should wait before retrying, for the errors that clear by themselves.
    fn retry_after_secs(&self) -> Option<u32> {
        match self {
            ApiError::Store(StoreError::Busy) => Some(2),
            // A move takes seconds.
            ApiError::Store(StoreError::AccountMoving) => Some(5),
            // Windows last a minute.
            ApiError::TooManyAttempts => Some(60),
            // The rate limiter sets its own; this is for paced file uploads.
            ApiError::RateLimited => Some(5),
            _ => None,
        }
    }

    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            ApiError::Store(e) => store_status_and_code(e),
            ApiError::BadRequest(code, _) => (StatusCode::BAD_REQUEST, code),
            ApiError::RegistrationClosed => (StatusCode::FORBIDDEN, "registration_closed"),
            ApiError::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            ApiError::TooManyAttempts => (StatusCode::TOO_MANY_REQUESTS, "too_many_attempts"),
            ApiError::ClientTooOld(_) => (StatusCode::UPGRADE_REQUIRED, "client_too_old"),
            ApiError::Conflict(code, _) => (StatusCode::CONFLICT, code),
            ApiError::PayloadTooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
            ApiError::UnsupportedMediaType | ApiError::ExpectedOctetStream => {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type")
            }
            ApiError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }
}

/// The status and code of the storage errors that `ApiError::Store` holds.
fn store_status_and_code(e: &StoreError) -> (StatusCode, &'static str) {
    match e {
        StoreError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
        StoreError::InvalidCredentials => (StatusCode::UNAUTHORIZED, "invalid_credentials"),
        StoreError::InvalidInvite => (StatusCode::FORBIDDEN, "invalid_invite"),
        StoreError::QuotaExceeded => (StatusCode::PAYLOAD_TOO_LARGE, "quota_exceeded"),
        StoreError::CollectionDenied => (StatusCode::FORBIDDEN, "collection_denied"),
        StoreError::FileTooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "file_too_large"),
        StoreError::Busy => (StatusCode::SERVICE_UNAVAILABLE, "busy"),
        StoreError::Full => (StatusCode::INSUFFICIENT_STORAGE, "server_full"),
        StoreError::AccountMoving => (StatusCode::SERVICE_UNAVAILABLE, "account_moving"),
        StoreError::AccountMoved(_) => (StatusCode::MISDIRECTED_REQUEST, "account_moved"),
        StoreError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
        StoreError::PreconditionFailed => (StatusCode::PRECONDITION_FAILED, "modified_since"),
        // Never held: converted to the API's own forms by `From<StoreError>`.
        StoreError::BadRequest { .. }
        | StoreError::Conflict { .. }
        | StoreError::Unsupported(_)
        | StoreError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
    }
}

/// A backend's error, as clients see it.
impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::BadRequest { message, .. } => ApiError::bad_request(message),
            StoreError::Conflict { code, message } => {
                let code = CONFLICT_CODES
                    .iter()
                    .find(|c| **c == code)
                    .copied()
                    .unwrap_or("conflict");
                ApiError::Conflict(code, message)
            }
            StoreError::Unsupported(message) => ApiError::BadRequest("unsupported", message),
            StoreError::Internal(message) => {
                ApiError::Internal(anyhow::anyhow!("storage: {message}"))
            }
            shared => ApiError::Store(shared),
        }
    }
}

/// What `store-serve` answers for a failed operation.
impl From<ApiError> for StoreError {
    fn from(e: ApiError) -> Self {
        match e {
            ApiError::Store(e) => e,
            ApiError::BadRequest(code, message) => StoreError::BadRequest {
                code: code.into(),
                message,
            },
            ApiError::Conflict(code, message) => StoreError::conflict(code, message),
            ApiError::Internal(e) => {
                tracing::error!(error = %e, "storage operation failed");
                StoreError::Internal(e.to_string())
            }
            // Request-level errors no storage operation returns.
            other => StoreError::Internal(other.to_string()),
        }
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        // SQLITE_FULL, in any of its extended codes.
        let full = matches!(&e, sqlx::Error::Database(db)
            if db.code().and_then(|c| c.parse::<i32>().ok()).is_some_and(|c| c & 0xff == 13));
        if full {
            return ApiError::Store(StoreError::Full);
        }
        // Contention, not a fault: the client should retry.
        let retryable = match &e {
            sqlx::Error::PoolTimedOut => true,
            // SQLITE_BUSY or SQLITE_LOCKED, in any of their extended codes: another
            // process (an admin command) held the database past the busy timeout.
            sqlx::Error::Database(db) => db
                .code()
                .and_then(|c| c.parse::<i32>().ok())
                .is_some_and(|c| matches!(c & 0xff, 5 | 6)),
            _ => false,
        };
        if retryable {
            ApiError::Store(StoreError::Busy)
        } else {
            ApiError::Internal(e.into())
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, error) = self.status_and_code();
        if let ApiError::Internal(e) = &self {
            tracing::error!(error = %e, "request failed");
        }
        let mut resp = (
            status,
            Json(ErrorBody {
                error,
                message: self.to_string(),
                cell: match &self {
                    ApiError::Store(StoreError::AccountMoved(cell)) => Some(cell.clone()),
                    _ => None,
                },
            }),
        )
            .into_response();
        let retry_after = self.retry_after_secs();
        if let Some(secs) = retry_after {
            resp.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from(secs),
            );
        }
        resp
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use super::*;

    /// The two enums mirror each other through hand-written conversions; a variant added to one and missed in the other
    /// would otherwise be turned into `Internal` silently. `Unsupported` is the exception: it has no `ApiError` twin and
    /// arrives as a bad request.
    #[test]
    fn store_errors_survive_the_trip_through_api_errors() {
        let cases = [
            StoreError::BadRequest {
                code: "x".into(),
                message: "m".into(),
            },
            StoreError::Unauthorized,
            StoreError::InvalidCredentials,
            StoreError::InvalidInvite,
            StoreError::QuotaExceeded,
            StoreError::CollectionDenied,
            StoreError::FileTooLarge,
            StoreError::Busy,
            StoreError::Full,
            StoreError::AccountMoving,
            StoreError::AccountMoved("c2".into()),
            StoreError::NotFound,
            StoreError::PreconditionFailed,
        ];
        for case in cases {
            let name = format!("{case:?}");
            let back = StoreError::from(ApiError::from(case));
            // BadRequest keeps its message; its code is the `&'static str` the API side needs, so only the message is compared.
            match (&back, name.as_str()) {
                (StoreError::BadRequest { message, .. }, _) => assert_eq!(message, "m"),
                _ => assert_eq!(format!("{back:?}"), name),
            }
        }
    }

    #[test]
    fn pool_exhaustion_asks_clients_to_retry() {
        let err = ApiError::from(sqlx::Error::PoolTimedOut);
        assert!(matches!(err, ApiError::Store(StoreError::Busy)));
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers()[axum::http::header::RETRY_AFTER], "2");
    }

    #[test]
    fn other_database_errors_are_internal_and_hide_details() {
        let err = ApiError::from(sqlx::Error::Protocol("secret detail".into()));
        assert!(matches!(err, ApiError::Internal(_)));
        assert_eq!(err.to_string(), "internal server error");
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            resp.headers()
                .get(axum::http::header::RETRY_AFTER)
                .is_none()
        );
    }
}
