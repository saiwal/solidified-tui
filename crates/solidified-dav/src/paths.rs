//! Path helpers: percent-encoding for URLs, and the sync identity of a name
//! (API-ASSUMPTIONS §10a: the server matches names case-insensitively and
//! keeps NFC and NFD spellings apart).

use unicode_normalization::UnicodeNormalization;

/// Percent-encodes one path segment (RFC 3986 unreserved characters stay).
pub fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Encodes a `/`-separated relative path segment by segment.
pub fn encode_path(rel: &str) -> String {
    rel.split('/')
        .filter(|s| !s.is_empty())
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

/// Decodes `%XX` (either case). Invalid UTF-8 is replaced rather than failing.
pub fn decode_percent(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Unicode NFC, the form uploads use and paths are compared in.
pub fn nfc(s: &str) -> String {
    s.nfc().collect()
}

/// The identity of a path for matching local and remote: NFC, then case-folded
/// (the server treats `Case.txt` and `case.txt` as one file).
/// ponytail: `to_lowercase` rather than full Unicode case folding (ß/ẞ etc.);
/// close enough for a server whose collation is MariaDB's.
pub fn key(path: &str) -> String {
    nfc(path).to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_roundtrips() {
        assert_eq!(
            encode_path("a dir/Ünï cödé.txt"),
            "a%20dir/%C3%9Cn%C3%AF%20c%C3%B6d%C3%A9.txt"
        );
        assert_eq!(
            decode_percent("/dav/u/%c3%9cn%c3%afc%c3%b6d%c3%a9.txt"),
            "/dav/u/Ünïcödé.txt"
        );
        assert_eq!(decode_percent("100%"), "100%");
        assert_eq!(decode_percent("%zz%4"), "%zz%4");
        for s in ["with space.txt", "Ünïcödé.txt", "a+b&c#d?.txt", "100%.txt"] {
            assert_eq!(decode_percent(&encode_segment(s)), s);
        }
    }

    #[test]
    fn keys_fold_case_and_normalization() {
        let nfd = "U\u{308}ni\u{308}co\u{308}de\u{301}.txt";
        assert_ne!(nfd, "Ünïcödé.txt");
        assert_eq!(key(nfd), key("Ünïcödé.txt"));
        assert_eq!(key("Case.TXT"), key("case.txt"));
        assert_ne!(key("a.txt"), key("b.txt"));
    }
}
