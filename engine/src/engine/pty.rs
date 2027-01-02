//! Interactive PTY relay.
//!
//! The engine allocates the local PTY, spawns the runtime child with the
//! replica on its stdin/stdout/stderr, and relays bytes as NDJSON frames
//! (`frame.rs`). It is deliberately one thread: `poll` over stdin, the PTY,
//! and a self-pipe fed by signal handlers. Keeping `fork`/`posix_spawn` and
//! terminal ioctls out of the SwiftUI process is the point of doing it here.

use crate::engine::frame::{self, Input};
use crate::providers::interactive_command;
use anyhow::{Context, Result};
use std::{
    collections::VecDeque,
    ffi::{CString, OsString},
    io::{self, Write},
    os::{fd::RawFd, unix::ffi::OsStrExt},
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
    time::{Duration, Instant},
};

/// Stop reading the PTY while this much input is still waiting to be written.
const INPUT_HIGH: usize = 128 * 1024;
/// Read size per PTY chunk; also the decoded cap of one `out` frame.
const READ_CHUNK: usize = 16 * 1024;
/// Grace period before HUP escalates to TERM, then to KILL.
const TERM_AFTER: Duration = Duration::from_secs(2);
const KILL_AFTER: Duration = Duration::from_secs(4);

/// macOS declares `POSIX_SPAWN_SETSID` in `sys/spawn.h` but the libc crate does
/// not expose it. It makes the child a session leader so the PTY can be its
/// terminal and `kill(-pid, ...)` reaches its whole group.
const POSIX_SPAWN_SETSID: libc::c_short = 0x0400;

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);
static TERMINATE: AtomicBool = AtomicBool::new(false);
static CHILD_CHANGED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(signal: libc::c_int) {
    // Async-signal-safe only: atomics plus one byte into the self-pipe.
    if signal == libc::SIGCHLD {
        CHILD_CHANGED.store(true, Ordering::SeqCst);
    } else {
        TERMINATE.store(true, Ordering::SeqCst);
    }
    let fd = SIGNAL_PIPE.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = 1u8;
        unsafe { libc::write(fd, &byte as *const u8 as *const _, 1) };
    }
}

fn install_handlers() {
    unsafe {
        let ignore = libc::SIG_IGN;
        libc::signal(libc::SIGPIPE, ignore);
        for signal in [libc::SIGCHLD, libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            libc::signal(signal, on_signal as *const () as libc::sighandler_t);
        }
    }
}

/// Closes a descriptor exactly once.
struct Fd(RawFd);

impl Drop for Fd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe { libc::close(self.0) };
            self.0 = -1;
        }
    }
}

/// Owns the signal pipe for the life of a session.
struct SignalPipe {
    read: Fd,
    write: Fd,
}

impl Drop for SignalPipe {
    fn drop(&mut self) {
        // The descriptors themselves close through `Fd`.
        let _ = (&self.read, &self.write);
        SIGNAL_PIPE.store(-1, Ordering::SeqCst);
    }
}

fn last_error(context: &'static str) -> anyhow::Error {
    anyhow::Error::from(io::Error::last_os_error()).context(context)
}

fn add_flags(fd: RawFd, flags: libc::c_int) -> Result<()> {
    let current = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if current < 0 {
        return Err(last_error("Could not read descriptor flags"));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, current | flags) } < 0 {
        return Err(last_error("Could not set descriptor flags"));
    }
    Ok(())
}

fn set_cloexec(fd: RawFd) -> Result<()> {
    let current = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if current < 0 {
        return Err(last_error("Could not read descriptor flags"));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, current | libc::FD_CLOEXEC) } < 0 {
        return Err(last_error("Could not set close-on-exec"));
    }
    Ok(())
}

fn signal_pipe() -> Result<SignalPipe> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(last_error("Could not create the signal pipe"));
    }
    for fd in fds {
        add_flags(fd, libc::O_NONBLOCK)?;
        set_cloexec(fd)?;
    }
    SIGNAL_PIPE.store(fds[1], Ordering::SeqCst);
    Ok(SignalPipe {
        read: Fd(fds[0]),
        write: Fd(fds[1]),
    })
}

/// The argv/envp the child needs, kept alive until `posix_spawn` returns.
struct Spawn {
    program: CString,
    argv: Vec<CString>,
    env: Vec<CString>,
}

impl Spawn {
    fn new(program: &std::ffi::OsStr, args: &[OsString]) -> Result<Self> {
        let program = CString::new(program.as_bytes()).context("Invalid program name")?;
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push(program.clone());
        for arg in args {
            argv.push(CString::new(arg.as_bytes()).context("Invalid argument")?);
        }
        // Inherit the app's environment but pin TERM: the remote shell must not
        // inherit a GUI process's missing or unusual terminal type.
        let mut env = Vec::new();
        for (key, value) in std::env::vars_os() {
            if key == "TERM" {
                continue;
            }
            let mut entry = key.as_bytes().to_vec();
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            if let Ok(entry) = CString::new(entry) {
                env.push(entry);
            }
        }
        env.push(CString::new("TERM=xterm-256color").unwrap());
        Ok(Self { program, argv, env })
    }

    fn argv(&self) -> Vec<*mut libc::c_char> {
        let mut pointers: Vec<*mut libc::c_char> = self
            .argv
            .iter()
            .map(|arg| arg.as_ptr() as *mut libc::c_char)
            .collect();
        pointers.push(std::ptr::null_mut());
        pointers
    }

    fn env(&self) -> Vec<*mut libc::c_char> {
        let mut pointers: Vec<*mut libc::c_char> = self
            .env
            .iter()
            .map(|entry| entry.as_ptr() as *mut libc::c_char)
            .collect();
        pointers.push(std::ptr::null_mut());
        pointers
    }
}

fn set_size(fd: RawFd, cols: u16, rows: u16) {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) };
}

/// Spawn the runtime on the replica and return (pid, primary).
fn spawn(cmd: &mut std::process::Command, cols: u16, rows: u16) -> Result<(libc::pid_t, Fd)> {
    let mut primary: libc::c_int = -1;
    let mut replica: libc::c_int = -1;
    let mut size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe {
        libc::openpty(
            &mut primary,
            &mut replica,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    } != 0
    {
        return Err(last_error("Could not allocate a terminal"));
    }
    let primary = Fd(primary);
    let replica = Fd(replica);

    // Raw mode: the container's TTY does canonicalization and signal
    // generation, so Ctrl-C reaches it as byte 0x03 instead of killing the
    // engine.
    unsafe {
        let mut term: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(replica.0, &mut term) == 0 {
            libc::cfmakeraw(&mut term);
            term.c_iflag |= libc::IUTF8;
            libc::tcsetattr(replica.0, libc::TCSANOW, &term);
        }
    }

    let program = cmd.get_program().to_owned();
    let args: Vec<OsString> = cmd.get_args().map(|arg| arg.to_owned()).collect();
    let spawn = Spawn::new(&program, &args)?;
    let argv = spawn.argv();
    let env = spawn.env();

    let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
    let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
    let mut pid: libc::pid_t = 0;
    // posix_spawn does not inherit Command's current_dir on its own; without
    // this a relative path (ssh's key, known_hosts) resolves against the
    // engine's directory instead of the one the caller set.
    let cwd = cmd
        .get_current_dir()
        .and_then(|dir| std::ffi::CString::new(dir.as_os_str().as_bytes()).ok());
    unsafe {
        libc::posix_spawn_file_actions_init(&mut actions);
        for target in [0, 1, 2] {
            libc::posix_spawn_file_actions_adddup2(&mut actions, replica.0, target);
        }
        libc::posix_spawn_file_actions_addclose(&mut actions, replica.0);
        libc::posix_spawn_file_actions_addclose(&mut actions, primary.0);
        if let Some(cwd) = &cwd {
            libc::posix_spawn_file_actions_addchdir_np(&mut actions, cwd.as_ptr());
        }

        libc::posix_spawnattr_init(&mut attr);
        libc::posix_spawnattr_setflags(
            &mut attr,
            POSIX_SPAWN_SETSID
                | (libc::POSIX_SPAWN_SETSIGDEF | libc::POSIX_SPAWN_SETSIGMASK) as libc::c_short,
        );
        let mut defaults: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut defaults);
        for signal in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGPIPE,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
        ] {
            libc::sigaddset(&mut defaults, signal);
        }
        libc::posix_spawnattr_setsigdefault(&mut attr, &defaults);
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::posix_spawnattr_setsigmask(&mut attr, &mask);
    }
    let result = unsafe {
        libc::posix_spawn(
            &mut pid,
            spawn.program.as_ptr(),
            &actions,
            &attr,
            argv.as_ptr(),
            env.as_ptr(),
        )
    };
    unsafe {
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attr);
    }
    drop(replica);
    if result != 0 {
        return Err(anyhow::Error::from(io::Error::from_raw_os_error(result))
            .context("Could not start the runtime shell"));
    }
    add_flags(primary.0, libc::O_NONBLOCK)?;
    Ok((pid, primary))
}

fn emit(line: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(line.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// [`emit`] for a frame already encoded into a scratch byte buffer.
fn emit_bytes(line: &[u8]) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(line);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn exit_code(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

fn reap(pid: libc::pid_t, blocking: bool) -> Option<i32> {
    let mut status: libc::c_int = 0;
    let flags = if blocking { 0 } else { libc::WNOHANG };
    let result = unsafe { libc::waitpid(pid, &mut status, flags) };
    (result == pid).then(|| exit_code(status))
}

fn signal_group(pid: libc::pid_t, signal: libc::c_int) {
    unsafe { libc::kill(-pid, signal) };
}

/// HUP, then TERM, then KILL, measured from the first request.
struct Teardown {
    started: Instant,
    stage: u8,
}

impl Teardown {
    fn begin(pid: libc::pid_t, slot: &mut Option<Self>) {
        if slot.is_none() {
            signal_group(pid, libc::SIGHUP);
            *slot = Some(Self {
                started: Instant::now(),
                stage: 0,
            });
        }
    }

    fn poll(&mut self, pid: libc::pid_t) {
        let elapsed = self.started.elapsed();
        if self.stage == 0 && elapsed >= TERM_AFTER {
            signal_group(pid, libc::SIGTERM);
            self.stage = 1;
        }
        if self.stage == 1 && elapsed >= KILL_AFTER {
            signal_group(pid, libc::SIGKILL);
            self.stage = 2;
        }
    }
}

enum Read {
    Data(usize),
    Again,
    Eof,
}

fn read_fd(fd: RawFd, buffer: &mut [u8]) -> Read {
    let n = unsafe { libc::read(fd, buffer.as_mut_ptr() as *mut _, buffer.len()) };
    if n > 0 {
        return Read::Data(n as usize);
    }
    if n == 0 {
        return Read::Eof;
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // The replica side is gone: the terminal has no more writers.
        Some(libc::EIO) | Some(libc::EBADF) => Read::Eof,
        _ if error.kind() == io::ErrorKind::WouldBlock => Read::Again,
        _ => Read::Eof,
    }
}

/// Assembles newline-terminated input lines with a hard cap. Returns complete
/// lines; an over-long line is reported once and its remainder skipped.
struct LineBuffer {
    pending: Vec<u8>,
    skipping: bool,
}

impl LineBuffer {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            skipping: false,
        }
    }

    fn push(&mut self, data: &[u8]) -> (Vec<Vec<u8>>, bool) {
        let mut lines = Vec::new();
        let mut overflow = false;
        let mut position = 0;
        while position < data.len() {
            let rest = &data[position..];
            let room = frame::MAX_LINE - self.pending.len();
            match frame::find_newline(rest) {
                Some(offset) => {
                    let segment = &rest[..offset];
                    if self.skipping {
                        self.skipping = false;
                    } else if segment.len() <= room {
                        if self.pending.is_empty() {
                            lines.push(segment.to_vec());
                        } else {
                            self.pending.extend_from_slice(segment);
                            lines.push(std::mem::take(&mut self.pending));
                        }
                    } else {
                        // Over-long line: the byte that would exceed the cap
                        // drops the buffered part, reports overflow once, and
                        // the rest of the line is skipped to its newline.
                        self.pending.clear();
                        overflow = true;
                    }
                    position += offset + 1;
                }
                None => {
                    if !self.skipping {
                        if rest.len() <= room {
                            self.pending.extend_from_slice(rest);
                        } else {
                            self.pending.clear();
                            self.skipping = true;
                            overflow = true;
                        }
                    }
                    break;
                }
            }
        }
        (lines, overflow)
    }
}

fn relay(pid: libc::pid_t, primary: &Fd, signal: &SignalPipe) -> i32 {
    let mut input: VecDeque<u8> = VecDeque::new();
    let mut lines = LineBuffer::new();
    let mut stdin_open = true;
    let mut pty_open = true;
    let mut child: Option<i32> = None;
    let mut teardown: Option<Teardown> = None;
    let mut buffer = [0u8; READ_CHUNK];
    // Reused every pass: the `out` frame buffer keeps its allocation across
    // chunks instead of a fresh String per read, and the poll entries are a
    // fixed stack slice (stdin, PTY, signal pipe) rebuilt in place.
    let mut frame_buffer: Vec<u8> = Vec::with_capacity(READ_CHUNK.div_ceil(3) * 4 + 10);
    let mut fds: [libc::pollfd; 3] = std::array::from_fn(|_| libc::pollfd {
        fd: -1,
        events: 0,
        revents: 0,
    });
    let mut kinds = [0u8; 3];

    loop {
        if let Some(teardown) = teardown.as_mut() {
            teardown.poll(pid);
        }
        if child.is_none() {
            child = reap(pid, false);
        }
        if child.is_some() {
            // The child is gone; drain what it left in the PTY, then finish.
            if pty_open {
                loop {
                    match read_fd(primary.0, &mut buffer) {
                        Read::Data(n) => {
                            frame::out_frame_into(&mut frame_buffer, &buffer[..n]);
                            emit_bytes(&frame_buffer);
                        }
                        Read::Again => break,
                        Read::Eof => break,
                    }
                }
            }
            break;
        }

        // `poll` needs a real array of `pollfd`; the parallel `kinds` slice
        // carries which source each entry belongs to. Casting a vector of
        // tuples would hand poll garbage layout and spin on POLLNVAL.
        let mut count = 0;
        if stdin_open && input.len() < INPUT_HIGH {
            kinds[count] = 0;
            fds[count] = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            count += 1;
        }
        if pty_open {
            let mut events = libc::POLLIN;
            if !input.is_empty() {
                events |= libc::POLLOUT;
            }
            kinds[count] = 1;
            fds[count] = libc::pollfd {
                fd: primary.0,
                events,
                revents: 0,
            };
            count += 1;
        }
        kinds[count] = 2;
        fds[count] = libc::pollfd {
            fd: signal.read.0,
            events: libc::POLLIN,
            revents: 0,
        };
        count += 1;

        let ready = unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, 200) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        for (kind, poll) in kinds[..count].iter().zip(&fds[..count]) {
            let revents = poll.revents;
            if revents == 0 {
                continue;
            }
            match kind {
                0 => match read_fd(0, &mut buffer) {
                    Read::Data(n) => {
                        let (complete, overflow) = lines.push(&buffer[..n]);
                        if overflow {
                            emit(&frame::error_frame("Input frame is too long"));
                            stdin_open = false;
                            Teardown::begin(pid, &mut teardown);
                        }
                        for line in complete {
                            match frame::decode_input(&line) {
                                Ok(Input::Data(data)) => input.extend(data),
                                Ok(Input::Resize { cols, rows }) => {
                                    set_size(primary.0, cols, rows);
                                    signal_group(pid, libc::SIGWINCH);
                                }
                                Ok(Input::Close) => {
                                    stdin_open = false;
                                    Teardown::begin(pid, &mut teardown);
                                }
                                Ok(Input::Ignored) => {}
                                Err(error) => {
                                    emit(&frame::error_frame(&format!("{error:#}")));
                                    stdin_open = false;
                                    Teardown::begin(pid, &mut teardown);
                                }
                            }
                        }
                    }
                    Read::Again => {}
                    Read::Eof => {
                        stdin_open = false;
                        Teardown::begin(pid, &mut teardown);
                    }
                },
                1 => {
                    if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                        match read_fd(primary.0, &mut buffer) {
                            Read::Data(n) => {
                                frame::out_frame_into(&mut frame_buffer, &buffer[..n]);
                                emit_bytes(&frame_buffer);
                            }
                            Read::Again => {}
                            Read::Eof => pty_open = false,
                        }
                    }
                    if revents & libc::POLLOUT != 0 {
                        while !input.is_empty() {
                            let (slice, _) = input.as_slices();
                            let n = unsafe {
                                libc::write(primary.0, slice.as_ptr() as *const _, slice.len())
                            };
                            if n > 0 {
                                input.drain(..n as usize);
                            } else {
                                break;
                            }
                        }
                    }
                }
                2 => {
                    let mut drain = [0u8; 64];
                    while unsafe {
                        libc::read(signal.read.0, drain.as_mut_ptr() as *mut _, drain.len())
                    } > 0
                    {}
                    if CHILD_CHANGED.swap(false, Ordering::SeqCst) && child.is_none() {
                        child = reap(pid, false);
                    }
                    if TERMINATE.swap(false, Ordering::SeqCst) {
                        stdin_open = false;
                        Teardown::begin(pid, &mut teardown);
                    }
                }
                _ => {}
            }
        }
    }

    // Every path reaps the child: a signalled engine must not leave a runtime
    // process behind.
    let code = child.unwrap_or_else(|| {
        signal_group(pid, libc::SIGKILL);
        reap(pid, true).unwrap_or(1)
    });
    emit(&frame::exit_frame(code));
    code
}

fn session(cmd: &mut std::process::Command) -> Result<i32> {
    let pipe = signal_pipe()?;
    install_handlers();
    let (pid, primary) = spawn(cmd, 80, 24)?;
    Ok(relay(pid, &primary, &pipe))
}

/// Run an interactive shell for `id`. Argument validation errors return
/// `Err`; anything that fails once the session exists is reported in-band as
/// an `error` frame followed by `exit`, so the app always sees a terminal
/// status instead of a silent EOF.
/// Run an already-built command in a PTY. The guest debug shell uses it with
/// an interactive `ssh -t`.
pub(crate) fn run_command(cmd: &mut std::process::Command) -> Result<i32> {
    session(cmd)
}

pub(crate) fn run(docker: bool, id: &str, command: Option<&str>) -> Result<i32> {
    let mut cmd = interactive_command(docker, id, command)?;
    match session(&mut cmd) {
        Ok(code) => Ok(code),
        Err(error) => {
            emit(&frame::error_frame(&format!("{error:#}")));
            emit(&frame::exit_frame(1));
            Ok(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_lines_survive_chunk_boundaries() {
        let mut lines = LineBuffer::new();
        let (complete, overflow) = lines.push(b"{\"in\":\"a\"}\n{\"cl");
        assert!(!overflow);
        assert_eq!(complete, [b"{\"in\":\"a\"}".to_vec()]);
        let (complete, _) = lines.push(b"ose\":true}\n");
        assert_eq!(complete, [b"{\"close\":true}".to_vec()]);
    }

    #[test]
    fn oversized_input_lines_are_skipped_not_buffered() {
        let mut lines = LineBuffer::new();
        let mut data = vec![b'x'; frame::MAX_LINE + 8];
        data.push(b'\n');
        data.extend_from_slice(b"ok\n");
        let (complete, overflow) = lines.push(&data);
        assert!(overflow);
        assert_eq!(complete, [b"ok".to_vec()]);
    }

    #[test]
    fn lines_at_exactly_the_cap_still_decode() {
        // A line of exactly MAX_LINE bytes fits; one more byte overflows.
        let mut lines = LineBuffer::new();
        let mut data = vec![b'x'; frame::MAX_LINE];
        data.push(b'\n');
        let (complete, overflow) = lines.push(&data);
        assert!(!overflow);
        assert_eq!(complete.len(), 1);
        assert_eq!(complete[0].len(), frame::MAX_LINE);

        let mut lines = LineBuffer::new();
        let (complete, overflow) = lines.push(&vec![b'x'; frame::MAX_LINE - 2]);
        assert!(complete.is_empty() && !overflow);
        let (complete, overflow) = lines.push(b"ab\n");
        assert!(!overflow);
        assert_eq!(complete[0].len(), frame::MAX_LINE);

        let mut lines = LineBuffer::new();
        let _ = lines.push(&vec![b'x'; frame::MAX_LINE - 2]);
        let (complete, overflow) = lines.push(b"abc\ntail\n");
        assert!(overflow);
        assert_eq!(complete, [b"tail".to_vec()]);
        // Overflow without a newline keeps skipping into the next chunk.
        let mut lines = LineBuffer::new();
        let (complete, overflow) = lines.push(&vec![b'x'; frame::MAX_LINE + 1]);
        assert!(complete.is_empty() && overflow);
        let (complete, overflow) = lines.push(b"more\nok\n");
        assert!(!overflow);
        assert_eq!(complete, [b"ok".to_vec()]);
    }

    #[test]
    fn exit_status_mapping() {
        assert_eq!(exit_code(0), 0);
        assert_eq!(exit_code(1 << 8), 1);
        assert_eq!(exit_code(libc::SIGTERM), 128 + libc::SIGTERM);
        assert_eq!(exit_code(libc::SIGKILL), 137);
    }
}
