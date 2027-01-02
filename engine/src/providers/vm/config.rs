use super::{
    root, LiveShare, VmConfig, CPU_RANGE, DEFAULT_CPUS, DEFAULT_MEMORY_MIB, IO_THREAD,
    MAX_RW_SHARES, MEMORY_RANGE, NETDEV, SSH_PORT,
};
use anyhow::{ensure, Context, Result};
use std::{
    fs,
    ops::RangeInclusive,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    thread,
};

/// Clamp an optional numeric setting to `range`, falling back to `default`.
pub(super) fn bounded(value: Option<u64>, range: RangeInclusive<u32>, default: u32) -> u32 {
    value
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| range.contains(v))
        .unwrap_or(default)
}

/// Parse `vm.json`. Invalid numbers are dropped field by field, so one bad
/// entry never discards a valid one. `memory` and `memoryMiB` are both MiB.
pub(super) fn parse_config(raw: &str) -> VmConfig {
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
pub(super) fn load_config(home: &Path) -> VmConfig {
    fs::read_to_string(home.join("vm.json"))
        .map(|raw| parse_config(&raw))
        .unwrap_or_default()
}

/// Interpret a raw sysctl value: the CPU counts are 4-byte ints and
/// `hw.memsize` an 8-byte int on macOS. Negative or other widths are not
/// a usable capacity, matching the old text parse of the command output.
pub(super) fn parse_sysctl_value(bytes: &[u8]) -> Option<u64> {
    match bytes {
        [b0, b1, b2, b3] => i32::from_ne_bytes([*b0, *b1, *b2, *b3]).try_into().ok(),
        [b0, b1, b2, b3, b4, b5, b6, b7] => {
            i64::from_ne_bytes([*b0, *b1, *b2, *b3, *b4, *b5, *b6, *b7])
                .try_into()
                .ok()
        }
        _ => None,
    }
}

/// In-process `sysctlbyname`: asking the kernel directly avoids forking
/// `/usr/sbin/sysctl` on every VM start.
fn sysctlbyname_u64(key: &str) -> Option<u64> {
    let name = std::ffi::CString::new(key).ok()?;
    let mut buf = [0u8; 8];
    let mut len = buf.len();
    // SAFETY: `name` is NUL-terminated for the call, `buf`/`len` describe a
    // valid writable out-buffer, and no new value is supplied.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || len > buf.len() {
        return None;
    }
    parse_sysctl_value(&buf[..len])
}

pub(super) fn sysctl_u64(key: &str) -> Option<u64> {
    if let Some(value) = sysctlbyname_u64(key) {
        return Some(value);
    }
    let output = Command::new("/usr/sbin/sysctl")
        .args(["-n", key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

/// Physical CPU count on this Mac, mirroring the machine provider's probe.
pub(super) fn host_cpus() -> u32 {
    sysctl_u64("hw.physicalcpu")
        .or_else(|| sysctl_u64("hw.ncpu"))
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .or_else(|| thread::available_parallelism().ok().map(|n| n.get() as u32))
        .unwrap_or(1)
}

/// Total RAM in MiB, or `None` when the host probe fails. Unknown capacity
/// must not invent a cap that refuses a valid configuration.
pub(super) fn host_memory_mib() -> Option<u32> {
    sysctl_u64("hw.memsize")
        .map(|bytes| bytes / 1_048_576)
        .and_then(|mib| u32::try_from(mib).ok())
        .filter(|mib| *mib > 0)
}

/// Refuse a configuration this host cannot satisfy, before QEMU is launched
/// against it. `vm.json` is written by the Settings UI and by hand, so boot
/// is the fail-closed gate: a VM sized past the physical CPUs, or past half
/// the host RAM (the machine provider's cap), errors here with the actual
/// numbers instead of thrashing the host or failing inside QEMU. The guest
/// disk is untouched; editing `~/.kiln/vm.json` and retrying is the fix.
pub(super) fn validate_resources(
    config: &VmConfig,
    cpus: u32,
    host_memory_mib: Option<u32>,
) -> Result<()> {
    ensure!(
        CPU_RANGE.contains(&config.cpus),
        "vm.json cpus {} is outside {}..={}",
        config.cpus,
        CPU_RANGE.start(),
        CPU_RANGE.end()
    );
    ensure!(
        MEMORY_RANGE.contains(&config.memory_mib),
        "vm.json memoryMiB {} is outside {}..={}",
        config.memory_mib,
        MEMORY_RANGE.start(),
        MEMORY_RANGE.end()
    );
    ensure!(
        config.cpus <= cpus,
        "vm.json requests {} CPUs but this Mac has {cpus}; lower cpus in ~/.kiln/vm.json",
        config.cpus
    );
    if let Some(host_mib) = host_memory_mib {
        let cap = host_mib / 2;
        ensure!(
            config.memory_mib <= cap,
            "vm.json requests {} MiB but this Mac has {host_mib} MiB (cap {cap} MiB, half of host RAM); lower memoryMiB in ~/.kiln/vm.json",
            config.memory_mib
        );
    }
    Ok(())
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
pub(super) fn memory_args() -> Vec<String> {
    vec![
        "-device".to_owned(),
        "virtio-balloon-pci,free-page-reporting=on".to_owned(),
    ]
}

/// QEMU resource flags, always as separate arguments.
pub(super) fn resource_args(config: VmConfig) -> Vec<String> {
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
pub(super) fn disk_args() -> Vec<String> {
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
pub(super) fn network_args() -> Vec<String> {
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
pub(super) fn share_args(shares: &Path) -> Result<Vec<String>> {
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
/// The canonical home, resolved once per validation batch: `$HOME` itself
/// may be a symlink (on macOS /var is one), so comparisons need the real
/// home, but canonicalizing it again for every configured root is wasted
/// path resolution.
fn canonical_home(home_dir: &Path) -> PathBuf {
    fs::canonicalize(home_dir).unwrap_or_else(|_| home_dir.to_path_buf())
}

#[cfg(test)]
pub(crate) fn rw_share_root(home_dir: &Path, configured: &Path) -> Result<PathBuf> {
    rw_share_root_at(&canonical_home(home_dir), configured)
}

/// [`rw_share_root`] against an already-canonical home.
fn rw_share_root_at(home_dir: &Path, configured: &Path) -> Result<PathBuf> {
    ensure!(
        configured.is_absolute(),
        "The read-write share path must be absolute"
    );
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
        canonical.as_path() != home_dir,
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

pub(super) fn share_identity(path: &Path) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in path.as_os_str().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

pub(super) fn rw_share_roots(
    home_dir: &Path,
    primary: Option<&Path>,
    additional: &[PathBuf],
) -> Result<Vec<LiveShare>> {
    let configured_count = usize::from(primary.is_some()) + additional.len();
    ensure!(
        configured_count <= MAX_RW_SHARES,
        "At most {MAX_RW_SHARES} live read-write folders can be configured"
    );
    let home_dir = canonical_home(home_dir);
    let mut roots: Vec<LiveShare> = Vec::with_capacity(configured_count);
    if let Some(path) = primary {
        let root = rw_share_root_at(&home_dir, path)?;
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
            guest_root: crate::providers::share::RW_GUEST_ROOT.to_owned(),
            tag: "kiln-rw".to_owned(),
            fsdev_id: "kilnrw".to_owned(),
        });
    }
    for path in additional {
        let root = rw_share_root_at(&home_dir, path)?;
        ensure!(
            roots
                .iter()
                .all(|existing| !root.starts_with(&existing.root)
                    && !existing.root.starts_with(&root)),
            "Live read-write folders cannot overlap: {}",
            root.display()
        );
        let id = share_identity(&root);
        let tag = format!("kiln-rw-{id}");
        let fsdev_id = format!("kilnrw{id}");
        ensure!(
            roots
                .iter()
                .all(|existing| existing.tag != tag && existing.fsdev_id != fsdev_id),
            "Live read-write folders have colliding identities"
        );
        roots.push(LiveShare {
            root,
            guest_root: format!("{}-{id}", crate::providers::share::RW_GUEST_ROOT),
            tag,
            fsdev_id,
        });
    }
    Ok(roots)
}

/// QEMU flags for the gated second 9p export. Read-write, so the guest can
/// change host files; the caller must have validated the root first.
pub(super) fn rw_share_args(share: &LiveShare) -> Result<Vec<String>> {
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
