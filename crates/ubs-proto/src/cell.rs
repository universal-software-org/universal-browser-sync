//! Cells: servers that each hold some of the accounts, behind a router that
//! sends every request to the right one. A single server is cell `c1`.
//!
//! Requests say which cell they belong to without the router looking anything
//! up. A device token is `<cell>.<secret>`, and a pairing channel ID starts with
//! the cell's number in two base32 characters. Neither is trusted: a server
//! hashes only a token's secret, so a request sent to the wrong cell finds no
//! device there.

/// The cell a server is unless told otherwise.
pub const DEFAULT: &str = "c1";

/// Cells are `c1` to `c1023`, the most that two base32 characters can number.
pub const MAX: u16 = 1023;

const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// The number of a cell named `c<n>`, with no leading zeros, if it is one.
pub fn number(cell: &str) -> Option<u16> {
    let digits = cell.strip_prefix('c')?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| (1..=MAX).contains(n))
}

pub fn is_valid(cell: &str) -> bool {
    number(cell).is_some()
}

/// A device token: the cell, a dot, and the secret.
pub fn token(cell: &str, secret: &str) -> String {
    format!("{cell}.{secret}")
}

/// Splits a device token into its cell and secret. `None` if it has no cell.
pub fn split_token(token: &str) -> Option<(&str, &str)> {
    let (cell, secret) = token.split_once('.')?;
    (is_valid(cell) && !secret.is_empty()).then_some((cell, secret))
}

/// The two characters that start a pairing channel ID made by `cell`.
pub fn channel_prefix(cell: &str) -> Option<String> {
    let n = usize::from(number(cell)?);
    Some(
        [BASE32[n >> 5] as char, BASE32[n & 31] as char]
            .iter()
            .collect(),
    )
}

/// The cell that made a pairing channel ID.
pub fn channel_cell(channel_id: &str) -> Option<String> {
    let digit = |b: u8| BASE32.iter().position(|&c| c == b);
    let bytes = channel_id.as_bytes();
    if bytes.len() < 3 {
        return None;
    }
    let n = digit(bytes[0])? << 5 | digit(bytes[1])?;
    (n >= 1).then(|| format!("c{n}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_are_c1_to_c1023() {
        assert_eq!(number("c1"), Some(1));
        assert_eq!(number("c1023"), Some(1023));
        for bad in [
            "", "c", "c0", "c01", "c1024", "C1", "d1", "c1a", "c-1", "c+1",
        ] {
            assert_eq!(number(bad), None, "{bad}");
        }
    }

    #[test]
    fn tokens_split_at_the_first_dot() {
        assert_eq!(split_token("c7.abc"), Some(("c7", "abc")));
        assert_eq!(split_token(&token("c12", "x.y")), Some(("c12", "x.y")));
        assert_eq!(split_token("abc"), None);
        assert_eq!(split_token("c7."), None);
        assert_eq!(split_token("c0.abc"), None);
    }

    #[test]
    fn channel_prefixes_round_trip() {
        assert_eq!(channel_prefix("c1").as_deref(), Some("AB"));
        for n in [1, 2, 31, 32, 33, 500, MAX] {
            let cell = format!("c{n}");
            let id = format!("{}K7Q2MXF4PZ9RTB3D", channel_prefix(&cell).unwrap());
            assert_eq!(channel_cell(&id), Some(cell));
        }
        assert_eq!(channel_prefix("nope"), None);
        assert_eq!(channel_cell("AAK7Q2"), None);
        assert_eq!(channel_cell("ab"), None);
        assert_eq!(channel_cell("a!K7Q2"), None);
    }

    /// The cases `extension/src/lib/cell.ts` runs too (`docs/cell-vectors.json`).
    #[test]
    fn shared_vectors() {
        let v: serde_json::Value =
            serde_json::from_str(include_str!("../../../docs/cell-vectors.json")).unwrap();
        for cell in v["valid_cells"].as_array().unwrap() {
            assert!(is_valid(cell.as_str().unwrap()), "{cell}");
        }
        for cell in v["invalid_cells"].as_array().unwrap() {
            assert!(!is_valid(cell.as_str().unwrap()), "{cell}");
        }
        for t in v["tokens"].as_array().unwrap() {
            let want = t["cell"].as_str().zip(t["secret"].as_str());
            assert_eq!(split_token(t["token"].as_str().unwrap()), want, "{t}");
        }
        for c in v["channels"].as_array().unwrap() {
            let want = c["cell"].as_str().map(str::to_owned);
            assert_eq!(channel_cell(c["id"].as_str().unwrap()), want, "{c}");
        }
    }

    /// `extension/src/lib/cell.generated.ts` is these constants. `UBS_UPDATE_GENERATED=1` rewrites it.
    #[test]
    fn the_extensions_constants_are_generated_from_these() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../extension/src/lib/cell.generated.ts"
        );
        let alphabet = std::str::from_utf8(BASE32).unwrap();
        let want = format!(
            "// Generated from crates/ubs-proto/src/cell.rs by `cargo test -p ubs-proto` (UBS_UPDATE_GENERATED=1 rewrites it). Do not edit.\n\n\
             /** The highest cell number: two base32 characters. */\n\
             export const CELL_MAX = {MAX};\n\n\
             /** The base32 alphabet of a pairing channel's cell prefix. */\n\
             export const CELL_BASE32 = '{alphabet}';\n"
        );
        if std::env::var_os("UBS_UPDATE_GENERATED").is_some() {
            std::fs::write(path, &want).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            want,
            "run with UBS_UPDATE_GENERATED=1"
        );
    }
}
