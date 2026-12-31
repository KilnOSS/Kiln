use crate::engine::output::checked;
use anyhow::{bail, ensure, Context, Result};
use std::{
    env, fs,
    fs::{File, OpenOptions},
    io::Write as _,
    ops::RangeInclusive,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Guest resources written to `~/.kiln/vm.json`. Anything outside these
/// ranges is ignored so a bad file can never starve or overcommit the host.
const CPU_RANGE: RangeInclusive<u32> = 1..=8;
const MEMORY_RANGE: RangeInclusive<u32> = 1024..=8192;
const DEFAULT_CPUS: u32 = 2;
const DEFAULT_MEMORY_MIB: u32 = 2048;
/// Cap on live read-write 9p roots. Every root is a separate single-function
/// `virtio-9p-pci` Integrated Endpoint on the `virt` machine's single `pcie.0`
/// root bus (see `rw_share_args` and `start`), which supports 32 slots. The
/// boot command already spends 6 of them (balloon, 2x blk, net, rng, read-only
/// 9p), so 16 rw roots (22 endpoints) leave headroom for the host bridge and
/// any QEMU defaults, while 32 rw roots (38 endpoints) would not fit without
/// root-port or multifunction placement that this setup does not use.
pub(crate) const MAX_RW_SHARES: usize = 16;

/// Bounds for the post-launch wait in [`start`]: long enough for a normal
/// boot to reach SSH/Docker, short enough that a QEMU that died (or hung
/// before QMP answered) is reported instead of a false "starting" success.
/// A guest still provisioning after this window is reported as
/// still-starting with the last SSH error, never as an error.
const BOOT_WAIT: Duration = Duration::from_secs(30);
const BOOT_POLL: Duration = Duration::from_millis(500);
/// `boot.log` lines surfaced when a boot fails. Enough for a kernel panic
/// tail, bounded so the error stays readable.
const BOOT_LOG_TAIL_LINES: usize = 12;
const BOOT_LOG_TAIL_CHARS: usize = 2048;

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

mod config;
mod process;
mod ssh;

pub(crate) use config::{configured_resources, configured_rw_shares, rw_share_root};
pub(crate) use process::{parse_pid, process_exists};
pub(crate) use ssh::{docker_prefix, ssh, ssh_options, ssh_tty};

use config::{
    disk_args, host_cpus, host_memory_mib, load_config, memory_args, network_args, resource_args,
    rw_share_args, rw_share_roots, share_args, validate_resources,
};
use process::{
    await_boot, boot_log_tail, cleanup_stale_runtime, process_looks_like_qemu, running, vm_state,
    StartLock, VmState,
};
use ssh::ready;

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
    // Held for the whole start (including first-boot provisioning) so two
    // engine processes cannot race a second QEMU onto the same disk.
    let _start_lock = StartLock::acquire(&home)?;
    match vm_state(&home) {
        (VmState::Running, _) => {
            // The VM survived an engine restart: drop ledger rows whose container
            // no longer exists before reporting the existing instance. A successful
            // reconcile already proved Docker answers, so the extra SSH probe is
            // only needed when the guest did not respond.
            let answered = super::forward::reconcile(&home)?;
            return Ok(running_message(answered || ready(&home)).into());
        }
        (VmState::Unreachable, pid) => {
            let pid = pid.context("QEMU pid vanished while its state was read")?;
            if process_looks_like_qemu(pid) {
                // A live QEMU owns disk.qcow2 and the SSH forward. Deleting
                // its pid file and booting a second one would fail on those
                // locks, so surface the hung state instead of retrying blind.
                bail!(
                    "The Docker VM process (pid {pid}) is alive but its QMP monitor is not answering, so it may be hung. Last boot.log lines:\n{}\nStop the VM (or wait for it to respond) before starting it again; its guest disk was not modified.",
                    boot_log_tail(&home)
                );
            }
            // The pid was reused by an unrelated process after QEMU died:
            // the pid file is stale, and only the leftover files go.
            cleanup_stale_runtime(&home)?;
        }
        (VmState::Stopped, _) => cleanup_stale_runtime(&home)?,
    }
    let config = load_config(&home);
    validate_resources(&config, host_cpus(), host_memory_mib())?;
    let provisioned_now = !provisioned(&home);
    if provisioned_now {
        checked(
            Command::new("/bin/bash").args(["-c", include_str!("../../../../runtime/provision.sh")]),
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
    // `-daemonize` only proves the launcher returned, not that QEMU stayed
    // up: wait (bounded) for the pid/QMP/SSH picture before claiming success,
    // so an immediate exit surfaces its boot.log tail instead.
    let mut message = await_boot(&home, BOOT_WAIT)?;
    if provisioned_now && message.contains("still starting") {
        message.push_str(" First boot installs Docker and Compose; this can take a few minutes.");
    }
    // A fresh QEMU knows only the SSH forward, so replay the ledger onto the
    // new netdev now. Entries that can no longer bind are dropped.
    super::forward::restore(&home)?;
    Ok(message)
}


#[cfg(test)]
mod tests;
