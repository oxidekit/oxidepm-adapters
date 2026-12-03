use std::fmt;

use sha2::{Digest, Sha256};

/// Remove controls and line breaks, then retain up to `max_chars` Unicode scalar values.
pub fn clean_line(text: &str, max_chars: usize) -> String {
    text.chars()
        .filter(|&ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
        .take(max_chars)
        .collect()
}

/// Text rendered as a bounded single line by both formatting traits.
pub struct Untrusted<T> {
    text: T,
    max_chars: usize,
}

impl<T> Untrusted<T> {
    pub fn new(text: T, max_chars: usize) -> Self {
        Self { text, max_chars }
    }
}

impl<T: AsRef<str>> fmt::Display for Untrusted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&clean_line(self.text.as_ref(), self.max_chars))
    }
}

impl<T: AsRef<str>> fmt::Debug for Untrusted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Return the lowercase SHA-256 of these bytes.
pub fn digest_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_line_removes_controls_and_cuts_on_char_boundary() {
        let input =
            "\x1bé\r\n\0\t\u{0085}\u{061c}\u{200e}\u{200f}\u{2028}\u{2029}\u{202e}\u{2067}界!";
        assert_eq!(clean_line(input, 2), "é界");
        assert_eq!(clean_line(input, 0), "");
        let text = Untrusted::new(input, 2);
        assert_eq!(text.to_string(), "é界");
        assert_eq!(format!("{text:?}"), "é界");
    }

    #[test]
    fn digest_is_lowercase_hex_sha256() {
        assert_eq!(
            digest_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
