use super::{
    ssh::{probe_ready, CONTROL_DIR},
    BOOT_LOG_TAIL_CHARS, BOOT_LOG_TAIL_LINES, BOOT_POLL,
};
use anyhow::{bail, Context, Result};
use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

/// Parse a pid file, rejecting empty, malformed and non-positive values.
pub(crate) fn parse_pid(text: &str) -> Option<u32> {
    text.trim().parse::<u32>().ok().filter(|pid| *pid > 0)
}

/// A pid is only trusted while the process it names still exists.
pub(super) fn pid_alive(pid: u32, exists: impl Fn(u32) -> bool) -> bool {
    pid > 0 && exists(pid)
}

pub(crate) fn process_exists(pid: u32) -> bool {
    // `kill(pid, 0)` only checks reachability, so it answers in-process instead
    // of paying the fork/exec floor of spawning `/bin/kill` on every query.
    // EPERM still means the process exists; ESRCH is the normal "gone" answer.
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: signal 0 performs no delivery; it only validates the pid.
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The pid recorded in `vm.pid`, when the file parses.
pub(super) fn pid_of(home: &Path) -> Option<u32> {
    fs::read_to_string(home.join("vm.pid"))
        .ok()
        .as_deref()
        .and_then(parse_pid)
}

/// What a boot attempt is looking at. The distinction matters: a live pid
/// without QMP is a hung or unreachable QEMU that still owns the guest disk,
/// so starting a second one would only fail on the disk and SSH locks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VmState {
    /// Pid alive and QMP answering.
    Running,
    /// Pid alive but QMP silent: QEMU is up (or hung) and must not be
    /// duplicated or have its pid file deleted underneath it.
    Unreachable,
    /// No live pid: any pid/QMP/SSH-control files are stale leftovers.
    Stopped,
}

pub(super) fn classify_state(pid_alive: bool, qmp: bool) -> VmState {
    if pid_alive && qmp {
        VmState::Running
    } else if pid_alive {
        VmState::Unreachable
    } else {
        VmState::Stopped
    }
}

/// Whether the QMP monitor socket accepts a connection.
pub(super) fn qmp_answers(home: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(home.join("qmp.sock")).is_ok()
}

pub(super) fn vm_state(home: &Path) -> (VmState, Option<u32>) {
    let pid = pid_of(home);
    let alive = pid.is_some_and(|pid| pid_alive(pid, process_exists));
    // Without a live pid the state is Stopped whatever QMP says, so probing
    // the (stale or absent) socket would only repeat a known answer.
    let qmp = alive && qmp_answers(home);
    (classify_state(alive, qmp), pid)
}

/// The VM counts as running only when QMP answers and its pid is alive.
pub(super) fn running(home: &Path) -> bool {
    vm_state(home).0 == VmState::Running
}

/// Whether `pid`'s command line names our QEMU. Pid reuse after a crash can
/// leave a dead VM's pid file pointing at an unrelated live process; only a
/// successful `ps` that does *not* name QEMU proves that, so any failure to
/// ask (or an empty answer) stays conservative and keeps the pid trusted.
pub(super) fn process_looks_like_qemu(pid: u32) -> bool {
    match Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
    {
        Ok(output) if output.status.success() && !output.stdout.is_empty() => {
            String::from_utf8_lossy(&output.stdout).contains("qemu-system-aarch64")
        }
        _ => true,
    }
}

/// Remove runtime leftovers of a dead VM: the QMP socket, the pid file and
/// stale SSH control sockets. The guest disk, `boot.log`, `vm.json` and
/// keys are user data or diagnostics and are never touched here; recovery
/// is restarting QEMU against the same disk. SSH control files are removed
/// best-effort (a stuck entry must not block a restart), the pid/QMP pair
/// is not, because booting over a live-looking pid file would corrupt the
/// next start's view. Callers must only call this when no QEMU pid is live.
pub(super) fn cleanup_stale_runtime(home: &Path) -> Result<()> {
    for stale in ["qmp.sock", "vm.pid"] {
        let path = home.join(stale);
        fs::remove_file(&path)
            .or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(e)
                }
            })
            .with_context(|| format!("Could not remove stale {}", path.display()))?;
    }
    if let Ok(entries) = fs::read_dir(home.join(CONTROL_DIR)) {
        for entry in entries.flatten() {
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if !is_dir {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

/// A dead lock holder is stale; a missing or malformed holder is not (the
/// creator may be between `create_new` and writing its pid), so it fails
/// closed instead of racing a second start.
pub(super) fn lock_holder_is_stale(holder: Option<u32>, exists: impl Fn(u32) -> bool) -> bool {
    holder.is_some_and(|pid| pid > 0 && !exists(pid))
}

/// Serializes VM starts under `~/.kiln/vm-start.lock`. Two engine processes
/// racing a boot would otherwise both pass the running check and launch
/// QEMU twice against one disk. A holder whose process is gone is stale and
/// replaced (bounded to two attempts); a live holder fails fast. Dropping
/// removes the file only while it still names this process.
pub(super) struct StartLock {
    path: PathBuf,
    pid: u32,
}

impl StartLock {
    pub(super) fn acquire(home: &Path) -> Result<Self> {
        let path = home.join("vm-start.lock");
        let pid = std::process::id();
        for attempt in 0..2 {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(mut file) => {
                    let _ = writeln!(file, "{pid}");
                    return Ok(Self { path, pid });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let holder = fs::read_to_string(&path)
                        .ok()
                        .as_deref()
                        .and_then(parse_pid);
                    if lock_holder_is_stale(holder, process_exists) && attempt == 0 {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    bail!(
                        "Another VM start is already in progress (lock {}); wait for it to finish or remove the lock if its process is gone",
                        path.display()
                    );
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Could not create {}", path.display()));
                }
            }
        }
        bail!("Another VM start is already in progress");
    }
}

impl Drop for StartLock {
    fn drop(&mut self) {
        let holder = fs::read_to_string(&self.path)
            .ok()
            .as_deref()
            .and_then(parse_pid);
        if holder == Some(self.pid) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The last `max_lines` lines of `log`, bounded in total size. Pure so the
/// tail shaping can be tested without a boot.
pub(super) fn tail_lines(log: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = log.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let tail = lines[start..].join("\n");
    let char_count = tail.chars().count();
    if char_count > BOOT_LOG_TAIL_CHARS {
        tail.chars()
            .skip(char_count - BOOT_LOG_TAIL_CHARS)
            .collect()
    } else {
        tail
    }
}

/// Bytes to tail: the last window of the log with its first partial line
/// dropped, or the whole file when the window cannot hold complete lines
/// (a single huge line). Reading a long-lived serial log whole just to
/// keep its last lines is the waste; the fallback keeps the result exact.
fn read_log_tail(path: &Path) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    const WINDOW: u64 = 32 * 1024;
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= WINDOW {
        let mut bytes = Vec::with_capacity(len as usize);
        file.read_to_end(&mut bytes).ok()?;
        return Some(bytes);
    }
    file.seek(SeekFrom::Start(len - WINDOW)).ok()?;
    let mut bytes = Vec::with_capacity(WINDOW as usize);
    file.read_to_end(&mut bytes).ok()?;
    // More newlines than the lines kept means at least that many complete
    // lines follow the first newline, so dropping the partial first line
    // leaves the true tail lines untouched.
    if bytes.iter().filter(|&&byte| byte == b'\n').count() > BOOT_LOG_TAIL_LINES {
        let start = bytes.iter().position(|&byte| byte == b'\n')? + 1;
        return Some(bytes[start..].to_vec());
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut all = Vec::with_capacity(len as usize);
    file.read_to_end(&mut all).ok()?;
    Some(all)
}

/// The tail of `~/.kiln/boot.log` for error messages, or why there is none.
pub(super) fn boot_log_tail(home: &Path) -> String {
    match read_log_tail(&home.join("boot.log")) {
        Some(bytes) => {
            let tail = tail_lines(&String::from_utf8_lossy(&bytes), BOOT_LOG_TAIL_LINES);
            if tail.trim().is_empty() {
                "(boot.log is empty)".to_owned()
            } else {
                tail
            }
        }
        None => "(no boot.log)".to_owned(),
    }
}

/// Bounded post-launch wait. Polls until the guest answers SSH/Docker, the
/// QEMU pid dies, QMP never comes up, or `wait` elapses. Death and a silent
/// QMP are errors carrying the `boot.log` tail (the guest disk is left
/// untouched, so a fixed retry boots the same disk); a live guest that is
/// merely still starting is a success message naming the last SSH error.
pub(super) fn await_boot(home: &Path, wait: Duration) -> Result<String> {
    let started = Instant::now();
    let deadline = started + wait;
    let mut saw_pid = false;
    let mut qmp_seen = false;
    let mut last_error = "SSH not probed yet".to_owned();
    loop {
        let pid = pid_of(home);
        let pid_label = pid.map_or_else(|| "none".to_owned(), |pid| pid.to_string());
        let pid_alive_now = pid.is_some_and(|pid| pid_alive(pid, process_exists));
        if !pid_alive_now {
            // The daemonized QEMU writes its pid file before the launcher
            // returns, so a brief initial absence is a write race; anything
            // later, or after we saw the pid, is the process dying.
            if saw_pid || started.elapsed() > Duration::from_secs(5) {
                bail!(
                    "QEMU exited during boot (pid {pid_label} is gone); the guest disk was not modified. Last boot.log lines:\n{}",
                    boot_log_tail(home)
                );
            }
        } else {
            saw_pid = true;
            // The pid was just read and is alive, so QMP alone decides here;
            // re-reading the pid file via `running` would say the same.
            if qmp_answers(home) {
                qmp_seen = true;
                let probe = probe_ready(home);
                if probe.ready {
                    return Ok("VM is running and ready".to_owned());
                }
                last_error = probe.error;
            }
        }
        if Instant::now() >= deadline {
            if !qmp_seen {
                bail!(
                    "QEMU (pid {pid_label}) is alive but its QMP monitor did not answer within {}s; the guest may be hung. The guest disk was not modified. Last boot.log lines:\n{}",
                    wait.as_secs(),
                    boot_log_tail(home)
                );
            }
            return Ok(format!(
                "VM is running but still starting; refresh shortly. Last SSH/Docker error: {last_error} (boot log: {})",
                home.join("boot.log").display()
            ));
        }
        thread::sleep(BOOT_POLL);
    }
}
