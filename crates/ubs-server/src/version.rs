//! Client/server version handshake. See `docs/protocol.md`, "Versioning".

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;

use crate::error::ApiError;

/// Protocol generation. Bumped only for a breaking change that needs `/v2` served alongside `/v1`.
pub const API_VERSION: u32 = 1;
/// The oldest client this server still works with. Raised by hand when a server change would break older clients.
pub const MIN_CLIENT_VERSION: &str = "0.1.0";
pub const CLIENT_HEADER: &str = "x-ubs-client";

/// `major.minor.patch`, ignoring any `-pre` or `+build` suffix. Deliberately not the `semver` crate: the handshake compares
/// release numbers only, so a pre-release of the minimum counts as the minimum.
fn parse(version: &str) -> Option<(u32, u32, u32)> {
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let mut next = || parts.next()?.parse().ok();
    let parsed = (next()?, next()?, next()?);
    parts.next().is_none().then_some(parsed)
}

/// What an `X-UBS-Client` header such as `extension/0.2.0` says about the client's version.
fn client_version(header: &str) -> Option<(u32, u32, u32)> {
    parse(header.rsplit('/').next()?.trim())
}

/// A missing or unreadable header is allowed, so curl and scripts keep working.
pub fn client_allowed(header: Option<&str>, min: &str) -> bool {
    let (Some(client), Some(min)) = (header.and_then(client_version), parse(min)) else {
        return true;
    };
    client >= min
}

pub async fn check_client(req: Request, next: Next) -> Result<Response, ApiError> {
    let header = req
        .headers()
        .get(CLIENT_HEADER)
        .and_then(|v| v.to_str().ok());
    if !client_allowed(header, MIN_CLIENT_VERSION) {
        return Err(ApiError::ClientTooOld(format!(
            "This server needs a client version {MIN_CLIENT_VERSION} or newer. Update the extension or app."
        )));
    }
    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(parse("0.1.0"), Some((0, 1, 0)));
        assert_eq!(parse("1.22.3-beta.1+build5"), Some((1, 22, 3)));
        for bad in ["", "1", "1.2", "1.2.3.4", "a.b.c", "1.2.x", "v1.2.3"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn compares_numerically_not_as_text() {
        assert!(client_allowed(Some("extension/0.10.0"), "0.9.0"));
        assert!(!client_allowed(Some("extension/0.9.0"), "0.10.0"));
        assert!(client_allowed(Some("cli/0.1.0"), "0.1.0"));
        assert!(!client_allowed(Some("extension/0.0.9"), "0.1.0"));
    }

    #[test]
    fn missing_or_unreadable_headers_are_allowed() {
        assert!(client_allowed(None, "9.9.9"));
        assert!(client_allowed(Some("curl"), "9.9.9"));
        assert!(client_allowed(Some("extension/not-a-version"), "9.9.9"));
    }
}
