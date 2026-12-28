use crate::engine::model::target;
use crate::engine::output::drain_tail;
use crate::providers::{command, error_code};
use anyhow::{bail, ensure, Context, Result};
use std::{
    io::{self, ErrorKind, Read, Write},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
    thread,
};

/// One runtime log line is forwarded per frame. Longer lines are truncated so
/// a single runaway line can never pin unbounded memory in the engine or the
/// Swift decoder.
const MAX_LINE: usize = 60 * 1024;
/// stderr is diagnostics, not log content: keep only enough tail to classify
/// the failure.
const STDERR_TAIL: usize = 4 * 1024;
const TRUNCATED: &str = "… [line truncated]";

fn push_json_string(out: &mut String, text: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    let bytes = text.as_bytes();
    let mut start = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        let escaped = match byte {
            b'"' => Some("\\\""),
            b'\\' => Some("\\\\"),
            0x08 => Some("\\b"),
            0x0C => Some("\\f"),
            b'\n' => Some("\\n"),
            b'\r' => Some("\\r"),
            b'\t' => Some("\\t"),
            0x00..=0x1F => None,
            _ => continue,
        };
        out.push_str(&text[start..index]);
        match escaped {
            Some(text) => out.push_str(text),
            None => {
                out.push_str("\\u00");
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0F) as usize] as char);
            }
        }
        start = index + 1;
    }
    out.push_str(&text[start..]);
    out.push('"');
}

fn push_line_frame(out: &mut String, line: &str) {
    out.push_str("{\"line\":");
    push_json_string(out, line);
    out.push('}');
}

/// A terminal `exit` frame ends every stream, so a nonzero runtime status is
/// data, not an engine failure.
#[cfg(test)]
pub(crate) fn line_frame(line: &str) -> String {
    let mut frame = String::with_capacity(line.len() + 16);
    push_line_frame(&mut frame, line);
    frame
}

pub(crate) fn error_frame(message: &str, code: &str) -> String {
    serde_json::json!({ "error": message, "code": code }).to_string()
}

pub(crate) fn exit_frame(status: i32) -> String {
    serde_json::json!({ "exit": status }).to_string()
}

/// Parse the options that follow the container id for `logs-follow`. Only the
/// Docker-only timestamps flag is accepted; anything else is rejected before a
/// child is spawned.
pub(crate) fn follow_options<S: AsRef<str>>(args: &[S], docker: bool) -> Result<bool> {
    let mut timestamps = false;
    for value in args {
        match value.as_ref() {
            "--timestamps" | "-t" | "timestamps" => {
                ensure!(!timestamps, "Duplicate logs option");
                timestamps = true;
            }
            _ => bail!("Unsupported logs option"),
        }
    }
    ensure!(
        !timestamps || docker,
        "Log timestamps are only available with Docker"
    );
    Ok(timestamps)
}

/// Build the runtime argv for a follow. The id is validated like every other
/// value crossing the command boundary, and the same argv works for Apple's
/// `container logs` and the guest's `docker logs` (the SSH wrapping happens in
/// `providers::command`).
pub(crate) fn follow_args<S: AsRef<str>>(
    id: &str,
    args: &[S],
    docker: bool,
) -> Result<Vec<String>> {
    let id = target(id)?;
    let timestamps = follow_options(args, docker)?;
    let mut cmd = vec!["logs".to_owned(), "-f".to_owned()];
    if timestamps {
        cmd.push("--timestamps".to_owned());
    }
    cmd.push(id.to_owned());
    Ok(cmd)
}

/// Assembles complete lines from arbitrary read chunks. UTF-8 is decoded only
/// after a line is complete, so a multi-byte scalar split across two reads is
/// never mangled.
struct LineBuffer {
    pending: Vec<u8>,
    truncated: bool,
}

impl LineBuffer {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            truncated: false,
        }
    }

    #[cfg(test)]
    fn push(&mut self, data: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        self.for_each_line(data, |line| {
            lines.push(line.to_owned());
            true
        });
        lines
    }

    /// Emit every complete line in `data`, stopping early if `emit` returns
    /// false. Complete lines that fit in the current chunk are passed as a
    /// borrowed slice straight from the read buffer, so the common case does
    /// not allocate a temporary String or copy the line twice.
    fn for_each_line(&mut self, data: &[u8], mut emit: impl FnMut(&str) -> bool) -> bool {
        let mut position = 0;
        while position < data.len() {
            let rest = &data[position..];
            match rest.iter().position(|&byte| byte == b'\n') {
                Some(offset) => {
                    let segment = &rest[..offset];
                    let ok = if self.pending.is_empty()
                        && !self.truncated
                        && segment.len() <= MAX_LINE
                    {
                        emit_slice(segment, &mut emit)
                    } else {
                        self.append(segment);
                        self.emit_pending(&mut emit)
                    };
                    if !ok {
                        return false;
                    }
                    position += offset + 1;
                }
                None => {
                    self.append(rest);
                    return true;
                }
            }
        }
        true
    }

    fn append(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let room = MAX_LINE - self.pending.len();
        if bytes.len() > room {
            self.pending.extend_from_slice(&bytes[..room]);
            self.truncated = true;
        } else {
            self.pending.extend_from_slice(bytes);
        }
    }

    fn emit_pending(&mut self, emit: &mut impl FnMut(&str) -> bool) -> bool {
        if self.truncated {
            self.pending.extend_from_slice(TRUNCATED.as_bytes());
            self.truncated = false;
        }
        let mut line = &self.pending[..];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        let ok = emit_text(line, emit);
        // Retain the allocation for the next line; lines are capped at
        // MAX_LINE so this buffer stays bounded.
        self.pending.clear();
        ok
    }

    fn finish(&mut self) -> String {
        let mut bytes = std::mem::take(&mut self.pending);
        if self.truncated {
            bytes.extend_from_slice(TRUNCATED.as_bytes());
            self.truncated = false;
        }
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        match String::from_utf8(bytes) {
            Ok(line) => line,
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        }
    }

    fn flush(&mut self) -> Option<String> {
        if self.pending.is_empty() && !self.truncated {
            None
        } else {
            Some(self.finish())
        }
    }
}

fn emit_slice(line: &[u8], emit: &mut impl FnMut(&str) -> bool) -> bool {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    emit_text(line, emit)
}

fn emit_text(line: &[u8], emit: &mut impl FnMut(&str) -> bool) -> bool {
    match std::str::from_utf8(line) {
        Ok(text) => emit(text),
        Err(_) => {
            let lossy = String::from_utf8_lossy(line);
            emit(&lossy)
        }
    }
}

/// The runtime child, published for the signal handler. Only a pid is stored,
/// so the handler stays async-signal-safe.
static CHILD: AtomicI32 = AtomicI32::new(0);
static CANCELLED: AtomicBool = AtomicBool::new(false);

extern "C" fn forward(_: i32) {
    CANCELLED.store(true, Ordering::SeqCst);
    let pid = CHILD.load(Ordering::SeqCst);
    if pid > 0 {
        // SIGTERM lets the runtime close its log stream cleanly.
        unsafe { kill(pid, 15) };
    }
}

extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    fn kill(pid: i32, sig: i32) -> i32;
}

fn install_signals() {
    // Cancellation of the Swift stream arrives as SIGTERM (then SIGKILL) on
    // this process. Forward it instead of orphaning the runtime child.
    unsafe {
        signal(15, forward);
        signal(2, forward);
    }
}

fn write_line(out: &mut impl Write, frame: &str) -> io::Result<()> {
    out.write_all(frame.as_bytes())?;
    out.write_all(b"\n")?;
    // One flush per line keeps the stream live for the UI.
    out.flush()
}

fn emit(frame: &str) {
    let mut out = io::stdout().lock();
    let _ = write_line(&mut out, frame);
}

fn stop(child: &mut Child) -> Option<std::process::ExitStatus> {
    let _ = child.kill();
    child.wait().ok()
}

/// Follow a container's logs until the runtime stops, the container goes away,
/// or the engine is cancelled. Argument errors return `Err` before any frame;
/// every failure after the child exists is reported in-band as `error` + `exit`.
pub(crate) fn logs(docker: bool, args: &[String]) -> Result<()> {
    let id = args.first().context("Missing argument")?;
    let argv = follow_args(id, &args[1..], docker)?;
    let mut cmd: Command = command(docker, &argv.iter().map(String::as_str).collect::<Vec<_>>())?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    install_signals();
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            let message = format!("Could not launch runtime logs: {error}");
            emit(&error_frame(&message, "runtime"));
            emit(&exit_frame(1));
            return Ok(());
        }
    };
    CHILD.store(child.id() as i32, Ordering::SeqCst);
    let stderr = child
        .stderr
        .take()
        .map(|err| thread::spawn(move || drain_tail(err, STDERR_TAIL)));
    let mut stdout = child.stdout.take().context("Missing runtime output")?;
    let mut buffer = LineBuffer::new();
    let mut frame = String::with_capacity(256);
    let mut out = io::stdout().lock();
    let mut closed = false;
    let mut chunk = [0u8; 32 * 1024];
    loop {
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let ok = buffer.for_each_line(&chunk[..n], |line| {
                    frame.clear();
                    push_line_frame(&mut frame, line);
                    write_line(&mut out, &frame).is_ok()
                });
                if !ok {
                    closed = true;
                    break;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if !closed {
        if let Some(line) = buffer.flush() {
            frame.clear();
            push_line_frame(&mut frame, &line);
            closed = write_line(&mut out, &frame).is_err();
        }
    }
    // The app went away (EPIPE) or asked us to stop: never leave the runtime
    // child behind, and do not write more frames into a closed pipe.
    let status = if closed || CANCELLED.load(Ordering::SeqCst) {
        stop(&mut child)
    } else {
        child.wait().ok()
    };
    CHILD.store(0, Ordering::SeqCst);
    if closed {
        return Ok(());
    }
    let code = status.and_then(|status| status.code()).unwrap_or(1);
    let tail = stderr
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let message = String::from_utf8_lossy(&tail);
    let message = message.trim();
    if code != 0 && !message.is_empty() {
        let _ = write_line(&mut out, &error_frame(message, error_code(message)));
    }
    let _ = write_line(&mut out, &exit_frame(code));
    let _ = out.flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn frame(raw: &str) -> Value {
        serde_json::from_str(raw).unwrap()
    }

    #[test]
    fn frames_are_one_json_object_per_line() {
        assert_eq!(
            frame(&line_frame("hello\nworld")),
            json!({"line": "hello\nworld"})
        );
        assert_eq!(
            frame(&error_frame("no such container", "not-found")),
            json!({"error": "no such container", "code": "not-found"})
        );
        assert_eq!(frame(&exit_frame(0)), json!({"exit": 0}));
        assert_eq!(frame(&exit_frame(137)), json!({"exit": 137}));
        // Escaping stays inside one line and round-trips every special byte.
        let tricky = "quote\" slash\\ tab\t nul\0 bell\u{7} café ✓";
        assert_eq!(frame(&line_frame(tricky)), json!({"line": tricky}));
        assert!(!line_frame(tricky).contains('\n'));
    }

    #[test]
    fn follow_option_validation() {
        assert!(!follow_options::<&str>(&[], true).unwrap());
        assert!(!follow_options::<&str>(&[], false).unwrap());
        assert!(follow_options(&["timestamps"], true).unwrap());
        assert!(follow_options(&["--timestamps"], true).unwrap());
        assert!(follow_options(&["-t"], true).unwrap());
        assert!(follow_options(&["timestamps"], false).is_err());
        for bad in [&["timestamps", "timestamps"][..], &["50"], &["--bad"]] {
            assert!(
                follow_options(bad, true).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn follow_command_building() {
        assert_eq!(
            follow_args("web", &[] as &[&str], false).unwrap(),
            ["logs", "-f", "web"]
        );
        assert_eq!(
            follow_args("db", &["timestamps"], true).unwrap(),
            ["logs", "-f", "--timestamps", "db"]
        );
        assert!(follow_args::<&str>("", &[], false).is_err());
        assert!(follow_args::<&str>("--bad", &[], false).is_err());
        assert!(follow_args("web", &["timestamps"], false).is_err());
    }

    #[test]
    fn lines_survive_chunk_boundaries() {
        let mut buffer = LineBuffer::new();
        assert_eq!(buffer.push(b"one\ntw"), ["one"]);
        assert_eq!(buffer.push(b"o\nthree"), ["two"]);
        assert_eq!(buffer.flush().unwrap(), "three");
        assert!(buffer.flush().is_none());
    }

    #[test]
    fn carriage_returns_and_split_scalars() {
        let mut buffer = LineBuffer::new();
        assert_eq!(buffer.push("caf\u{e9}\r\n".as_bytes()), ["caf\u{e9}"]);
        // é split across two reads: the second half completes it after the line.
        let bytes = "é\n".as_bytes();
        assert!(buffer.push(&bytes[..1]).is_empty());
        assert_eq!(buffer.push(&bytes[1..]), ["é"]);
    }

    #[test]
    fn long_lines_are_truncated_and_bounded() {
        let mut buffer = LineBuffer::new();
        let mut data = vec![b'x'; MAX_LINE + 10];
        data.push(b'\n');
        let lines = buffer.push(&data);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ends_with(TRUNCATED));
        assert!(lines[0].len() <= MAX_LINE + TRUNCATED.len());
    }
}
