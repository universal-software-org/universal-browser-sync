//! Runs under `wasm-pack test --node`: proves the WASM build derives the same
//! values as native (vectors pinned in `ubs-crypto/tests/crypto.rs`).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ubs_wasm::{
    AccountKey, FileKey, LoginKeys, PairingCode, PairingKeypair, QueueKeypair, QueueOpener,
    QueueSealer, RecoveryKey,
};
use wasm_bindgen_test::wasm_bindgen_test;

const AUTH_KEY_HEX: &str = "c420c48d662134a25e90873c3622c3245ec2f0f63ff6807a4677060f5a3292e1";
const HISTORY_RECORD_ID: &str = "hXSO3QCYOkpQR2CxIBfD67";
const RECORD_ENVELOPE_B64: &str = "AtTKojV1OGZGMUIlk8Rkz2zp1Egn0n6WeMBE69IbLJGjgPNrlY2ng9EMShyClD8nrGCMsGAKB9IhwrdnvV3uvaA7Mj5uFPD/aK1UISWeqoPTeSX99Hj1BmOtVfgII4oBeUS61W3VKkOGBqgqGH0ueQPXXb0NvISe4344G1BQHxGNBPkKph2oYm+UNzmlznTOjwdDfYVlknKwMAsG15M3LUYaoFtmqmr4j5Brlquv6KcS3qor7g/Zr3tJ3l6UWKc1LdZPdohLON04sEGO3QZV+V1aKqOwCtPL3u1A7phdPfs81h4w7vPuauQZr14qw8McPTZNsvfNd0jwossufv8ygc+QMoLlweRK2mx5FkCiuaVuSRtaUeNoyrZ35EZxK/LedMGSKkiO8TCM";
const FILE_CHUNK_B64: &str =
    "ARBg1afQfdPauTKyre4DhBec5XVANwFUNXk1mS5PBvljA/DZ+N6reFn+nPdKCrJIf1k2lbw=";
const QUEUE_PRIV_B64: &str = "AQyk93mlm/pO1Gka+CE0g0JhsKbiiyiHe2c/y4/lhkW1ab7r0tp9kuikwpjYDbTigBEhS3LA/C769L1mse3P/46b7EwVvNgTqSWs2SogMWMzWEyP64hJqTo/n60m2IqrfQ==";
const QUEUE_ENCAP_B64: &str = "Af0w44VZuir8xnYoBYpwrm5y3S0AqpPEEDTWzUmR7jUHLoYa9BCP6VshddnC/V+FeyBkxwtHhIWo3yoiGObWkY81uwG7VK6cmf+C7PhbeMGP1G7v/601KvNsL5eHctWJm3aebaGm5YsPEJiK3sAzVh1UFrK7R/HC8fKZCr2ZlTjsPIZCQ364gYNivIV6lmcSEtynEle7Q1qIUWXjfBvqv/5o2k6Upf77nWj1Ha0+Q6COfgTb1l1LqFDmLmlrdCoBa8LbHL97J1eRQkWys3XepbDzfpN+JBnCCoouiLHpSFhGib+k7Ed7VhEZ5QvxAO/HkYgz1PNcWOPu0k2/q/DOFxYoE1J3Q93LTeIsipCxJ2IGaMY1bQDHoqkR+efua/C4uuHSAIu9VzcL71q10lkDzrBYE31aAEGlIKlH48RdVQWbqmYTfEGH8JdeX7cYXgTa8c03xt6Gj8UuxhLOuvGHuzZWCkYvjoEcfxA1ZgUvVdHgoO2Rzjtfz/s9e0vMXsWN8PPSDtVitmpb7vvo8eLzt9V59qVYjKDxglz1hFe+mQfgGWR8SAzphJvKIrQLqpeIH1hlk+0eNKmD0+E/VOJBmOdpJT3kHH/51vDN88PtpZwY0BNcku7VQ3/iJD6/SUbMKRcexp/RV+hMzn5Gmsx0WQkxqda5XKPcgmi4BCwzJCToLAw95NlYtuYMlnNCSZ1GvazY9bAIOrPCx67bBPL0ElXhJYcFT3KM7wJszRYZC19UL8KXcvQI5D72tcLBmB8pkMAH+P/my80kud++27MGIsrGWwPMO/gQDMuq3Gvyo/WcaMeFDzBrQ6UUMdT7KY8Dpbs/OCYYk+Xc7s2IMwsqrOySbArIDs4ktsutMWxdvo3i27TJ/W0hhDuJ/ONuMXegr5ouHW3jOIoBgCAUO6UfwuWD0I1n5jiqmSoEoJmJ3LhKESk8NFJpS1gLc05IE6IjlAWnpi1U5HlLGJBhSeAyyF5n6mYWoORj01xIC833AVdqAyiQmiUEtqihBJJrcz0UFY2W9IECmCUqfWf69XYv2QQkDhFHJeoAZBIfXeLo8e2amFEWgFcvlzJKE2z18IOH9ZEEKEeIi/ZgR2YpNr0ZF2wMhFkPuj8DMbg9ARmh+kAJjPdyF305J6DiWE0v4N/u5M5JrZ2utQkW4hd2jNW/dc3ig19dg1zYX1xxz6PO/JT0OhGT3kv+5kL2VEmHoNEw/4h0rLFhsNG/b+s56TKfAhVujRloB9KVM37UkZDbxtwtGapC179HZT0qkkzd0dKrlxHV78K2AR5aHLNQRQ+MWgKJvYcpfnqAfY81+eCvm8ckU/08AO2TczEGnHylUlu8dtTPU/eugBV0FvnakLAqCfcEDDwP9G6FOfJYi/dUF6txCHaBRwElGgW+s1D0MxqCmMV+qGq0a8BkUa2ANk9F0OJ18ArYIkOQBq0Iu9y5qgLQLSuEwrlU3gdb8EJow+KbUnZ+/mDcx0Hp6jl3IDZ9sp8=";
const QUEUE_ENV_B64: &str =
    "AViYoEYbjXlkDoZbQQdTS5D/0rV4lMTCXZWDyggS0aOX5NRpAxcDXJV6fYbjC0acDYjsO62h8M68ss89B8EWcw==";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[wasm_bindgen_test]
fn known_answer_vectors_match_native() {
    let keys = LoginKeys::derive(
        "correct horse battery staple",
        b"0123456789abcdef",
        "argon2id",
        19 * 1024,
        2,
        1,
    )
    .unwrap();
    assert_eq!(hex(&keys.auth_key()), AUTH_KEY_HEX);
    let ak = AccountKey::from_bytes(&[0x42; 32]).unwrap();
    let history = ak.collection("history");
    assert_eq!(history.record_id("https://example.com/"), HISTORY_RECORD_ID);

    let rec_env = STANDARD.decode(RECORD_ENVELOPE_B64).unwrap();
    assert_eq!(
        history.decrypt(HISTORY_RECORD_ID, 1, &rec_env).unwrap(),
        br#"{"url":"https://example.com/"}"#
    );

    let fk = FileKey::from_bytes(&[0x55; 32]).unwrap();
    let chunk_env = STANDARD.decode(FILE_CHUNK_B64).unwrap();
    assert_eq!(
        fk.open_chunk("blob-vec", 0, true, &chunk_env).unwrap(),
        b"pinned-chunk"
    );

    let q_priv = STANDARD.decode(QUEUE_PRIV_B64).unwrap();
    let q_encap = STANDARD.decode(QUEUE_ENCAP_B64).unwrap();
    let q_env = STANDARD.decode(QUEUE_ENV_B64).unwrap();
    let mut opener = QueueOpener::from_private_key(&q_priv).unwrap();
    assert_eq!(
        opener.open(&q_encap, &q_env).unwrap(),
        b"https://pinned.example/"
    );
}

#[wasm_bindgen_test]
fn history_queue_in_wasm() {
    let kp = QueueKeypair::generate();
    let sealer = QueueSealer::start(&kp.public_key()).unwrap();
    let encap = sealer.encap();
    let env = sealer.seal(b"https://wasm.example/");
    let mut opener = QueueOpener::from_private_key(&kp.private_key()).unwrap();
    assert_eq!(opener.open(&encap, &env).unwrap(), b"https://wasm.example/");
}

#[wasm_bindgen_test]
fn full_flow_in_wasm() {
    let keys = LoginKeys::derive(
        "pw",
        &ubs_wasm::generate_salt(),
        "argon2id",
        19 * 1024,
        2,
        1,
    )
    .unwrap();
    let ak = AccountKey::generate();
    let unwrapped = keys
        .unwrap_account_key(&keys.wrap_account_key(&ak))
        .unwrap();
    assert_eq!(unwrapped.to_bytes(), ak.to_bytes());

    let rk = RecoveryKey::generate();
    let rk2 = RecoveryKey::parse(&rk.to_display()).unwrap();
    assert_eq!(
        rk2.unwrap_account_key(&rk.wrap_account_key(&ak))
            .unwrap()
            .to_bytes(),
        ak.to_bytes()
    );

    let coll = ak.collection("tabs");
    let ct = coll.encrypt("dev1", 1, b"hello");
    assert_eq!(coll.decrypt("dev1", 1, &ct).unwrap(), b"hello");
    // Version 2 envelope, padded to a 256-byte bucket (as native).
    assert_eq!(ct[0], 2);
    assert_eq!(ct.len(), 1 + 24 + 256 + 16);

    let code = PairingCode::new("chan").unwrap();
    let (a, b) = (PairingKeypair::generate(), PairingKeypair::generate());
    let (a_pub, b_pub) = (a.public_key(), b.public_key());
    let a = a.finish(true, &code, &b_pub).unwrap();
    let b = b
        .finish(
            false,
            &PairingCode::parse(&code.to_string_js()).unwrap(),
            &a_pub,
        )
        .unwrap();
    assert_eq!(a.sas(), b.sas());
    assert_eq!(a.open(&b.seal(&ak.to_bytes())).unwrap(), ak.to_bytes());

    // Each side's details travel under the code's secret before any keys are
    // exchanged, bound to the side that sealed them.
    let typed = PairingCode::parse(&code.to_string_js()).unwrap();
    let info = code.seal_device_info(true, b"device");
    assert_eq!(typed.open_device_info(true, &info).unwrap(), b"device");
    assert!(typed.open_device_info(false, &info).is_err());
    assert_eq!(typed.join_token(), code.join_token());
}

#[wasm_bindgen_test]
fn file_chunks_in_wasm() {
    let key = FileKey::generate();
    let ct = key.seal_chunk("blob", 0, true, b"file");
    let restored = FileKey::from_bytes(&key.to_bytes()).unwrap();
    assert_eq!(restored.open_chunk("blob", 0, true, &ct).unwrap(), b"file");
    assert!(restored.open_chunk("blob", 0, false, &ct).is_err());
    assert!(restored.open_chunk("blob", 1, true, &ct).is_err());
    assert_eq!(ubs_wasm::file_chunk_len(), 1024 * 1024);
}
