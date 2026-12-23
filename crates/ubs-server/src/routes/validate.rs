//! Checks on names and sealed device details that arrive in requests and in the admin CLI, shared by the route handlers and the admin API.

use ubs_crypto::{ENVELOPE_OVERHEAD, ENVELOPE_V2};

use crate::error::{ApiError, ApiResult};

const META_MAX_LEN: usize = 1024;

/// Sealed device details, whether kept for a device or relayed while pairing. The server
/// cannot read them, so it only checks the shape: a padded envelope (clients open no other
/// kind) of a sensible size.
pub(crate) fn validate_meta(meta: &[u8]) -> ApiResult<()> {
    if (ENVELOPE_OVERHEAD..=META_MAX_LEN).contains(&meta.len()) && meta[0] == ENVELOPE_V2 {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "meta must be a padded (version 2) encrypted envelope of at most 1024 bytes",
        ))
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_details_are_a_padded_envelope_of_41_to_1024_bytes() {
        for len in [41, 1024] {
            assert!(validate_meta(&vec![2; len]).is_ok(), "{len} bytes");
        }
        for len in [0, 1, 40, 1025] {
            assert!(validate_meta(&vec![2; len]).is_err(), "{len} bytes");
        }
        for version in [0, 1, 3, 9] {
            assert!(validate_meta(&[version; 100]).is_err(), "version {version}");
        }
    }
}
