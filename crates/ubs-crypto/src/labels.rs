//! Every domain-separation label, in one place. Each context that derives a key or authenticates data under a label of its own can't have
//! its output reused in another: keep them distinct (the test below checks it) and add a new one here, never inline.

/// Password-derived login: the HKDF info for the auth key and for the key-encrypting key.
pub const AUTH: &str = "ubs/v1/auth";
pub const KEK: &str = "ubs/v1/kek";

/// The account key wrapped under a key-encrypting key (AAD).
pub const WRAP_AK: &str = "ubs/v1/wrap/ak";

/// The recovery key: its checksum, and the HKDF info for its auth key and key-encrypting key.
pub const RECOVERY_CHECK: &str = "ubs/v1/recovery-check";
pub const RECOVERY_AUTH: &str = "ubs/v1/recovery-auth";
pub const RECOVERY_KEK: &str = "ubs/v1/recovery-kek";

/// A collection's keys are derived under this prefix followed by the collection name; a record is sealed with `RECORD` as AAD.
pub const COLLECTION_PREFIX: &str = "ubs/v1/coll/";
pub const RECORD: &str = "ubs/v1/rec";

/// A file chunk (AAD).
pub const FILE_CHUNK: &str = "ubs/v1/file";

/// Pairing: the HKDF salt, directional/SAS labels, the messages' AAD, the PQ message key info,
/// the device details (used as both AAD and HKDF info, which are different roles) and the join token.
pub const PAIR_SALT: &str = "ubs/v1/pair";
pub const PAIR_TO_EXISTING: &str = "ubs/v1/pair/new->existing";
pub const PAIR_TO_NEW: &str = "ubs/v1/pair/existing->new";
pub const PAIR_SAS: &str = "ubs/v1/pair/sas";
pub const PAIR_MESSAGE: &str = "ubs/v1/pair/msg";
pub const PAIR_PQ_SEAL: &str = "ubs/v1/pair/pq-seal";
pub const PAIR_DEVICE_INFO: &str = "ubs/v1/pair/device-info";
pub const PAIR_JOIN: &str = "ubs/v1/pair/join";

/// Local history queue (sealed to a public key while the account key is locked).
pub const QUEUE_SALT: &str = "ubs/v1/queue";
pub const QUEUE_KEY: &str = "ubs/v1/queue/key";
pub const QUEUE_ENTRY: &str = "ubs/v1/queue/entry";

#[cfg(test)]
const ALL: &[&str] = &[
    AUTH,
    KEK,
    WRAP_AK,
    RECOVERY_CHECK,
    RECOVERY_AUTH,
    RECOVERY_KEK,
    COLLECTION_PREFIX,
    RECORD,
    FILE_CHUNK,
    PAIR_SALT,
    PAIR_TO_EXISTING,
    PAIR_TO_NEW,
    PAIR_SAS,
    PAIR_MESSAGE,
    PAIR_PQ_SEAL,
    PAIR_DEVICE_INFO,
    PAIR_JOIN,
    QUEUE_SALT,
    QUEUE_KEY,
    QUEUE_ENTRY,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_distinct_and_none_extends_another() {
        for (i, a) in ALL.iter().enumerate() {
            assert!(a.starts_with("ubs/v1/"), "{a}");
            for b in &ALL[i + 1..] {
                assert_ne!(a, b);
                // `PAIR_SALT` and `QUEUE_SALT` are HKDF salts, `COLLECTION_PREFIX` a prefix, and
                // `RECORD` (an AAD) happens to begin the recovery labels (HKDF info and a hash
                // input): different roles, so no collision. The rest must not be prefixes of each other.
                let by_design = |x: &str| {
                    x == PAIR_SALT || x == QUEUE_SALT || x == COLLECTION_PREFIX || x == RECORD
                };
                if !by_design(a) && !by_design(b) {
                    assert!(!a.starts_with(b) && !b.starts_with(a), "{a} / {b}");
                }
            }
        }
    }
}
