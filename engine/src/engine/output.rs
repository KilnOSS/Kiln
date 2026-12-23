use anyhow::{bail, ensure, Context, Result};
use std::{
    io::{ErrorKind, Read},
    process::{Command, Stdio},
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

pub(crate) fn drain<R: Read>(mut r: R, cap: usize) -> Vec<u8> {
    // Most replies are a few KiB; grow only when a chatty command needs it.
    let mut kept = Vec::with_capacity(cap.min(16 * 1024));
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

/// Convert child output without copying valid UTF-8.
pub(crate) fn text(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

pub(crate) fn checked(cmd: &mut Command) -> Result<String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Could not launch {:?}", cmd.get_program()))?;
    let out = child.stdout.take().context("Missing runtime output")?;
    let err = child.stderr.take().context("Missing runtime errors")?;
    let out = thread::spawn(move || drain(out, OUTPUT_CAP));
    let err = thread::spawn(move || drain(err, OUTPUT_CAP));
    let start = Instant::now();
    let mut waited = Duration::ZERO;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > COMMAND_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "Runtime command timed out after {} seconds",
                COMMAND_TIMEOUT.as_secs()
            );
        }
        // Most runtime calls finish in tens of milliseconds, so poll finely
        // at first, then back off to keep long pulls quiet.
        let step = if waited < Duration::from_millis(50) {
            Duration::from_millis(1)
        } else if waited < Duration::from_secs(2) {
            Duration::from_millis(5)
        } else {
            Duration::from_millis(25)
        };
        thread::sleep(step);
        waited += step;
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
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
}
