//! How the binary messages of a push channel look on the wire: CBOR, packed if that is shorter. Most
//! of a message is field names and paths, or already encrypted.

use std::borrow::Cow;

use ubs_crypto::compress::{compress, decompress};

/// Messages as they usually are, without what changes from one to the next. The likeliest come last,
/// as nearer references are shorter. Both ends must have the same.
const MESSAGES: &[u8] = b"\
    \xa8dtypedauthetokenx.c7.ikeepalivefserverhrequests\xf5fclientoextension/0.lkeepalive_ms\x1a\x00\
    \x02\xbf\x20eknownpewatch\x82ghistoryibookmarks\
    \xa5dtypegcommandbidamsender_deviceagcreated\x1b\x00\x00\x01\xa2gpayloadY\x01)\xa3bid\x09fmeth\
    odcGETdpathq/v1/state?known=\xa3bid\x09fmethodfDELETEdpathn/v1/commands/\xa4bid\x09fmethoddPOS\
    Tdpathv/v1/devices//commandsdbodyY\x015\xa1gpayloadY\x01)\xa2dtypeereadyestate\xa6kcollections\
    \x83\xa2dnameibookmarksmlast_modified\x1b\x00\x00\x01\xa2\xa2dnameghistorymlast_modified\x1b\
    \x00\x00\x01\xa2\xa2dnamedtabsmlast_modified\x1b\x00\x00\x01\xa2hidentity\xa2gaccount\xa4elogi\
    nadsaltackdf\xa4calghargon2idfm_cost\x1a\x00\x01\x00\x00ft_cost\x03fp_cost\x01jwrapped_akagdev\
    ices\x82\xa4bidadmetaailast_seen\x1b\x00\x00\x01\xa2gcurrent\xf5\xa4bidadmetaailast_seen\x1b\
    \x00\x00\x01\xa2gcurrent\xf4lidentity_tagaeepochahcommands\x80eusage\xa5jused_bytes\x1a\x00\
    \x01\x00\x00kquota_bytes\x1a@\x00\x00\x00rdenied_collections\x80nretention_days\x18Znmax_file_\
    bytes\x1a\x80\x00\x00\x00\xa4dtypegrecordsjcollectionibookmarksesince\x1b\x00\x00\x01\xa2dpage\
    \xa6grecords\x80mlast_modified\x1b\x00\x00\x01\xa2wtombstones_purged_until\x00eepochanrestored\
    _until\x00dnext\xf6\xa4dtypeereplybid\x09fstatus\x18\xccdbody@\xa4dtypegrecordsjcollectionghis\
    toryesince\x1b\x00\x00\x01\xa2dpage\xa6grecords\x82\xa5bidahmodified\x1b\x00\x00\x01\xa2fschem\
    a\x01gdeleted\xf4gpayloadY\x01)\xa5bidahmodified\x1b\x00\x00\x01\xa2fschema\x01gdeleted\xf4gpa\
    yloadY\x01)mlast_modified\x1b\x00\x00\x01\xa2wtombstones_purged_until\x00eepochanrestored_unti\
    l\x00dnext\xf6\xa4dtypeereplybid\x09fstatus\x18\xc8dbodyX'\x82\xa1hmodified\x1b\x00\x00\x01\
    \xa2\xa1hmodified\x1b\x00\x00\x01\xa2\xa4dtypeereplybid\x09fstatus\x18\xc8dbodyS\xa1hmodified\
    \x1b\x00\x00\x01\xa2\xa5bid\x09fmethoddPOSTdpathw/v1/collections/historyesince\x1b\x00\x00\x01\
    \xa2dbodyX/\x81\xa5bidafschema\x01gdeleted\xf5gpayload@httl_secs\x1a\x00v\xa7\x00\xa4bid\x09fm\
    ethoddPOSTdpatht/v1/collections/tabsdbodyY\x01Z\x81\xa5bidafschema\x01gdeleted\xf4gpayloadY\
    \x01)httl_secs\x1a\x00\x1b\xaf\x80\xa4bid\x09fmethoddPOSTdpatho/v1/collectionsdbodyY\x02\xf9\
    \x82\xa2jcollectiondtabsgrecords\x81\xa5bidafschema\x01gdeleted\xf4gpayloadY\x01)httl_secs\x1a\
    \x00\x1b\xaf\x80\xa3jcollectionghistorygrecords\x81\xa5bidafschema\x01gdeleted\xf4gpayloadY\
    \x01)httl_secs\x1a\x00v\xa7\x00esince\x1b\x00\x00\x01\xa2";

/// Before a payload of 256 to 65,535 bytes, whose length is in the next two. It is encrypted, so it
/// doesn't shrink, and among names it would even grow.
const PAYLOAD: &[u8] = b"gpayloadY";

/// A packed message starts with the length of what was packed, in this many bytes.
const LEN: usize = 3;
/// The first byte of a CBOR map, as every message is: above that of any length we send.
const MAP: u8 = 0xa0;

/// Where the first payload in `bytes` would start, and its length.
fn next_payload(bytes: &[u8]) -> Option<(usize, usize)> {
    let start = bytes.windows(PAYLOAD.len()).position(|w| w == PAYLOAD)? + PAYLOAD.len();
    let len = bytes[start..].first_chunk::<2>()?;
    Some((start + 2, u16::from_be_bytes(*len).into()))
}

/// The frame that carries `message`: `[length of names][packed names][payloads]`, where the names are
/// the message without its payloads; or the message itself if that isn't longer.
pub fn pack(message: Vec<u8>) -> Vec<u8> {
    debug_assert!(message.first().is_some_and(|b| *b >= MAP));
    let (mut names, mut payloads) = (Vec::new(), Vec::new());
    let mut rest = &message[..];
    while let Some((start, len)) = next_payload(rest) {
        let Some(payload) = rest[start..].get(..len) else {
            // Only looked like one: nothing could tell where it goes back.
            return message;
        };
        names.extend_from_slice(&rest[..start]);
        payloads.extend_from_slice(payload);
        rest = &rest[start + len..];
    }
    names.extend_from_slice(rest);

    let len = u32::try_from(names.len()).unwrap_or(u32::MAX).to_be_bytes();
    if len[0] != 0 || len[1] >= MAP {
        return message;
    }
    match compress(MESSAGES, &names, names.len().saturating_sub(LEN)) {
        Some(packed) => [&len[1..], &packed, &payloads].concat(),
        None => message,
    }
}

/// The message in `frame`, unless it isn't one or is over `max` bytes long.
pub fn unpack(frame: &[u8], max: usize) -> Option<Cow<'_, [u8]>> {
    if *frame.first()? >= MAP {
        return (frame.len() <= max).then_some(Cow::Borrowed(frame));
    }
    let (len, packed) = frame.split_first_chunk::<LEN>()?;
    let len = u32::from_be_bytes([0, len[0], len[1], len[2]]) as usize;
    if len > max {
        return None;
    }
    let (names, read) = decompress(MESSAGES, packed, len)?;
    let mut payloads = &packed[read..];
    if names.len() + payloads.len() > max {
        return None;
    }
    let mut message = Vec::with_capacity(names.len() + payloads.len());
    let mut rest = &names[..];
    while let Some((start, len)) = next_payload(rest) {
        message.extend_from_slice(&rest[..start]);
        message.extend_from_slice(payloads.split_off(..len)?);
        rest = &rest[start..];
    }
    message.extend_from_slice(rest);
    payloads.is_empty().then_some(Cow::Owned(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// A record as it comes and goes, with a payload of `len` bytes that don't compress.
    fn record(len: u16) -> Vec<u8> {
        let mut payload: Vec<u8> =
            std::iter::repeat_with(|| *ubs_crypto::AccountKey::generate().as_bytes())
                .take(usize::from(len) / 32 + 1)
                .flatten()
                .collect();
        payload.truncate(len.into());
        let names = b"\xa5bidvq0Jv5cSx8ZkT1mWb7RyL2dfschema\x01gdeleted\xf4gpayloadY";
        [
            &names[..],
            &len.to_be_bytes(),
            &payload,
            b"httl_secs\x1a\x00v\xa7\x00",
        ]
        .concat()
    }

    #[test]
    fn a_record_costs_little_more_than_its_payload() {
        for (len, most) in [(297, 55), (553, 55), (0, 55)] {
            let message = record(len);
            let frame = pack(message.clone());
            assert!(
                frame.len() < usize::from(len) + most,
                "{len}: {}",
                frame.len()
            );
            assert_eq!(unpack(&frame, message.len()).unwrap(), message);
            assert!(
                unpack(&frame, message.len() - 1).is_none(),
                "over the limit"
            );
        }
        let many = record(297).repeat(100);
        let frame = pack(many.clone());
        assert!(frame.len() < 100 * (297 + 25), "{}", frame.len());
        assert_eq!(unpack(&frame, many.len()).unwrap(), many);
    }

    #[test]
    fn what_only_looks_like_a_payload_comes_back_too() {
        for end in [
            &b"gpayloadY"[..],
            b"gpayloadY\x01",
            b"gpayloadY\x01\x29",
            b"gpayloadY\x00\x09gpayloadY",
        ] {
            let message = [&record(300), end].concat();
            assert_eq!(unpack(&pack(message.clone()), 1000).unwrap(), message);
        }
    }

    fn map(rest: &[u8]) -> Vec<u8> {
        [&[MAP], rest].concat()
    }

    #[test]
    fn a_message_of_names_shrinks_to_little() {
        let reply = b"\xa4dtypeereplybid\x05fstatus\x18\xc8dbodyS\xa1hmodified\x1b\x00\x00\x01\xa2\x11\x22\x33\x44";
        let frame = pack(reply.to_vec());
        assert!(frame.len() < 32, "{}", frame.len());
        assert_eq!(unpack(&frame, reply.len()).unwrap(), &reply[..]);
        assert!(unpack(&frame, reply.len() - 1).is_none(), "over the limit");
        assert!(
            unpack(&[&frame[..], b"!"].concat(), 1000).is_none(),
            "something after it"
        );
        assert!(
            unpack(&frame[..frame.len() - 1], 1000).is_none(),
            "cut short"
        );
    }

    proptest! {
        #[test]
        fn every_message_comes_back(
            parts in proptest::collection::vec(prop_oneof![
                proptest::collection::vec(any::<u8>(), 0..400),
                Just(b"gpayloadY".to_vec()),
                (0u16..700).prop_map(record),
                (0u8..2, any::<u8>()).prop_map(|(high, low)| [PAYLOAD, &[high, low]].concat()),
            ], 0..8),
        ) {
            let message = map(&parts.concat());
            let frame = pack(message.clone());
            prop_assert!(frame.len() <= message.len());
            prop_assert_eq!(unpack(&frame, message.len()).unwrap(), message);
        }

        #[test]
        fn noise_is_refused_or_read_within_the_limit(noise in proptest::collection::vec(any::<u8>(), 0..600)) {
            if let Some(message) = unpack(&noise, 5000) {
                prop_assert!(message.len() <= 5000);
            }
        }
    }
}
