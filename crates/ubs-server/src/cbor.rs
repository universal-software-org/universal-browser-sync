//! `application/cbor` extractor and response, used for record and command
//! bodies so ciphertext travels as raw bytes rather than base64.

use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::ApiError;

pub const CONTENT_TYPE: &str = "application/cbor";

pub struct Cbor<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Cbor<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        let is_cbor = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|m| m.trim().eq_ignore_ascii_case(CONTENT_TYPE))
            });
        if !is_cbor {
            return Err(ApiError::UnsupportedMediaType);
        }
        let body = Bytes::from_request(req, state)
            .await
            .map_err(|e| ApiError::PayloadTooLarge(e.body_text()))?;
        ciborium::from_reader(body.as_ref())
            .map(Cbor)
            .map_err(|e| ApiError::BadRequest("invalid_cbor", e.to_string()))
    }
}

impl<T: Serialize> IntoResponse for Cbor<T> {
    fn into_response(self) -> Response {
        let mut buf = Vec::new();
        if let Err(e) = ciborium::into_writer(&self.0, &mut buf) {
            return ApiError::Internal(anyhow::anyhow!("CBOR encoding failed: {e}"))
                .into_response();
        }
        (
            [(header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE))],
            buf,
        )
            .into_response()
    }
}
