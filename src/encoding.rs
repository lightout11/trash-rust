//! Percent-encoding of file names, as used in `.trashinfo` files and the
//! `directorysizes` cache (RFC 2396, section 2).
//!
//! Names are handled as raw bytes, the way the file system stores them.

use std::fmt::Write;

fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
        )
}

/// Encodes a path, keeping `/` as is. Used for the `Path=` key.
pub fn encode_path(bytes: &[u8]) -> String {
    encode(bytes, true)
}

/// Encodes a single file name, escaping `/` too. Used for `directorysizes`.
pub fn encode_name(bytes: &[u8]) -> String {
    encode(bytes, false)
}

fn encode(bytes: &[u8], keep_slash: bool) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if is_unreserved(b) || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Decodes `%XX` escapes. Malformed escapes are kept literally, so that
/// names written by other, less strict implementations can still be read.
pub fn decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(hi << 4 | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_reserved_and_non_ascii_bytes() {
        assert_eq!(encode_path(b"/home/u/a b%c.txt"), "/home/u/a%20b%25c.txt");
        assert_eq!(encode_path("é".as_bytes()), "%C3%A9");
        assert_eq!(encode_path(b"\xff\n"), "%FF%0A");
        assert_eq!(encode_name(b"a/b"), "a%2Fb");
    }

    #[test]
    fn round_trips_arbitrary_bytes() {
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(decode(&encode_path(&all)), all);
        assert_eq!(decode(&encode_name(&all)), all);
    }

    #[test]
    fn decode_is_lenient() {
        assert_eq!(decode("100%"), b"100%");
        assert_eq!(decode("%zz%4"), b"%zz%4");
        assert_eq!(decode("%41%62"), b"Ab");
        assert_eq!(decode("plain é"), "plain é".as_bytes());
    }
}
