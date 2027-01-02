//! Dependency-free base64 (RFC 4648, standard alphabet, padded).
//!
//! The PTY wire protocol carries terminal bytes inside JSON strings, so both
//! directions need the same small codec. Decoding is strict: the input must be
//! a multiple of four, padding may only end the text, and every other byte
//! must be a character of the alphabet. A hostile frame therefore cannot make
//! the decoder allocate from anything but its own (already capped) length.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode_block([a, b, c]: [u8; 3]) -> [u8; 4] {
    let n = u32::from_be_bytes([0, a, b, c]) as usize;
    [
        ALPHABET[n >> 18],
        ALPHABET[(n >> 12) & 63],
        ALPHABET[(n >> 6) & 63],
        ALPHABET[n & 63],
    ]
}

pub(crate) fn encode_into(out: &mut Vec<u8>, data: &[u8]) {
    let (blocks, tail) = data.as_chunks::<3>();
    let tail_len = if tail.is_empty() { 0 } else { 4 };
    // Grow once, then write each block straight into its slot instead of a
    // bounds/capacity check per four output bytes.
    let start = out.len();
    out.resize(start + blocks.len() * 4 + tail_len, 0);
    for (slot, &block) in out[start..].as_chunks_mut::<4>().0.iter_mut().zip(blocks) {
        slot.copy_from_slice(&encode_block(block));
    }
    if !tail.is_empty() {
        let mut block = [0; 3];
        block[..tail.len()].copy_from_slice(tail);
        let mut encoded = encode_block(block);
        encoded[tail.len() + 1..].fill(b'=');
        out[start + blocks.len() * 4..].copy_from_slice(&encoded);
    }
}

#[cfg(test)]
pub(crate) fn encode(data: &[u8]) -> String {
    let mut out = Vec::with_capacity(data.len().div_ceil(3) * 4);
    encode_into(&mut out, data);
    String::from_utf8(out).expect("base64 alphabet is ASCII")
}

const INVALID: u8 = 0xff;
const DIGITS: [u8; 256] = {
    let mut table = [INVALID; 256];
    let mut i = 0;
    while i < ALPHABET.len() {
        table[ALPHABET[i] as usize] = i as u8;
        i += 1;
    }
    table
};

fn decode_block(block: [u8; 4]) -> Option<[u8; 3]> {
    let [a, b, c, d] = block.map(|byte| DIGITS[byte as usize]);
    // Valid digits use only six bits, so one check catches any invalid byte.
    if a | b | c | d == INVALID {
        return None;
    }
    Some([a << 2 | b >> 4, b << 4 | c >> 2, c << 6 | d])
}

pub(crate) fn decode(text: &str) -> Option<Vec<u8>> {
    let (blocks, remainder) = text.as_bytes().as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    // Handle padding once so the main loop only processes complete blocks.
    let (full, tail, used) = match blocks.split_last() {
        Some((&[a, b, b'=', b'='], rest)) => (rest, decode_block([a, b, b'A', b'A'])?, 1),
        Some((&[a, b, c, b'='], rest)) => (rest, decode_block([a, b, c, b'A'])?, 2),
        _ => (blocks, [0; 3], 0),
    };
    // One exact allocation, filled block by block in place.
    let mut out = vec![0u8; full.len() * 3 + used];
    for (slot, &block) in out.as_chunks_mut::<3>().0.iter_mut().zip(full) {
        slot.copy_from_slice(&decode_block(block)?);
    }
    out[full.len() * 3..].copy_from_slice(&tail[..used]);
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
    fn binary_blocks_and_padded_tails() {
        for (encoded, raw) in [
            ("+///", &[0xfb, 0xff, 0xff][..]),
            ("+////w==", &[0xfb, 0xff, 0xff, 0xff]),
            ("+////+4=", &[0xfb, 0xff, 0xff, 0xff, 0xee]),
        ] {
            assert_eq!(encode(raw), encoded);
            assert_eq!(decode(encoded).as_deref(), Some(raw));
        }
    }

    #[test]
    fn rejects_invalid_digits_in_full_blocks_and_tails() {
        for bad in [
            "éAA", "AAAAé==", "AAAA====", "AAA=AAAA", "AAAAA=AA", "AAAA!A==", "AAAAAA!=",
            "AAA!AAAA",
        ] {
            assert_eq!(decode(bad), None, "{bad:?}");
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
