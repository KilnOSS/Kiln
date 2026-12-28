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

pub(crate) fn decode_input(line: &[u8]) -> Result<Input> {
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
        // base64 is at most 4/3 of the decoded size; reject before decoding so
        // an oversized string never allocates its decoded form.
        if raw.len() > MAX_INPUT.div_ceil(3) * 4 {
            bail!("Input frame is too large");
        }
        let data = base64::decode(raw).context("Invalid base64 in input frame")?;
        if data.len() > MAX_INPUT {
            bail!("Input frame is too large");
        }
        return Ok(Input::Data(data));
    }
    Ok(Input::Ignored)
}

pub(crate) fn out_frame(data: &[u8]) -> String {
    // The payload is base64, which is JSON-safe ASCII, so the frame can be
    // written directly instead of building a Value map per chunk. Encode
    // straight into the frame's buffer to avoid a second full-size copy.
    let mut frame = Vec::with_capacity(data.len().div_ceil(3) * 4 + 10);
    frame.extend_from_slice(b"{\"out\":\"");
    base64::encode_into(&mut frame, data);
    frame.extend_from_slice(b"\"}");
    String::from_utf8(frame).expect("base64 alphabet is ASCII")
}

pub(crate) fn exit_frame(code: i32) -> String {
    format!("{{\"exit\":{code}}}")
}

pub(crate) fn error_frame(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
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
