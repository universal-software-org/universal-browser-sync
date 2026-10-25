//! Versioned XChaCha20-Poly1305 envelope: `[version: u8][nonce: 24][ciphertext + tag]`.
//!
//! Version 1 encrypts the plaintext as is, for fixed-size secrets (the account
//! key, wrapped or sent while pairing). Version 2, for everything else, first frames it as
//! `[len: u32 BE][data][zero padding]` and pads to a bucket size, so the length of
//! a stored ciphertext says less about the URL, title or name inside it. Each
//! opener accepts only its own version, and version 2 also authenticates its
//! version byte, so an envelope cannot be relabelled.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use zeroize::Zeroizing;

use crate::{Error, KEY_LEN, Result};

pub(crate) const ENVELOPE_V1: u8 = 1;
pub(crate) const ENVELOPE_V2: u8 = 2;
/// Padded plaintexts are a multiple of this up to `COARSE_FROM`, then of `COARSE_STEP`.
const FINE_STEP: usize = 256;
const COARSE_FROM: usize = 4096;
const COARSE_STEP: usize = 1024;
const LEN_PREFIX: usize = 4;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;

pub(crate) fn seal(key: &[u8; KEY_LEN], aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).expect("system random number generator");
    seal_with_nonce(key, &nonce, aad, plaintext)
}

pub(crate) fn seal_with_nonce(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Vec<u8> {
    let ct = XChaCha20Poly1305::new(key.into())
        .encrypt(
            &XNonce::from(*nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .expect("XChaCha20-Poly1305 encryption cannot fail for in-memory buffers");
    let mut out = Vec::with_capacity(1 + NONCE_LEN + ct.len());
    out.push(ENVELOPE_V1);
    out.extend_from_slice(nonce);
    out.extend_from_slice(&ct);
    out
}

/// Size of the framed, padded plaintext for `data_len` bytes of data.
pub(crate) fn padded_len(data_len: usize) -> usize {
    let framed = LEN_PREFIX + data_len;
    let step = if framed <= COARSE_FROM {
        FINE_STEP
    } else {
        COARSE_STEP
    };
    framed.div_ceil(step) * step
}

/// Like [`seal`], but writes a version-2 envelope with a padded plaintext.
pub(crate) fn seal_padded(key: &[u8; KEY_LEN], aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let mut framed = vec![0u8; padded_len(plaintext.len())];
    framed[..LEN_PREFIX].copy_from_slice(
        &u32::try_from(plaintext.len())
            .expect("records are far below 4 GiB")
            .to_be_bytes(),
    );
    framed[LEN_PREFIX..LEN_PREFIX + plaintext.len()].copy_from_slice(plaintext);

    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).expect("system random number generator");
    let ct = XChaCha20Poly1305::new(key.into())
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: &framed,
                aad: &v2_aad(aad),
            },
        )
        .expect("XChaCha20-Poly1305 encryption cannot fail for in-memory buffers");
    framed.fill(0);
    let mut out = Vec::with_capacity(1 + NONCE_LEN + ct.len());
    out.push(ENVELOPE_V2);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out
}

fn v2_aad(aad: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(aad.len() + 1);
    out.extend_from_slice(aad);
    out.push(ENVELOPE_V2);
    out
}

/// Opens a version-1 envelope.
pub(crate) fn open(key: &[u8; KEY_LEN], aad: &[u8], envelope: &[u8]) -> Result<Vec<u8>> {
    let (nonce, ct) = split(envelope, ENVELOPE_V1)?;
    XChaCha20Poly1305::new(key.into())
        .decrypt(nonce, Payload { msg: ct, aad })
        .map_err(|_| Error::Decrypt)
}

/// Opens a version-2 envelope, as written by [`seal_padded`].
pub(crate) fn open_padded(key: &[u8; KEY_LEN], aad: &[u8], envelope: &[u8]) -> Result<Vec<u8>> {
    let (nonce, ct) = split(envelope, ENVELOPE_V2)?;
    let framed = Zeroizing::new(
        XChaCha20Poly1305::new(key.into())
            .decrypt(
                nonce,
                Payload {
                    msg: ct,
                    aad: &v2_aad(aad),
                },
            )
            .map_err(|_| Error::Decrypt)?,
    );
    let len = framed
        .get(..LEN_PREFIX)
        .and_then(|p| p.try_into().ok())
        .map(u32::from_be_bytes)
        .ok_or(Error::MalformedEnvelope)? as usize;
    // The framing is authenticated, so a bad length means a buggy writer, not tampering.
    if len > framed.len() - LEN_PREFIX || framed.len() != padded_len(len) {
        return Err(Error::MalformedEnvelope);
    }
    Ok(framed[LEN_PREFIX..LEN_PREFIX + len].to_vec())
}

/// Splits an envelope of the `expected` version into its nonce and ciphertext.
fn split(envelope: &[u8], expected: u8) -> Result<(&XNonce, &[u8])> {
    let (&version, rest) = envelope.split_first().ok_or(Error::MalformedEnvelope)?;
    if version != expected {
        return Err(Error::UnsupportedVersion(version));
    }
    if rest.len() < NONCE_LEN + TAG_LEN {
        return Err(Error::MalformedEnvelope);
    }
    let (nonce, ct) = rest.split_at(NONCE_LEN);
    let nonce = <&XNonce>::try_from(nonce).map_err(|_| Error::MalformedEnvelope)?;
    Ok((nonce, ct))
}

/// Builds associated data as a domain label followed by length-prefixed fields,
/// so that no two distinct field lists can produce the same bytes.
pub(crate) fn aad(label: &str, fields: &[&[u8]]) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(label.len() + 1 + fields.iter().map(|f| 4 + f.len()).sum::<usize>());
    out.extend_from_slice(label.as_bytes());
    out.push(0);
    for field in fields {
        out.extend_from_slice(&(field.len() as u32).to_be_bytes());
        out.extend_from_slice(field);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; KEY_LEN] = [7; KEY_LEN];

    #[test]
    fn buckets_round_up_to_the_step() {
        // 4 bytes of length prefix count toward the bucket.
        assert_eq!(padded_len(0), 256);
        assert_eq!(padded_len(252), 256);
        assert_eq!(padded_len(253), 512);
        assert_eq!(padded_len(4092), 4096);
        assert_eq!(padded_len(4093), 5120);
        assert_eq!(padded_len(5116), 5120);
        assert_eq!(padded_len(5117), 6144);
    }

    #[test]
    fn padded_roundtrip_at_boundaries() {
        for n in [
            0usize, 1, 251, 252, 253, 255, 256, 4091, 4092, 4093, 4096, 4097, 100_000,
        ] {
            let data: Vec<u8> = (0..n).map(|i| i as u8).collect();
            let env = seal_padded(&KEY, b"aad", &data);
            assert_eq!(env[0], ENVELOPE_V2);
            assert_eq!(env.len(), 1 + NONCE_LEN + padded_len(n) + TAG_LEN, "n={n}");
            assert_eq!(open_padded(&KEY, b"aad", &env).unwrap(), data, "n={n}");
        }
    }

    #[test]
    fn same_bucket_gives_same_length() {
        let a = seal_padded(&KEY, b"aad", &[1; 20]);
        let b = seal_padded(&KEY, b"aad", &[2; 200]);
        assert_eq!(a.len(), b.len());
        assert!(seal_padded(&KEY, b"aad", &[3; 300]).len() > a.len());
    }

    #[test]
    fn each_opener_takes_only_its_version() {
        let v1 = seal(&KEY, b"aad", b"key");
        let v2 = seal_padded(&KEY, b"aad", b"record");
        assert_eq!(open(&KEY, b"aad", &v1).unwrap(), b"key");
        assert_eq!(open_padded(&KEY, b"aad", &v2).unwrap(), b"record");
        assert_eq!(
            open(&KEY, b"aad", &v2).unwrap_err(),
            Error::UnsupportedVersion(2)
        );
        assert_eq!(
            open_padded(&KEY, b"aad", &v1).unwrap_err(),
            Error::UnsupportedVersion(1)
        );

        // Relabelling either version as the other must fail authentication.
        let mut as_v2 = v1.clone();
        as_v2[0] = ENVELOPE_V2;
        assert_eq!(
            open_padded(&KEY, b"aad", &as_v2).unwrap_err(),
            Error::Decrypt
        );
        let mut as_v1 = v2.clone();
        as_v1[0] = ENVELOPE_V1;
        assert_eq!(open(&KEY, b"aad", &as_v1).unwrap_err(), Error::Decrypt);
    }

    #[test]
    fn padded_envelope_is_bound_to_its_aad() {
        let env = seal_padded(&KEY, b"aad", b"x");
        assert_eq!(
            open_padded(&KEY, b"other", &env).unwrap_err(),
            Error::Decrypt
        );
    }
}
