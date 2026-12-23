use anyhow::{bail, ensure, Context, Result};
use std::{
    io::{ErrorKind, Read, Write},
    process::{Command, Stdio},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

/// Keep a bounded amount of runtime output in memory so a chatty command
/// cannot exhaust the engine, while still draining the pipe so the child
/// never blocks on a full buffer.
const OUTPUT_CAP: usize = 512 * 1024;
/// Upper bound for one runtime command. Image pulls and VM-less boot can be
/// slow, but nothing should hang the UI forever.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(600);

/// Spawn a short-lived worker with a small stack. These threads only move pipe
/// bytes through a fixed 16 KiB buffer, so the default 2 MiB reservation is
/// pure address-space waste; 128 KiB leaves ample headroom.
fn worker<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> thread::JoinHandle<T> {
    thread::Builder::new()
        .stack_size(128 * 1024)
        .spawn(f)
        .expect("spawn worker thread")
}

pub(crate) fn drain<R: Read>(mut r: R, cap: usize) -> Vec<u8> {
    // Most replies are a few KiB; grow only when a chatty command needs it.
    let mut kept = Vec::with_capacity(cap.min(4 * 1024));
    let mut buf = [0u8; 16 * 1024];
    let mut truncated = false;
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
                truncated |= n > room;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if truncated {
        kept.extend_from_slice(b"\n[output truncated by Kiln]\n");
    }
    kept
}

/// Like [`drain`], but keeps the last `cap` bytes instead of the first.
///
/// A registry or daemon error is printed at the end of its output, after
/// progress lines; keeping the head would hide exactly the useful part. The
/// pipe is still drained completely so the child never blocks.
pub(crate) fn drain_tail<R: Read>(mut r: R, cap: usize) -> Vec<u8> {
    let mut kept = Vec::with_capacity(cap.min(4 * 1024));
    let mut buf = [0u8; 16 * 1024];
    let mut truncated = false;
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                if chunk.len() >= cap {
                    kept.clear();
                    kept.extend_from_slice(&chunk[chunk.len() - cap..]);
                    truncated = true;
                } else {
                    let overflow = (kept.len() + chunk.len()).saturating_sub(cap);
                    if overflow > 0 {
                        kept.drain(..overflow);
                        truncated = true;
                    }
                    kept.extend_from_slice(chunk);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if truncated {
        let mut marked = b"[output truncated by Kiln]\n".to_vec();
        marked.extend_from_slice(&kept);
        kept = marked;
    }
    kept
}

/// Convert child output without copying valid UTF-8.
pub(crate) fn text(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

#[derive(Default)]
struct Guard {
    finished: bool,
    timed_out: bool,
}

/// Wait for the child to exit while a watchdog enforces `timeout`. The
/// watchdog sleeps on a condvar instead of polling, and only signals the
/// child when the deadline actually passes and the wait has not finished.
fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<std::process::ExitStatus> {
    let (status, timed_out) = wait_watched(child, timeout)?;
    if timed_out {
        bail!(
            "Runtime command timed out after {} seconds",
            timeout.as_secs_f64()
        );
    }
    Ok(status)
}

/// The shared watchdog behind [`wait_with_timeout`] and [`capture`]. Returns
/// the exit status and whether the watchdog killed the child at the deadline.
fn wait_watched(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<(std::process::ExitStatus, bool)> {
    let pid = child.id();
    let guard = Arc::new((Mutex::new(Guard::default()), Condvar::new()));
    let watchdog = {
        let guard = Arc::clone(&guard);
        worker(move || {
            let (lock, cvar) = &*guard;
            let deadline = Instant::now() + timeout;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !state.finished {
                let now = Instant::now();
                if now >= deadline {
                    // Hold the lock across the kill so the waiting thread
                    // cannot mark the child finished and release its pid
                    // between the check and the signal.
                    state.timed_out = true;
                    let _ = Command::new("/bin/kill")
                        .args(["-KILL", &pid.to_string()])
                        .status();
                    break;
                }
                let (next, _) = cvar
                    .wait_timeout(state, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                state = next;
            }
        })
    };
    let status = child.wait();
    {
        let (lock, cvar) = &*guard;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.finished = true;
        cvar.notify_all();
    }
    let _ = watchdog.join();
    let timed_out = guard.0.lock().unwrap_or_else(|e| e.into_inner()).timed_out;
    Ok((status?, timed_out))
}

/// One runtime probe's outcome. A nonzero exit is data, not a Rust error, so
/// the caller can decide whether it is a retryable failure or a hard stop.
pub(crate) struct Captured {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// Run one command with a bounded timeout and keep its exit code and output
/// tails instead of turning a nonzero exit into an error. Only a failure to
/// spawn (or to wait) is an `Err`.
pub(crate) fn capture(cmd: &mut Command, timeout: Duration) -> Result<Captured> {
    const PROBE_CAP: usize = 16 * 1024;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Could not launch {:?}", cmd.get_program()))?;
    let out = child.stdout.take().context("Missing runtime output")?;
    let err = child.stderr.take().context("Missing runtime errors")?;
    let out = worker(move || drain_tail(out, PROBE_CAP));
    let err = worker(move || drain_tail(err, PROBE_CAP));
    let (status, timed_out) = wait_watched(&mut child, timeout)?;
    let stdout = text(out.join().unwrap_or_default());
    let stderr = text(err.join().unwrap_or_default());
    Ok(Captured {
        code: if timed_out { None } else { status.code() },
        stdout,
        stderr,
        timed_out,
    })
}

pub(crate) fn checked(cmd: &mut Command) -> Result<String> {
    checked_with_timeout(cmd, COMMAND_TIMEOUT)
}

/// [`checked`] with bytes written to the child's stdin. The writer runs on its
/// own thread so a child that never reads stdin cannot deadlock against the
/// output drains; a broken pipe (the child exited early) is not an error here,
/// the exit status still reports the real failure.
pub(crate) fn checked_with_input(cmd: &mut Command, input: &[u8]) -> Result<String> {
    checked_input_with_timeout(cmd, input, COMMAND_TIMEOUT)
}

fn checked_input_with_timeout(
    cmd: &mut Command,
    input: &[u8],
    timeout: Duration,
) -> Result<String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Could not launch {:?}", cmd.get_program()))?;
    let mut stdin = child.stdin.take().context("Missing runtime input")?;
    let input = input.to_vec();
    let writer = worker(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.stdout.take().context("Missing runtime output")?;
    let err = child.stderr.take().context("Missing runtime errors")?;
    let out = worker(move || drain(out, OUTPUT_CAP));
    let err = worker(move || drain(err, OUTPUT_CAP));
    let status = wait_with_timeout(&mut child, timeout);
    let _ = writer.join();
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    let status = status?;
    ensure!(
        status.success(),
        "{} {}",
        status,
        String::from_utf8_lossy(&stderr).trim()
    );
    Ok(text(stdout))
}

/// [`checked`] with the stderr tail preserved. Use it when the failure reason
/// arrives after a long stream of progress output, such as an image pull.
pub(crate) fn checked_tail(cmd: &mut Command) -> Result<String> {
    checked_with(cmd, COMMAND_TIMEOUT, true)
}

fn checked_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<String> {
    checked_with(cmd, timeout, false)
}

fn checked_with(cmd: &mut Command, timeout: Duration, keep_tail: bool) -> Result<String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Could not launch {:?}", cmd.get_program()))?;
    let out = child.stdout.take().context("Missing runtime output")?;
    let err = child.stderr.take().context("Missing runtime errors")?;
    let out = worker(move || drain(out, OUTPUT_CAP));
    let err = worker(move || {
        if keep_tail {
            drain_tail(err, OUTPUT_CAP)
        } else {
            drain(err, OUTPUT_CAP)
        }
    });
    let status = wait_with_timeout(&mut child, timeout);
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    let status = status?;
    ensure!(
        status.success(),
        "{} {}",
        status,
        String::from_utf8_lossy(&stderr).trim()
    );
    Ok(text(stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_text() {
        assert_eq!(text(b"hello".to_vec()), "hello");
        assert!(text(vec![0xff, b'a']).contains('\u{fffd}'));
    }

    #[test]
    fn bounded_output() {
        use std::io::Cursor;
        let small = drain(Cursor::new(b"hello"), 16);
        assert_eq!(small, b"hello");
        let big = vec![b'x'; 64];
        let kept = drain(Cursor::new(big), 16);
        assert!(kept.starts_with(b"xxxxxxxxxxxxxxxx"));
        assert!(String::from_utf8_lossy(&kept).contains("truncated"));
    }

    #[test]
    fn the_tail_is_kept() {
        use std::io::Cursor;
        // Short output is returned untouched, with no marker.
        assert_eq!(drain_tail(Cursor::new(b"hello"), 16), b"hello");
        // A long stream keeps its last bytes, where the error is.
        let mut stream = Vec::new();
        for index in 0..100u8 {
            stream.extend_from_slice(format!("line {index:02}\n").as_bytes());
        }
        stream.extend_from_slice(b"registry error: manifest unknown\n");
        let kept = drain_tail(Cursor::new(stream.clone()), 64);
        let kept_text = String::from_utf8_lossy(&kept);
        assert!(kept_text.starts_with("[output truncated by Kiln]\n"));
        assert!(kept_text.ends_with("registry error: manifest unknown\n"));
        assert!(kept_text.contains("line 99"));
        assert!(!kept_text.contains("line 00"));
        // The payload after the marker is never more than the cap.
        assert!(kept.len() <= 64 + b"[output truncated by Kiln]\n".len());
    }

    #[test]
    fn a_pull_error_tail_survives_the_cap() {
        // More than the 512 KiB cap of progress noise, then the real error.
        // Keeping the head would lose the last line; keeping the tail must not.
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "yes progress | head -c 600000 >&2; \
             echo 'registry error: manifest unknown' >&2; exit 1",
        ]);
        let error = checked_tail(&mut cmd).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("manifest unknown"), "{message}");
        assert!(message.contains("truncated"), "{message}");
    }

    #[test]
    fn input_reaches_the_child_and_output_is_drained() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "cat; printf ' done'"]);
        assert_eq!(
            checked_with_input(&mut cmd, b"hello stdin").unwrap(),
            "hello stdin done"
        );

        // A child that exits without reading all of stdin must not deadlock.
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exit 3"]);
        let big = vec![b'x'; 1024 * 1024];
        let error = checked_with_input(&mut cmd, &big).unwrap_err();
        assert!(format!("{error:#}").contains("exit status"), "{error:#}");
    }

    #[test]
    fn capture_keeps_the_exit_code_and_reports_timeouts() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "echo out; echo bad >&2; exit 7"]);
        let captured = capture(&mut cmd, Duration::from_secs(5)).unwrap();
        assert_eq!(captured.code, Some(7));
        assert!(!captured.timed_out);
        assert_eq!(captured.stdout.trim(), "out");
        assert_eq!(captured.stderr.trim(), "bad");

        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let start = Instant::now();
        let captured = capture(&mut cmd, Duration::from_millis(100)).unwrap();
        assert!(captured.timed_out);
        assert_eq!(captured.code, None);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn timeout_kills_the_child() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let start = Instant::now();
        let error = checked_with_timeout(&mut cmd, Duration::from_millis(100)).unwrap_err();
        assert!(format!("{error:#}").contains("timed out"));
        // The watchdog must kill the child instead of waiting out the sleep.
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
