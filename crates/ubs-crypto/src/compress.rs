//! Raw DEFLATE with a preset dictionary: most of a short message is field names, and in an address
//! the parts that all addresses share.

use miniz_oxide::deflate::core::{
    CompressorOxide, TDEFLFlush, TDEFLStatus, compress as deflate,
    create_comp_flags_from_zip_params,
};
use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress as inflate};
use zeroize::Zeroizing;

/// For the JSON inside padded envelopes ([`crate::aead`]). Part of the format: changing it makes stored
/// records unreadable. The likeliest text comes last, as nearer references are shorter.
pub(crate) const RECORDS: &[u8] = br##"facebook.com/instagram.com/linkedin.com/in/twitter.com/x.com/status/reddit.com/r/comments/stackoverflow.com/questions/medium.com/github.com/issues/pull/blob/main/en.wikipedia.org/wiki/mail.google.com/mail/u/0/#inbox/docs.google.com/document/d/edit?tab=t.0www.google.com/search?q=&source=hp&client=firefox-b-dwww.youtube.com/watch?v=www.amazon.com/dp/news/article/index.html?utm_source=&utm_medium=&utm_campaign=.co.uk/.org/.net/.de/.io/.dev/ - Wikipedia - Stack Overflow - Google Search - Google Docs - YouTube | GitHub{"kind":"receipt","id":"","ref":"","status":"opened","senderDeviceId":"","senderName":"Chrome on Windows","sent":179{"kind":"openTab","id":"","url":"https://www.","title":"","senderDeviceId":"","senderName":"Firefox on Linux","sent":179{"type":"folder","parentId":"unfiled","title":"","children":["{"type":"bookmark","parentId":"toolbar","title":"","url":"https://www.{"url":"https://www.","title":"","visits":[179{"deviceId":"","deviceName":"","browser":"firefox","updated":179{"base":"","updated":179,"windows":[[[0,1],{"url":"http://","title":"","pinned":true}],"favIconUrl":"https://www./static/images/icons/apple-touch-icon.png","favIconUrl":"https:///favicon-32x32.png","favIconUrl":"https:///favicon.ico"},{"url":"https://www..com/","title":"The ","pinned":false,"favIconUrl":"https://"##;

/// Raw DEFLATE, however hard to find a match (level 9), without a zlib header.
fn compressor() -> Box<CompressorOxide> {
    Box::new(CompressorOxide::new(create_comp_flags_from_zip_params(
        9, -15, 0,
    )))
}

/// `data` compressed, if that takes less than `limit` bytes.
///
/// `dictionary` is what both sides know before the first byte, at most 32 KiB of it.
pub fn compress(dictionary: &[u8], data: &[u8], limit: usize) -> Option<Zeroizing<Vec<u8>>> {
    let mut state = compressor();
    // Compressing the dictionary first puts it in the window; what that wrote is thrown away. The
    // flush ends on a whole byte, so what follows can stand alone for whoever has the same window.
    let mut skipped = vec![0; 2 * dictionary.len() + 64];
    let (status, read, _) = deflate(&mut state, dictionary, &mut skipped, TDEFLFlush::Sync);
    debug_assert!(status == TDEFLStatus::Okay && read == dictionary.len());

    let mut out = Zeroizing::new(vec![0; limit]);
    let (status, _, written) = deflate(&mut state, data, &mut out, TDEFLFlush::Finish);
    if status != TDEFLStatus::Done || written >= limit {
        return None;
    }
    out.truncate(written);
    Some(out)
}

/// The `len` bytes that [`compress`] was given, and how much of `packed` it took to say so.
pub fn decompress(dictionary: &[u8], packed: &[u8], len: usize) -> Option<(Vec<u8>, usize)> {
    // No DEFLATE stream says more than this: don't make room for a length that can't be true.
    if len > packed.len().saturating_mul(1032) {
        return None;
    }
    let mut out = Zeroizing::new(vec![0; dictionary.len() + len]);
    out[..dictionary.len()].copy_from_slice(dictionary);
    let mut state = Box::new(DecompressorOxide::new());
    let (status, read, written) = inflate(
        &mut state,
        packed,
        &mut out,
        dictionary.len(),
        TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
    );
    (status == TINFLStatus::Done && written == len)
        .then(|| (out[dictionary.len()..].to_vec(), read))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const TAB: &str = r#"{"url":"https://www.example.com/news","title":"The news","pinned":false}"#;

    /// Written when the format was decided. If this fails, stored records have become unreadable.
    #[test]
    fn the_format_stays_as_it_is() {
        let packed = data_encoding::HEXLOWER
            .decode(b"6dd4a10d00000c02c169bb434d772f2418081671ee69dc2c0ad56130f09035997e0f")
            .unwrap();
        let (data, read) = decompress(RECORDS, &packed, TAB.len()).unwrap();
        assert_eq!(data, TAB.as_bytes());
        assert_eq!(read, packed.len());
    }

    #[test]
    fn a_wrong_length_is_refused() {
        let packed = compress(RECORDS, TAB.as_bytes(), 1000).unwrap();
        for len in [0, TAB.len() - 1, TAB.len() + 1, usize::MAX] {
            assert!(decompress(RECORDS, &packed, len).is_none(), "{len}");
        }
    }

    proptest! {
        #[test]
        fn noise_is_refused_or_read_but_never_panics(
            noise in proptest::collection::vec(any::<u8>(), 0..600),
            len in 0usize..5000,
        ) {
            if let Some((data, read)) = decompress(RECORDS, &noise, len) {
                prop_assert_eq!(data.len(), len);
                prop_assert!(read <= noise.len());
            }
        }
    }
}
