//! SHA-256 certificate fingerprints: how they are written, shown and read.
//!
//! A client can pin a server certificate by its SHA-256 digest (`cactus+s://host?fingerprint=...`,
//! the server's `--tls-fingerprint`), and the server shows its self-signed certificate's digest in
//! its log. Both sides must agree on the spellings, so the pure text handling lives here. This
//! crate has no cryptography: computing the digest of a certificate stays with the TLS code of the
//! server and of the client.

use std::fmt;

/// The length of a SHA-256 digest in bytes.
pub const LEN: usize = 32;

/// A fingerprint that is not 64 hexadecimal digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FingerprintError;

impl fmt::Display for FingerprintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a SHA-256 fingerprint is 64 hexadecimal digits (colons allowed)")
    }
}

impl std::error::Error for FingerprintError {}

/// A SHA-256 digest as colon-separated upper-case hex, the way fingerprints are usually shown:
/// `AB:CD:...`.
pub fn to_hex(digest: &[u8]) -> String {
    let mut out = String::with_capacity(digest.len() * 3);
    for (i, b) in digest.iter().enumerate() {
        if i > 0 {
            out.push(':');
        }
        out.push_str(&format!("{b:02X}"));
    }
    out
}

/// Parses a SHA-256 fingerprint: 64 hexadecimal digits in either case, optionally separated by
/// colons, optionally prefixed with `sha256:`. Surrounding white space is ignored.
///
/// # Errors
/// [`FingerprintError`] if the text is not exactly 32 bytes of hex.
pub fn parse(s: &str) -> Result<[u8; LEN], FingerprintError> {
    let s = s.trim();
    let s = s.strip_prefix("sha256:").unwrap_or(s);
    let mut digits = [0u8; LEN * 2];
    let mut n = 0;
    for c in s.chars().filter(|c| *c != ':') {
        let d = c.to_digit(16).ok_or(FingerprintError)?;
        if n == digits.len() {
            return Err(FingerprintError);
        }
        digits[n] = d as u8;
        n += 1;
    }
    if n != digits.len() {
        return Err(FingerprintError);
    }
    let mut out = [0u8; LEN];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = (digits[2 * i] << 4) | digits[2 * i + 1];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest() -> [u8; LEN] {
        let mut d = [0u8; LEN];
        for (i, b) in d.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        d
    }

    #[test]
    fn fingerprints_parse_in_the_usual_spellings() {
        let d = digest();
        let colon = to_hex(&d);
        assert_eq!(colon.len(), 32 * 3 - 1);
        assert_eq!(parse(&colon).unwrap(), d);
        assert_eq!(parse(&colon.replace(':', "").to_lowercase()).unwrap(), d);
        assert_eq!(parse(&format!("sha256:{colon}")).unwrap(), d);
        assert_eq!(parse(&format!("  {colon}\n")).unwrap(), d);
    }

    #[test]
    fn the_shown_form_is_upper_case_with_colons() {
        assert_eq!(to_hex(&[0x0a, 0xff, 0x00]), "0A:FF:00");
        assert_eq!(to_hex(&[]), "");
    }

    #[test]
    fn anything_else_is_refused() {
        let good = to_hex(&digest());
        for bad in [
            "",
            "abc",
            "sha256:",
            // too short and too long
            &good[..good.len() - 3],
            &format!("{good}:00"),
            // not hex
            &"Z".repeat(64),
            // not ASCII
            "\u{e9}\u{e9}",
        ] {
            assert_eq!(parse(bad), Err(FingerprintError), "{bad:?}");
        }
    }
}
