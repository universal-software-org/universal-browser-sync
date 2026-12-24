//! Wire types for the `/v1` API.
//!
//! Control endpoints speak JSON, where binary fields are base64 (see [`b64`]).
//! Record and command bodies speak CBOR, where the same `Vec<u8>` fields travel
//! as raw byte strings.

use unicode_normalization::UnicodeNormalization;

pub mod accounts;
pub mod b64;
pub mod b64_opt;
pub mod cell;
pub mod devices;
pub mod files;
pub mod frame;
pub mod pairing;
pub mod push;
pub mod records;

pub use accounts::*;
pub use devices::*;
pub use files::*;
pub use pairing::*;
pub use push::*;
pub use records::*;

/// The form a login is stored and looked up in: lowercased, NFKC-normalized and
/// trimmed, so `Ann@Example.com ` and `ann@example.com` are one account, and so
/// are a name typed composed (`é`) or decomposed (`e` + accent). Anything that
/// routes by login (a router in front of several cells) must agree, and so must
/// the extension's copy of this rule.
pub fn normalize_login(login: &str) -> String {
    login
        .to_lowercase()
        .nfkc()
        .collect::<String>()
        .trim()
        .to_owned()
}

pub mod collections {
    pub const BOOKMARKS: &str = "bookmarks";
    pub const HISTORY: &str = "history";
    pub const TABS: &str = "tabs";
    pub const ALL: [&str; 3] = [BOOKMARKS, HISTORY, TABS];
}

/// Milliseconds since the Unix epoch, assigned by the server. Server timestamps
/// are monotonic per account, so they double as sync cursors.
pub type Timestamp = i64;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_binary_fields_are_base64() {
        let r = PreloginResponse {
            salt: vec![0, 1, 2, 255],
            kdf: KdfParams {
                alg: "argon2id".into(),
                m_cost: 1,
                t_cost: 2,
                p_cost: 3,
            },
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains(r#""salt":"AAEC/w==""#), "{json}");
        let back: PreloginResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back.salt, r.salt);
    }

    #[test]
    fn push_message_is_tagged() {
        let json = serde_json::to_string(&PushMessage::Changed {
            collections: vec!["tabs".into()],
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"changed","collections":["tabs"]}"#);
    }

    #[test]
    fn logins_are_one_account_however_typed() {
        assert_eq!(normalize_login(" Ann@Example.com "), "ann@example.com");
        // Composed and decomposed é, upper and lower case.
        let composed = normalize_login("Jos\u{e9}");
        assert_eq!(composed, "jos\u{e9}");
        assert_eq!(normalize_login("JOSE\u{301}"), composed);
        // Full-width letters fold to ASCII.
        assert_eq!(normalize_login("\u{ff21}nn"), "ann");
    }
}
