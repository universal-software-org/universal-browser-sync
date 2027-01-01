use ubs_crypto::pairing::{PairingCode, PairingKeypair, Role};
use ubs_crypto::queue::{
    QUEUE_ENCAP_LEN, QUEUE_PRIVATE_KEY_LEN, QUEUE_PUBLIC_KEY_LEN, QUEUE_V1, QueueKeypair,
    QueueOpener, QueueSealer,
};
use ubs_crypto::{AccountKey, Error, FileKey, KdfAlg, KdfParams, RecoveryKey, derive_login_keys};

const SALT: [u8; 16] = *b"0123456789abcdef";

fn fast_params() -> KdfParams {
    KdfParams::MIN
}

#[test]
fn login_keys_are_deterministic_and_separated() {
    let a = derive_login_keys("correct horse", &SALT, &fast_params()).unwrap();
    let b = derive_login_keys("correct horse", &SALT, &fast_params()).unwrap();
    let c = derive_login_keys("wrong horse", &SALT, &fast_params()).unwrap();
    assert_eq!(*a.auth_key, *b.auth_key);
    assert_ne!(*a.auth_key, *c.auth_key);

    // The KEK from one derivation must unwrap what the other wrapped.
    let ak = AccountKey::generate();
    let wrapped = a.kek.wrap(&ak);
    assert_eq!(b.kek.unwrap(&wrapped).unwrap().as_bytes(), ak.as_bytes());
    assert_eq!(c.kek.unwrap(&wrapped).unwrap_err(), Error::Decrypt);
}

#[test]
fn passphrases_are_normalized_before_hashing() {
    // "café" composed (U+00E9) and decomposed (e + U+0301) is the same passphrase.
    let composed = derive_login_keys("caf\u{e9} horse", &SALT, &fast_params()).unwrap();
    let decomposed = derive_login_keys("cafe\u{301} horse", &SALT, &fast_params()).unwrap();
    assert_eq!(*composed.auth_key, *decomposed.auth_key);
    // NFKC also folds compatibility forms, such as full-width letters.
    let full_width = derive_login_keys("\u{ff43}orrect horse", &SALT, &fast_params()).unwrap();
    let plain = derive_login_keys("correct horse", &SALT, &fast_params()).unwrap();
    assert_eq!(*full_width.auth_key, *plain.auth_key);
}

#[test]
fn weak_or_absurd_kdf_params_are_rejected() {
    let weak = [
        KdfParams {
            m_cost: 1024,
            ..KdfParams::MIN
        },
        KdfParams {
            t_cost: 1,
            ..KdfParams::MIN
        },
        KdfParams {
            p_cost: 0,
            ..KdfParams::MIN
        },
        KdfParams {
            m_cost: 4 * 1024 * 1024,
            ..KdfParams::MIN
        },
    ];
    for params in weak {
        assert_eq!(
            derive_login_keys("pw", &SALT, &params).err(),
            Some(Error::WeakKdfParams),
            "{params:?}"
        );
    }
    assert!(KdfParams::default().validate().is_ok());
}

#[test]
fn kdf_algorithms_are_named() {
    assert_eq!(KdfAlg::parse("argon2id"), Ok(KdfAlg::Argon2id));
    assert_eq!(KdfAlg::Argon2id.as_str(), "argon2id");
    assert_eq!(KdfAlg::parse("scrypt"), Err(Error::UnsupportedKdf));
}

#[test]
fn login_refuses_parameters_weaker_than_the_defaults() {
    let d = KdfParams::default();
    assert!(d.validate_for_login().is_ok());
    assert!(
        KdfParams {
            m_cost: d.m_cost * 2,
            ..d
        }
        .validate_for_login()
        .is_ok()
    );
    // Valid for the server to store, but not something a client would have created.
    for weak in [
        KdfParams::MIN,
        KdfParams {
            m_cost: d.m_cost - 1,
            ..d
        },
        KdfParams {
            t_cost: d.t_cost - 1,
            ..d
        },
    ] {
        assert_eq!(
            weak.validate_for_login(),
            Err(Error::WeakKdfParams),
            "{weak:?}"
        );
    }
    // The upper bounds still apply.
    assert_eq!(
        KdfParams {
            m_cost: 4 * 1024 * 1024,
            ..d
        }
        .validate_for_login(),
        Err(Error::WeakKdfParams)
    );
}

#[test]
fn rejects_wrong_salt_length() {
    assert_eq!(
        derive_login_keys("pw", &SALT[..8], &fast_params()).err(),
        Some(Error::InvalidSalt)
    );
}

#[test]
fn recovery_key_roundtrip_and_wrap() {
    let rk = RecoveryKey::generate();
    let display = rk.to_display();
    assert_eq!(display.len(), 56 + 13, "56 base32 chars plus 13 dashes");

    let messy = display.to_lowercase().replace('-', " ");
    let parsed = RecoveryKey::parse(&messy).unwrap();

    let ak = AccountKey::generate();
    let wrapped = rk.kek().wrap(&ak);
    assert_eq!(
        parsed.kek().unwrap(&wrapped).unwrap().as_bytes(),
        ak.as_bytes()
    );
    assert!(RecoveryKey::parse("not-a-key").is_err());

    // One mistyped character fails the checksum, wherever it is.
    for i in (0..display.len()).filter(|&i| display.as_bytes()[i] != b'-') {
        let mut typo = display.clone().into_bytes();
        typo[i] = if typo[i] == b'A' { b'B' } else { b'A' };
        let typo = String::from_utf8(typo).unwrap();
        assert_eq!(
            RecoveryKey::parse(&typo).err(),
            Some(Error::MalformedKey),
            "{typo}"
        );
    }

    // The auth key is stable, and independent of the wrapping key.
    assert_eq!(*rk.auth_key(), *parsed.auth_key());
    assert_ne!(*rk.auth_key(), *RecoveryKey::generate().auth_key());
}

#[test]
fn record_roundtrip() {
    let ak = AccountKey::generate();
    let keys = ak.collection_keys("history");
    let id = keys.record_id("https://example.com/");
    let ct = keys.encrypt(&id, 1, b"{\"title\":\"Example\"}");
    assert_eq!(
        keys.decrypt(&id, 1, &ct).unwrap(),
        b"{\"title\":\"Example\"}"
    );
    // Random nonces: encrypting twice gives different ciphertexts.
    assert_ne!(ct, keys.encrypt(&id, 1, b"{\"title\":\"Example\"}"));
}

#[test]
fn record_ciphertext_is_bound_to_its_slot() {
    let ak = AccountKey::generate();
    let history = ak.collection_keys("history");
    let ct = history.encrypt("rec-a", 1, b"secret");

    assert_eq!(
        history.decrypt("rec-b", 1, &ct).unwrap_err(),
        Error::Decrypt,
        "moved to other record"
    );
    assert_eq!(
        history.decrypt("rec-a", 2, &ct).unwrap_err(),
        Error::Decrypt,
        "schema version changed"
    );
    let tabs = ak.collection_keys("tabs");
    assert_eq!(
        tabs.decrypt("rec-a", 1, &ct).unwrap_err(),
        Error::Decrypt,
        "moved to other collection"
    );
    let other = AccountKey::generate().collection_keys("history");
    assert_eq!(
        other.decrypt("rec-a", 1, &ct).unwrap_err(),
        Error::Decrypt,
        "other account"
    );
}

#[test]
fn file_chunks_roundtrip() {
    let key = FileKey::generate();
    let ct = key.seal_chunk("blob-a", 0, false, b"first");
    assert_eq!(key.open_chunk("blob-a", 0, false, &ct).unwrap(), b"first");
    let restored = FileKey::from_slice(key.as_bytes()).unwrap();
    assert_eq!(
        restored.open_chunk("blob-a", 0, false, &ct).unwrap(),
        b"first"
    );
    assert_eq!(
        FileKey::from_slice(&[0; 31]).unwrap_err(),
        Error::MalformedKey
    );
}

#[test]
fn file_chunks_are_bound_to_their_place() {
    let key = FileKey::generate();
    let ct = key.seal_chunk("blob-a", 1, false, b"middle");

    assert_eq!(
        key.open_chunk("blob-a", 2, false, &ct).unwrap_err(),
        Error::Decrypt,
        "reordered"
    );
    assert_eq!(
        key.open_chunk("blob-b", 1, false, &ct).unwrap_err(),
        Error::Decrypt,
        "moved to another blob"
    );
    assert_eq!(
        key.open_chunk("blob-a", 1, true, &ct).unwrap_err(),
        Error::Decrypt,
        "file cut short after this chunk"
    );
    assert_eq!(
        FileKey::generate()
            .open_chunk("blob-a", 1, false, &ct)
            .unwrap_err(),
        Error::Decrypt,
        "other key"
    );
}

#[test]
fn tampered_envelopes_are_rejected() {
    let keys = AccountKey::generate().collection_keys("bookmarks");
    let ct = keys.encrypt("id", 1, b"payload");

    for i in [1, 10, 25, ct.len() - 1] {
        let mut bad = ct.clone();
        bad[i] ^= 0x01;
        assert_eq!(
            keys.decrypt("id", 1, &bad).unwrap_err(),
            Error::Decrypt,
            "flipped byte {i}"
        );
    }
    let mut bad_version = ct.clone();
    bad_version[0] = 9;
    assert_eq!(
        keys.decrypt("id", 1, &bad_version).unwrap_err(),
        Error::UnsupportedVersion(9)
    );
    bad_version[0] = 1; // records are always padded
    assert_eq!(
        keys.decrypt("id", 1, &bad_version).unwrap_err(),
        Error::UnsupportedVersion(1)
    );
    assert_eq!(
        keys.decrypt("id", 1, &ct[..20]).unwrap_err(),
        Error::MalformedEnvelope
    );
    assert_eq!(
        keys.decrypt("id", 1, &[]).unwrap_err(),
        Error::MalformedEnvelope
    );
}

#[test]
fn record_ids_are_stable_per_account_and_collection() {
    let ak = AccountKey::from_bytes([7; 32]);
    let h = ak.collection_keys("history");
    assert_eq!(
        h.record_id("https://a.example/"),
        h.record_id("https://a.example/")
    );
    assert_ne!(
        h.record_id("https://a.example/"),
        h.record_id("https://b.example/")
    );
    assert_ne!(
        h.record_id("https://a.example/"),
        ak.collection_keys("tabs").record_id("https://a.example/")
    );
    assert_eq!(h.record_id("x").len(), 22);
}

#[test]
fn pairing_transfers_account_key() {
    let code = PairingCode::new("chan234").unwrap();
    let scanned = PairingCode::parse(&code.to_string()).unwrap();
    assert!(scanned == code);

    let new_dev = PairingKeypair::generate();
    let existing = PairingKeypair::generate();
    let (new_pub, existing_pub) = (new_dev.public_bytes(), existing.public_bytes());

    let new_chan = new_dev
        .finish(Role::NewDevice, &code, &existing_pub)
        .unwrap();
    let existing_chan = existing
        .finish(Role::ExistingDevice, &scanned, &new_pub)
        .unwrap();
    assert_eq!(new_chan.sas(), existing_chan.sas());
    assert_eq!(new_chan.sas().len(), 6);

    let ak = AccountKey::generate();
    let sealed = existing_chan.seal(ak.as_bytes());
    assert_eq!(new_chan.open(&sealed).unwrap(), ak.as_bytes());
    // Directional keys: the sender cannot open its own message (no reflection).
    assert_eq!(existing_chan.open(&sealed).unwrap_err(), Error::Decrypt);
}

#[test]
fn pairing_resists_server_key_substitution() {
    let code = PairingCode::new("chan").unwrap();
    let new_dev = PairingKeypair::generate();
    let existing = PairingKeypair::generate();
    let new_pub = new_dev.public_bytes();

    // The server replaces the existing device's key with its own. It knows the
    // channel ID but not the code secret, so it guesses a fresh code.
    let mitm = PairingKeypair::generate();
    let mitm_pub = mitm.public_bytes();
    let mitm_guess = PairingCode::parse(&format!("chan.{}", "A".repeat(26))).unwrap();
    let mitm_chan = mitm
        .finish(Role::ExistingDevice, &mitm_guess, &new_pub)
        .unwrap();

    let new_chan = new_dev.finish(Role::NewDevice, &code, &mitm_pub).unwrap();
    let existing_chan = existing
        .finish(Role::ExistingDevice, &code, &new_pub)
        .unwrap();

    let forged = mitm_chan.seal(&[0u8; 32]);
    assert_eq!(new_chan.open(&forged).unwrap_err(), Error::Decrypt);
    assert_ne!(new_chan.sas(), existing_chan.sas());
}

#[test]
fn pairing_rejects_low_order_peer_key() {
    let code = PairingCode::new("chan").unwrap();
    let mut peer = PairingKeypair::generate().public_bytes();
    peer[..32].fill(0);
    let result = PairingKeypair::generate().finish(Role::NewDevice, &code, &peer);
    assert_eq!(result.err().map(|_| ()), Some(()));
}

#[test]
fn pairing_uses_hybrid_x25519_mlkem768() {
    let code = PairingCode::new("chan234").unwrap();
    let new_dev = PairingKeypair::generate();
    let existing = PairingKeypair::generate();
    let new_pub = new_dev.public_bytes();
    let existing_pub = existing.public_bytes();

    // 32-byte X25519 public key || 1184-byte ML-KEM-768 encapsulation key
    assert_eq!(new_pub.len(), 32 + 1184);
    assert_eq!(existing_pub.len(), 32 + 1184);

    let new_chan = new_dev
        .finish(Role::NewDevice, &code, &existing_pub)
        .unwrap();
    let existing_chan = existing
        .finish(Role::ExistingDevice, &code, &new_pub)
        .unwrap();
    assert_eq!(new_chan.sas(), existing_chan.sas());

    let ak = AccountKey::generate();
    let mut sealed = existing_chan.seal(ak.as_bytes());
    // 1088-byte ML-KEM-768 ciphertext || XChaCha20-Poly1305 envelope
    assert!(sealed.len() > 1088);
    assert_eq!(new_chan.open(&sealed).unwrap(), ak.as_bytes());

    // Tampering with the ML-KEM-768 ciphertext must break decryption.
    sealed[0] ^= 1;
    assert_eq!(new_chan.open(&sealed).unwrap_err(), Error::Decrypt);
}

#[test]
fn queue_sealer_uses_hybrid_x25519_mlkem768() {
    let kp = QueueKeypair::generate();
    assert_eq!(kp.public_bytes().len(), QUEUE_PUBLIC_KEY_LEN);
    assert_eq!(kp.public_bytes()[0], QUEUE_V1);
    assert_eq!(kp.private_bytes().len(), QUEUE_PRIVATE_KEY_LEN);
    assert_eq!(kp.private_bytes()[0], QUEUE_V1);

    let sealer = QueueSealer::start(kp.public_bytes()).unwrap();
    assert_eq!(sealer.encap().len(), QUEUE_ENCAP_LEN);
    assert_eq!(sealer.encap()[0], QUEUE_V1);

    let e1 = sealer.seal(b"https://one.example/");
    let e2 = sealer.seal(b"https://two.example/");
    assert_ne!(e1, sealer.seal(b"https://one.example/"));

    let mut opener = QueueOpener::from_private_key(kp.private_bytes().as_ref()).unwrap();
    assert_eq!(
        opener.open(sealer.encap(), &e1).unwrap(),
        b"https://one.example/"
    );
    assert_eq!(
        opener.open(sealer.encap(), &e2).unwrap(),
        b"https://two.example/"
    );

    // Wrong key fails.
    let other = QueueKeypair::generate();
    let mut wrong_opener = QueueOpener::from_private_key(other.private_bytes().as_ref()).unwrap();
    assert_eq!(
        wrong_opener.open(sealer.encap(), &e1).unwrap_err(),
        Error::Decrypt
    );

    // Tampering with either X25519 epk or ML-KEM-768 ciphertext fails.
    let mut bad_x25519 = *sealer.encap();
    bad_x25519[1] ^= 1;
    assert_eq!(opener.open(&bad_x25519, &e1).unwrap_err(), Error::Decrypt);

    let mut bad_kem = *sealer.encap();
    bad_kem[33] ^= 1;
    assert_eq!(opener.open(&bad_kem, &e1).unwrap_err(), Error::Decrypt);

    // Unsupported version rejected.
    let mut bad_ver = *kp.public_bytes();
    bad_ver[0] = 99;
    assert_eq!(
        QueueSealer::start(&bad_ver).err().map(|e| e),
        Some(Error::UnsupportedVersion(99))
    );
}

#[test]
fn pairing_code_parsing() {
    assert!(PairingCode::new("has.dot").is_err());
    assert!(PairingCode::new("").is_err());
    assert!(PairingCode::parse("nodot").is_err());
    assert!(PairingCode::parse(".AAAA").is_err());
    assert!(PairingCode::parse("chan.tooshort").is_err());
}

/// Pinned known-answer vectors. The WASM build is checked against the same values,
/// so a change here is a breaking protocol change.
pub mod vectors {
    pub const PASSPHRASE: &str = "correct horse battery staple";
    pub const SALT: [u8; 16] = *b"0123456789abcdef";
    pub const ACCOUNT_KEY: [u8; 32] = [0x42; 32];
    pub const AUTH_KEY_HEX: &str =
        "c420c48d662134a25e90873c3622c3245ec2f0f63ff6807a4677060f5a3292e1";
    pub const HISTORY_RECORD_ID: &str = "hXSO3QCYOkpQR2CxIBfD67";
    /// Pinned v2 record envelope for `HISTORY_RECORD_ID`, schema 1, plaintext `{"url":"https://example.com/"}`.
    pub const RECORD_ENVELOPE_B64: &str = "AtTKojV1OGZGMUIlk8Rkz2zp1Egn0n6WeMBE69IbLJGjgPNrlY2ng9EMShyClD8nrGCMsGAKB9IhwrdnvV3uvaA7Mj5uFPD/aK1UISWeqoPTeSX99Hj1BmOtVfgII4oBeUS61W3VKkOGBqgqGH0ueQPXXb0NvISe4344G1BQHxGNBPkKph2oYm+UNzmlznTOjwdDfYVlknKwMAsG15M3LUYaoFtmqmr4j5Brlquv6KcS3qor7g/Zr3tJ3l6UWKc1LdZPdohLON04sEGO3QZV+V1aKqOwCtPL3u1A7phdPfs81h4w7vPuauQZr14qw8McPTZNsvfNd0jwossufv8ygc+QMoLlweRK2mx5FkCiuaVuSRtaUeNoyrZ35EZxK/LedMGSKkiO8TCM";
    /// Pinned v1 file chunk envelope for key `[0x55; 32]`, blob `"blob-vec"`, index 0, last `true`, plaintext `"pinned-chunk"`.
    pub const FILE_CHUNK_B64: &str =
        "ARBg1afQfdPauTKyre4DhBec5XVANwFUNXk1mS5PBvljA/DZ+N6reFn+nPdKCrJIf1k2lbw=";
    /// Pinned hybrid X25519 + ML-KEM-768 history queue vector, plaintext `"https://pinned.example/"`.
    pub const QUEUE_PRIV_B64: &str = "AQyk93mlm/pO1Gka+CE0g0JhsKbiiyiHe2c/y4/lhkW1ab7r0tp9kuikwpjYDbTigBEhS3LA/C769L1mse3P/46b7EwVvNgTqSWs2SogMWMzWEyP64hJqTo/n60m2IqrfQ==";
    pub const QUEUE_ENCAP_B64: &str = "Af0w44VZuir8xnYoBYpwrm5y3S0AqpPEEDTWzUmR7jUHLoYa9BCP6VshddnC/V+FeyBkxwtHhIWo3yoiGObWkY81uwG7VK6cmf+C7PhbeMGP1G7v/601KvNsL5eHctWJm3aebaGm5YsPEJiK3sAzVh1UFrK7R/HC8fKZCr2ZlTjsPIZCQ364gYNivIV6lmcSEtynEle7Q1qIUWXjfBvqv/5o2k6Upf77nWj1Ha0+Q6COfgTb1l1LqFDmLmlrdCoBa8LbHL97J1eRQkWys3XepbDzfpN+JBnCCoouiLHpSFhGib+k7Ed7VhEZ5QvxAO/HkYgz1PNcWOPu0k2/q/DOFxYoE1J3Q93LTeIsipCxJ2IGaMY1bQDHoqkR+efua/C4uuHSAIu9VzcL71q10lkDzrBYE31aAEGlIKlH48RdVQWbqmYTfEGH8JdeX7cYXgTa8c03xt6Gj8UuxhLOuvGHuzZWCkYvjoEcfxA1ZgUvVdHgoO2Rzjtfz/s9e0vMXsWN8PPSDtVitmpb7vvo8eLzt9V59qVYjKDxglz1hFe+mQfgGWR8SAzphJvKIrQLqpeIH1hlk+0eNKmD0+E/VOJBmOdpJT3kHH/51vDN88PtpZwY0BNcku7VQ3/iJD6/SUbMKRcexp/RV+hMzn5Gmsx0WQkxqda5XKPcgmi4BCwzJCToLAw95NlYtuYMlnNCSZ1GvazY9bAIOrPCx67bBPL0ElXhJYcFT3KM7wJszRYZC19UL8KXcvQI5D72tcLBmB8pkMAH+P/my80kud++27MGIsrGWwPMO/gQDMuq3Gvyo/WcaMeFDzBrQ6UUMdT7KY8Dpbs/OCYYk+Xc7s2IMwsqrOySbArIDs4ktsutMWxdvo3i27TJ/W0hhDuJ/ONuMXegr5ouHW3jOIoBgCAUO6UfwuWD0I1n5jiqmSoEoJmJ3LhKESk8NFJpS1gLc05IE6IjlAWnpi1U5HlLGJBhSeAyyF5n6mYWoORj01xIC833AVdqAyiQmiUEtqihBJJrcz0UFY2W9IECmCUqfWf69XYv2QQkDhFHJeoAZBIfXeLo8e2amFEWgFcvlzJKE2z18IOH9ZEEKEeIi/ZgR2YpNr0ZF2wMhFkPuj8DMbg9ARmh+kAJjPdyF305J6DiWE0v4N/u5M5JrZ2utQkW4hd2jNW/dc3ig19dg1zYX1xxz6PO/JT0OhGT3kv+5kL2VEmHoNEw/4h0rLFhsNG/b+s56TKfAhVujRloB9KVM37UkZDbxtwtGapC179HZT0qkkzd0dKrlxHV78K2AR5aHLNQRQ+MWgKJvYcpfnqAfY81+eCvm8ckU/08AO2TczEGnHylUlu8dtTPU/eugBV0FvnakLAqCfcEDDwP9G6FOfJYi/dUF6txCHaBRwElGgW+s1D0MxqCmMV+qGq0a8BkUa2ANk9F0OJ18ArYIkOQBq0Iu9y5qgLQLSuEwrlU3gdb8EJow+KbUnZ+/mDcx0Hp6jl3IDZ9sp8=";
    pub const QUEUE_ENV_B64: &str =
        "AViYoEYbjXlkDoZbQQdTS5D/0rV4lMTCXZWDyggS0aOX5NRpAxcDXJV6fYbjC0acDYjsO62h8M68ss89B8EWcw==";
}

#[test]
fn known_answer_vectors() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    let keys = derive_login_keys(vectors::PASSPHRASE, &vectors::SALT, &KdfParams::MIN).unwrap();
    let ak = AccountKey::from_bytes(vectors::ACCOUNT_KEY);
    let history = ak.collection_keys("history");
    let id = history.record_id("https://example.com/");
    assert_eq!(
        data_encoding::HEXLOWER.encode(&*keys.auth_key),
        vectors::AUTH_KEY_HEX
    );
    assert_eq!(id, vectors::HISTORY_RECORD_ID);

    let rec_env = STANDARD.decode(vectors::RECORD_ENVELOPE_B64).unwrap();
    assert_eq!(
        history.decrypt(&id, 1, &rec_env).unwrap(),
        br#"{"url":"https://example.com/"}"#
    );

    let fk = FileKey::from_slice(&[0x55; 32]).unwrap();
    let chunk_env = STANDARD.decode(vectors::FILE_CHUNK_B64).unwrap();
    assert_eq!(
        fk.open_chunk("blob-vec", 0, true, &chunk_env).unwrap(),
        b"pinned-chunk"
    );

    let q_priv = STANDARD.decode(vectors::QUEUE_PRIV_B64).unwrap();
    let q_encap = STANDARD.decode(vectors::QUEUE_ENCAP_B64).unwrap();
    let q_env = STANDARD.decode(vectors::QUEUE_ENV_B64).unwrap();
    let mut opener = QueueOpener::from_private_key(&q_priv).unwrap();
    assert_eq!(
        opener.open(&q_encap, &q_env).unwrap(),
        b"https://pinned.example/"
    );
}

#[test]
fn new_records_are_padded_to_a_bucket() {
    let keys = AccountKey::generate().collection_keys("history");
    let short = keys.encrypt("a", 1, b"https://a.example/");
    let longer = keys.encrypt("a", 1, &[b'x'; 200]);
    assert_eq!(short[0], 2);
    assert_eq!(
        short.len(),
        longer.len(),
        "different lengths, same bucket, same size"
    );
    assert_eq!(short.len(), 1 + 24 + 256 + 16);
}

#[test]
fn join_token_comes_from_the_code_secret() {
    let code = PairingCode::new("CHANNEL").unwrap();
    let typed = PairingCode::parse(&code.to_string()).unwrap();
    assert_eq!(code.join_token(), typed.join_token());
    assert_eq!(code.join_token().len(), 43, "32 bytes, base64url");
    // Same channel, different secret: the server's guess doesn't match.
    assert_ne!(
        PairingCode::new("CHANNEL").unwrap().join_token(),
        code.join_token()
    );
    // Nothing of the secret shows in the code's other uses.
    assert!(!code.to_string().contains(&code.join_token()));
}

#[test]
fn a_code_seals_before_its_channel_is_assigned() {
    let mut code = PairingCode::generate();
    let token = code.join_token();
    let sealed = code.seal_device_info(Role::ExistingDevice, b"me");
    assert!(code.assign("has.dot").is_err());
    code.assign("chan").unwrap();
    assert_eq!(code.channel_id(), "CHAN");
    let typed = PairingCode::parse(&code.to_string()).unwrap();
    assert_eq!(typed.join_token(), token);
    assert_eq!(
        typed
            .open_device_info(Role::ExistingDevice, &sealed)
            .unwrap(),
        b"me"
    );
}

#[test]
fn device_info_travels_under_the_pairing_code() {
    let code = PairingCode::new("CHANNEL").unwrap();
    let typed = PairingCode::parse(&code.to_string()).unwrap();
    let sealed = code.seal_device_info(
        Role::NewDevice,
        b"{\"name\":\"Work laptop\",\"browser\":\"firefox\"}",
    );
    // Bound to the side that sealed it: the server can't pass it off as the other's.
    assert_eq!(
        typed
            .open_device_info(Role::ExistingDevice, &sealed)
            .unwrap_err(),
        Error::Decrypt
    );
    assert_eq!(
        typed.open_device_info(Role::NewDevice, &sealed).unwrap(),
        b"{\"name\":\"Work laptop\",\"browser\":\"firefox\"}"
    );
    assert_eq!(sealed.len(), 1 + 24 + 256 + 16, "padded");

    // The server knows the channel but not the secret.
    let guess = PairingCode::new("CHANNEL").unwrap();
    assert_eq!(
        guess
            .open_device_info(Role::NewDevice, &sealed)
            .unwrap_err(),
        Error::Decrypt
    );
    let mut tampered = sealed.clone();
    *tampered.last_mut().unwrap() ^= 1;
    assert_eq!(
        typed
            .open_device_info(Role::NewDevice, &tampered)
            .unwrap_err(),
        Error::Decrypt
    );
}

#[test]
fn pairing_codes_survive_being_typed_from_a_screen() {
    use ubs_crypto::pairing::PairingCode;
    let code = PairingCode::new("AB").unwrap();
    let shown = code.to_string();
    // Grouped with spaces and dashes, in lower case, with look-alike digits for O, I and B.
    let typed: String = shown
        .chars()
        .collect::<Vec<_>>()
        .chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" - ")
        .to_lowercase()
        .replace('o', "0")
        .replace('i', "1")
        .replace('b', "8");
    assert_eq!(PairingCode::parse(&typed).unwrap().to_string(), shown);
}

mod hostile_envelopes {
    use proptest::prelude::*;
    use ubs_crypto::{AccountKey, FileKey};

    proptest! {
        /// Whatever a server (or someone in between) hands back, opening it answers
        /// rather than panics; it opens only an envelope we sealed, unchanged; and
        /// what we seal opens to what we put in.
        #[test]
        fn records_open_only_what_was_sealed(
            noise in proptest::collection::vec(any::<u8>(), 0..3000),
            plain in proptest::collection::vec(any::<u8>(), 0..3000),
            at in any::<prop::sample::Index>(),
            flip in 1u8..,
            cut in any::<prop::sample::Index>(),
        ) {
            let keys = AccountKey::generate().collection_keys("history");
            prop_assert!(keys.decrypt("id", 1, &noise).is_err());
            let sealed = keys.encrypt("id", 1, &plain);
            prop_assert_eq!(keys.decrypt("id", 1, &sealed).unwrap(), plain);
            let mut changed = sealed.clone();
            let i = at.index(changed.len());
            changed[i] ^= flip;
            prop_assert!(keys.decrypt("id", 1, &changed).is_err());
            prop_assert!(keys.decrypt("id", 1, &sealed[..cut.index(sealed.len())]).is_err());
        }

        #[test]
        fn file_chunks_open_only_what_was_sealed(
            noise in proptest::collection::vec(any::<u8>(), 0..3000),
            plain in proptest::collection::vec(any::<u8>(), 0..3000),
            index in any::<u32>(),
            last in any::<bool>(),
            at in any::<prop::sample::Index>(),
            flip in 1u8..,
        ) {
            let key = FileKey::generate();
            prop_assert!(key.open_chunk("blob", index, last, &noise).is_err());
            let sealed = key.seal_chunk("blob", index, last, &plain);
            prop_assert_eq!(key.open_chunk("blob", index, last, &sealed).unwrap(), plain);
            prop_assert!(key.open_chunk("blob", index, !last, &sealed).is_err());
            let mut changed = sealed;
            let i = at.index(changed.len());
            changed[i] ^= flip;
            prop_assert!(key.open_chunk("blob", index, last, &changed).is_err());
        }
    }
}

mod compression {
    use super::*;
    use proptest::prelude::*;

    fn sealed(data: &[u8]) -> usize {
        let keys = AccountKey::generate().collection_keys("tabs");
        let envelope = keys.encrypt("id", 1, data);
        assert_eq!(keys.decrypt("id", 1, &envelope).unwrap(), data);
        envelope.len()
    }

    /// The smallest envelope: one 256-byte step, and 41 bytes around it.
    const SMALLEST: usize = 297;

    #[test]
    fn a_long_address_and_title_still_fit_the_smallest_envelope() {
        let tab = r#"{"base":"0b7efaf8-f28d-4c1a-9d41-2f1c5dae1e3c","updated":1798113034916,"windows":[[[0,14],{"url":"https://www.example.co.uk/news/2026/dec/24/government-budget-housing-energy-review-before-the-election","title":"Government budget: housing and energy under review before the election | Example News","pinned":false,"favIconUrl":"https://static.example.co.uk/icons/favicon-32.png"},[15,85]]]}"#;
        assert!(tab.len() > 330);
        assert_eq!(sealed(tab.as_bytes()), SMALLEST);
    }

    #[test]
    fn a_hundred_tabs_shrink_by_a_quarter_each_on_its_own() {
        let tabs: Vec<_> = (0..100)
            .map(|i| format!(r#"{{"url":"https://site{}.example/articles/{}/some-long-readable-name","title":"Article number {} on site {}","pinned":false}}"#, i % 9, i * 7919, i, i % 9))
            .collect();
        let json = format!("[{}]", tabs.join(","));
        assert!(sealed(json.as_bytes()) * 4 < json.len() * 3);
    }

    #[test]
    fn what_does_not_shrink_costs_nothing_extra() {
        let noise: Vec<u8> = (0..63)
            .flat_map(|_| *AccountKey::generate().as_bytes())
            .collect();
        // As without compression: 4 bytes of length, in steps of 256.
        for len in [0, 252, 253, 1000, 2000] {
            assert_eq!(
                sealed(&noise[..len]),
                (len + 4).div_ceil(256) * 256 + 41,
                "{len}"
            );
        }
    }

    proptest! {
        #[test]
        fn anything_comes_back_as_it_was(
            parts in proptest::collection::vec("[a-c]{0,40}|\\PC{0,20}|\"url\":\"https://www\\.", 0..200),
        ) {
            sealed(parts.concat().as_bytes());
        }
    }
}
