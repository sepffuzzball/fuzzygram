//! Minimal standard base64 encoder/decoder (no external dependency needed here).
//!
//! TDLib's `database_encryption_key` and its `bytes` fields are base64-encoded.
//! We encode the key bytes from `FUZZYGRAM_TDLIB_DB_KEY` and both encode and
//! decode call signaling data (the `sendCallSignalingData` / `updateNewCallSignalingData`
//! lanes carry `bytes` as base64 strings).

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(ALPHABET[(b0 >> 2) as usize] as char);
        out.push(ALPHABET[(((b0 & 0b11) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b1 & 0b1111) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b2 & 0b111111) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decode standard base64 (with `=` padding) into bytes. Returns `None` on any
/// invalid character or a malformed length, so callers fail closed rather than
/// trusting a bad payload.
pub fn decode(input: &str) -> Option<Vec<u8>> {
    // Strip legal whitespace and tolerate an absent final `=` pad pair, but reject
    // any other non-alphabet byte.
    let compact: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if compact.is_empty() {
        return Some(Vec::new());
    }
    // The unpadded length must be a multiple of 4 minus 0, 1 or 2 padding chars.
    let mut parts = compact.split(|&b| b == b'=');
    let body = parts.next().unwrap_or(&[]);
    let tail: Vec<&[u8]> = parts.collect();
    let pad = tail.len();
    if pad > 2 || body.len() % 4 == 1 || !tail.iter().all(|s| s.is_empty()) {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() / 4 * 3 + 3);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for &b in body {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_standard_vectors() {
        assert_eq!(encode(b""), "");
        assert_eq!(encode(b"f"), "Zg==");
        assert_eq!(encode(b"fo"), "Zm8=");
        assert_eq!(encode(b"foo"), "Zm9v");
        assert_eq!(encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn decodes_standard_vectors() {
        assert_eq!(decode("").as_deref(), Some(&[] as &[u8]));
        assert_eq!(decode("Zg==").as_deref(), Some(&b"f"[..]));
        assert_eq!(decode("Zm8=").as_deref(), Some(&b"fo"[..]));
        assert_eq!(decode("Zm9v").as_deref(), Some(&b"foo"[..]));
        assert_eq!(decode("Zm9vYmFy").as_deref(), Some(&b"foobar"[..]));
        // Unpadded input is accepted.
        assert_eq!(decode("Zg").as_deref(), Some(&b"f"[..]));
    }

    #[test]
    fn decode_round_trips_arbitrary_bytes() {
        for len in 0..=64 {
            let data: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
            let encoded = encode(&data);
            assert_eq!(decode(&encoded).as_deref(), Some(data.as_slice()));
        }
    }

    #[test]
    fn decode_rejects_malformed_input() {
        assert_eq!(decode("A").as_deref(), None); // mod-4 length 1
        assert_eq!(decode("Zm=v"), None); // '=' in the body
        assert_eq!(decode("Zm9$"), None); // invalid char
        assert_eq!(decode("Zm9v==="), None); // too much padding
    }
}
