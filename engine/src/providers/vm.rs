use crate::engine::output::checked;
use anyhow::{bail, ensure, Context, Result};
use std::{
    env, fs,
    fs::{File, OpenOptions},
    ops::RangeInclusive,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

/// Guest resources written to `~/.kiln/vm.json`. Anything outside these
/// ranges is ignored so a bad file can never starve or overcommit the host.
const CPU_RANGE: RangeInclusive<u32> = 1..=8;
const MEMORY_RANGE: RangeInclusive<u32> = 1024..=8192;
const DEFAULT_CPUS: u32 = 2;
const DEFAULT_MEMORY_MIB: u32 = 2048;
pub(crate) const MAX_RW_SHARES: usize = 8;

/// The slirp netdev is addressed by name from the QMP monitor, so it needs an
/// explicit id instead of the `-nic` shorthand.
pub(crate) const NETDEV: &str = "net0";
/// Block I/O is serviced on this thread instead of the vCPU threads.
const IO_THREAD: &str = "io0";
/// Host port reserved for SSH into the guest. It is never a publish target.
pub(crate) const SSH_PORT: u16 = 55229;

#[derive(Debug, Clone, PartialEq, Eq)]
struct VmConfig {
    cpus: u32,
    memory_mib: u32,
    /// The legacy-compatible primary export and additional stable-identity
    /// exports. Changes need a VM restart, so these are boot settings.
    share_rw: Option<PathBuf>,
    share_rws: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveShare {
    pub root: PathBuf,
    pub guest_root: String,
    pub tag: String,
    fsdev_id: String,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            cpus: DEFAULT_CPUS,
            memory_mib: DEFAULT_MEMORY_MIB,
            share_rw: None,
            share_rws: Vec::new(),
        }
    }
}

pub(crate) fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(env::var("HOME")?))
}

pub(crate) fn root() -> Result<PathBuf> {
    Ok(home()?.join(".kiln"))
}

/// Reuse one authenticated SSH transport across engine calls. The control
/// socket lives under `~/.kiln/ssh` with owner-only permissions and `%C` keeps
/// its name to a short hash, well under the ~104-byte Unix socket limit. The
/// tradeoff is a small on-disk resource: `ControlPersist` makes the master
/// exit (and remove the socket) after a few idle minutes, and a stale socket
/// is harmless because `ControlMaster=auto` falls back to a fresh connection.
/// The master lives for the whole VM session (it exits when the guest does),
/// so the ~50 ms handshake is paid once instead of after every idle pause.
/// That is a transport cache, not a daemon: no Kiln process stays running.
const CONTROL_DIR: &str = "ssh";
const CONTROL_PATH: &str = "ssh/%C";
const CONTROL_PERSIST: &str = "yes";
const SERVER_ALIVE_INTERVAL: &str = "15";

/// SSH options shared by every guest call, without the destination. A caller
/// that needs its own options before the destination (the API tunnel) can
/// append them itself. Each value stays its own argument, and `BatchMode`
/// guarantees a call never waits on an interactive prompt.
pub(crate) fn ssh_options(connect_timeout: &str) -> Vec<String> {
    let mut args = vec!["-F".to_owned(), "/dev/null".to_owned()];
    for option in [
        format!("ConnectTimeout={connect_timeout}"),
        "BatchMode=yes".to_owned(),
        "IdentitiesOnly=yes".to_owned(),
        "StrictHostKeyChecking=accept-new".to_owned(),
        "UserKnownHostsFile=known_hosts".to_owned(),
        format!("ServerAliveInterval={SERVER_ALIVE_INTERVAL}"),
    ] {
        args.push("-o".to_owned());
        args.push(option);
    }
    for value in [
        "-i".to_owned(),
        "id_ed25519".to_owned(),
        "-p".to_owned(),
        SSH_PORT.to_string(),
    ] {
        args.push(value);
    }
    args
}

/// [`ssh_options`] plus the connection multiplexing used by ordinary calls and
/// the destination.
fn ssh_args(connect_timeout: &str) -> Vec<String> {
    let mut args = ssh_options(connect_timeout);
    for option in [
        "ControlMaster=auto".to_owned(),
        format!("ControlPath={CONTROL_PATH}"),
        format!("ControlPersist={CONTROL_PERSIST}"),
    ] {
        args.push("-o".to_owned());
        args.push(option);
    }
    args.push("ubuntu@127.0.0.1".to_owned());
    args
}

/// Create the multiplexing directory with owner-only access. `ControlPath` is
/// relative to the guest working directory (`~/.kiln`), so this is where the
/// socket lands.
fn control_dir(home: &Path) -> Result<PathBuf> {
    let dir = home.join(CONTROL_DIR);
    fs::create_dir_all(&dir)?;
    restrict(home, 0o700)?;
    restrict(&dir, 0o700)?;
    Ok(dir)
}

pub(crate) fn ssh() -> Result<Command> {
    ssh_command(false)
}

/// Like [`ssh`], but asks the remote side for a TTY (needed for an interactive
/// shell). `-t` must precede the destination, so it is inserted before the
/// final host argument rather than appended.
pub(crate) fn ssh_tty() -> Result<Command> {
    ssh_command(true)
}

fn ssh_command(tty: bool) -> Result<Command> {
    let home = root()?;
    control_dir(&home)?;
    let mut args = ssh_args("4");
    if tty {
        let host = args.pop().context("Missing SSH destination")?;
        args.push("-t".to_owned());
        args.push(host);
    }
    let mut cmd = Command::new("/usr/bin/ssh");
    cmd.current_dir(home).args(args);
    Ok(cmd)
}

/// A short, non-interactive probe: connect within two seconds and confirm the
/// Docker daemon actually answers. SSH alone goes up before `docker.service`,
/// so `true` would report ready too early; `docker info` is the real gate.
/// The remote command is bounded by `timeout` so a wedged daemon cannot hold
/// the probe open, and the SSH connect timeout stays at two seconds.
fn probe_args() -> Vec<String> {
    let mut args = ssh_args("2");
    args.push("timeout 5 docker info".to_owned());
    args
}

/// True only when SSH to the guest succeeds right now. Any failure (refused,
/// timed out, host key not yet known) simply means "not ready".
fn ready(home: &Path) -> bool {
    let _ = control_dir(home);
    Command::new("/usr/bin/ssh")
        .current_dir(home)
        .args(probe_args())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Recorded result of the one-time probe for whether the default user can run
/// `docker` without sudo. Guests that predate the docker group have no file,
/// or the sudo value, so they keep the old behaviour.
const DOCKER_PREFIX_FILE: &str = "docker-prefix";
const DOCKER_PLAIN: &str = "docker";
const DOCKER_SUDO: &str = "sudo -n docker";

/// Map a cached marker to a prefix. Anything unrecognized is a miss, so a
/// truncated or edited file can only cause a fresh probe, never a wrong guess.
fn cached_prefix(raw: Option<&str>) -> Option<&'static str> {
    match raw.map(str::trim) {
        Some(DOCKER_PLAIN) => Some(DOCKER_PLAIN),
        Some(DOCKER_SUDO) => Some(DOCKER_SUDO),
        _ => None,
    }
}

/// Docker's permission error, not a connection failure. Only the former means
/// the guest is up and the fallback is worth caching.
fn permission_denied(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr)
        .to_ascii_lowercase()
        .contains("permission denied")
}

/// The prefix for guest Docker commands: plain `docker` once the default user
/// is in the docker group, otherwise the sudo fallback that always worked.
///
/// The choice is probed at most once per guest and cached in
/// `~/.kiln/docker-prefix`, so the hot path is one small file read. A probe
/// that cannot reach the guest is never cached: the next call retries.
pub(crate) fn docker_prefix() -> &'static str {
    let Ok(home) = root() else {
        return DOCKER_SUDO;
    };
    let marker = home.join(DOCKER_PREFIX_FILE);
    let raw = fs::read_to_string(&marker).ok();
    if let Some(prefix) = cached_prefix(raw.as_deref()) {
        return prefix;
    }
    // Do not spend a connect timeout when the VM is down: the command that
    // follows would fail at SSH anyway.
    if !is_running() {
        return DOCKER_SUDO;
    }
    let _ = control_dir(&home);
    let output = Command::new("/usr/bin/ssh")
        .current_dir(&home)
        .args(ssh_args("2"))
        .args([DOCKER_PLAIN, "version"])
        .stdin(Stdio::null())
        .output();
    let (prefix, cache) = match &output {
        Ok(output) if output.status.success() => (DOCKER_PLAIN, true),
        Ok(output) if permission_denied(&output.stderr) => (DOCKER_SUDO, true),
        _ => (DOCKER_SUDO, false),
    };
    if cache {
        let _ = fs::write(&marker, format!("{prefix}\n"));
        let _ = restrict(&marker, 0o600);
    }
    prefix
}

/// Message for the already-running branch, kept pure so it can be tested.
fn running_message(ready: bool) -> &'static str {
    if ready {
        "VM is running and ready"
    } else {
        "VM is running but still starting; refresh shortly"
    }
}
/// Set an owner-only mode, tolerating a file the guest has not created yet.
pub(crate) fn restrict(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match fs::set_permissions(path, fs::Permissions::from_mode(mode)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("Could not restrict {}", path.display())),
    }
}

/// A unique owner-only file under `~/.kiln/tmp`, with `label` as a prefix.
/// Created with `create_new` so a stale file is never reused or followed, and
/// with mode `0600` so staged context bytes are never readable by others.
pub(crate) fn temp_file(home: &Path, label: &str) -> Result<(PathBuf, File)> {
    let dir = home.join(".kiln").join("tmp");
    fs::create_dir_all(&dir)?;
    restrict(&dir, 0o700)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for attempt in 0..100 {
        let path = dir.join(format!("{label}-{}-{nanos}-{attempt}", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("Could not create {}", path.display()))
            }
        }
    }
    bail!("Could not create a temporary file")
}

/// Clamp an optional numeric setting to `range`, falling back to `default`.
fn bounded(value: Option<u64>, range: RangeInclusive<u32>, default: u32) -> u32 {
    value
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| range.contains(v))
        .unwrap_or(default)
}

/// Parse `vm.json`. Invalid numbers are dropped field by field, so one bad
/// entry never discards a valid one. `memory` and `memoryMiB` are both MiB.
fn parse_config(raw: &str) -> VmConfig {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return VmConfig::default();
    };
    let number = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| value.get(*key).and_then(serde_json::Value::as_u64))
    };
    VmConfig {
        cpus: bounded(number(&["cpus", "vcpus"]), CPU_RANGE, DEFAULT_CPUS),
        memory_mib: bounded(
            number(&["memoryMiB", "memory"]),
            MEMORY_RANGE,
            DEFAULT_MEMORY_MIB,
        ),
        // Validated again where it is exported: a config file is not trusted
        // input just because it is ours.
        share_rw: match value.get("shareRw") {
            Some(serde_json::Value::String(path)) if !path.is_empty() => Some(PathBuf::from(path)),
            Some(serde_json::Value::Null) | None => None,
            _ => Some(PathBuf::new()),
        },
        share_rws: match value.get("shareRws") {
            None => Vec::new(),
            Some(serde_json::Value::Array(roots)) => roots
                .iter()
                .map(|root| {
                    root.as_str()
                        .filter(|path| !path.is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_default()
                })
                .collect(),
            Some(_) => vec![PathBuf::new()],
        },
    }
}

/// The config file is optional: a missing or unreadable file means defaults.
fn load_config(home: &Path) -> VmConfig {
    fs::read_to_string(home.join("vm.json"))
        .map(|raw| parse_config(&raw))
        .unwrap_or_default()
}

/// The validated read-write roots for the current boot. `home_dir` is the
/// user's home (`$HOME` in production).
pub(crate) fn configured_rw_shares(home_dir: &Path) -> Result<Vec<LiveShare>> {
    let config = load_config(&home_dir.join(".kiln"));
    rw_share_roots(home_dir, config.share_rw.as_deref(), &config.share_rws)
}

/// The CPU and memory the next VM boot would use. Kubernetes warns from this
/// instead of editing `vm.json`, which is only read at boot anyway.
pub(crate) fn configured_resources() -> (u32, u32) {
    root()
        .map(|home| load_config(&home))
        .map(|config| (config.cpus, config.memory_mib))
        .unwrap_or((DEFAULT_CPUS, DEFAULT_MEMORY_MIB))
}

/// Memory-return device. Free-page reporting hands unused guest pages back to
/// macOS, so the VM does not hold its full working set forever (measured: QEMU
/// RSS fell to ~59 MB while the guest reported ~1.4 GB free). No deflate policy
/// is set: `auto` without an agent is not something to rely on.
fn memory_args() -> Vec<String> {
    vec![
        "-device".to_owned(),
        "virtio-balloon-pci,free-page-reporting=on".to_owned(),
    ]
}

/// QEMU resource flags, always as separate arguments.
fn resource_args(config: VmConfig) -> Vec<String> {
    vec![
        "-smp".to_string(),
        config.cpus.to_string(),
        "-m".to_string(),
        config.memory_mib.to_string(),
    ]
}

/// Disk flags.
///
/// - `cache=writeback` (the QEMU default, now explicit) lets the guest see
///   writes acknowledged from the host page cache instead of paying an fsync
///   per request; the qcow2 image is not expected to survive a host crash.
/// - `aio=threads` is the only usable async engine here: this macOS build has
///   neither `aio=io_uring` nor working `aio=native`, so neither may be added.
/// - `discard=unmap` and `detect-zeroes=unmap` pass the guest's TRIM and
///   zero-writes through as sparse holes, which keeps the qcow2 image from only
///   growing and lets `fstrim` reclaim space.
/// - A dedicated iothread keeps block completion off the HVF vCPU threads.
/// - `cache=unsafe` is never an option: it ignores guest flushes and can
///   corrupt qcow2 even on a guest crash.
///
/// Both drives go through `if=none` + an explicit `virtio-blk-pci` device
/// because `-drive if=virtio` cannot be given an iothread.
fn disk_args() -> Vec<String> {
    vec![
        "-object".to_owned(),
        format!("iothread,id={IO_THREAD}"),
        "-drive".to_owned(),
        "file=disk.qcow2,if=none,id=disk0,format=qcow2,\
         cache=writeback,aio=threads,discard=unmap,detect-zeroes=unmap"
            .to_owned(),
        "-device".to_owned(),
        format!("virtio-blk-pci,drive=disk0,iothread={IO_THREAD},discard=on"),
        "-drive".to_owned(),
        "file=seed.iso,if=none,id=seed0,format=raw,readonly=on".to_owned(),
        "-device".to_owned(),
        "virtio-blk-pci,drive=seed0".to_owned(),
    ]
}

/// The explicit netdev/device pair replaces the `-nic` shorthand so the QMP
/// monitor can add and remove host forwards on the named netdev `net0`.
/// SSH stays on loopback only.
///
/// Multiqueue is deliberately absent. `mq=on` is accepted by the device, but
/// the slirp (`user`) backend has no `queues` option, so QEMU can only ever
/// give the guest one queue pair; enabling it would just consume MSI-X
/// vectors. Matching the vCPU count would need a tap/vhost backend, which
/// requires root and changes the networking model.
fn network_args() -> Vec<String> {
    vec![
        "-netdev".to_owned(),
        format!("user,id={NETDEV},hostfwd=tcp:127.0.0.1:{SSH_PORT}-:22"),
        "-device".to_owned(),
        format!("virtio-net-pci,netdev={NETDEV}"),
    ]
}

/// One fixed 9p export of the share root. The path is a QEMU option value, so
/// a comma inside it would start another fsdev option; reject that instead of
/// letting a home directory with a comma change the device configuration.
fn share_args(shares: &Path) -> Result<Vec<String>> {
    let path = shares
        .to_str()
        .context("The share root is not valid UTF-8")?;
    ensure!(
        !path.contains(','),
        "Cannot share folders from a home directory containing a comma"
    );
    Ok(vec![
        "-fsdev".to_owned(),
        format!("local,id=kilnfs,path={path},security_model=none,readonly=on,multidevs=remap"),
        "-device".to_owned(),
        "virtio-9p-pci,fsdev=kilnfs,mount_tag=kiln".to_owned(),
    ])
}

/// The optional read-write export. Only a real directory that is not `$HOME`,
/// one of its ancestors, or `~/.kiln` itself is accepted: the guest gets write
/// access, so the root must be a deliberate project tree.
pub(crate) fn rw_share_root(home_dir: &Path, configured: &Path) -> Result<PathBuf> {
    ensure!(
        configured.is_absolute(),
        "The read-write share path must be absolute"
    );
    // $HOME itself may be a symlink (on macOS /var is one), so compare
    // canonical forms or an ancestor check would miss the real home.
    let home_dir = &fs::canonicalize(home_dir).unwrap_or_else(|_| home_dir.to_path_buf());
    let canonical = fs::canonicalize(configured).with_context(|| {
        format!(
            "The read-write share {} does not exist",
            configured.display()
        )
    })?;
    ensure!(
        canonical.is_dir(),
        "The read-write share must be a directory"
    );
    ensure!(
        canonical.as_path() != home_dir.as_path(),
        "Refusing to share the home directory read-write"
    );
    ensure!(
        !home_dir.starts_with(&canonical),
        "Refusing to share a parent of the home directory read-write"
    );
    ensure!(
        !canonical.starts_with(home_dir.join(".kiln")),
        "Refusing to share Kiln's own state directory read-write"
    );
    Ok(canonical)
}

fn share_identity(path: &Path) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in path.as_os_str().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn rw_share_roots(
    home_dir: &Path,
    primary: Option<&Path>,
    additional: &[PathBuf],
) -> Result<Vec<LiveShare>> {
    let configured_count = usize::from(primary.is_some()) + additional.len();
    ensure!(
        configured_count <= MAX_RW_SHARES,
        "At most {MAX_RW_SHARES} live read-write folders can be configured"
    );
    let mut roots: Vec<LiveShare> = Vec::with_capacity(configured_count);
    if let Some(path) = primary {
        let root = rw_share_root(home_dir, path)?;
        ensure!(
            roots
                .iter()
                .all(|existing| !root.starts_with(&existing.root)
                    && !existing.root.starts_with(&root)),
            "Live read-write folders cannot overlap: {}",
            root.display()
        );
        roots.push(LiveShare {
            root,
            guest_root: super::share::RW_GUEST_ROOT.to_owned(),
            tag: "kiln-rw".to_owned(),
            fsdev_id: "kilnrw".to_owned(),
        });
    }
    for path in additional {
        let root = rw_share_root(home_dir, path)?;
        ensure!(
            roots
                .iter()
                .all(|existing| !root.starts_with(&existing.root)
                    && !existing.root.starts_with(&root)),
            "Live read-write folders cannot overlap: {}",
            root.display()
        );
        let id = share_identity(&root);
        ensure!(
            roots.iter().all(|existing| {
                existing.tag != format!("kiln-rw-{id}")
                    && existing.fsdev_id != format!("kilnrw{id}")
            }),
            "Live read-write folders have colliding identities"
        );
        roots.push(LiveShare {
            root,
            guest_root: format!("{}-{id}", super::share::RW_GUEST_ROOT),
            tag: format!("kiln-rw-{id}"),
            fsdev_id: format!("kilnrw{id}"),
        });
    }
    Ok(roots)
}

/// QEMU flags for the gated second 9p export. Read-write, so the guest can
/// change host files; the caller must have validated the root first.
fn rw_share_args(share: &LiveShare) -> Result<Vec<String>> {
    let path = share
        .root
        .to_str()
        .context("The read-write share path is not valid UTF-8")?;
    ensure!(
        !path.contains(','),
        "Cannot read-write share a directory containing a comma"
    );
    Ok(vec![
        "-fsdev".to_owned(),
        format!(
            "local,id={},path={path},security_model=none,readonly=off,multidevs=remap",
            share.fsdev_id
        ),
        "-device".to_owned(),
        format!(
            "virtio-9p-pci,fsdev={},mount_tag={}",
            share.fsdev_id, share.tag
        ),
    ])
}

/// Parse a pid file, rejecting empty, malformed and non-positive values.
pub(crate) fn parse_pid(text: &str) -> Option<u32> {
    text.trim().parse::<u32>().ok().filter(|pid| *pid > 0)
}

/// A pid is only trusted while the process it names still exists.
fn pid_alive(pid: u32, exists: impl Fn(u32) -> bool) -> bool {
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

fn alive(pidfile: &Path) -> bool {
    fs::read_to_string(pidfile)
        .ok()
        .as_deref()
        .and_then(parse_pid)
        .is_some_and(|pid| pid_alive(pid, process_exists))
}

/// The VM counts as running only when QMP answers and its pid is alive.
fn running(home: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(home.join("qmp.sock")).is_ok()
        && alive(&home.join("vm.pid"))
}

/// Whether the Docker guest is up right now. Forward bookkeeping uses this to
/// skip QMP when there is no QEMU process to talk to.
pub(crate) fn is_running() -> bool {
    root().map(|home| running(&home)).unwrap_or(false)
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn is_newer(candidate: &Path, reference: &Path) -> bool {
    match (modified(candidate), modified(reference)) {
        (Some(candidate), Some(reference)) => candidate > reference,
        // Unknown timestamps are not evidence of freshness.
        _ => true,
    }
}

/// provision.sh is idempotent, but it still costs a process start. Skipping it
/// is only safe when every artifact exists and the seed was built from the
/// current key: the script rebuilds the seed whenever the public key is newer.
fn provisioned(home: &Path) -> bool {
    ["disk.qcow2", "ubuntu.img", "seed.iso", "id_ed25519"]
        .iter()
        .all(|name| home.join(name).exists())
        && !is_newer(&home.join("id_ed25519.pub"), &home.join("seed.iso"))
}

pub(crate) fn start() -> Result<String> {
    // Read before `home` shadows the function with the state directory.
    let user_home = home()?;
    let home = root()?;
    if !home.is_dir() {
        fs::create_dir_all(&home)?;
    }
    restrict(&home, 0o700)?;
    let shares = home.join(super::share::SHARE_DIR);
    fs::create_dir_all(&shares)?;
    restrict(&shares, 0o700)?;
    let bin = PathBuf::from("/opt/homebrew/bin/qemu-system-aarch64");
    ensure!(bin.exists(), "Install QEMU with Homebrew for Docker mode");
    if running(&home) {
        // The VM survived an engine restart: drop ledger rows whose container
        // no longer exists before reporting the existing instance. A successful
        // reconcile already proved Docker answers, so the extra SSH probe is
        // only needed when the guest did not respond.
        let answered = super::forward::reconcile(&home)?;
        return Ok(running_message(answered || ready(&home)).into());
    }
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
    if !provisioned(&home) {
        checked(
            Command::new("/bin/bash").args(["-c", include_str!("../../../runtime/provision.sh")]),
        )?;
    }
    for name in ["disk.qcow2", "ubuntu.img"] {
        ensure!(
            home.join(name).exists(),
            "Missing {} in {}. Re-run runtime/provision.sh to provision the Docker VM",
            name,
            home.display()
        );
    }
    let config = load_config(&home);
    // The read-write export is a boot device: a configured root that no longer
    // validates is an error, not a silently missing mount.
    let rw_roots = rw_share_roots(&user_home, config.share_rw.as_deref(), &config.share_rws)?;
    let mut rw_args = Vec::new();
    for share in &rw_roots {
        rw_args.extend(rw_share_args(share)?);
    }
    let resources = resource_args(config);
    // Follow-up, not enabled: `-nodefaults` and direct kernel boot
    // (`-kernel`/`-initrd`/`-append` instead of `-bios` + edk2) are the largest
    // realistic boot-time wins, but a wrong device set or `root=` leaves the
    // guest unbootable. Prove either on a disposable guest before shipping.
    checked(
        Command::new(bin)
            .current_dir(&home)
            .args([
                "-name",
                "Kiln",
                "-machine",
                "virt,accel=hvf,highmem=off",
                "-cpu",
                "host",
            ])
            .args(&resources)
            .args(memory_args())
            .args(disk_args())
            .args(network_args())
            .args(share_args(&shares)?)
            .args(&rw_args)
            .args([
                // Skip edk2's boot menu and its PXE attempts on the slirp NIC:
                // the virtio disk is the only bootable device Kiln wants.
                "-boot",
                "order=c,menu=off",
                "-bios",
                "/opt/homebrew/share/qemu/edk2-aarch64-code.fd",
                "-device",
                "virtio-rng-pci",
                "-display",
                "none",
                "-serial",
                "file:boot.log",
                "-qmp",
                "unix:qmp.sock,server=on,wait=off",
                "-pidfile",
                "vm.pid",
                "-daemonize",
            ]),
    )?;
    for name in ["boot.log", "vm.pid"] {
        restrict(&home.join(name), 0o600)?;
    }
    // A fresh QEMU knows only the SSH forward, so replay the ledger onto the
    // new netdev now. Entries that can no longer bind are dropped.
    super::forward::restore(&home)?;
    Ok("Starting Linux. First boot installs Docker and Compose. Refresh in a few minutes.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_ranges() {
        let default = VmConfig {
            cpus: 2,
            memory_mib: 2048,
            share_rw: None,
            share_rws: Vec::new(),
        };
        assert_eq!(parse_config("{}"), default);
        assert_eq!(parse_config("not json"), default);
        assert_eq!(
            parse_config(r#"{"cpus":4,"memoryMiB":4096}"#),
            VmConfig {
                cpus: 4,
                memory_mib: 4096,
                share_rw: None,
                share_rws: Vec::new(),
            }
        );
        assert_eq!(
            parse_config(r#"{"vcpus":8,"memory":8192}"#),
            VmConfig {
                cpus: 8,
                memory_mib: 8192,
                share_rw: None,
                share_rws: Vec::new(),
            }
        );
        // Boundaries are inclusive.
        assert_eq!(
            parse_config(r#"{"cpus":1,"memoryMiB":1024}"#),
            VmConfig {
                cpus: 1,
                memory_mib: 1024,
                share_rw: None,
                share_rws: Vec::new(),
            }
        );
        // Out-of-range, wrong-typed and negative values fall back.
        for raw in [
            r#"{"cpus":0,"memoryMiB":1023}"#,
            r#"{"cpus":9,"memoryMiB":8193}"#,
            r#"{"cpus":"4","memoryMiB":null}"#,
            r#"{"cpus":-2,"memoryMiB":-1}"#,
        ] {
            assert_eq!(parse_config(raw), default, "{raw}");
        }
        // One bad field never discards a valid one.
        assert_eq!(
            parse_config(r#"{"cpus":4,"memoryMiB":100}"#),
            VmConfig {
                cpus: 4,
                memory_mib: 2048,
                share_rw: None,
                share_rws: Vec::new(),
            }
        );
    }

    #[test]
    fn live_share_configuration_migrates_legacy_and_preserves_multiple_roots() {
        assert_eq!(
            parse_config(r#"{"shareRw":"/Users/me/Projects"}"#).share_rw,
            Some(PathBuf::from("/Users/me/Projects"))
        );
        assert_eq!(
            parse_config(r#"{"shareRw":"/Users/me/Projects","shareRws":["/Volumes/work/Repos"]}"#),
            VmConfig {
                share_rw: Some(PathBuf::from("/Users/me/Projects")),
                share_rws: vec![PathBuf::from("/Volumes/work/Repos")],
                ..VmConfig::default()
            }
        );
        assert_eq!(
            parse_config(r#"{"shareRws":["/Users/me/Code","/Volumes/work/Repos"]}"#).share_rws,
            [
                PathBuf::from("/Users/me/Code"),
                PathBuf::from("/Volumes/work/Repos")
            ]
        );
        assert_eq!(
            parse_config(r#"{"shareRws":[12]}"#).share_rws,
            [PathBuf::new()]
        );
        assert_eq!(
            parse_config(r#"{"shareRws":null}"#).share_rws,
            [PathBuf::new()]
        );
    }

    #[test]
    fn rw_share_root_is_validated() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let home = std::env::temp_dir().join(format!(
            "kiln-rw-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let project = home.join("code/app");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(home.join(".kiln")).unwrap();

        assert_eq!(
            rw_share_root(&home, &project).unwrap(),
            std::fs::canonicalize(&project).unwrap()
        );
        assert!(rw_share_root(&home, &home).is_err());
        assert!(rw_share_root(&home, &home.join(".kiln")).is_err());
        assert!(rw_share_root(&home, &home.join("missing")).is_err());
        assert!(rw_share_root(&project, &home).is_err());
        assert!(rw_share_root(&home, Path::new("relative")).is_err());

        let other = home.join("other");
        let third = home.join("third");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(&third).unwrap();
        let roots = rw_share_roots(&home, Some(&project), std::slice::from_ref(&other)).unwrap();
        assert_eq!(roots[0].root, std::fs::canonicalize(&project).unwrap());
        assert_eq!(roots[0].guest_root, super::super::share::RW_GUEST_ROOT);
        assert_eq!(roots[1].root, std::fs::canonicalize(&other).unwrap());
        assert_ne!(roots[1].guest_root, roots[0].guest_root);
        let before_remove = rw_share_roots(&home, None, &[other.clone(), third.clone()]).unwrap();
        let after_remove = rw_share_roots(&home, None, std::slice::from_ref(&third)).unwrap();
        assert_eq!(before_remove[1].guest_root, after_remove[0].guest_root);
        assert!(rw_share_roots(
            &home,
            Some(&home.join("code")),
            std::slice::from_ref(&project)
        )
        .is_err());
        assert!(rw_share_roots(
            &home,
            None,
            &(0..=MAX_RW_SHARES)
                .map(|index| home.join(format!("root-{index}")))
                .collect::<Vec<_>>()
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn live_share_devices_have_stable_unique_tags() {
        assert_eq!(
            rw_share_args(&LiveShare {
                root: PathBuf::from("/Users/me/Projects"),
                guest_root: "/mnt/kiln-rw".to_owned(),
                tag: "kiln-rw".to_owned(),
                fsdev_id: "kilnrw".to_owned(),
            })
            .unwrap(),
            [
                "-fsdev",
                "local,id=kilnrw,path=/Users/me/Projects,security_model=none,readonly=off,multidevs=remap",
                "-device",
                "virtio-9p-pci,fsdev=kilnrw,mount_tag=kiln-rw",
            ]
        );
        let additional_root = Path::new("/Volumes/work");
        let id = share_identity(additional_root);
        assert_eq!(
            rw_share_args(&LiveShare {
                root: additional_root.to_path_buf(),
                guest_root: format!("/mnt/kiln-rw-{id}"),
                tag: format!("kiln-rw-{id}"),
                fsdev_id: format!("kilnrw{id}"),
            })
            .unwrap(),
            [
                "-fsdev",
                &format!("local,id=kilnrw{id},path=/Volumes/work,security_model=none,readonly=off,multidevs=remap"),
                "-device",
                &format!("virtio-9p-pci,fsdev=kilnrw{id},mount_tag=kiln-rw-{id}"),
            ]
        );
    }

    #[test]
    fn pid_liveness() {
        assert_eq!(parse_pid("123\n"), Some(123));
        assert_eq!(parse_pid(" 42 "), Some(42));
        for bad in ["", "abc", "-1", "0", "1.5"] {
            assert_eq!(parse_pid(bad), None, "{bad:?}");
        }
        assert!(pid_alive(7, |pid| pid == 7));
        assert!(!pid_alive(7, |_| false));
        assert!(!pid_alive(0, |_| true));
        // The in-process probe agrees with reality: we exist, pid 0 and a
        // certainly-dead pid do not.
        assert!(process_exists(std::process::id()));
        assert!(!process_exists(0));
        assert!(!process_exists(u32::MAX));
    }

    #[test]
    fn resources_are_separate_arguments() {
        assert_eq!(
            resource_args(VmConfig {
                cpus: 4,
                memory_mib: 4096,
                share_rw: None,
                share_rws: Vec::new(),
            }),
            ["-smp", "4", "-m", "4096"]
        );
    }

    #[test]
    fn memory_is_reported_back_but_never_auto_deflated() {
        let args = memory_args();
        assert_eq!(
            args,
            ["-device", "virtio-balloon-pci,free-page-reporting=on"]
        );
        assert!(!args.iter().any(|arg| arg.contains("deflate")));
    }

    #[test]
    fn network_uses_an_explicit_netdev() {
        let args = network_args();
        assert_eq!(
            args,
            [
                "-netdev",
                "user,id=net0,hostfwd=tcp:127.0.0.1:55229-:22",
                "-device",
                "virtio-net-pci,netdev=net0",
            ]
        );
        assert!(!args.iter().any(|arg| arg == "-nic"));
        // Slirp cannot provide more than one queue, so no multiqueue flags.
        assert!(!args.iter().any(|arg| arg.contains("mq=on")));
        assert!(!args.iter().any(|arg| arg.contains("queues=")));
    }

    #[test]
    fn shares_use_one_fixed_read_only_export() {
        let args = share_args(Path::new("/Users/me/.kiln/shares")).unwrap();
        assert_eq!(
            args,
            [
                "-fsdev",
                "local,id=kilnfs,path=/Users/me/.kiln/shares,security_model=none,readonly=on,multidevs=remap",
                "-device",
                "virtio-9p-pci,fsdev=kilnfs,mount_tag=kiln",
            ]
        );
        // The path is never folded into a shell string.
        assert!(args.iter().all(|arg| !arg.contains(char::is_whitespace)));
        // A comma in the home path would inject an fsdev option.
        assert!(share_args(Path::new("/Users/me,evil/.kiln/shares")).is_err());
    }

    #[test]
    fn disks_use_an_iothread_and_safe_io_options() {
        let args = disk_args();
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-object", "iothread,id=io0"]));
        let disk = args
            .iter()
            .find(|arg| arg.starts_with("file=disk.qcow2"))
            .expect("the main disk is present");
        for option in [
            "if=none",
            "format=qcow2",
            "cache=writeback",
            "aio=threads",
            "discard=unmap",
            "detect-zeroes=unmap",
        ] {
            assert!(disk.contains(option), "{option} missing from {disk}");
        }
        // This QEMU build rejects aio=native on macOS.
        assert!(!disk.contains("aio=native"));
        let seed = args
            .iter()
            .find(|arg| arg.starts_with("file=seed.iso"))
            .expect("the seed ISO is present");
        assert!(seed.contains("readonly=on"));
        assert!(args
            .iter()
            .any(|arg| arg == "virtio-blk-pci,drive=disk0,iothread=io0,discard=on"));
        // Each option stays its own argument: none carries whitespace.
        assert!(args.iter().all(|arg| !arg.contains(char::is_whitespace)));
    }

    #[test]
    fn ssh_options_are_separate_arguments() {
        let fast = probe_args();
        assert!(fast
            .windows(2)
            .any(|pair| pair == ["-o", "ConnectTimeout=2"]));
        assert!(fast.windows(2).any(|pair| pair == ["-o", "BatchMode=yes"]));
        // Ready means Docker answers, not merely that SSH does, and the remote
        // command is bounded without waiting forever on a wedged daemon.
        assert_eq!(
            fast.last().map(String::as_str),
            Some("timeout 5 docker info")
        );
        assert!(fast.iter().any(|arg| arg == "ubuntu@127.0.0.1"));
        // Every option stays its own argument; only the remote command is a
        // single string, as ssh expects.
        assert!(fast[..fast.len() - 1]
            .iter()
            .all(|arg| !arg.contains(char::is_whitespace)));
        // Regular guest calls keep the longer connect timeout.
        assert!(ssh_args("4").contains(&"ConnectTimeout=4".to_owned()));
    }

    #[test]
    fn ssh_multiplexing_options_are_separate_arguments() {
        for args in [ssh_args("4"), probe_args()] {
            for option in [
                "ControlMaster=auto",
                "ControlPath=ssh/%C",
                "ControlPersist=yes",
                "ServerAliveInterval=15",
            ] {
                assert!(
                    args.windows(2).any(|pair| pair == ["-o", option]),
                    "{option} is not a separate -o argument"
                );
            }
            // The socket path stays short enough for a Unix socket.
            let control = args
                .iter()
                .find(|arg| arg.starts_with("ControlPath="))
                .expect("ControlPath is present");
            assert!(control.len() < 104, "{control:?} is too long for a socket");
            assert!(control.starts_with("ControlPath=ssh/"));
        }
    }

    #[test]
    fn ssh_arguments_never_form_a_shell_string() {
        for arg in ssh_args("4") {
            assert!(!arg.contains(char::is_whitespace), "{arg:?}");
            assert!(
                !arg.contains([';', '&', '|', '$', '`', '>', '<', '\'', '"']),
                "{arg:?} carries shell syntax"
            );
        }
    }

    #[test]
    fn readiness_messages() {
        assert_eq!(running_message(true), "VM is running and ready");
        assert_eq!(
            running_message(false),
            "VM is running but still starting; refresh shortly"
        );
    }

    #[test]
    fn docker_prefix_marker_is_parsed_conservatively() {
        assert_eq!(cached_prefix(Some("docker\n")), Some("docker"));
        assert_eq!(
            cached_prefix(Some(" sudo -n docker ")),
            Some("sudo -n docker")
        );
        for bad in [None, Some(""), Some("dockerx"), Some("sudo docker")] {
            assert_eq!(cached_prefix(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn only_permission_errors_are_cached() {
        assert!(permission_denied(
            b"permission denied while trying to connect to the docker API"
        ));
        assert!(!permission_denied(
            b"ssh: connect to host 127.0.0.1 port 55229: Connection refused"
        ));
        assert!(!permission_denied(b""));
    }
}
