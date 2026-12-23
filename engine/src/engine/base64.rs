//! Dependency-free base64 (RFC 4648, standard alphabet, padded).
//!
//! The PTY wire protocol carries terminal bytes inside JSON strings, so both
//! directions need the same small codec. Decoding is strict: the input must be
//! a multiple of four, padding may only end the text, and every other byte
//! must be a character of the alphabet. A hostile frame therefore cannot make
//! the decoder allocate from anything but its own (already capped) length.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

pub(crate) fn decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (index, chunk) in bytes.chunks(4).enumerate() {
        let last = index + 1 == bytes.len() / 4;
        let padding = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        if padding > 2 || (padding > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for (position, &byte) in chunk.iter().enumerate() {
            let digit = if byte == b'=' {
                if position < 4 - padding {
                    return None;
                }
                0
            } else {
                value(byte)?
            };
            n = (n << 6) | digit as u32;
        }
        out.push((n >> 16) as u8);
        if padding < 2 {
            out.push((n >> 8) as u8);
        }
        if padding < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        for (raw, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode(raw.as_bytes()), encoded, "{raw:?}");
            assert_eq!(decode(encoded).unwrap(), raw.as_bytes(), "{encoded}");
        }
    }

    #[test]
    fn every_byte_round_trips() {
        let data: Vec<u8> = (0..=255u8).collect();
        assert_eq!(decode(&encode(&data)).unwrap(), data);
        // Every length exercises a different padding case.
        for len in 0..=64 {
            let part = &data[..len];
            assert_eq!(decode(&encode(part)).unwrap(), part, "len {len}");
        }
    }

    #[test]
    fn malformed_input_is_rejected() {
        for bad in [
            "A", "AAA", "!!!!", "AA=A", "A===", "=AAA", "AA==AA==", "Zg=a", "Zg=\n", "Zm9v!",
        ] {
            assert_eq!(decode(bad), None, "{bad:?} should be rejected");
        }
    }
}
