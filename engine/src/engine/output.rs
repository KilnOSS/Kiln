use anyhow::{bail, ensure, Context, Result};
use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    path::Path,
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
/// Read size for draining a runtime pipe. 64 KiB matches the usual pipe
/// capacity, so a large listing takes a handful of reads instead of dozens of
/// 16 KiB trips through `poll`.
const IO_BUFFER: usize = 64 * 1024;

/// Bounded accumulator for one stream. `tail` selects whether the first or
/// the last bytes survive the cap.
///
/// Head output is the common case and lives in a plain `Vec` so each read is
/// one slice copy. Tail output uses a fixed ring buffer, copying chunks with
/// slice operations instead of pushing a byte at a time.
struct Sink {
    buf: Vec<u8>,
    start: usize,
    len: usize,
    cap: usize,
    tail: bool,
    truncated: bool,
}

impl Sink {
    fn new(cap: usize, tail: bool) -> Self {
        // Most replies are a few KiB; grow only when a chatty command needs it.
        let buf = if tail {
            vec![0; cap]
        } else {
            // Starting larger than a few KiB avoids repeated reallocations
            // while copying a listing; short replies still leave the tail of
            // the allocation untouched.
            Vec::with_capacity(cap.min(IO_BUFFER))
        };
        Self {
            buf,
            start: 0,
            len: 0,
            cap,
            tail,
            truncated: false,
        }
    }

    fn len(&self) -> usize {
        if self.tail {
            self.len
        } else {
            self.buf.len()
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let room = self.cap - self.len();
        self.truncated |= chunk.len() > room;
        if !self.tail {
            self.buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
            return;
        }
        if chunk.len() >= self.cap {
            if self.cap > 0 {
                self.buf[..self.cap].copy_from_slice(&chunk[chunk.len() - self.cap..]);
            }
            self.start = 0;
            self.len = self.cap;
            return;
        }
        // The chunk is shorter than the ring, so cap is at least 2 here.
        let overflow = chunk.len().saturating_sub(room);
        if overflow > 0 {
            self.start = (self.start + overflow) % self.cap;
            self.len -= overflow;
        }
        let position = (self.start + self.len) % self.cap;
        let first = (self.cap - position).min(chunk.len());
        self.buf[position..position + first].copy_from_slice(&chunk[..first]);
        if first < chunk.len() {
            let rest = chunk.len() - first;
            self.buf[..rest].copy_from_slice(&chunk[first..]);
        }
        self.len += chunk.len();
    }

    fn finish(self) -> Vec<u8> {
        const MARKER: &[u8] = b"[output truncated by Kiln]\n";
        if !self.tail {
            let mut kept = self.buf;
            if self.truncated {
                kept.extend_from_slice(b"\n[output truncated by Kiln]\n");
            }
            return kept;
        }
        let prefix = usize::from(self.truncated) * MARKER.len();
        let mut out = Vec::with_capacity(prefix + self.len);
        if self.truncated {
            out.extend_from_slice(MARKER);
        }
        if self.len > 0 {
            let first = (self.cap - self.start).min(self.len);
            out.extend_from_slice(&self.buf[self.start..self.start + first]);
            if first < self.len {
                out.extend_from_slice(&self.buf[..self.len - first]);
            }
        }
        out
    }
}

/// Head-keeping drain. The runtime paths now use [`collect`], which keeps the
/// head inline; this remains for the bounded-output tests.
#[cfg(test)]
pub(crate) fn drain<R: Read>(mut r: R, cap: usize) -> Vec<u8> {
    let mut sink = Sink::new(cap, false);
    let mut buf = [0u8; IO_BUFFER];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => sink.push(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    sink.finish()
}

/// Like [`drain`], but keeps the last `cap` bytes instead of the first.
///
/// A registry or daemon error is printed at the end of its output, after
/// progress lines; keeping the head would hide exactly the useful part. The
/// pipe is still drained completely so the child never blocks.
pub(crate) fn drain_tail<R: Read>(mut r: R, cap: usize) -> Vec<u8> {
    let mut sink = Sink::new(cap, true);
    let mut buf = [0u8; IO_BUFFER];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => sink.push(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    sink.finish()
}

/// Convert child output without copying valid UTF-8.
pub(crate) fn text(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

enum ReadOutcome {
    /// Bytes were read; more may already be waiting.
    Data,
    /// The (nonblocking) pipe is drained for now; keep polling it.
    Again,
    /// EOF or a real error: stop polling this descriptor.
    Closed,
}

/// Read once into `sink`.
fn read_once<R: Read>(stream: &mut R, sink: &mut Sink, buf: &mut [u8]) -> ReadOutcome {
    loop {
        match stream.read(buf) {
            Ok(0) => return ReadOutcome::Closed,
            Ok(n) => {
                sink.push(&buf[..n]);
                return ReadOutcome::Data;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => return ReadOutcome::Again,
            Err(_) => return ReadOutcome::Closed,
        }
    }
}

/// Reads per ready event before returning to the poll loop: enough that a
/// 64 KiB pipe drains in a handful of reads, bounded so the deadline and
/// exit checks still run under a continuous flood (64 × 64 KiB = 4 MiB).
const MAX_DRAIN_READS: usize = 64;

/// Drain a ready stream until it would block. Returns whether the stream is
/// still open. Requires a nonblocking descriptor (see [`collect`]).
fn drain_ready<R: Read>(stream: &mut R, sink: &mut Sink, buf: &mut [u8]) -> bool {
    for _ in 0..MAX_DRAIN_READS {
        match read_once(stream, sink, buf) {
            ReadOutcome::Data => {}
            ReadOutcome::Again => return true,
            ReadOutcome::Closed => return false,
        }
    }
    true
}

fn set_nonblocking(fd: i32) {
    // SAFETY: plain fcntl flag reads/writes on a descriptor we own.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 {
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
}

/// Drain what is left after the child exited, without blocking: a grandchild
/// may still hold the write end open, and the old drainer threads would have
/// waited on it forever.
fn drain_rest<R: Read>(stream: &mut R, fd: i32, sink: &mut Sink, buf: &mut [u8]) {
    set_nonblocking(fd);
    loop {
        match stream.read(buf) {
            Ok(0) => break,
            Ok(n) => sink.push(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
}

/// Run `child` to completion while one poll loop drains both pipes and
/// enforces the deadline. This replaces two drainer threads plus a watchdog:
/// the calling thread waits in `poll`, so nothing is copied in userspace
/// between threads and an idle command costs one sleeping thread, not three.
///
/// Returns the exit status, stdout, stderr and whether the deadline killed it.
fn collect(
    child: &mut std::process::Child,
    timeout: Duration,
    stdout_cap: usize,
    stderr_cap: usize,
    stderr_tail: bool,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>, bool)> {
    use std::os::fd::AsRawFd;
    // Either stream may be absent: a caller can hand stdout straight to a
    // file, and then there is nothing to poll for it.
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let out_fd = out.as_ref().map_or(-1, |stream| stream.as_raw_fd());
    let err_fd = err.as_ref().map_or(-1, |stream| stream.as_raw_fd());
    // `poll` is the only thing that may wait. With both pipes nonblocking a
    // ready event drains to `WouldBlock` in one pass (see `drain_ready`)
    // instead of a poll round-trip per buffer, and no read can block past
    // the deadline. The flags die with these descriptors when `collect`
    // returns; the child's write ends are separate open descriptions.
    if out.is_some() {
        set_nonblocking(out_fd);
    }
    if err.is_some() {
        set_nonblocking(err_fd);
    }
    let mut out_sink = Sink::new(stdout_cap, false);
    let mut err_sink = Sink::new(stderr_cap, stderr_tail);
    let mut buf = [0u8; IO_BUFFER];
    let deadline = Instant::now() + timeout;
    let (mut out_open, mut err_open) = (out.is_some(), err.is_some());
    let mut timed_out = false;
    // Short slice right after any activity so a just-exited child is noticed
    // promptly; back off while nothing happens so a long quiet command does
    // not wake dozens of times a second.
    let mut slice = Duration::from_millis(1);
    // Rebuilt in place each pass from the open flags; only `fd`/`revents`
    // change, so the entries themselves are allocated once.
    let mut fds = [
        libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            // Signal directly instead of spawning `/bin/kill`.
            let _ = child.kill();
            break child.wait()?;
        }
        let wait = (deadline - now).min(slice);
        fds[0].fd = if out_open { out_fd } else { -1 };
        fds[0].revents = 0;
        fds[1].fd = if err_open { err_fd } else { -1 };
        fds[1].revents = 0;
        let millis = wait.as_millis().max(1).min(i32::MAX as u128) as i32;
        // SAFETY: two valid pollfd entries, and poll only writes revents.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, millis) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            bail!("Could not read runtime output: {error}");
        }
        if out_open && fds[0].revents != 0 {
            if let Some(stream) = out.as_mut() {
                out_open = drain_ready(stream, &mut out_sink, &mut buf);
            }
        }
        if err_open && fds[1].revents != 0 {
            if let Some(stream) = err.as_mut() {
                err_open = drain_ready(stream, &mut err_sink, &mut buf);
            }
        }
        slice = if ready > 0 {
            Duration::from_millis(1)
        } else {
            (slice * 2).min(Duration::from_millis(200))
        };
    };
    if let Some(stream) = out.as_mut() {
        drain_rest(stream, out_fd, &mut out_sink, &mut buf);
    }
    if let Some(stream) = err.as_mut() {
        drain_rest(stream, err_fd, &mut err_sink, &mut buf);
    }
    Ok((status, out_sink.finish(), err_sink.finish(), timed_out))
}

fn timeout_error(timeout: Duration) -> anyhow::Error {
    anyhow::anyhow!(
        "Runtime command timed out after {} seconds",
        timeout.as_secs_f64()
    )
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
    let (status, stdout, stderr, timed_out) =
        collect(&mut child, timeout, PROBE_CAP, PROBE_CAP, true)?;
    Ok(Captured {
        code: if timed_out { None } else { status.code() },
        stdout: text(stdout),
        stderr: text(stderr),
        timed_out,
    })
}

pub(crate) fn checked(cmd: &mut Command) -> Result<String> {
    checked_with_timeout(cmd, COMMAND_TIMEOUT)
}

/// [`checked`] with the child's stdout written straight to `path`. There is no
/// pipe and no in-memory copy, so a binary archive is neither bounded nor
/// corrupted by the text cap; only stderr is collected for the error message.
pub(crate) fn checked_to_file(cmd: &mut Command, path: &Path) -> Result<()> {
    let file =
        File::create(path).with_context(|| format!("Could not create {}", path.display()))?;
    cmd.stdout(Stdio::from(file)).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Could not launch {:?}", cmd.get_program()))?;
    let (status, _, stderr, timed_out) =
        collect(&mut child, COMMAND_TIMEOUT, 0, OUTPUT_CAP, false)?;
    ensure!(!timed_out, timeout_error(COMMAND_TIMEOUT));
    ensure!(
        status.success(),
        "{} {}",
        status,
        String::from_utf8_lossy(&stderr).trim()
    );
    Ok(())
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
    // The scoped writer borrows `input` instead of copying it into an owned
    // buffer for a `'static` thread; the scope joins it before returning.
    // A small stack suffices: the thread only forwards pipe bytes.
    thread::scope(|scope| {
        let writer = thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn_scoped(scope, move || {
                let _ = stdin.write_all(input);
            })
            .expect("spawn worker thread");
        let result = collect(&mut child, timeout, OUTPUT_CAP, OUTPUT_CAP, false);
        let _ = writer.join();
        let (status, stdout, stderr, timed_out) = result?;
        ensure!(!timed_out, timeout_error(timeout));
        ensure!(
            status.success(),
            "{} {}",
            status,
            String::from_utf8_lossy(&stderr).trim()
        );
        Ok(text(stdout))
    })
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
    let (status, stdout, stderr, timed_out) =
        collect(&mut child, timeout, OUTPUT_CAP, OUTPUT_CAP, keep_tail)?;
    ensure!(!timed_out, timeout_error(timeout));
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
    fn tail_matches_suffix_across_chunk_boundaries() {
        let input: Vec<u8> = (0..=255).collect();
        for cap in [0, 1, 7, 16, 256] {
            for size in [1, 3, 7, 16, 17, 256] {
                let mut sink = Sink::new(cap, true);
                for chunk in input.chunks(size) {
                    sink.push(chunk);
                    assert!(sink.len() <= cap);
                }
                let mut expected = Vec::new();
                if input.len() > cap {
                    expected.extend_from_slice(b"[output truncated by Kiln]\n");
                }
                expected.extend_from_slice(&input[input.len() - cap..]);
                assert_eq!(sink.finish(), expected, "cap={cap}, size={size}");
            }
        }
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
