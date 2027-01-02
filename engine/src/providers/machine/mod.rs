//! Persistent Linux machines on the QEMU/HVF fallback.
//!
//! Every machine lives in its own owner-only directory under
//! `~/.kiln/machines/<name>`. Base cloud images are shared, read-only and
//! pinned by SHA-256 in `~/.kiln/images`. Nothing here ever boots on `list`,
//! `catalog`, `ssh-config` or `logs`: `start` is the only boot path.

use super::vm;
use crate::engine::output::{checked, checked_tail};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    net::TcpListener,
    os::unix::{
        fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod actions;
mod package;
mod runtime;
#[cfg(test)]
mod tests;

use actions::{
    catalog, create, delete, list, logs, machine_devices, set_passthrough, set_resources,
    ssh_config_action, start, stop,
};
use package::{clone_machine, export_machine, import_machine, list_snapshots, manage_snapshot};

pub(super) const QEMU: &str = "/opt/homebrew/bin/qemu-system-aarch64";
pub(super) const QEMU_IMG: &str = "/opt/homebrew/bin/qemu-img";
pub(super) const QEMU_BIOS: &str = "/opt/homebrew/share/qemu/edk2-aarch64-code.fd";

pub(super) const DEFAULT_CPUS: u32 = 2;
pub(super) const DEFAULT_MEMORY_MIB: u32 = 2048;
pub(super) const DEFAULT_DISK_GIB: u32 = 32;
pub(super) const MIN_MEMORY_MIB: u32 = 1024;

/// The Docker guest owns 55229; machines use the next hundred ports.
pub(super) const PORT_FIRST: u16 = 55230;
pub(super) const PORT_LAST: u16 = 55329;

/// Graceful shutdown budget before the destructive escalation.
pub(super) const STOP_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const FORCE_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const TERM_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const KILL_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const QMP_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) const LOG_TAIL_BYTES: usize = 256 * 1024;
pub(super) const LOG_TAIL_LINES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ImagePin {
    distro: &'static str,
    version: &'static str,
    arch: &'static str,
    url: &'static str,
    sha256: &'static str,
    tier: u32,
    download_mib: u32,
    min_disk_gib: u32,
}

/// Ubuntu 24.04 LTS (noble) arm64 cloud image, pinned to a dated serial.
/// The digest is the trust anchor; the URL is only a transport.
pub(super) const UBUNTU: ImagePin = ImagePin {
    distro: "ubuntu",
    version: "24.04",
    arch: "arm64",
    url: "https://cloud-images.ubuntu.com/noble/20261215/noble-server-cloudimg-arm64.img",
    sha256: "988fa609ca9078ab9374d7574adb0c86ff108340a1afd24e1131018dcf9fb6c5",
    tier: 1,
    download_mib: 577,
    min_disk_gib: 16,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Machine {
    name: String,
    distro: String,
    version: String,
    arch: String,
    image_sha256: String,
    cpus: u32,
    memory_mib: u32,
    disk_gib: u32,
    ssh_user: String,
    ssh_host: String,
    ssh_port: u16,
    created_at: String,
    usb_passthrough: Option<String>,
    serial_passthrough: Option<String>,
}

impl Machine {
    fn image_filename(&self) -> String {
        image_filename(&self.image_sha256, &self.distro, &self.version)
    }

    fn to_json(&self) -> Value {
        json!({
            "schema": 1,
            "name": self.name,
            "backend": "qemu",
            "distro": self.distro,
            "version": self.version,
            "arch": self.arch,
            "image": self.image_filename(),
            "imageSHA256": self.image_sha256,
            "cpus": self.cpus,
            "memoryMiB": self.memory_mib,
            "diskVirtualGiB": self.disk_gib,
            "sshUser": self.ssh_user,
            "sshHost": self.ssh_host,
            "sshPort": self.ssh_port,
            "profile": "isolated",
            "homeMount": "none",
            "mounts": [],
            "createdAt": self.created_at,
            "usbPassthrough": self.usb_passthrough,
            "serialPassthrough": self.serial_passthrough,
        })
    }

    fn from_json(value: &Value) -> Result<Self> {
        let schema = value
            .get("schema")
            .and_then(Value::as_u64)
            .context("machine.json has no schema")?;
        ensure!(schema == 1, "Unsupported machine.json schema {schema}");
        ensure!(
            value.get("backend").and_then(Value::as_str) == Some("qemu"),
            "machine.json has an unsupported backend"
        );
        let machine = Self {
            name: string_field(value, "name")?,
            distro: string_field(value, "distro")?,
            version: string_field(value, "version")?,
            arch: string_field(value, "arch")?,
            image_sha256: string_field(value, "imageSHA256")?,
            cpus: u32_field(value, "cpus")?,
            memory_mib: u32_field(value, "memoryMiB")?,
            disk_gib: u32_field(value, "diskVirtualGiB")?,
            ssh_user: string_field(value, "sshUser")?,
            ssh_host: string_field(value, "sshHost")?,
            ssh_port: port_field(value, "sshPort")?,
            created_at: string_field(value, "createdAt")?,
            usb_passthrough: optional_string(value, "usbPassthrough")?,
            serial_passthrough: optional_string(value, "serialPassthrough")?,
        };
        validate_name(&machine.name)?;
        ensure!(machine.arch == "arm64", "machine.json is not arm64");
        ensure!(
            is_sha256(&machine.image_sha256),
            "machine.json has an invalid image digest"
        );
        ensure!(
            machine.ssh_host == "127.0.0.1",
            "machine.json does not use loopback SSH"
        );
        ensure!(
            !machine.ssh_user.is_empty() && machine.ssh_user != "root",
            "machine.json has an invalid SSH user"
        );
        ensure!(machine.cpus > 0, "machine.json has no CPUs");
        ensure!(machine.memory_mib > 0, "machine.json has no memory");
        ensure!(machine.disk_gib > 0, "machine.json has no disk");
        Ok(machine)
    }
}

pub(super) fn string_field(value: &Value, key: &str) -> Result<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("machine.json is missing {key}"))
}

pub(super) fn optional_string(value: &Value, key: &str) -> Result<Option<String>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => bail!("machine.json has an invalid {key}"),
    }
}

pub(super) fn u32_field(value: &Value, key: &str) -> Result<u32> {
    let number = value
        .get(key)
        .and_then(Value::as_u64)
        .with_context(|| format!("machine.json is missing {key}"))?;
    u32::try_from(number).with_context(|| format!("machine.json has an invalid {key}"))
}

pub(super) fn port_field(value: &Value, key: &str) -> Result<u16> {
    let number = u32_field(value, key)?;
    u16::try_from(number).with_context(|| format!("machine.json has an invalid {key}"))
}

/// A machine name is one lowercase DNS label. It becomes a directory name, a
/// QEMU `-name` value and an SSH host alias, so nothing else is accepted.
pub(super) fn validate_name(name: &str) -> Result<()> {
    ensure!(!name.is_empty(), "Machine name is required");
    ensure!(
        name.len() <= 63,
        "Machine name must be at most 63 characters"
    );
    let bytes = name.as_bytes();
    ensure!(
        bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit(),
        "Machine name must start with a lowercase letter or digit"
    );
    ensure!(
        bytes[bytes.len() - 1].is_ascii_lowercase() || bytes[bytes.len() - 1].is_ascii_digit(),
        "Machine name must end with a lowercase letter or digit"
    );
    ensure!(
        bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-'),
        "Machine name may contain only lowercase letters, digits and hyphens"
    );
    ensure!(name != "_images", "Machine name is reserved");
    Ok(())
}

pub(super) fn validate_usb_passthrough(raw: &str) -> Result<String> {
    let (vendor, product) = raw
        .split_once(':')
        .context("USB passthrough must use vendor:product in 4 hex digits")?;
    ensure!(
        vendor.len() == 4
            && product.len() == 4
            && vendor.bytes().all(|byte| byte.is_ascii_hexdigit())
            && product.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "USB passthrough must use vendor:product in 4 hex digits"
    );
    let mut normalized = String::with_capacity(9);
    for (index, part) in [vendor, product].iter().enumerate() {
        if index > 0 {
            normalized.push(':');
        }
        for byte in part.bytes() {
            normalized.push(char::from(byte.to_ascii_lowercase()));
        }
    }
    Ok(normalized)
}

pub(super) fn validate_serial_passthrough(raw: &str) -> Result<String> {
    ensure!(
        raw.starts_with("/dev/cu.") && !raw.contains(char::is_whitespace) && !raw.contains(".."),
        "Serial passthrough must be an absolute /dev/cu.* device path"
    );
    let metadata =
        fs::symlink_metadata(raw).with_context(|| format!("Serial device {raw} was not found"))?;
    ensure!(
        metadata.file_type().is_symlink() || metadata.file_type().is_char_device(),
        "Serial passthrough must refer to a character device"
    );
    Ok(raw.to_owned())
}

pub(super) fn check_cpus(cpus: u32, max: u32) -> Result<()> {
    ensure!(cpus > 0, "CPUs must be at least 1");
    ensure!(cpus <= max, "CPUs must be at most {max} on this Mac");
    Ok(())
}

pub(super) fn check_memory(mib: u32, max: u32) -> Result<()> {
    ensure!(
        mib >= MIN_MEMORY_MIB,
        "Memory must be at least {MIN_MEMORY_MIB} MiB"
    );
    ensure!(mib <= max, "Memory must be at most {max} MiB on this Mac");
    Ok(())
}

pub(super) fn sysctl_u64(key: &str) -> Option<u64> {
    let output = Command::new("/usr/sbin/sysctl")
        .args(["-n", key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

pub(super) fn host_cpus() -> u32 {
    sysctl_u64("hw.physicalcpu")
        .or_else(|| sysctl_u64("hw.ncpu"))
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .or_else(|| thread::available_parallelism().ok().map(|n| n.get() as u32))
        .unwrap_or(1)
}

pub(super) fn host_memory_mib() -> u32 {
    sysctl_u64("hw.memsize")
        .map(|bytes| bytes / 1_048_576)
        .and_then(|mib| u32::try_from(mib).ok())
        .filter(|mib| *mib > 0)
        .unwrap_or(8192)
}

/// No x86_64 path and no Rosetta. The engine itself must be a native arm64
/// process; a translated process would hand QEMU the wrong architecture.
pub(super) fn ensure_native_arm() -> Result<()> {
    ensure!(
        cfg!(target_arch = "aarch64"),
        "Kiln machines require an Apple Silicon (arm64) host; x86_64 is not supported"
    );
    if sysctl_u64("sysctl.proc_translated") == Some(1) {
        bail!("Kiln is running under Rosetta. Use the arm64 build; x86_64 is not supported");
    }
    Ok(())
}

pub(super) fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn has_dated_segment(url: &str) -> bool {
    url.split('/')
        .any(|segment| segment.len() >= 6 && segment.bytes().all(|b| b.is_ascii_digit()))
}

/// Case-insensitive substring search for the short ASCII needles used below,
/// without allocating a lowercased copy of the haystack.
pub(super) fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    // Match `str::contains` for the empty needle; every caller below passes
    // a non-empty literal, but the helper should not diverge from `contains`.
    if needle.is_empty() {
        return true;
    }
    let (haystack, needle) = (haystack.as_bytes(), needle.as_bytes());
    haystack.len() >= needle.len()
        && haystack
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

/// A pin is usable only when it is arm64, HTTPS, dated and carries a real
/// digest. `PENDING` or a moving `current/` path fails closed.
pub(super) fn validate_pin(pin: &ImagePin) -> Result<()> {
    ensure!(pin.arch == "arm64", "The image is not arm64");
    ensure!(is_sha256(pin.sha256), "The pinned SHA-256 is invalid");
    ensure!(
        pin.url.starts_with("https://"),
        "The image URL is not HTTPS"
    );
    ensure!(
        !pin.url.contains(['?', '#']),
        "The image URL has a query or fragment"
    );
    ensure!(has_dated_segment(pin.url), "The image URL is not dated");
    for rejected in ["current", "latest", "rosetta", "x86_64", "amd64"] {
        ensure!(
            !contains_ascii_ci(pin.url, rejected),
            "The image URL contains the rejected term {rejected}"
        );
    }
    Ok(())
}

/// Base images never come from a Homebrew prefix or an emulation path.
pub(super) fn validate_image_path(path: &Path) -> Result<()> {
    let text = path.to_string_lossy();
    ensure!(
        !text.starts_with("/opt/homebrew"),
        "Refusing to use an image from a Homebrew prefix"
    );
    for rejected in ["rosetta", "x86_64", "amd64"] {
        ensure!(
            !contains_ascii_ci(&text, rejected),
            "Refusing to use a non-arm64 image path"
        );
    }
    Ok(())
}

pub(super) fn image_filename(sha256: &str, distro: &str, version: &str) -> String {
    format!("{sha256}-{distro}-{version}-arm64.img")
}

pub(super) fn image_path(machine: &Machine) -> Result<PathBuf> {
    let path = vm::root()?.join("images").join(machine.image_filename());
    validate_image_path(&path)?;
    Ok(path)
}

pub(super) fn choose_port(used: &HashSet<u16>, bindable: impl Fn(u16) -> bool) -> Option<u16> {
    (PORT_FIRST..=PORT_LAST).find(|port| !used.contains(port) && bindable(*port))
}

pub(super) fn can_bind(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

pub(crate) fn run(action: &str, args: &[String]) -> Result<Value> {
    match action {
        "list" => list(),
        "catalog" => Ok(catalog()),
        "create" => create(args),
        "clone" => clone_machine(args),
        "export" => export_machine(args),
        "import" => import_machine(args),
        "snapshots" => list_snapshots(args),
        "snapshot-create" => manage_snapshot(args, "create"),
        "snapshot-restore" => manage_snapshot(args, "restore"),
        "snapshot-delete" => manage_snapshot(args, "delete"),
        "devices" => machine_devices(),
        "set-passthrough" => set_passthrough(args),
        "set-resources" => set_resources(args),
        "start" => start(args),
        "stop" => stop(args),
        "delete" => delete(args),
        "ssh-config" => ssh_config_action(args),
        "logs" => logs(args),
        _ => bail!("Unsupported machine action"),
    }
}

/// Stable code for machine errors, mapped before the generic runtime words.
pub(crate) fn error_code(message: &str) -> &'static str {
    if contains_ascii_ci(message, "checksum-mismatch") {
        return "checksum-mismatch";
    }
    // "no free ssh port" contains "ssh port", so it needs no second scan.
    if contains_ascii_ci(message, "ssh port") {
        return "port-in-use";
    }
    if contains_ascii_ci(message, "timed out") || contains_ascii_ci(message, "timeout:") {
        return "timeout";
    }
    if contains_ascii_ci(message, "already exists") || contains_ascii_ci(message, "in progress") {
        return "in-use";
    }
    if contains_ascii_ci(message, "is running") || contains_ascii_ci(message, "running but") {
        return "running";
    }
    if contains_ascii_ci(message, "not found")
        || contains_ascii_ci(message, "was not found")
        || contains_ascii_ci(message, "does not exist")
    {
        return "not-found";
    }
    super::error_code(message)
}
