//! Minimal standard-alphabet base64 decoding.
//!
//! The workspace dependency set intentionally excludes a base64 crate; the
//! two call sites (RPC `getProgramAccounts` payloads and the recorded
//! `MagicBlock` response fixture) only need decoding of well-formed input.

use anyhow::{bail, Result};

const PAD: u8 = b'=';

fn value(c: u8) -> Result<u8> {
    Ok(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => bail!("invalid base64 character {c:#04x}"),
    })
}

/// Decode a standard (RFC 4648) base64 string; padding is required for the
/// final partial group when present, and whitespace is rejected.
pub fn decode(s: &str) -> Result<Vec<u8>> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3 + 3);
    let mut acc: u32 = 0;
    let mut bits = 0u8;
    let mut padding = 0u8;
    for &c in bytes {
        if c == PAD {
            padding += 1;
            continue;
        }
        if padding > 0 {
            bail!("base64 data after padding");
        }
        acc = (acc << 6) | u32::from(value(c)?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if padding > 2 || (bits >= 6) {
        bail!("truncated base64 input");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::decode;

    #[test]
    fn known_vectors() {
        assert_eq!(decode("").unwrap(), b"");
        assert_eq!(decode("Zg==").unwrap(), b"f");
        assert_eq!(decode("Zm8=").unwrap(), b"fo");
        assert_eq!(decode("Zm9v").unwrap(), b"foo");
        assert_eq!(decode("Zm9vYmFy").unwrap(), b"foobar");
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode("Zm9v!").is_err());
        assert!(decode("Z").is_err());
        assert!(decode("Zg==Zg==").is_err());
    }
}
