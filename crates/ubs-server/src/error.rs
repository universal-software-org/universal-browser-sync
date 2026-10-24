use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

/// Error body for every non-2xx response: a stable machine-readable `error`
/// code plus a human-readable `message`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ErrorBody {
    pub error: &'static str,
    pub message: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{1}")]
    BadRequest(&'static str, String),
    #[error("missing or invalid device token")]
    Unauthorized,
    #[error("invalid login or passphrase")]
    InvalidCredentials,
    #[error("registration is closed on this server")]
    RegistrationClosed,
    #[error("a valid invite code is required to sign up on this server")]
    InvalidInvite,
    #[error("storage quota exceeded")]
    QuotaExceeded,
    #[error("too many requests; slow down")]
    RateLimited,
    #[error("server is busy; retry shortly")]
    Busy,
    #[error("{0}")]
    ClientTooOld(String),
    #[error("not found")]
    NotFound,
    #[error("{1}")]
    Conflict(&'static str, String),
    #[error("collection was modified since the given timestamp")]
    PreconditionFailed,
    #[error("{0}")]
    PayloadTooLarge(String),
    #[error("expected Content-Type: application/cbor")]
    UnsupportedMediaType,
    #[error("internal server error")]
    Internal(#[from] anyhow::Error),
}

impl ApiError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        ApiError::BadRequest("bad_request", message.into())
    }

    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            ApiError::BadRequest(code, _) => (StatusCode::BAD_REQUEST, code),
            ApiError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            ApiError::InvalidCredentials => (StatusCode::UNAUTHORIZED, "invalid_credentials"),
            ApiError::RegistrationClosed => (StatusCode::FORBIDDEN, "registration_closed"),
            ApiError::InvalidInvite => (StatusCode::FORBIDDEN, "invalid_invite"),
            ApiError::QuotaExceeded => (StatusCode::PAYLOAD_TOO_LARGE, "quota_exceeded"),
            ApiError::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            ApiError::Busy => (StatusCode::SERVICE_UNAVAILABLE, "busy"),
            ApiError::ClientTooOld(_) => (StatusCode::UPGRADE_REQUIRED, "client_too_old"),
            ApiError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            ApiError::Conflict(code, _) => (StatusCode::CONFLICT, code),
            ApiError::PreconditionFailed => (StatusCode::PRECONDITION_FAILED, "modified_since"),
            ApiError::PayloadTooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
            ApiError::UnsupportedMediaType => {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type")
            }
            ApiError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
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
            ApiError::Busy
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
            }),
        )
            .into_response();
        if matches!(self, ApiError::Busy) {
            resp.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from_static("2"),
            );
        }
        resp
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_exhaustion_asks_clients_to_retry() {
        let err = ApiError::from(sqlx::Error::PoolTimedOut);
        assert!(matches!(err, ApiError::Busy));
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
