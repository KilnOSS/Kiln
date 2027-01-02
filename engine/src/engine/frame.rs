//! NDJSON frames for an interactive PTY session.
//!
//! Engine output is one JSON object per line:
//! `{"out":"<base64>"}`, `{"exit":<status>}` and `{"error":"..."}`.
//! App input is `{"in":"<base64>"}`, `{"resize":{"cols":N,"rows":M}}` or
//! `{"close":true}`. Unknown fields are ignored so either side can grow.

use crate::engine::base64;
use anyhow::{bail, Context, Result};

/// A frame line is capped so a hostile writer can never make the reader
/// buffer without bound.
pub(crate) const MAX_LINE: usize = 1024 * 1024;
/// Decoded keyboard/paste bytes accepted in one input frame.
pub(crate) const MAX_INPUT: usize = 64 * 1024;
/// Grid bounds, shared with the Swift view's resize clamp.
pub(crate) const MAX_COLS: u64 = 500;
pub(crate) const MAX_ROWS: u64 = 200;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Input {
    Data(Vec<u8>),
    Resize {
        cols: u16,
        rows: u16,
    },
    Close,
    /// A well-formed frame with no field this version understands.
    Ignored,
}

/// Clamp a requested dimension into `1..=max`. Zero and huge values are
/// clamped rather than rejected: a window can legitimately report zero while
/// it is being laid out, and the terminal must stay usable.
fn dimension(value: Option<&serde_json::Value>, max: u64, name: &str) -> Result<u16> {
    let raw = value
        .and_then(serde_json::Value::as_u64)
        .with_context(|| format!("Resize needs an integer {name}"))?;
    Ok(raw.clamp(1, max) as u16)
}

/// Decode the base64 payload of an `in` frame, with the same caps and error
/// text on both the fast and the general path.
fn decode_data(raw: &str) -> Result<Input> {
    // base64 is at most 4/3 of the decoded size; reject before decoding so
    // an oversized string never allocates its decoded form.
    if raw.len() > MAX_INPUT.div_ceil(3) * 4 {
        bail!("Input frame is too large");
    }
    let data = base64::decode(raw).context("Invalid base64 in input frame")?;
    if data.len() > MAX_INPUT {
        bail!("Input frame is too large");
    }
    Ok(Input::Data(data))
}

/// Byte cursor for [`fast_input`]. Every helper returns `None` on input it
/// does not recognize exactly, which sends the frame to the serde path.
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn expect(&mut self, token: &[u8]) -> Option<()> {
        self.skip_ws();
        if self.bytes[self.at..].starts_with(token) {
            self.at += token.len();
            Some(())
        } else {
            None
        }
    }

    fn finish(&mut self) -> Option<()> {
        self.skip_ws();
        (self.at == self.bytes.len()).then_some(())
    }

    /// A string body with no escapes or control bytes, between quotes.
    /// Escaped strings return `None` so the serde path decodes them.
    fn quoted(&mut self) -> Option<&'a [u8]> {
        self.expect(b"\"")?;
        let end = self.at
            + self.bytes[self.at..]
                .iter()
                .position(|&byte| byte == b'"')?;
        let body = &self.bytes[self.at..end];
        if body.iter().any(|&byte| byte == b'\\' || byte < 0x20) {
            return None;
        }
        self.at = end + 1;
        Some(body)
    }

    /// A canonical non-negative integer (no leading zeros). Anything else —
    /// negative, fractional, exponential or overflowing — returns `None`
    /// for the serde path to judge exactly as before.
    fn uint(&mut self) -> Option<u64> {
        self.skip_ws();
        let start = self.at;
        while matches!(self.bytes.get(self.at), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        let digits = &self.bytes[start..self.at];
        if digits.is_empty() || (digits.len() > 1 && digits[0] == b'0') {
            return None;
        }
        digits.iter().try_fold(0u64, |value, &digit| {
            value.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
        })
    }
}

/// Fast path for the three compact frames the app actually sends
/// (`{"in":"…"}`, `{"resize":{…}}`, `{"close":true}`). Returns `Some` only
/// when the whole line is exactly one of those shapes with a literal key —
/// one key, so the serde path's key-priority order cannot matter — and
/// `None` for everything else, which the general path handles unchanged.
fn fast_input(line: &[u8]) -> Option<Result<Input>> {
    let mut cursor = Cursor { bytes: line, at: 0 };
    cursor.expect(b"{")?;
    match cursor.quoted()? {
        b"in" => {
            cursor.expect(b":")?;
            let raw = cursor.quoted()?;
            cursor.expect(b"}")?;
            cursor.finish()?;
            // Alphabet bytes only: anything else (escapes already excluded,
            // non-ASCII, punctuation) goes to the general path so its
            // base64 error is produced there.
            if !raw
                .iter()
                .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
            {
                return None;
            }
            let raw = std::str::from_utf8(raw).ok()?;
            Some(decode_data(raw))
        }
        b"close" => {
            cursor.expect(b":true")?;
            cursor.expect(b"}")?;
            cursor.finish()?;
            Some(Ok(Input::Close))
        }
        b"resize" => {
            cursor.expect(b":{")?;
            let (mut cols, mut rows) = (None, None);
            for field in 0..2 {
                let (slot, max) = match cursor.quoted()? {
                    b"cols" => (&mut cols, MAX_COLS),
                    b"rows" => (&mut rows, MAX_ROWS),
                    _ => return None,
                };
                if slot.is_some() {
                    return None;
                }
                cursor.expect(b":")?;
                *slot = Some(cursor.uint()?.clamp(1, max) as u16);
                if field == 0 {
                    cursor.expect(b",")?;
                }
            }
            cursor.expect(b"}")?;
            cursor.expect(b"}")?;
            cursor.finish()?;
            Some(Ok(Input::Resize {
                cols: cols?,
                rows: rows?,
            }))
        }
        _ => None,
    }
}

pub(crate) fn decode_input(line: &[u8]) -> Result<Input> {
    if let Some(input) = fast_input(line) {
        return input;
    }
    let value: serde_json::Value = serde_json::from_slice(line).context("Invalid JSON frame")?;
    let Some(object) = value.as_object() else {
        bail!("Frame must be a JSON object");
    };
    if object.get("close").and_then(serde_json::Value::as_bool) == Some(true) {
        return Ok(Input::Close);
    }
    if let Some(size) = object.get("resize") {
        let Some(size) = size.as_object() else {
            bail!("Resize must be an object");
        };
        let cols = dimension(size.get("cols"), MAX_COLS, "cols")?;
        let rows = dimension(size.get("rows"), MAX_ROWS, "rows")?;
        return Ok(Input::Resize { cols, rows });
    }
    if let Some(value) = object.get("in") {
        let Some(raw) = value.as_str() else {
            bail!("Input must be a base64 string");
        };
        return decode_data(raw);
    }
    Ok(Input::Ignored)
}

/// Append an `out` frame to `frame`, reusing its capacity. The PTY relay
/// clears one scratch buffer per chunk instead of allocating a fresh frame
/// String for every read; the payload is base64 JSON-safe ASCII, so the
/// frame is written directly instead of building a Value map per chunk.
pub(crate) fn out_frame_into(frame: &mut Vec<u8>, data: &[u8]) {
    frame.clear();
    frame.extend_from_slice(b"{\"out\":\"");
    base64::encode_into(frame, data);
    frame.extend_from_slice(b"\"}");
}

#[cfg(test)]
pub(crate) fn out_frame(data: &[u8]) -> String {
    let mut frame = Vec::with_capacity(data.len().div_ceil(3) * 4 + 10);
    out_frame_into(&mut frame, data);
    String::from_utf8(frame).expect("base64 alphabet is ASCII")
}

pub(crate) fn exit_frame(code: i32) -> String {
    format!("{{\"exit\":{code}}}")
}

pub(crate) fn error_frame(message: &str) -> String {
    let mut frame = String::with_capacity(message.len() + 16);
    frame.push_str("{\"error\":");
    push_json_string(&mut frame, message);
    frame.push('}');
    frame
}

/// Per-byte lanes used by the SWAR scanners below. Addends stay within a
/// lane (masked lanes are at most 0x7f and addends at most 0x7f), so no
/// carry or borrow ever crosses into the next byte: the resulting masks
/// are exact, with no false positives on bytes above a matching byte.
const LANES: u64 = 0x7f7f_7f7f_7f7f_7f7f;
const HIGHS: u64 = 0x8080_8080_8080_8080;

/// High bit of each byte lane whose byte equals the broadcast byte.
#[inline]
fn eq_mask(word: u64, broadcast: u64) -> u64 {
    let diff = word ^ broadcast;
    !((diff & LANES) + LANES) & !diff & HIGHS
}

/// Index of the first `\n` in `bytes`. A short scalar head covers the tiny
/// lines of interactive input, then eight bytes at a time (SWAR) cover the
/// long paste/log lines where a per-byte scan dominates.
pub(crate) fn find_newline(bytes: &[u8]) -> Option<usize> {
    let head = bytes.len().min(16);
    if let Some(offset) = bytes[..head].iter().position(|&byte| byte == b'\n') {
        return Some(offset);
    }
    let rest = &bytes[head..];
    let (chunks, tail) = rest.as_chunks::<8>();
    for (index, chunk) in chunks.iter().enumerate() {
        let mask = eq_mask(u64::from_le_bytes(*chunk), 0x0a0a_0a0a_0a0a_0a0a);
        if mask != 0 {
            return Some(head + index * 8 + (mask.trailing_zeros() / 8) as usize);
        }
    }
    tail.iter()
        .position(|&byte| byte == b'\n')
        .map(|offset| head + chunks.len() * 8 + offset)
}

/// First byte that JSON string escaping must change: a control character,
/// `"` or `\`.
fn next_escapable(bytes: &[u8]) -> Option<usize> {
    let (chunks, tail) = bytes.as_chunks::<8>();
    for (index, chunk) in chunks.iter().enumerate() {
        let word = u64::from_le_bytes(*chunk);
        // Bytes below 0x20: lane sum reaches 0x80 exactly from 0x20 up, and
        // bytes at or above 0x80 are excluded by `!word`.
        let below = !((word & LANES) + 0x6060_6060_6060_6060) & !word & HIGHS;
        let mask =
            below | eq_mask(word, 0x2222_2222_2222_2222) | eq_mask(word, 0x5c5c_5c5c_5c5c_5c5c);
        if mask != 0 {
            return Some(index * 8 + (mask.trailing_zeros() / 8) as usize);
        }
    }
    tail.iter()
        .position(|&byte| byte == b'"' || byte == b'\\' || byte < 0x20)
        .map(|offset| chunks.len() * 8 + offset)
}

/// Append `text` to `out` as a quoted, escaped JSON string. Runs without
/// escapes are copied as one slice; the SWAR scan finds the next byte that
/// needs escaping eight bytes at a time instead of one branch per byte.
pub(crate) fn push_json_string(out: &mut String, text: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    let bytes = text.as_bytes();
    let (mut start, mut index) = (0, 0);
    while index < bytes.len() {
        let Some(offset) = next_escapable(&bytes[index..]) else {
            break;
        };
        let at = index + offset;
        out.push_str(&text[start..at]);
        match bytes[at] {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x08 => out.push_str("\\b"),
            0x0C => out.push_str("\\f"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            byte => {
                out.push_str("\\u00");
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0F) as usize] as char);
            }
        }
        index = at + 1;
        start = index;
    }
    out.push_str(&text[start..]);
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn parse(line: &str) -> Value {
        serde_json::from_str(line).unwrap()
    }

    #[test]
    fn output_frames_round_trip_binary() {
        let bytes = b"\x1b[31mhi\x07\r\n\xff\x00";
        let frame = parse(&out_frame(bytes));
        let encoded = frame["out"].as_str().unwrap();
        assert_eq!(base64::decode(encoded).unwrap(), bytes);
        // One line, and JSON-escaped, so no raw control byte leaks.
        assert!(!out_frame(bytes).contains('\n'));
        assert_eq!(parse(&exit_frame(0)), json!({"exit": 0}));
        assert_eq!(parse(&exit_frame(130)), json!({"exit": 130}));
        assert_eq!(parse(&error_frame("boom")), json!({"error": "boom"}));
        // The hand-written escaper matches serde_json byte for byte.
        let tricky = "quote\" slash\\ tab\t nul\0 bell\u{7} café ✓ 𝄞";
        assert_eq!(parse(&error_frame(tricky)), json!({"error": tricky}));
    }

    #[test]
    fn json_string_escaping_matches_serde_at_every_offset() {
        fn quoted(text: &str) -> String {
            let mut out = String::new();
            push_json_string(&mut out, text);
            out
        }
        // Every escapable byte at every offset around the SWAR word size,
        // plus every ASCII byte and multi-byte scalars (whose lead bytes
        // must never be mistaken for escapable bytes).
        for special in [0x00u8, 0x07, 0x08, 0x09, 0x0A, 0x0C, 0x0D, 0x1F, 0x22, 0x5C] {
            for offset in 0..20 {
                let mut text = "a".repeat(offset);
                text.push(special as char);
                text.push_str("tail");
                assert_eq!(
                    quoted(&text),
                    serde_json::to_string(&text).unwrap(),
                    "{text:?}"
                );
            }
        }
        let all_ascii: String = (0..128u8).map(char::from).collect();
        assert_eq!(
            quoted(&all_ascii),
            serde_json::to_string(&all_ascii).unwrap()
        );
        for text in ["", "plain", "café ✓ 𝄞", &"x".repeat(1000)] {
            assert_eq!(quoted(text), serde_json::to_string(text).unwrap());
        }
        let mut long = "x".repeat(1000);
        long.push('"');
        assert_eq!(quoted(&long), serde_json::to_string(&long).unwrap());
    }

    #[test]
    fn newline_search_matches_scalar_at_every_position() {
        for len in 0..41usize {
            assert_eq!(find_newline(&vec![b'x'; len]), None, "len {len}");
            for at in 0..len {
                let mut data = vec![b'x'; len];
                data[at] = b'\n';
                assert_eq!(find_newline(&data), Some(at), "len {len} at {at}");
            }
        }
    }

    #[test]
    fn input_frames_decode() {
        assert_eq!(
            decode_input(br#"{"in":"aGkNCg=="}"#).unwrap(),
            Input::Data(b"hi\r\n".to_vec())
        );
        assert_eq!(decode_input(br#"{"in":""}"#).unwrap(), Input::Data(vec![]));
        assert_eq!(decode_input(br#"{"close":true}"#).unwrap(), Input::Close);
        assert_eq!(decode_input(br#"{"unknown":1}"#).unwrap(), Input::Ignored);
        // `close:false` is not a close request.
        assert_eq!(decode_input(br#"{"close":false}"#).unwrap(), Input::Ignored);
    }

    #[test]
    fn fast_path_frames_decode_without_serde() {
        // Whitespace and field order are free; the shapes are the app's own.
        assert_eq!(
            decode_input(b" { \"in\" : \"aGk=\" } ").unwrap(),
            Input::Data(b"hi".to_vec())
        );
        assert_eq!(decode_input(br#"{"close" : true}"#).unwrap(), Input::Close);
        assert_eq!(
            decode_input(br#"{"resize":{"rows":0,"cols":9999}}"#).unwrap(),
            Input::Resize { cols: 500, rows: 1 }
        );
        // A decided fast-path rejection keeps the general path's error text.
        for bad in [br#"{"in":"QQ=A"}"#.as_slice(), br#"{"in":"!!!"}"#] {
            let error = decode_input(bad).unwrap_err();
            assert!(format!("{error:#}").contains("Invalid base64"), "{error:#}");
        }
    }

    #[test]
    fn non_literal_frames_fall_back_to_serde_unchanged() {
        // Escaped key and escaped payload decode as before.
        assert_eq!(
            decode_input(br#"{"\u0069n":"aGk="}"#).unwrap(),
            Input::Data(b"hi".to_vec())
        );
        assert_eq!(
            decode_input(br#"{"in":"aGk\u003d"}"#).unwrap(),
            Input::Data(b"hi".to_vec())
        );
        // Extra and duplicate fields keep the serde path's answers.
        assert_eq!(
            decode_input(br#"{"x":{"deep":[1,{"y":"}"}]},"in":"aGk="}"#).unwrap(),
            Input::Data(b"hi".to_vec())
        );
        assert_eq!(
            decode_input(br#"{"in":"QQ==","in":"aGk="}"#).unwrap(),
            Input::Data(b"hi".to_vec())
        );
        // Key priority is unchanged: close wins, close:false falls through.
        assert_eq!(
            decode_input(br#"{"close":true,"resize":10}"#).unwrap(),
            Input::Close
        );
        assert_eq!(
            decode_input(br#"{"close":false,"in":"aGk="}"#).unwrap(),
            Input::Data(b"hi".to_vec())
        );
        // Non-canonical resize numbers are still rejected by serde.
        for bad in [
            br#"{"resize":{"cols":012,"rows":4}}"#.as_slice(),
            br#"{"resize":{"cols":-1,"rows":4}}"#,
            br#"{"resize":{"cols":1.5,"rows":4}}"#,
            br#"{"resize":{"cols":99999999999999999999999,"rows":4}}"#,
            br#"{"resize":{"cols":10}}"#,
        ] {
            assert!(
                decode_input(bad).is_err(),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn resize_is_validated_and_clamped() {
        assert_eq!(
            decode_input(br#"{"resize":{"cols":120,"rows":32}}"#).unwrap(),
            Input::Resize {
                cols: 120,
                rows: 32
            }
        );
        // Zero and oversized values clamp to the grid bounds.
        assert_eq!(
            decode_input(br#"{"resize":{"cols":0,"rows":0}}"#).unwrap(),
            Input::Resize { cols: 1, rows: 1 }
        );
        assert_eq!(
            decode_input(br#"{"resize":{"cols":9999,"rows":9999}}"#).unwrap(),
            Input::Resize {
                cols: 500,
                rows: 200
            }
        );
        for bad in [
            br#"{"resize":{}}"#.as_slice(),
            br#"{"resize":{"cols":10}}"#,
            br#"{"resize":{"cols":"10","rows":4}}"#,
            br#"{"resize":{"cols":-1,"rows":4}}"#,
            br#"{"resize":10}"#,
        ] {
            assert!(
                decode_input(bad).is_err(),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn malformed_frames_are_rejected() {
        for bad in [
            br#"not json"#.as_slice(),
            br#"[]"#,
            br#"{"in":"!!!"}"#,
            br#"{"in":12}"#,
        ] {
            assert!(decode_input(bad).is_err());
        }
        // A line over the decoded cap is rejected before decoding.
        let huge = format!(r#"{{"in":"{}"}}"#, "A".repeat(MAX_INPUT * 2));
        assert!(decode_input(huge.as_bytes()).is_err());
    }
}
