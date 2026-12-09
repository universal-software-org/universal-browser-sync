//! Rust client for the `/v1` API.
//!
//! [`Client`] is a thin typed wrapper over HTTP. [`Session`] adds the
//! end-to-end encryption on top: it signs up or logs in, holds the unlocked
//! account key, and encrypts and decrypts records.

use ubs_proto::*;

mod client;
mod error;
mod pairing;
mod session;

pub use client::*;
pub use error::*;
pub use pairing::*;
pub use session::*;

pub(crate) fn now_ms() -> Timestamp {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after 1970")
        .as_millis() as Timestamp
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reqwest::StatusCode;

    use super::*;

    fn api(status: StatusCode) -> ClientError {
        ClientError::Api {
            status,
            error: String::new(),
            message: String::new(),
            cell: None,
        }
    }

    #[tokio::test]
    async fn chunks_are_tried_again_only_while_failing_for_now() {
        let delays = [Duration::ZERO; 2];
        let tries = std::cell::Cell::new(0);
        let failing = |status| {
            let tries = &tries;
            move |again: bool| {
                assert_eq!(again, tries.get() > 0);
                tries.set(tries.get() + 1);
                async move { Err::<(), _>(api(status)) }
            }
        };
        for (status, expected) in [
            (StatusCode::BAD_GATEWAY, 3),
            (StatusCode::TOO_MANY_REQUESTS, 3),
            (StatusCode::PAYLOAD_TOO_LARGE, 1),
        ] {
            tries.set(0);
            assert!(retry_chunk(&delays, failing(status)).await.is_err());
            assert_eq!(tries.get(), expected, "{status}");
        }

        tries.set(0);
        let healed = retry_chunk(&delays, |_| {
            tries.set(tries.get() + 1);
            let n = tries.get();
            async move {
                if n < 3 {
                    Err(api(StatusCode::SERVICE_UNAVAILABLE))
                } else {
                    Ok(n)
                }
            }
        });
        assert_eq!(healed.await.unwrap(), 3);
    }

    #[test]
    fn reads_a_receipt_as_the_extension_writes_it() {
        let json = r#"{"kind":"receipt","id":"r1","ref":"c1","status":"saved","senderDeviceId":"d","senderName":"Phone","sent":1}"#;
        let DeviceCommand::Receipt(receipt) = serde_json::from_str(json).unwrap() else {
            panic!("not a receipt");
        };
        assert_eq!(
            (receipt.reference.as_str(), receipt.status.as_str()),
            ("c1", "saved")
        );
    }

    /// reqwest's TLS offers the hybrid post-quantum key exchange first, so a server that supports it never settles on plain X25519
    /// (the `prefer-post-quantum` feature on `rustls` in Cargo.toml).
    #[test]
    fn tls_prefers_post_quantum_key_exchange() {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        assert_eq!(provider.kx_groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
    }
}
