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
    let mut streams = Unpacker::new(dictionary, packed, len)?;
    let (data, read) = streams.next(packed, len)?;
    (data.len() == len).then(|| (data.to_vec(), read))
}

/// Reads streams that all start from the same dictionary.
struct Unpacker {
    state: Box<DecompressorOxide>,
    /// The dictionary, then room for a stream's data.
    window: Zeroizing<Vec<u8>>,
    dictionary: usize,
}

impl Unpacker {
    fn new(dictionary: &[u8], packed: &[u8], len: usize) -> Option<Self> {
        // No DEFLATE stream says more than this: don't make room for a length that can't be true.
        if len > packed.len().saturating_mul(1032) {
            return None;
        }
        let mut window = Zeroizing::new(vec![0; dictionary.len() + len]);
        window[..dictionary.len()].copy_from_slice(dictionary);
        Some(Self {
            state: Box::new(DecompressorOxide::new()),
            window,
            dictionary: dictionary.len(),
        })
    }

    /// The data of the stream `packed` starts with, at most `limit` bytes, and the stream's length.
    fn next(&mut self, packed: &[u8], limit: usize) -> Option<(&[u8], usize)> {
        self.state.init();
        let (status, read, written) = inflate(
            &mut self.state,
            packed,
            &mut self.window[..self.dictionary + limit],
            self.dictionary,
            TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        );
        (status == TINFLStatus::Done).then(|| (&self.window[self.dictionary..][..written], read))
    }
}

/// More objects than this aren't worth the time it takes to compress each.
const MAX_OBJECTS: usize = 2000;

/// JSON, as a stream for each object in it: an object's text can't shorten another's, so the size
/// tells a site whose tab is in a list nothing about the tabs beside it (as in CRIME).
///
/// `None` unless that takes less than `limit` bytes.
pub(crate) fn compress_objects(json: &[u8], limit: usize) -> Option<Zeroizing<Vec<u8>>> {
    // Strings hold no bare quote, so none can hide where an object starts. One that ends in `{` looks
    // like a start as well, which only splits its own object.
    let mut starts: Vec<usize> = (1..json.len())
        .filter(|&i| json[i..].starts_with(b"{\""))
        .collect();
    if starts.len() >= MAX_OBJECTS {
        return None;
    }
    starts.push(json.len());
    let mut out = Zeroizing::new(Vec::with_capacity(limit));
    let mut from = 0;
    for to in starts {
        let room = limit.checked_sub(out.len())?;
        out.extend_from_slice(&compress(RECORDS, &json[from..to], room)?);
        from = to;
    }
    Some(out)
}

/// The `len` bytes that [`compress_objects`] was given, and how much of `packed` it took.
pub(crate) fn decompress_objects(packed: &[u8], len: usize) -> Option<(Vec<u8>, usize)> {
    let mut streams = Unpacker::new(RECORDS, packed, len)?;
    let mut out = Vec::with_capacity(len);
    let mut read = 0;
    while out.len() < len {
        let (data, took) = streams.next(&packed[read..], len - out.len())?;
        if data.is_empty() {
            return None;
        }
        out.extend_from_slice(data);
        read += took;
    }
    Some((out, read))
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

    fn list(tabs: &[&str]) -> Vec<u8> {
        let tabs: Vec<_> = tabs
            .iter()
            .map(|title| format!(r#"{{"url":"https://a.example/","title":{title:?}}}"#))
            .collect();
        format!(r#"{{"windows":[[{}]],"base":"x"}}"#, tabs.join(",")).into_bytes()
    }

    fn size(json: &[u8]) -> isize {
        let packed = compress_objects(json, 10_000).unwrap();
        let (data, read) = decompress_objects(&packed, json.len()).unwrap();
        assert_eq!((data.as_slice(), read), (json, packed.len()));
        packed.len() as isize
    }

    #[test]
    fn a_right_guess_about_another_tab_saves_nothing() {
        let secret = "Your verification code is 482913 - Example Bank";
        let gain = |guess| size(&list(&[guess, secret])) - size(&list(&[guess, "nothing"]));
        assert_eq!(
            gain(secret),
            gain("My pictures of a very long walk along the canal")
        );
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
        fn a_tab_adds_the_same_whatever_is_beside_it(
            // Also what looks like the start of an object, or its end.
            one in r#"([a-c]{0,8}|\{"|"\}|\\|,){0,12}"#, other in r#"([a-c]{0,8}|\{"|"\}|\\|,){0,12}"#,
            third in r#"([a-c]{0,8}|\{"|"\}|\\|,){0,12}"#, fourth in r#"([a-c]{0,8}|\{"|"\}|\\|,){0,12}"#,
        ) {
            prop_assert_eq!(
                size(&list(&[&one, &third])) - size(&list(&[&other, &third])),
                size(&list(&[&one, &fourth])) - size(&list(&[&other, &fourth])),
            );
        }

        #[test]
        fn noise_is_refused_or_read_but_never_panics(
            noise in proptest::collection::vec(any::<u8>(), 0..600),
            len in 0usize..5000,
        ) {
            if let Some((data, read)) = decompress(RECORDS, &noise, len) {
                prop_assert_eq!(data.len(), len);
                prop_assert!(read <= noise.len());
            }
            if let Some((data, read)) = decompress_objects(&noise, len) {
                prop_assert_eq!(data.len(), len);
                prop_assert!(read <= noise.len());
            }
        }
    }
}
