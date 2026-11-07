//! Checks on names that arrive in requests and in the admin CLI, shared by the route handlers and the admin API.

use crate::error::{ApiError, ApiResult};

pub fn validate_collection(name: &str) -> ApiResult<()> {
    let ok = (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "collection names are 1-32 chars of [a-z0-9_-]",
        ))
    }
}

/// A collection a deny list may name: one of the kinds of data that sync. Devices and
/// commands are how devices find and reach each other, so they can't be denied, and any
/// other name is a typo that would deny nothing.
pub fn validate_deniable(name: &str) -> ApiResult<()> {
    let names = ubs_proto::collections::ALL;
    if names.contains(&name) {
        Ok(())
    } else {
        Err(ApiError::bad_request(format!(
            "{name:?} can't be denied: the collections are {}",
            names.join(", ")
        )))
    }
}
