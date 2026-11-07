//! Pairing a new device: the link, the offering side and the joining side.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use ubs_crypto::AccountKey;
use ubs_crypto::pairing::{PairingChannel, PairingCode, PairingKeypair, Role};

use crate::*;

/// What the code's QR shows: a link to the server's `/pair` help page, with the
/// code in the fragment so it never reaches a server.
pub fn pairing_link(server: &str, code: &PairingCode) -> String {
    format!("{}/pair#{code}", server.trim_end_matches('/'))
}

/// Splits a scanned link into its server and code; a bare code has no server. Same grammar as the extension's `parsePairingLink`
/// (`docs/protocol.md`): an `http(s)://` server, then `/pair#`, then a code. Anything else is taken as a bare code.
pub fn parse_pairing_link(input: &str) -> (Option<&str>, &str) {
    let input = input.trim();
    match input.split_once("/pair#") {
        Some((server, code))
            if !code.is_empty()
                && (server.starts_with("http://") || server.starts_with("https://")) =>
        {
            (Some(server), code)
        }
        _ => (None, input),
    }
}

/// The signed-in device's side of a pairing it offered.
pub struct OfferedPairing<'a> {
    pub(crate) session: &'a Session,
    pub(crate) keypair: Option<PairingKeypair>,
    /// What the joining device committed to, as first seen; its key must match.
    pub(crate) committed: Option<Vec<u8>>,
    pub(crate) answered: bool,
    pub(crate) channel: Option<PairingChannel>,
    pub code: PairingCode,
    /// When the server drops the offer (ms since the epoch).
    pub expires: Timestamp,
    /// What the joining device says it is called, once one has joined and if it could be read.
    pub new_device: Option<DeviceMeta>,
}

impl OfferedPairing<'_> {
    pub fn link(&self) -> String {
        pairing_link(self.session.client.base(), &self.code)
    }

    /// Whether a device has joined and both devices hold each other's keys. Call it until it
    /// says so: it answers the joiner's commitment with this device's key, then waits for the
    /// joiner's key, which must be the one committed to. Fails with 404 once the offer expires.
    pub async fn poll(&mut self) -> Result<bool> {
        if self.channel.is_some() {
            return Ok(true);
        }
        let status = self
            .session
            .client
            .pairing_status(self.code.channel_id())
            .await?;
        let Some(hash) = status.new_public_key_hash else {
            return Ok(false);
        };
        // Our key goes out only once the joiner's is fixed, and the joiner's must stay the one
        // first seen: otherwise a relay could pick each after seeing the other.
        if self.committed.get_or_insert_with(|| hash.clone()) != &hash {
            return Err(ClientError::Protocol("pairing commitment changed"));
        }
        if !self.answered {
            let keypair = self
                .keypair
                .as_ref()
                .ok_or(ClientError::Protocol("pairing already finished"))?;
            self.session
                .client
                .pairing_respond(self.code.channel_id(), keypair.public_bytes().to_vec())
                .await?;
            self.answered = true;
        }
        let Some(peer) = status.new_public_key else {
            return Ok(false);
        };
        if Sha256::digest(&peer).as_slice() != hash.as_slice() {
            return Err(ClientError::Protocol(
                "pairing key does not match its commitment",
            ));
        }
        let peer: [u8; 32] = peer
            .as_slice()
            .try_into()
            .map_err(|_| ClientError::Protocol("bad public key"))?;
        let keypair = self
            .keypair
            .take()
            .ok_or(ClientError::Protocol("pairing already finished"))?;
        self.channel = Some(keypair.finish(Role::ExistingDevice, &self.code, &peer)?);
        // Sealed under the code's secret; unreadable means unnamed.
        self.new_device = status
            .new_meta
            .and_then(|sealed| self.code.open_device_info(Role::NewDevice, &sealed).ok())
            .and_then(|json| serde_json::from_slice(&json).ok());
        Ok(true)
    }

    /// Whether `typed` is the number the joined device shows (spaces ignored).
    pub fn check_sas(&self, typed: &str) -> bool {
        let typed: String = typed.chars().filter(|c| !c.is_whitespace()).collect();
        self.channel.as_ref().is_some_and(|c| c.sas() == typed)
    }

    /// Sends the account key, sealed to the joined device. Check its number first.
    pub async fn approve(self) -> Result<()> {
        let channel = self
            .channel
            .as_ref()
            .ok_or(ClientError::Protocol("no device has joined"))?;
        let sealed = channel.seal(self.session.account_key.as_bytes());
        self.session
            .client
            .pairing_complete(self.code.channel_id(), sealed)
            .await
    }

    pub async fn cancel(self) -> Result<()> {
        self.session
            .client
            .pairing_cancel(self.code.channel_id())
            .await
    }
}

/// The new device's side of a pairing, after joining an offer.
pub struct JoinedPairing {
    pub(crate) client: Client,
    /// Held until the offering device's key arrives; then it is revealed and used up.
    pub(crate) keypair: Option<PairingKeypair>,
    pub(crate) channel: Option<PairingChannel>,
    pub(crate) code: PairingCode,
    /// The token this device made for itself; the server only ever sees its hash.
    pub(crate) token: String,
    pub(crate) device: DeviceMeta,
    /// The account and device that offered, as they describe themselves.
    pub offer: PairingOfferMeta,
}

impl JoinedPairing {
    /// Joins the offer behind `code` (the text code, or the link without its server).
    pub async fn join(client: Client, code: &str, device: DeviceMeta) -> Result<JoinedPairing> {
        let code = PairingCode::parse(code)?;
        // The device lives in the cell that opened the channel; its token says so.
        let cell = ubs_proto::cell::channel_cell(code.channel_id())
            .ok_or(ClientError::Protocol("pairing code names no cell"))?;
        let keypair = PairingKeypair::generate();
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).expect("system random number generator");
        let secret = URL_SAFE_NO_PAD.encode(raw);
        let token = ubs_proto::cell::token(&cell, &secret);
        let joined = client
            .pairing_join(
                code.channel_id(),
                &code.join_token(),
                &PairingJoin {
                    public_key_hash: Sha256::digest(keypair.public_bytes()).to_vec(),
                    token_hash: Sha256::digest(secret.as_bytes()).to_vec(),
                    meta: code.seal_device_info(
                        Role::NewDevice,
                        &serde_json::to_vec(&device).expect("DeviceMeta serializes"),
                    ),
                },
            )
            .await?;
        // A server without the code can't write this, so it also proves the offer is genuine.
        let offer = code
            .open_device_info(Role::ExistingDevice, &joined.existing_meta)
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .ok_or(ClientError::Protocol("unreadable pairing offer"))?;
        Ok(JoinedPairing {
            client,
            keypair: Some(keypair),
            channel: None,
            code,
            token,
            device,
            offer,
        })
    }

    /// The device token this joiner made, for tests that speak the protocol by hand.
    #[doc(hidden)]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The number to enter on the offering device, once [`poll`](Self::poll) has exchanged keys.
    pub fn sas(&self) -> Option<&str> {
        self.channel.as_ref().map(PairingChannel::sas)
    }

    /// The session once the offering device approves; `None` until then. The first calls
    /// exchange keys: the offering device's arrives only after it has seen this device's
    /// commitment, and this device reveals its own only after that. Fails with 404 if the
    /// offering device cancelled or the offer expired.
    pub async fn poll(&mut self) -> Result<Option<(Session, AccountKeys)>> {
        let result = self
            .client
            .pairing_result(self.code.channel_id(), &self.token)
            .await?;
        if self.channel.is_none() {
            let Some(peer) = result.existing_public_key else {
                return Ok(None);
            };
            let peer: [u8; 32] = peer
                .as_slice()
                .try_into()
                .map_err(|_| ClientError::Protocol("bad public key"))?;
            // Taken only after the reveal succeeds, so a failed call can be retried.
            let keypair = self
                .keypair
                .as_ref()
                .ok_or(ClientError::Protocol("pairing already finished"))?;
            self.client
                .pairing_reveal(
                    self.code.channel_id(),
                    &self.token,
                    keypair.public_bytes().to_vec(),
                )
                .await?;
            let keypair = self.keypair.take().expect("checked above");
            self.channel = Some(keypair.finish(Role::NewDevice, &self.code, &peer)?);
        }
        let channel = self.channel.as_ref().expect("set above");
        let (Some(sealed), Some(session), Some(keys)) =
            (result.sealed, result.session, result.keys)
        else {
            return Ok(None);
        };
        let account_key = AccountKey::from_slice(&channel.open(&sealed)?)?;
        let session = Session {
            client: self.client.clone().with_token(&self.token),
            login: self.offer.login.clone(),
            device_id: session.device_id,
            device_token: self.token.clone(),
            account_key,
        };
        session
            .set_device_meta(&session.device_id, &self.device)
            .await?;
        Ok(Some((session, keys)))
    }
}

#[cfg(test)]
mod link_tests {
    use super::*;

    #[test]
    fn links_need_an_http_server_and_a_code() {
        assert_eq!(
            parse_pairing_link(" https://sync.example.com/pair#AB.CD "),
            (Some("https://sync.example.com"), "AB.CD")
        );
        assert_eq!(
            parse_pairing_link("http://h:8080/base/pair#X"),
            (Some("http://h:8080/base"), "X")
        );
        // Not links: taken whole as a code, as the extension refuses them.
        assert_eq!(parse_pairing_link("AB.CD"), (None, "AB.CD"));
        assert_eq!(
            parse_pairing_link("ftp://h/pair#X"),
            (None, "ftp://h/pair#X")
        );
        assert_eq!(
            parse_pairing_link("https://h/pair#"),
            (None, "https://h/pair#")
        );
    }
}
