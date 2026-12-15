//! Device pairing (JSON).

use serde::{Deserialize, Serialize};

use crate::accounts::AccountKeys;
use crate::{Timestamp, b64, b64_opt};

//
// The signed-in device offers, the new device joins (as Firefox does: the
// signed-in device shows the code, the new one scans it).
//
// 1. Existing device: POST /pairing with its details sealed under the code
//    secret and the hash of the code's join token. It shows the code
//    `CHANNEL.SECRET`; the server never sees the secret.
// 2. New device: POST /pairing/{id}/join (X-Pairing-Join: join token) with the
//    hash of its public key (a commitment), its sealed details and the hash of a
//    device token it made.
// 2b. Existing device, polling GET /pairing/{id}, sees the commitment and only
//    then POST /pairing/{id}/respond with its public key. The new device sees it
//    in GET /pairing/{id}/result (X-Pairing-Token) and only then POST
//    /pairing/{id}/reveal with its own key, which the existing device checks
//    against the commitment. Each key is fixed before the other is known, so a
//    relay that substitutes keys cannot tune them to make the short codes agree,
//    even if it learned the code's secret.
// 3. The new device shows the short code; the user types it on the existing
//    device, which polls GET /pairing/{id} to see the joiner.
// 4. Existing device: POST /pairing/{id}/complete with the account key sealed
//    to the new device; the server registers the new device.
// 5. New device: GET /pairing/{id}/result (X-Pairing-Token: its device token)
//    receives the sealed key and its session. The channel is then deleted.

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingOffer {
    /// The existing device's login, name and browser, sealed under the code's secret.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub meta: Vec<u8>,
    /// SHA-256 of the code's join token, which a joiner must present.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub join_hash: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingOffered {
    pub channel_id: String,
    pub expires: Timestamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingJoin {
    /// SHA-256 of the new device's public key. It commits to the key before it has seen the
    /// offering device's, and reveals it afterwards (`PairingReveal`), so a relay that
    /// substitutes keys cannot tune them to make the short codes agree.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub public_key_hash: Vec<u8>,
    /// SHA-256 of the device token the new device made for itself. The server
    /// never sees the token until the device uses it.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub token_hash: Vec<u8>,
    /// The new device's name and browser, sealed under the code's secret.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub meta: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingJoined {
    /// The existing device's sealed details, from its offer.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub existing_meta: Vec<u8>,
}

/// What the existing device sees while it waits for a joiner.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingStatus {
    /// What the joining device committed to; the key it reveals must hash to this.
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub new_public_key_hash: Option<Vec<u8>>,
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub new_public_key: Option<Vec<u8>>,
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub new_meta: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingRespond {
    /// The offering device's public key, sent only once a joiner has committed to its own.
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub public_key: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingReveal {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub public_key: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingComplete {
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub sealed: Vec<u8>,
    /// A device of the account to revoke as the new one is added: the browser being set up again.
    /// It must not be the approving device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
}

/// What the new device sees while it waits for approval; all set once approved.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairingResult {
    /// The offering device's public key, once it has answered the joiner's commitment.
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub existing_public_key: Option<Vec<u8>>,
    #[serde(default, with = "b64_opt")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = Byte))]
    pub sealed: Option<Vec<u8>>,
    pub session: Option<PairedSession>,
    pub keys: Option<AccountKeys>,
}

/// What a newly paired device is told. It made its own token, so none is returned.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PairedSession {
    pub account_id: String,
    pub device_id: String,
    #[serde(with = "b64")]
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = Byte))]
    pub wrapped_ak: Vec<u8>,
}

/// What a pairing code's QR shows: a link to the server's `/pair` help page, with the code in the fragment so it never reaches a server.
pub fn pairing_link(server: &str, code: &str) -> String {
    format!("{}/pair#{code}", server.trim_end_matches('/'))
}

/// The input is shaped like a link (it starts with a scheme) but not like a pairing link.
#[derive(Debug, PartialEq, Eq)]
pub struct NotAPairingLink;

impl std::fmt::Display for NotAPairingLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("that is not a pairing link")
    }
}

impl std::error::Error for NotAPairingLink {}

/// Splits a scanned or pasted link into its server and code; a bare code has no server. A link is an `http(s)` server, then `/pair`,
/// then `#` and a non-empty code. Input that starts with a scheme but is not that (`ftp://…`, `https://elsewhere/login#…`,
/// `javascript:…`) is an error rather than a code. One implementation for the CLI and, through ubs-wasm, the extension.
pub fn parse_pairing_link(input: &str) -> Result<(Option<&str>, &str), NotAPairingLink> {
    let input = input.trim();
    let scheme_len = input.find(':').filter(|&i| {
        let scheme = &input[..i];
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    if scheme_len.is_none() {
        return Ok((None, input));
    }
    let (before, code) = input.split_once('#').ok_or(NotAPairingLink)?;
    let server = before
        .trim_end_matches('/')
        .strip_suffix("/pair")
        .ok_or(NotAPairingLink)?;
    let has_host = server
        .strip_prefix("https://")
        .or_else(|| server.strip_prefix("http://"))
        .is_some_and(|rest| !rest.is_empty());
    if code.is_empty() || !has_host {
        return Err(NotAPairingLink);
    }
    Ok((Some(server), code))
}

#[cfg(test)]
mod link_tests {
    use super::*;

    #[test]
    fn links_need_an_http_server_and_a_code() {
        assert_eq!(
            parse_pairing_link(" https://sync.example.com/pair#AB.CD "),
            Ok((Some("https://sync.example.com"), "AB.CD"))
        );
        assert_eq!(
            parse_pairing_link("http://h:8080/base/pair#X"),
            Ok((Some("http://h:8080/base"), "X"))
        );
        assert_eq!(
            parse_pairing_link("https://h/pair/#X"),
            Ok((Some("https://h"), "X"))
        );
        assert_eq!(parse_pairing_link("AB.CD"), Ok((None, "AB.CD")));
        for bad in [
            "ftp://h/pair#X",
            "https://h/pair#",
            "https://evil.example.com/login#ABC.DEF",
            "javascript:alert(1)/pair#A.B",
            "https://h/pair",
        ] {
            assert_eq!(parse_pairing_link(bad), Err(NotAPairingLink), "{bad}");
        }
        assert_eq!(pairing_link("https://h/", "A.B"), "https://h/pair#A.B");
    }

    proptest::proptest! {
        /// Whatever is scanned or pasted, parsing answers, and what it returns is
        /// cut from the input: a server that is an `http(s)` URL and a code that
        /// isn't empty.
        #[test]
        fn any_text_parses_or_is_refused(input in "\\PC{0,200}|[a-z+.:/#@ ]{0,60}") {
            if let Ok((server, code)) = parse_pairing_link(&input) {
                proptest::prop_assert!(input.contains(code));
                if let Some(server) = server {
                    proptest::prop_assert!(!code.is_empty());
                    proptest::prop_assert!(server.starts_with("http://") || server.starts_with("https://"));
                    proptest::prop_assert!(input.contains(server));
                }
            }
        }

        /// A link made by `pairing_link` parses back to its parts.
        #[test]
        fn made_links_parse_back(host in "[a-z0-9.-]{1,30}", code in "[A-Za-z0-9.-]{1,40}") {
            let server = format!("https://{host}");
            let link = pairing_link(&server, &code);
            proptest::prop_assert_eq!(parse_pairing_link(&link), Ok((Some(server.as_str()), code.as_str())));
        }
    }
}
