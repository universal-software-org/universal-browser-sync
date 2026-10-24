//! Runs under `wasm-pack test --node`: proves the WASM build derives the same
//! values as native (vectors pinned in `ubs-crypto/tests/crypto.rs`).

use ubs_wasm::{AccountKey, LoginKeys, PairingCode, PairingKeypair, RecoveryKey};
use wasm_bindgen_test::wasm_bindgen_test;

const AUTH_KEY_HEX: &str = "c420c48d662134a25e90873c3622c3245ec2f0f63ff6807a4677060f5a3292e1";
const HISTORY_RECORD_ID: &str = "hXSO3QCYOkpQR2CxIBfD67";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[wasm_bindgen_test]
fn known_answer_vectors_match_native() {
    let keys = LoginKeys::derive(
        "correct horse battery staple",
        b"0123456789abcdef",
        19 * 1024,
        2,
        1,
    )
    .unwrap();
    assert_eq!(hex(&keys.auth_key()), AUTH_KEY_HEX);
    let ak = AccountKey::from_bytes(&[0x42; 32]).unwrap();
    assert_eq!(
        ak.collection("history").record_id("https://example.com/"),
        HISTORY_RECORD_ID
    );
}

#[wasm_bindgen_test]
fn full_flow_in_wasm() {
    let keys = LoginKeys::derive("pw", &ubs_wasm::generate_salt(), 19 * 1024, 2, 1).unwrap();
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
fn envelopes_written_before_padding_still_open() {
    // Same version-1 vector as `records_written_by_older_clients_still_decrypt` in ubs-crypto.
    let hex_str = "0183c83504a1a3e90eebd8040d0b08758fbdcc1c7c60ac7e43bb5d6fd2fe105cd690b62145f3d7938e46e53bc54898997e50c4bf7765375b3a7bb5dbcd9f4c10e0fa";
    let v1: Vec<u8> = (0..hex_str.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex_str[i..i + 2], 16).unwrap())
        .collect();
    let ak = AccountKey::from_bytes(&[0x42; 32]).unwrap();
    assert_eq!(
        ak.collection("history").decrypt("rec-1", 1, &v1).unwrap(),
        b"v1 envelope compatibility"
    );
}
