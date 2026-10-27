//! Runs under `wasm-pack test --node`: proves the WASM build derives the same
//! values as native (vectors pinned in `ubs-crypto/tests/crypto.rs`).

use ubs_wasm::{AccountKey, FileKey, LoginKeys, PairingCode, PairingKeypair, RecoveryKey};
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
        "argon2id",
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
