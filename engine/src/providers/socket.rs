//! Kiln-owned Docker API socket for the Docker guest.
//!
//! `socket` starts one detached `ssh -N -L` stream-local forward from
//! `~/.kiln/docker.sock` to the guest `/var/run/docker.sock`; `socket-stop`
//! terminates it. The pidfile is the only authorization to signal a process,
//! and every existing path is inspected with `lstat` before it is used or
//! removed. There is no TCP listener: the filesystem is the authentication.
//!
//! Access to the socket is root-equivalent inside the guest. The Docker API
//! can start a privileged container, so this is a single-user convenience, not
//! a sandbox.

use super::vm;
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const SOCKET: &str = "docker.sock";
/// Used only when the full path would not fit in `sockaddr_un.sun_path`.
const FALLBACK_SOCKET: &str = "d.sock";
const PIDFILE: &str = "docker.sock.pid";
const LOGFILE: &str = "docker.sock.log";
const GUEST_SOCKET: &str = "/var/run/docker.sock";
/// macOS `sockaddr_un.sun_path`, including the trailing NUL.
const SUN_PATH_MAX: usize = 104;
/// macOS `O_NOFOLLOW`.
const O_NOFOLLOW: i32 = 0x0100;
const READY_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const STEP: Duration = Duration::from_millis(100);
/// Back off after the first probes: once the socket exists but the tunnel is
/// still warming up, each attempt costs a full HTTP round trip, so polling it
/// ten times a second is wasted work.
const MAX_STEP: Duration = Duration::from_millis(500);

extern "C" {
    fn geteuid() -> u32;
}

fn euid() -> u32 {
    // SAFETY: geteuid has no arguments, cannot fail and touches no memory.
    unsafe { geteuid() }
}

/// One socket path, chosen only by length so `ssh` never sees a truncated path.
fn select_socket(home: &Path) -> Result<PathBuf> {
    for name in [SOCKET, FALLBACK_SOCKET] {
        let path = home.join(name);
        if path.as_os_str().as_bytes().len() < SUN_PATH_MAX {
            return Ok(path);
        }
    }
    bail!(
        "The Docker socket path under {} is too long for a Unix socket ({} bytes maximum)",
        home.display(),
        SUN_PATH_MAX - 1
    )
}

/// The state of the socket and its recorded tunnel.
#[derive(Debug, PartialEq, Eq)]
enum State {
    Ready(u32),
    Broken(u32),
    Stale,
    Absent,
    Conflict(String),
}

/// Read a pidfile only when it is an owner-owned regular file with no group or
/// other access. Anything else is treated as absent, never as authority.
fn read_private(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.uid() != euid() || meta.mode() & 0o077 != 0 {
        return None;
    }
    fs::read_to_string(path).ok()
}

/// A ps command line is ours only when it names our ssh binary and our exact
/// forward as whole words. A recycled PID therefore never authorizes a kill.
fn tunnel_command(command: &str, socket: &Path) -> bool {
    let whole_word = |needle: &str| {
        command.match_indices(needle).any(|(index, _)| {
            let before = command[..index].chars().next_back();
            let after = command[index + needle.len()..].chars().next();
            before.is_none_or(char::is_whitespace) && after.is_none_or(char::is_whitespace)
        })
    };
    whole_word("/usr/bin/ssh") && whole_word(&format!("-L {}:{GUEST_SOCKET}", socket.display()))
}

fn is_our_tunnel(pid: u32, socket: &Path) -> bool {
    Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .is_some_and(|command| tunnel_command(&command, socket))
}

/// The recorded pid, trusted only while it is alive and still our tunnel.
fn recorded_pid(pidfile: &Path, socket: &Path) -> Option<u32> {
    let pid = vm::parse_pid(&read_private(pidfile)?)?;
    (vm::process_exists(pid) && is_our_tunnel(pid, socket)).then_some(pid)
}

/// Only an owner-owned, owner-only socket is ever used or removed. Symlinks,
/// foreign files, loose modes and a missing path all fail closed.
fn vet_socket(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("Could not inspect {}", path.display()))?;
    ensure!(
        meta.file_type().is_socket(),
        "{} is not a Unix socket",
        path.display()
    );
    ensure!(
        meta.uid() == euid(),
        "{} is owned by another user",
        path.display()
    );
    ensure!(
        meta.mode() & 0o077 == 0,
        "{} is accessible by group or other",
        path.display()
    );
    Ok(())
}

/// End-to-end probe: a connect alone is not proof, because `ssh` accepts the
/// local connection even when the remote channel cannot open.
fn ping(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    if stream
        .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut buf = [0u8; 64];
    matches!(stream.read(&mut buf), Ok(n) if buf[..n].starts_with(b"HTTP/1.1 200"))
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn probe(home: &Path, socket: &Path) -> Result<State> {
    let pid = recorded_pid(&home.join(PIDFILE), socket);
    let present = exists(socket);
    if present {
        vet_socket(socket)?;
    }
    let answers = present && ping(socket);
    Ok(match (pid, answers) {
        (Some(pid), true) => State::Ready(pid),
        (Some(pid), false) => State::Broken(pid),
        (None, true) => State::Conflict(format!(
            "{} is live but is not tracked by Kiln",
            socket.display()
        )),
        (None, false) if present => State::Stale,
        (None, false) => State::Absent,
    })
}

fn open_private(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("Could not open {}", path.display()))?;
    // `mode` only applies on creation, so force it on an existing file too.
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("Could not restrict {}", path.display()))?;
    Ok(file)
}

fn write_pidfile(home: &Path, pid: u32) -> Result<()> {
    let mut file = open_private(&home.join(PIDFILE))?;
    writeln!(file, "{pid}")?;
    file.sync_all()?;
    Ok(())
}

fn ensure_root(home: &Path) -> Result<()> {
    if !home.exists() {
        fs::create_dir_all(home)?;
    }
    let meta = fs::symlink_metadata(home)?;
    ensure!(meta.is_dir(), "{} is not a directory", home.display());
    ensure!(
        meta.uid() == euid(),
        "{} is owned by another user",
        home.display()
    );
    vm::restrict(home, 0o700)
}

/// The tunnel argv, as separate arguments, with the destination last.
fn tunnel_args(socket: &Path) -> Vec<String> {
    let mut args = vm::ssh_options("4");
    for value in [
        "-N".to_owned(),
        "-o".to_owned(),
        "ExitOnForwardFailure=yes".to_owned(),
        "-o".to_owned(),
        "StreamLocalBindUnlink=no".to_owned(),
        "-o".to_owned(),
        "StreamLocalBindMask=0177".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        "-o".to_owned(),
        "ControlMaster=no".to_owned(),
        "-o".to_owned(),
        "ControlPath=none".to_owned(),
        "-o".to_owned(),
        "LogLevel=ERROR".to_owned(),
        "-L".to_owned(),
        format!("{}:{GUEST_SOCKET}", socket.display()),
        "ubuntu@127.0.0.1".to_owned(),
    ] {
        args.push(value);
    }
    args
}

fn spawn_tunnel(home: &Path, socket: &Path) -> Result<Child> {
    let log = open_private(&home.join(LOGFILE))?;
    let mut command = Command::new("/usr/bin/ssh");
    command
        .current_dir(home)
        .env_clear()
        .env("HOME", home.parent().context("HOME has no parent")?)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .args(tunnel_args(socket))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    let child = command
        .spawn()
        .context("Could not start the Docker API tunnel")?;
    if let Err(error) = write_pidfile(home, child.id()) {
        signal(child.id(), "-TERM");
        return Err(error);
    }
    Ok(child)
}

fn wait_ready(child: &mut Child, socket: &Path) -> Result<()> {
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut step = STEP;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            bail!("The Docker API tunnel exited ({status})");
        }
        if let Ok(meta) = fs::symlink_metadata(socket) {
            if meta.file_type().is_socket() && ping(socket) {
                vet_socket(socket)?;
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "The Docker API socket did not become ready in {} seconds",
                READY_TIMEOUT.as_secs()
            );
        }
        std::thread::sleep(step);
        step = (step * 2).min(MAX_STEP);
    }
}

fn signal(pid: u32, signal: &str) {
    // Best effort: the process may exit between the check and the signal.
    let _ = Command::new("/bin/kill")
        .args([signal, &pid.to_string()])
        .stderr(Stdio::null())
        .status();
}

/// Stop only the pid recorded in the pidfile, after checking it is still ours.
fn stop_pid(pid: u32, socket: &Path) -> Result<()> {
    if !(vm::process_exists(pid) && is_our_tunnel(pid, socket)) {
        return Ok(());
    }
    signal(pid, "-TERM");
    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        if !vm::process_exists(pid) {
            return Ok(());
        }
        std::thread::sleep(STEP);
    }
    // Re-verify immediately before escalating.
    if vm::process_exists(pid) && is_our_tunnel(pid, socket) {
        signal(pid, "-KILL");
    }
    Ok(())
}

fn remove_socket(socket: &Path) -> Result<()> {
    match fs::symlink_metadata(socket) {
        Ok(_) => {
            vet_socket(socket)?;
            fs::remove_file(socket)
                .with_context(|| format!("Could not remove {}", socket.display()))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Remove the pidfile only when it is our own regular file.
fn remove_pidfile(home: &Path) -> Result<()> {
    let path = home.join(PIDFILE);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() && meta.uid() == euid() => {
            fs::remove_file(&path)
                .with_context(|| format!("Could not remove {}", path.display()))?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn log_tail(home: &Path) -> String {
    let raw = fs::read_to_string(home.join(LOGFILE)).unwrap_or_default();
    let tail: String = raw
        .chars()
        .rev()
        .take(2000)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if tail.trim().is_empty() {
        "The Docker API tunnel did not start".to_owned()
    } else {
        format!("The Docker API tunnel did not start: {}", tail.trim())
    }
}

fn started(socket: &Path, pid: u32) -> String {
    format!(
        "Docker API socket is running (pid {pid}) at unix://{}\n\
         export DOCKER_HOST=\"unix://{}\"\n\
         Warning: access to this socket is root-equivalent in the Docker guest.",
        socket.display(),
        socket.display()
    )
}

pub(crate) fn start() -> Result<String> {
    ensure!(vm::is_running(), "Start the Docker VM first");
    let home = vm::root()?;
    ensure_root(&home)?;
    let socket = select_socket(&home)?;
    match probe(&home, &socket)? {
        State::Ready(pid) => {
            return Ok(format!(
                "Docker API socket is already running (pid {pid}) at unix://{}",
                socket.display()
            ))
        }
        State::Conflict(reason) => bail!("Docker API socket conflict: {reason}"),
        State::Broken(pid) => {
            stop_pid(pid, &socket)?;
            remove_socket(&socket)?;
        }
        State::Stale => remove_socket(&socket)?,
        State::Absent => {}
    }
    // A pidfile without a live tunnel is stale too.
    remove_pidfile(&home)?;
    let mut child = spawn_tunnel(&home, &socket)?;
    let pid = child.id();
    if let Err(error) = wait_ready(&mut child, &socket) {
        let _ = stop_pid(pid, &socket);
        let _ = remove_socket(&socket);
        let _ = remove_pidfile(&home);
        return Err(error).with_context(|| log_tail(&home));
    }
    // Detach: dropping the handle leaves ssh running after the engine exits.
    drop(child);
    Ok(started(&socket, pid))
}

pub(crate) fn stop() -> Result<String> {
    let home = vm::root()?;
    let socket = select_socket(&home)?;
    match probe(&home, &socket)? {
        State::Ready(pid) | State::Broken(pid) => {
            stop_pid(pid, &socket)?;
            remove_socket(&socket)?;
        }
        State::Conflict(reason) => bail!("Docker API socket conflict: {reason}"),
        State::Stale => remove_socket(&socket)?,
        State::Absent => {}
    }
    remove_pidfile(&home)?;
    Ok("Docker API socket stopped".to_owned())
}

/// Best-effort cleanup for the VM shutdown path: never let a socket problem
/// block the poweroff, and never kill a process that is not ours.
pub(crate) fn stop_quietly() {
    let _ = stop();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::net::UnixListener,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_home(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // A Unix socket path is limited to 104 bytes, so the test root must be
        // short; the system temp directory is far too long on macOS.
        let dir = Path::new("/tmp").join(format!("ks-{}-{label}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn socket_paths_are_selected_by_length_only() {
        let short = Path::new("/Users/me/.kiln");
        assert_eq!(select_socket(short).unwrap(), short.join("docker.sock"));

        // Long enough that docker.sock overflows 104 bytes but d.sock fits.
        let medium = Path::new("/tmp").join("a".repeat(90));
        assert!(medium.join("docker.sock").as_os_str().as_bytes().len() >= SUN_PATH_MAX);
        assert!(medium.join("d.sock").as_os_str().as_bytes().len() < SUN_PATH_MAX);
        assert_eq!(select_socket(&medium).unwrap(), medium.join("d.sock"));

        let long = Path::new("/tmp").join("a".repeat(110));
        assert!(select_socket(&long).is_err());
    }

    #[test]
    fn only_our_exact_forward_counts() {
        let socket = Path::new("/Users/me/.kiln/docker.sock");
        let good = "/usr/bin/ssh -F /dev/null -N -L /Users/me/.kiln/docker.sock:/var/run/docker.sock ubuntu@127.0.0.1";
        assert!(tunnel_command(good, socket));
        for bad in [
            "/usr/bin/ssh -L /tmp/other.sock:/var/run/docker.sock ubuntu@127.0.0.1",
            "/bin/ssh -L /Users/me/.kiln/docker.sock:/var/run/docker.sock ubuntu@127.0.0.1",
            "/usr/bin/ssh -L /Users/me/.kiln/docker.sock:/tmp/docker.sock ubuntu@127.0.0.1",
            "",
        ] {
            assert!(!tunnel_command(bad, socket), "{bad:?}");
        }
    }

    #[test]
    fn pidfiles_must_be_private_and_owned() {
        let home = temp_home("pid");
        let path = home.join(PIDFILE);
        fs::write(&path, "4242\n").unwrap();
        mode(&path, 0o644);
        assert_eq!(read_private(&path), None, "a loose pidfile is not trusted");
        mode(&path, 0o600);
        assert_eq!(read_private(&path).as_deref(), Some("4242\n"));
        assert_eq!(vm::parse_pid(&read_private(&path).unwrap()), Some(4242));

        // A symlink is inspected as a link, never followed.
        fs::remove_file(&path).unwrap();
        let target = home.join("target");
        fs::write(&target, "1\n").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(read_private(&path), None);
        assert!(target.exists());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn only_vetted_sockets_are_accepted() {
        let home = temp_home("vet");
        let path = home.join(SOCKET);
        let listener = UnixListener::bind(&path).unwrap();
        mode(&path, 0o600);
        assert!(vet_socket(&path).is_ok());

        mode(&path, 0o666);
        assert!(vet_socket(&path).is_err(), "group/other access must fail");
        mode(&path, 0o600);
        drop(listener);
        fs::remove_file(&path).unwrap();

        // A regular file is refused even when it is private.
        fs::write(&path, "not a socket").unwrap();
        mode(&path, 0o600);
        assert!(vet_socket(&path).is_err());
        fs::remove_file(&path).unwrap();

        // A symlink is refused and its target is left intact.
        let target = home.join("target");
        fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(vet_socket(&path).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");

        assert!(vet_socket(&home.join("missing")).is_err());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn stale_socket_is_removed_but_a_symlink_is_not() {
        use std::os::unix::net::UnixListener;
        let home = temp_home("stale");
        let path = home.join(SOCKET);
        let listener = UnixListener::bind(&path).unwrap();
        mode(&path, 0o600);
        drop(listener);
        remove_socket(&path).unwrap();
        assert!(!exists(&path));

        // The target of a planted symlink survives removal.
        let target = home.join("target");
        fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(remove_socket(&path).is_err());
        assert!(target.exists());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn pidfile_removal_respects_ownership() {
        let home = temp_home("remove-pid");
        let path = home.join(PIDFILE);
        fs::write(&path, "123\n").unwrap();
        mode(&path, 0o600);
        remove_pidfile(&home).unwrap();
        assert!(!exists(&path));
        // Missing is fine.
        remove_pidfile(&home).unwrap();

        // A symlink is never removed.
        let target = home.join("target");
        fs::write(&target, "1\n").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        remove_pidfile(&home).unwrap();
        assert!(exists(&path));
        assert!(target.exists());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn socket_selection_is_exact_at_the_byte_limit() {
        // lengths choose the home path so docker.sock or d.sock land exactly
        // on 103 bytes (the maximum path length is SUN_PATH_MAX - 1).
        let home = |len: usize| PathBuf::from(format!("/{}", "a".repeat(len - 1)));

        let fits = home(91);
        assert_eq!(fits.join(SOCKET).as_os_str().as_bytes().len(), 103);
        assert_eq!(select_socket(&fits).unwrap(), fits.join(SOCKET));

        // 104 bytes is one too many, so the shorter fallback is selected.
        let fallback = home(92);
        assert_eq!(fallback.join(SOCKET).as_os_str().as_bytes().len(), 104);
        assert_eq!(
            select_socket(&fallback).unwrap(),
            fallback.join(FALLBACK_SOCKET)
        );

        let fallback_edge = home(96);
        assert_eq!(
            fallback_edge
                .join(FALLBACK_SOCKET)
                .as_os_str()
                .as_bytes()
                .len(),
            103
        );
        assert_eq!(
            select_socket(&fallback_edge).unwrap(),
            fallback_edge.join(FALLBACK_SOCKET)
        );

        let too_long = home(97);
        assert_eq!(
            too_long.join(FALLBACK_SOCKET).as_os_str().as_bytes().len(),
            104
        );
        let error = select_socket(&too_long).unwrap_err().to_string();
        assert!(error.contains("103 bytes maximum"), "{error}");
    }

    #[test]
    fn tunnel_command_requires_whole_word_tokens() {
        let socket = Path::new("/Users/me/.kiln/docker.sock");
        let forward = format!("-L {}:{GUEST_SOCKET}", socket.display());
        for good in [
            format!("/usr/bin/ssh -N {forward} ubuntu@127.0.0.1"),
            format!("/usr/bin/ssh\n-N\n{forward}\nubuntu@127.0.0.1"),
            format!("env /usr/bin/ssh -N {forward} "),
        ] {
            assert!(tunnel_command(&good, socket), "{good:?}");
        }
        for bad in [
            format!("/opt/usr/bin/ssh -N {forward} ubuntu@127.0.0.1"),
            format!("/usr/bin/ssh-helper -N {forward} ubuntu@127.0.0.1"),
            format!("/usr/bin/ssh -N {forward}extra ubuntu@127.0.0.1"),
            format!("/usr/bin/ssh -N {forward}:extra ubuntu@127.0.0.1"),
            format!("/usr/bin/ssh -N x{forward} ubuntu@127.0.0.1"),
            format!("ssh -N {forward} ubuntu@127.0.0.1"),
        ] {
            assert!(!tunnel_command(&bad, socket), "{bad:?}");
        }
        // Paths with spaces remain recognizable as one forward argument.
        let spaced = Path::new("/Users/me/My Kiln/docker.sock");
        let command = format!(
            "/usr/bin/ssh -N -L {}:{GUEST_SOCKET} ubuntu@127.0.0.1",
            spaced.display()
        );
        assert!(tunnel_command(&command, spaced));
    }

    #[test]
    fn log_tail_is_bounded_and_trimmed() {
        let home = temp_home("log");
        let log = home.join(LOGFILE);
        assert_eq!(log_tail(&home), "The Docker API tunnel did not start");
        fs::write(&log, " \n\t").unwrap();
        assert_eq!(log_tail(&home), "The Docker API tunnel did not start");
        fs::write(&log, "  bind failed  \n").unwrap();
        assert_eq!(
            log_tail(&home),
            "The Docker API tunnel did not start: bind failed"
        );

        // Long logs keep the last 2000 characters, never splitting a scalar.
        let long = "x".repeat(2500);
        fs::write(&log, &long).unwrap();
        let tail = log_tail(&home);
        let expected = format!("The Docker API tunnel did not start: {}", "x".repeat(2000));
        assert_eq!(tail, expected);

        let unicode = "é".repeat(2100);
        fs::write(&log, unicode).unwrap();
        let tail = log_tail(&home);
        let prefix = "The Docker API tunnel did not start: ";
        let expected_tail = "é".repeat(2000);
        assert_eq!(tail.strip_prefix(prefix), Some(expected_tail.as_str()));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn started_message_names_the_socket_pid_and_warning() {
        let socket = Path::new("/Users/me/.kiln/docker.sock");
        let message = started(socket, 4242);
        assert!(message.contains("pid 4242"), "{message}");
        assert!(message.contains("unix:///Users/me/.kiln/docker.sock"));
        assert!(message.contains("export DOCKER_HOST="));
        assert!(message.contains("root-equivalent"));
    }

    #[test]
    fn probe_distinguishes_absent_and_stale_sockets() {
        let home = temp_home("probe");
        let socket = home.join(SOCKET);
        assert_eq!(probe(&home, &socket).unwrap(), State::Absent);

        let listener = UnixListener::bind(&socket).unwrap();
        mode(&socket, 0o600);
        // No live tunnel serves this socket and no pidfile records one.
        drop(listener);
        assert_eq!(probe(&home, &socket).unwrap(), State::Stale);
        let _ = fs::remove_dir_all(&home);
    }
}
