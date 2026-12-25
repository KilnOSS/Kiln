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

const QEMU: &str = "/opt/homebrew/bin/qemu-system-aarch64";
const QEMU_IMG: &str = "/opt/homebrew/bin/qemu-img";
const QEMU_BIOS: &str = "/opt/homebrew/share/qemu/edk2-aarch64-code.fd";

const DEFAULT_CPUS: u32 = 2;
const DEFAULT_MEMORY_MIB: u32 = 2048;
const DEFAULT_DISK_GIB: u32 = 32;
const MIN_MEMORY_MIB: u32 = 1024;

/// The Docker guest owns 55229; machines use the next hundred ports.
const PORT_FIRST: u16 = 55230;
const PORT_LAST: u16 = 55329;

/// Graceful shutdown budget before the destructive escalation.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const FORCE_TIMEOUT: Duration = Duration::from_secs(10);
const TERM_TIMEOUT: Duration = Duration::from_secs(5);
const KILL_TIMEOUT: Duration = Duration::from_secs(5);
const QMP_TIMEOUT: Duration = Duration::from_secs(30);

const LOG_TAIL_BYTES: usize = 256 * 1024;
const LOG_TAIL_LINES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ImagePin {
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
const UBUNTU: ImagePin = ImagePin {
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
struct Machine {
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

fn string_field(value: &Value, key: &str) -> Result<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("machine.json is missing {key}"))
}

fn optional_string(value: &Value, key: &str) -> Result<Option<String>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => bail!("machine.json has an invalid {key}"),
    }
}

fn u32_field(value: &Value, key: &str) -> Result<u32> {
    let number = value
        .get(key)
        .and_then(Value::as_u64)
        .with_context(|| format!("machine.json is missing {key}"))?;
    u32::try_from(number).with_context(|| format!("machine.json has an invalid {key}"))
}

fn port_field(value: &Value, key: &str) -> Result<u16> {
    let number = u32_field(value, key)?;
    u16::try_from(number).with_context(|| format!("machine.json has an invalid {key}"))
}

/// A machine name is one lowercase DNS label. It becomes a directory name, a
/// QEMU `-name` value and an SSH host alias, so nothing else is accepted.
fn validate_name(name: &str) -> Result<()> {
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

fn validate_usb_passthrough(raw: &str) -> Result<String> {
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
    Ok(format!(
        "{}:{}",
        vendor.to_ascii_lowercase(),
        product.to_ascii_lowercase()
    ))
}

fn validate_serial_passthrough(raw: &str) -> Result<String> {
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

fn check_cpus(cpus: u32, max: u32) -> Result<()> {
    ensure!(cpus > 0, "CPUs must be at least 1");
    ensure!(cpus <= max, "CPUs must be at most {max} on this Mac");
    Ok(())
}

fn check_memory(mib: u32, max: u32) -> Result<()> {
    ensure!(
        mib >= MIN_MEMORY_MIB,
        "Memory must be at least {MIN_MEMORY_MIB} MiB"
    );
    ensure!(mib <= max, "Memory must be at most {max} MiB on this Mac");
    Ok(())
}

fn sysctl_u64(key: &str) -> Option<u64> {
    let output = Command::new("/usr/sbin/sysctl")
        .args(["-n", key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

fn host_cpus() -> u32 {
    sysctl_u64("hw.physicalcpu")
        .or_else(|| sysctl_u64("hw.ncpu"))
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .or_else(|| thread::available_parallelism().ok().map(|n| n.get() as u32))
        .unwrap_or(1)
}

fn host_memory_mib() -> u32 {
    sysctl_u64("hw.memsize")
        .map(|bytes| bytes / 1_048_576)
        .and_then(|mib| u32::try_from(mib).ok())
        .filter(|mib| *mib > 0)
        .unwrap_or(8192)
}

/// No x86_64 path and no Rosetta. The engine itself must be a native arm64
/// process; a translated process would hand QEMU the wrong architecture.
fn ensure_native_arm() -> Result<()> {
    ensure!(
        cfg!(target_arch = "aarch64"),
        "Kiln machines require an Apple Silicon (arm64) host; x86_64 is not supported"
    );
    if sysctl_u64("sysctl.proc_translated") == Some(1) {
        bail!("Kiln is running under Rosetta. Use the arm64 build; x86_64 is not supported");
    }
    Ok(())
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn has_dated_segment(url: &str) -> bool {
    url.split('/')
        .any(|segment| segment.len() >= 6 && segment.bytes().all(|b| b.is_ascii_digit()))
}

/// A pin is usable only when it is arm64, HTTPS, dated and carries a real
/// digest. `PENDING` or a moving `current/` path fails closed.
fn validate_pin(pin: &ImagePin) -> Result<()> {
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
    let lower = pin.url.to_ascii_lowercase();
    for rejected in ["current", "latest", "rosetta", "x86_64", "amd64"] {
        ensure!(
            !lower.contains(rejected),
            "The image URL contains the rejected term {rejected}"
        );
    }
    Ok(())
}

/// Base images never come from a Homebrew prefix or an emulation path.
fn validate_image_path(path: &Path) -> Result<()> {
    let text = path.to_string_lossy();
    ensure!(
        !text.starts_with("/opt/homebrew"),
        "Refusing to use an image from a Homebrew prefix"
    );
    let lower = text.to_ascii_lowercase();
    for rejected in ["rosetta", "x86_64", "amd64"] {
        ensure!(
            !lower.contains(rejected),
            "Refusing to use a non-arm64 image path"
        );
    }
    Ok(())
}

fn image_filename(sha256: &str, distro: &str, version: &str) -> String {
    format!("{sha256}-{distro}-{version}-arm64.img")
}

fn image_path(machine: &Machine) -> Result<PathBuf> {
    let path = vm::root()?.join("images").join(machine.image_filename());
    validate_image_path(&path)?;
    Ok(path)
}

fn choose_port(used: &HashSet<u16>, bindable: impl Fn(u16) -> bool) -> Option<u16> {
    (PORT_FIRST..=PORT_LAST).find(|port| !used.contains(port) && bindable(*port))
}

fn can_bind(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

fn machines_root() -> Result<PathBuf> {
    Ok(vm::root()?.join("machines"))
}

/// Read-only verbs never create the machines root.
fn existing_root() -> Result<Option<PathBuf>> {
    let root = machines_root()?;
    match fs::symlink_metadata(&root) {
        Ok(meta) => {
            ensure!(
                meta.is_dir() && !meta.file_type().is_symlink(),
                "{} must be a real directory",
                root.display()
            );
            Ok(Some(root))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Could not read {}", root.display())),
    }
}

fn ensure_machines_root() -> Result<PathBuf> {
    let root = machines_root()?;
    fs::create_dir_all(&root)?;
    vm::restrict(&root, 0o700)?;
    Ok(root)
}

fn machine_dir(root: &Path, name: &str) -> Result<PathBuf> {
    validate_name(name)?;
    Ok(root.join(name))
}

fn config_path(dir: &Path) -> PathBuf {
    dir.join("machine.json")
}

fn read_machine(dir: &Path) -> Result<Machine> {
    let path = config_path(dir);
    let raw =
        fs::read_to_string(&path).with_context(|| format!("Could not read {}", path.display()))?;
    let value: Value = serde_json::from_str(&raw)
        .with_context(|| format!("{} is not valid JSON", path.display()))?;
    let machine = Machine::from_json(&value)?;
    let dir_name = dir.file_name().and_then(|name| name.to_str());
    ensure!(
        dir_name == Some(machine.name.as_str()),
        "Machine configuration does not match its directory"
    );
    Ok(machine)
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let parent = path.parent().context("The path has no parent")?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp = parent.join(format!(
        ".{}.tmp-{}-{nanos}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("machine"),
        std::process::id()
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temp)
            .with_context(|| format!("Could not create {}", temp.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// A pid lock under the machines root. A lock whose process is gone is stale
/// and may be replaced; a live one makes a second mutation fail instead of
/// racing port allocation or deletion.
struct Lock {
    path: PathBuf,
}

impl Lock {
    fn acquire(root: &Path) -> Result<Self> {
        let path = root.join(".lock");
        for attempt in 0..2 {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(mut file) => {
                    let _ = writeln!(file, "{}", std::process::id());
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let holder = fs::read_to_string(&path)
                        .ok()
                        .and_then(|text| text.trim().parse::<u32>().ok());
                    let stale = holder.is_some_and(|pid| !vm::process_exists(pid));
                    if stale && attempt == 0 {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    bail!("Another machine operation is in progress");
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Could not create {}", path.display()))
                }
            }
        }
        bail!("Another machine operation is in progress")
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    let output = checked(
        Command::new("/usr/bin/shasum")
            .args(["-a", "256"])
            .arg(path),
    )?;
    let hash = output.split_whitespace().next().unwrap_or("").to_owned();
    ensure!(is_sha256(&hash), "Could not read a SHA-256 digest");
    Ok(hash)
}

/// Download the pinned image once, verify it, and reuse it from then on.
/// A cached file is re-hashed before every use: a corrupted base would corrupt
/// every machine built on it.
fn ensure_image(machine: &Machine) -> Result<PathBuf> {
    validate_pin(&UBUNTU)?;
    ensure!(
        machine.image_sha256 == UBUNTU.sha256,
        "This machine's pinned image is not in the catalog"
    );
    let path = image_path(machine)?;
    if path.is_file() {
        let actual = sha256_file(&path)?;
        ensure!(
            actual == machine.image_sha256,
            "checksum-mismatch: cached image has {actual}, expected {}. Remove it and create again.",
            machine.image_sha256
        );
        return Ok(path);
    }
    let dir = path.parent().context("The image path has no parent")?;
    fs::create_dir_all(dir)?;
    vm::restrict(dir, 0o700)?;
    let part = dir.join(format!(".part.{}", machine.image_sha256));
    let _ = fs::remove_file(&part);
    let mut curl = Command::new("/usr/bin/curl");
    curl.args([
        "-fL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "5",
        "--retry",
        "3",
        "--retry-delay",
        "2",
        "--connect-timeout",
        "30",
        "--silent",
        "--show-error",
        "-o",
    ])
    .arg(&part)
    .arg(UBUNTU.url);
    if let Err(error) = checked_tail(&mut curl) {
        let _ = fs::remove_file(&part);
        return Err(error).context("Could not download the Ubuntu image");
    }
    let actual = sha256_file(&part)?;
    if actual != machine.image_sha256 {
        let _ = fs::remove_file(&part);
        bail!(
            "checksum-mismatch: downloaded image has {actual}, expected {}. It was discarded.",
            machine.image_sha256
        );
    }
    fs::rename(&part, &path)?;
    vm::restrict(&path, 0o600)?;
    Ok(path)
}

fn verified_cached_image(machine: &Machine) -> Result<PathBuf> {
    let path = image_path(machine)?;
    let metadata = fs::symlink_metadata(&path)
        .with_context(|| format!("The pinned base image is missing: {}", path.display()))?;
    ensure!(
        metadata.file_type().is_file(),
        "The pinned base image is not a regular file"
    );
    let actual = sha256_file(&path)?;
    ensure!(
        actual == machine.image_sha256,
        "checksum-mismatch: cached image has {actual}, expected {}",
        machine.image_sha256
    );
    Ok(path)
}

fn user_data(public_key: &str, refresh_identity: bool) -> String {
    let mut data = format!(
        "#cloud-config\n\
         ssh_pwauth: false\n\
         disable_root: true\n\
         users:\n\
         \x20 - name: ubuntu\n\
         \x20   gecos: Kiln Machine\n\
         \x20   groups: [sudo]\n\
         \x20   sudo: ALL=(ALL) NOPASSWD:ALL\n\
         \x20   shell: /bin/bash\n\
         \x20   lock_passwd: true\n\
         \x20   ssh_authorized_keys:\n\
         \x20     - {public_key}\n\
         growpart:\n\
         \x20 mode: auto\n\
         \x20 devices: ['/']\n\
         resize_rootfs: true\n\
         package_update: true\n\
         packages: [openssh-server]\n"
    );
    if refresh_identity {
        data.push_str(
            "bootcmd:\n\
             \x20 - cloud-init-per instance kiln-machine-identity sh -c 'rm -f /etc/machine-id /var/lib/dbus/machine-id /etc/ssh/ssh_host_* && systemd-machine-id-setup && ssh-keygen -A'\n\
             write_files:\n\
             \x20 - path: /home/ubuntu/.ssh/authorized_keys\n\
             \x20   owner: ubuntu:ubuntu\n\
             \x20   permissions: '0600'\n\
             \x20   defer: true\n\
             \x20   content: |\n\
             \x20     {public_key}\n",
        );
    }
    data.push_str(
        "runcmd:\n\
         \x20 - systemctl enable --now ssh || systemctl enable --now sshd\n\
         \x20 - [touch, /var/lib/kiln-ready]\n\
         final_message: \"Kiln machine ready after $UPTIME seconds\"\n",
    );
    data
}

fn write_seed(
    dir: &Path,
    machine: &Machine,
    public_key: &str,
    refresh_identity: bool,
) -> Result<()> {
    let temp = dir.join(format!(".seed-{}", std::process::id()));
    if temp.exists() {
        fs::remove_dir_all(&temp)?;
    }
    fs::create_dir(&temp)?;
    vm::restrict(&temp, 0o700)?;
    let result = (|| -> Result<()> {
        let seed = temp.join("seed");
        fs::create_dir(&seed)?;
        let meta = format!(
            "instance-id: kiln-{}-{}\nlocal-hostname: {}\n",
            machine.name, machine.ssh_port, machine.name
        );
        write_atomic(&seed.join("meta-data"), meta.as_bytes(), 0o600)?;
        write_atomic(
            &seed.join("user-data"),
            user_data(public_key, refresh_identity).as_bytes(),
            0o600,
        )?;
        let iso = temp.join("seed.iso");
        checked(
            Command::new("/usr/bin/hdiutil")
                .args(["makehybrid", "-quiet", "-o"])
                .arg(&iso)
                .arg(&seed)
                .args(["-iso", "-joliet", "-default-volume-name", "cidata"]),
        )
        .context("Could not build the cloud-init seed")?;
        fs::rename(&iso, dir.join("seed.iso"))?;
        vm::restrict(&dir.join("seed.iso"), 0o600)?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&temp);
    result
}

fn ssh_config(machine: &Machine, dir: &Path) -> String {
    format!(
        "Host kiln-{name}\n\
         \x20 HostName {host}\n\
         \x20 Port {port}\n\
         \x20 User {user}\n\
         \x20 IdentityFile {key}\n\
         \x20 IdentitiesOnly yes\n\
         \x20 StrictHostKeyChecking yes\n\
         \x20 UserKnownHostsFile {known}\n",
        name = machine.name,
        host = machine.ssh_host,
        port = machine.ssh_port,
        user = machine.ssh_user,
        key = dir.join("id_ed25519").display(),
        known = dir.join("known_hosts").display(),
    )
}

/// QEMU argv for one machine. Every flag and value is a separate element; the
/// only forward is loopback SSH and there is no Rosetta or x86_64 option.
fn qemu_args(machine: &Machine) -> Vec<String> {
    let pairs = [
        ("-name", format!("kiln-{}", machine.name)),
        ("-machine", "virt,accel=hvf,highmem=off".to_owned()),
        ("-cpu", "host".to_owned()),
        ("-smp", machine.cpus.to_string()),
        ("-m", machine.memory_mib.to_string()),
        ("-object", "iothread,id=io0".to_owned()),
        (
            "-drive",
            "file=disk.qcow2,if=none,id=disk0,format=qcow2,cache=writeback,\
             aio=threads,discard=unmap,detect-zeroes=unmap"
                .to_owned(),
        ),
        (
            "-device",
            "virtio-blk-pci,drive=disk0,iothread=io0,discard=on".to_owned(),
        ),
        (
            "-drive",
            "file=seed.iso,if=none,id=seed0,format=raw,readonly=on".to_owned(),
        ),
        ("-device", "virtio-blk-pci,drive=seed0".to_owned()),
        (
            "-netdev",
            format!(
                "user,id=net0,hostfwd=tcp:127.0.0.1:{}-:22",
                machine.ssh_port
            ),
        ),
        ("-device", "virtio-net-pci,netdev=net0".to_owned()),
        ("-bios", QEMU_BIOS.to_owned()),
        ("-device", "virtio-rng-pci".to_owned()),
        ("-display", "none".to_owned()),
        ("-serial", "file:serial.log".to_owned()),
        ("-qmp", "unix:qmp.sock,server=on,wait=off".to_owned()),
        ("-pidfile", "vm.pid".to_owned()),
    ];
    let mut args = Vec::with_capacity(pairs.len() * 2 + 1);
    for (flag, value) in pairs {
        args.push(flag.to_owned());
        args.push(value);
    }
    if machine.usb_passthrough.is_some() || machine.serial_passthrough.is_some() {
        args.push("-device".to_owned());
        args.push("qemu-xhci,id=xhci,p2=4,p3=4".to_owned());
    }
    if let Some(usb) = machine.usb_passthrough.as_deref() {
        args.push("-device".to_owned());
        args.push(format!(
            "usb-host,bus=xhci.0,vendorid=0x{usb}",
            usb = usb.replace(':', ",productid=0x")
        ));
    }
    if let Some(path) = machine.serial_passthrough.as_deref() {
        args.push("-chardev".to_owned());
        args.push(format!("serial,id=serial0,path={path}"));
        args.push("-device".to_owned());
        args.push("usb-serial,bus=xhci.0,chardev=serial0".to_owned());
    }
    args.push("-daemonize".to_owned());
    args
}

fn pid_of(dir: &Path) -> Option<u32> {
    fs::read_to_string(dir.join("vm.pid"))
        .ok()
        .as_deref()
        .and_then(vm::parse_pid)
}

/// A live pid without QMP is `unreachable`, never a stuck `running`.
fn state_from(pid_alive: bool, qmp: bool) -> &'static str {
    if pid_alive && qmp {
        "running"
    } else if pid_alive {
        "unreachable"
    } else {
        "stopped"
    }
}

fn machine_state(dir: &Path) -> &'static str {
    let pid_alive = pid_of(dir).is_some_and(vm::process_exists);
    let qmp = UnixStream::connect(dir.join("qmp.sock")).is_ok();
    state_from(pid_alive, qmp)
}

fn cleanup_runtime(dir: &Path) {
    for name in ["qmp.sock", "vm.pid"] {
        let _ = fs::remove_file(dir.join(name));
    }
}

fn wait_for_pid(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !vm::process_exists(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(200));
    }
    !vm::process_exists(pid)
}

fn signal(signal: &str, pid: u32) {
    let _ = Command::new("/bin/kill")
        .args([signal, &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Send QMP commands, skipping asynchronous events. Used for a graceful
/// powerdown and for the explicit force path; never for a normal stop's exit.
fn qmp(dir: &Path, commands: &[&str]) -> Result<()> {
    let mut stream = UnixStream::connect(dir.join("qmp.sock"))
        .context("Could not connect to the QMP monitor")?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut greeting = String::new();
    reader.read_line(&mut greeting)?;
    for command in commands {
        let request = json!({ "execute": command });
        writeln!(stream, "{request}")?;
        stream.flush()?;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let Ok(value) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if let Some(error) = value.get("error") {
                        bail!("QMP {command} failed: {error}");
                    }
                    if value.get("return").is_some() {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    bail!("QMP did not answer {command}")
                }
                Err(error) => return Err(error).context("Could not read QMP"),
            }
        }
    }
    Ok(())
}

fn wait_for_qmp(dir: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if UnixStream::connect(dir.join("qmp.sock")).is_ok() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn rotate_serial(dir: &Path) -> Result<()> {
    let log = dir.join("serial.log");
    if log.exists() {
        let old = dir.join("serial.log.1");
        let _ = fs::remove_file(&old);
        fs::rename(&log, &old)?;
        vm::restrict(&old, 0o600)?;
    }
    Ok(())
}

fn spawn_qemu(dir: &Path, machine: &Machine) -> Result<()> {
    ensure!(
        Path::new(QEMU).is_file(),
        "Install QEMU with Homebrew (qemu-system-aarch64 was not found)"
    );
    ensure!(
        Path::new(QEMU_BIOS).is_file(),
        "QEMU's aarch64 firmware was not found at {QEMU_BIOS}"
    );
    let mut command = Command::new("/bin/sh");
    command
        .current_dir(dir)
        .args(["-c", "umask 077; exec \"$0\" \"$@\"", QEMU]);
    command.args(qemu_args(machine));
    checked(&mut command).context("Could not start QEMU")?;
    for name in ["vm.pid", "serial.log", "qmp.sock"] {
        vm::restrict(&dir.join(name), 0o600)?;
    }
    Ok(())
}

fn disk_backing(disk: &Path) -> Result<Option<String>> {
    Ok(disk_info(disk)?.0)
}

fn disk_info(disk: &Path) -> Result<(Option<String>, u64)> {
    let output = checked(
        Command::new(QEMU_IMG)
            .args(["info", "--output=json"])
            .arg(disk),
    )?;
    let value: Value = serde_json::from_str(&output).context("Unexpected qemu-img output")?;
    let backing = value
        .get("backing-filename")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let virtual_size = value
        .get("virtual-size")
        .and_then(Value::as_u64)
        .context("qemu-img did not report a virtual disk size")?;
    Ok((backing, virtual_size))
}

fn timestamp() -> String {
    Command::new("/bin/date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs().to_string())
                .unwrap_or_default()
        })
}

fn build_machine(dir: &Path, machine: &Machine) -> Result<()> {
    vm::restrict(dir, 0o700)?;
    let public_key = generate_ssh_key(dir, machine)?;
    let image = ensure_image(machine)?;
    let disk = dir.join("disk.qcow2");
    checked(
        Command::new(QEMU_IMG)
            .args(["create", "-f", "qcow2", "-F", "qcow2", "-b"])
            .arg(&image)
            .arg(&disk)
            .arg(format!("{}G", machine.disk_gib)),
    )
    .context("Could not create the machine disk")?;
    vm::restrict(&disk, 0o600)?;
    write_machine_support_files(dir, machine, &public_key, false)?;
    Ok(())
}

fn generate_ssh_key(dir: &Path, machine: &Machine) -> Result<String> {
    let key = dir.join("id_ed25519");
    let mut keygen = Command::new("/usr/bin/ssh-keygen");
    keygen
        .args(["-q", "-t", "ed25519", "-f"])
        .arg(&key)
        .args(["-N", ""])
        .args(["-C"])
        .arg(format!("kiln-machine-{}", machine.name));
    checked(&mut keygen).context("Could not generate the machine SSH key")?;
    vm::restrict(&key, 0o600)?;
    let public = dir.join("id_ed25519.pub");
    vm::restrict(&public, 0o644)?;
    fs::read_to_string(public)
        .context("Could not read the machine public key")
        .map(|key| key.trim().to_owned())
}

fn write_machine_support_files(
    dir: &Path,
    machine: &Machine,
    public_key: &str,
    refresh_identity: bool,
) -> Result<()> {
    write_seed(dir, machine, public_key, refresh_identity)?;
    write_atomic(&dir.join("known_hosts"), b"", 0o600)?;
    write_atomic(
        &dir.join("ssh_config"),
        ssh_config(machine, dir).as_bytes(),
        0o600,
    )?;
    let config = serde_json::to_string_pretty(&machine.to_json())?;
    write_atomic(&config_path(dir), format!("{config}\n").as_bytes(), 0o600)
}

fn used_ports(root: &Path) -> HashSet<u16> {
    let mut used = HashSet::new();
    let Ok(entries) = fs::read_dir(root) else {
        return used;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') || !entry.path().is_dir() {
            continue;
        }
        if let Ok(machine) = read_machine(&entry.path()) {
            used.insert(machine.ssh_port);
        }
    }
    used
}

fn machine_item(dir: &Path, machine: &Machine, state: &str) -> Value {
    json!({
        "key": machine.name,
        "name": machine.name,
        "source": format!("Ubuntu {}", machine.version),
        "state": state,
        "detail": format!("{}@{}:{}", machine.ssh_user, machine.ssh_host, machine.ssh_port),
        "machine": {
            "backend": "qemu",
            "distro": machine.distro,
            "version": machine.version,
            "arch": machine.arch,
            "cpus": machine.cpus,
            "memoryMiB": machine.memory_mib,
            "diskVirtualGiB": machine.disk_gib,
            "diskUsedGiB": Value::Null,
            "sshUser": machine.ssh_user,
            "sshHost": machine.ssh_host,
            "sshPort": machine.ssh_port,
            "sshAvailable": state == "running",
            "shellAvailable": true,
            "isolated": true,
            "homeMount": "none",
            "createdAt": machine.created_at,
            "configPath": config_path(dir).display().to_string(),
            "usbPassthrough": machine.usb_passthrough,
            "serialPassthrough": machine.serial_passthrough,
        }
    })
}

fn list() -> Result<Value> {
    let Some(root) = existing_root()? else {
        return Ok(json!({ "items": [] }));
    };
    let mut items = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !entry.path().is_dir() {
            continue;
        }
        let dir = entry.path();
        match read_machine(&dir) {
            Ok(machine) => {
                let state = machine_state(&dir);
                items.push(machine_item(&dir, &machine, state));
            }
            Err(_) => items.push(json!({
                "key": name,
                "name": name,
                "source": "Unknown",
                "state": "unreachable",
                "detail": "The machine configuration is invalid",
            })),
        }
    }
    items.sort_by(|a, b| a["key"].as_str().cmp(&b["key"].as_str()));
    Ok(json!({ "items": items }))
}

fn catalog() -> Value {
    json!({
        "items": [{
            "key": format!("{}:{}", UBUNTU.distro, UBUNTU.version),
            "name": "Ubuntu",
            "source": format!("{} LTS", UBUNTU.version),
            "state": format!("tier-{}", UBUNTU.tier),
            "detail": format!("{} · ~{} MB download", UBUNTU.arch, UBUNTU.download_mib),
            "machine": {
                "distro": UBUNTU.distro,
                "version": UBUNTU.version,
                "arch": UBUNTU.arch,
                "tier": UBUNTU.tier,
                "backends": ["qemu"],
                "downloadMiB": UBUNTU.download_mib,
                "default": true,
            }
        }]
    })
}

fn parse_number(raw: &str, label: &str) -> Result<u32> {
    raw.parse::<u32>()
        .with_context(|| format!("{label} must be a whole number"))
}

fn create(args: &[String]) -> Result<Value> {
    ensure!(!args.is_empty(), "Expected a machine name");
    ensure!(
        args.len() <= 3,
        "Expected a name, and optional CPUs and memory in MiB"
    );
    let name = &args[0];
    validate_name(name)?;
    ensure_native_arm()?;
    let cpus = match args.get(1) {
        Some(raw) => parse_number(raw, "CPUs")?,
        None => DEFAULT_CPUS,
    };
    let memory_mib = match args.get(2) {
        Some(raw) => parse_number(raw, "Memory")?,
        None => DEFAULT_MEMORY_MIB,
    };
    check_cpus(cpus, host_cpus())?;
    check_memory(memory_mib, host_memory_mib() / 2)?;
    let root = ensure_machines_root()?;
    let dir = machine_dir(&root, name)?;
    ensure!(!dir.exists(), "A machine named {name} already exists");
    let _lock = Lock::acquire(&root)?;
    ensure!(!dir.exists(), "A machine named {name} already exists");
    let port = choose_port(&used_ports(&root), can_bind)
        .context("No free SSH port in the Kiln range (55230-55329)")?;
    let machine = Machine {
        name: name.clone(),
        distro: UBUNTU.distro.to_owned(),
        version: UBUNTU.version.to_owned(),
        arch: UBUNTU.arch.to_owned(),
        image_sha256: UBUNTU.sha256.to_owned(),
        cpus,
        memory_mib,
        disk_gib: DEFAULT_DISK_GIB,
        ssh_user: "ubuntu".to_owned(),
        ssh_host: "127.0.0.1".to_owned(),
        ssh_port: port,
        created_at: timestamp(),
        usb_passthrough: None,
        serial_passthrough: None,
    };
    fs::create_dir(&dir).with_context(|| format!("Could not create machine {name}"))?;
    let result = build_machine(&dir, &machine);
    if result.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    result?;
    Ok(json!({
        "items": [machine_item(&dir, &machine, "stopped")],
        "output": format!("Created {name} (Ubuntu {}) on SSH port {port}. It is stopped.", UBUNTU.version),
    }))
}

fn cloned_config(source: &Machine, name: &str, ssh_port: u16, created_at: String) -> Machine {
    Machine {
        name: name.to_owned(),
        ssh_port,
        created_at,
        ..source.clone()
    }
}

fn clone_machine(args: &[String]) -> Result<Value> {
    ensure!(
        args.len() == 2,
        "Expected a source machine name and a new machine name"
    );
    let source_name = &args[0];
    let name = &args[1];
    validate_name(source_name)?;
    validate_name(name)?;
    ensure!(source_name != name, "Choose a different name for the clone");
    ensure_native_arm()?;
    let root = existing_root()?.context("Machine not found")?;
    let source_dir = machine_dir(&root, source_name)?;
    let dest = machine_dir(&root, name)?;
    let _lock = Lock::acquire(&root)?;
    let source = read_machine(&source_dir)?;
    ensure!(
        machine_state(&source_dir) == "stopped",
        "Only a stopped machine can be cloned"
    );
    match fs::symlink_metadata(&dest) {
        Ok(_) => bail!("A machine named {name} already exists"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not inspect the clone destination"),
    }

    let port = choose_port(&used_ports(&root), can_bind)
        .context("No free SSH port in the Kiln range (55230-55329)")?;
    let machine = cloned_config(&source, name, port, timestamp());
    let source_disk = source_dir.join("disk.qcow2");
    let disk_meta = fs::symlink_metadata(&source_disk)
        .with_context(|| format!("Machine {source_name} is missing its disk"))?;
    ensure!(
        disk_meta.file_type().is_file(),
        "Refusing to clone a disk that is not a regular file"
    );
    let image = verified_cached_image(&source)?;
    let backing = disk_backing(&source_disk)?;
    ensure!(
        backing.as_deref().map(Path::new) == Some(image.as_path()),
        "The source disk is not backed by its pinned base image"
    );

    fs::create_dir(&dest).with_context(|| format!("Could not create clone {name}"))?;
    let result = (|| -> Result<()> {
        vm::restrict(&dest, 0o700)?;
        let disk = dest.join("disk.qcow2");
        checked(
            Command::new(QEMU_IMG)
                .args(["convert", "-q", "-f", "qcow2", "-O", "qcow2", "-b"])
                .arg(&image)
                .args(["-F", "qcow2"])
                .arg(&source_disk)
                .arg(&disk),
        )
        .context("Could not create an independent qcow2 clone of the machine disk")?;
        vm::restrict(&disk, 0o600)?;
        let public_key = generate_ssh_key(&dest, &machine)?;
        write_machine_support_files(&dest, &machine, &public_key, true)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&dest);
    }
    result?;

    Ok(json!({
        "items": [machine_item(&dest, &machine, "stopped")],
        "output": format!(
            "Cloned {source_name} as {name}. Its disk is independent; its machine ID and SSH keys refresh on first boot. It is stopped."
        ),
    }))
}

fn validate_package_entries(names: &HashSet<String>) -> Result<()> {
    for name in names {
        ensure!(
            matches!(
                name.as_str(),
                "machine.json" | "disk.qcow2" | "base.qcow2" | ".DS_Store"
            ),
            "Machine package contains an unsupported entry: {name}"
        );
    }
    for required in ["machine.json", "disk.qcow2", "base.qcow2"] {
        ensure!(
            names.contains(required),
            "Machine package is missing {required}"
        );
    }
    Ok(())
}

fn machine_package(package_path: &Path) -> Result<(PathBuf, Machine, PathBuf, PathBuf)> {
    let metadata =
        fs::symlink_metadata(package_path).context("Could not inspect the machine package")?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "A machine package must be a directory"
    );
    let package = fs::canonicalize(package_path)?;
    let mut names = HashSet::new();
    for entry in fs::read_dir(&package)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("Machine package contains an invalid filename"))?;
        let metadata = fs::symlink_metadata(entry.path())?;
        ensure!(
            metadata.file_type().is_file(),
            "Machine package entries must be regular files"
        );
        names.insert(name);
    }
    validate_package_entries(&names)?;

    let raw = fs::read_to_string(package.join("machine.json"))?;
    let value: Value = serde_json::from_str(&raw).context("machine.json is not valid JSON")?;
    let source = Machine::from_json(&value)?;
    validate_pin(&UBUNTU)?;
    ensure!(
        source.image_sha256 == UBUNTU.sha256
            && source.distro == UBUNTU.distro
            && source.version == UBUNTU.version
            && source.arch == UBUNTU.arch,
        "This machine package uses an unsupported base image"
    );
    check_cpus(source.cpus, host_cpus())?;
    check_memory(source.memory_mib, host_memory_mib() / 2)?;

    let base = package.join("base.qcow2");
    ensure!(
        sha256_file(&base)? == source.image_sha256,
        "checksum-mismatch: packaged base image does not match machine.json"
    );
    let disk = package.join("disk.qcow2");
    let (backing, virtual_size) = disk_info(&disk)?;
    ensure!(
        backing.as_deref() == Some("base.qcow2"),
        "The package disk does not use its packaged base image"
    );
    let expected_size = u64::from(source.disk_gib) * 1024 * 1024 * 1024;
    ensure!(
        virtual_size == expected_size,
        "The package disk size does not match machine.json"
    );
    Ok((package, source, disk, base))
}

fn install_package_image(machine: &Machine, package_image: &Path) -> Result<PathBuf> {
    let image = image_path(machine)?;
    match fs::symlink_metadata(&image) {
        Ok(_) => return verified_cached_image(machine),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not inspect the cached base image"),
    }
    let parent = image.parent().context("The image path has no parent")?;
    fs::create_dir_all(parent)?;
    vm::restrict(parent, 0o700)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp = parent.join(format!(
        ".{}.import-{}-{nanos}",
        machine.image_filename(),
        std::process::id()
    ));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .with_context(|| format!("Could not reserve {}", temp.display()))?;
    let result = (|| -> Result<()> {
        fs::copy(package_image, &temp).context("Could not install the packaged base image")?;
        ensure!(
            sha256_file(&temp)? == machine.image_sha256,
            "checksum-mismatch: packaged base image changed during import"
        );
        fs::rename(&temp, &image)?;
        vm::restrict(&image, 0o600)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result?;
    Ok(image)
}

fn export_machine(args: &[String]) -> Result<Value> {
    ensure!(
        args.len() == 2,
        "Expected a machine name and a destination package path"
    );
    let name = &args[0];
    validate_name(name)?;
    ensure_native_arm()?;
    let root = existing_root()?.context("Machine not found")?;
    let source_dir = machine_dir(&root, name)?;
    let _lock = Lock::acquire(&root)?;
    let machine = read_machine(&source_dir)?;
    ensure!(
        machine_state(&source_dir) == "stopped",
        "Only a stopped machine can be exported"
    );
    let source_disk = source_dir.join("disk.qcow2");
    let metadata = fs::symlink_metadata(&source_disk)
        .with_context(|| format!("Machine {name} is missing its disk"))?;
    ensure!(
        metadata.file_type().is_file(),
        "Refusing to export a disk that is not a regular file"
    );
    let image = verified_cached_image(&machine)?;
    let (backing, virtual_size) = disk_info(&source_disk)?;
    ensure!(
        backing.as_deref().map(Path::new) == Some(image.as_path()),
        "The machine disk is not backed by its pinned base image"
    );
    ensure!(
        virtual_size == u64::from(machine.disk_gib) * 1024 * 1024 * 1024,
        "The machine disk size does not match machine.json"
    );

    let requested_path = PathBuf::from(&args[1]);
    let parent = requested_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).context("The destination parent does not exist")?;
    let leaf = requested_path
        .file_name()
        .context("The destination has no filename")?;
    let destination = parent.join(leaf);
    match fs::symlink_metadata(&destination) {
        Ok(_) => bail!("The export destination already exists"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not inspect the export destination"),
    }

    fs::create_dir(&destination).context("Could not create the machine package")?;
    let result = (|| -> Result<()> {
        vm::restrict(&destination, 0o700)?;
        let package_image = destination.join("base.qcow2");
        fs::copy(&image, &package_image).context("Could not copy the pinned base image")?;
        vm::restrict(&package_image, 0o600)?;
        ensure!(
            sha256_file(&package_image)? == machine.image_sha256,
            "checksum-mismatch: copied base image did not match its pinned digest"
        );

        let disk = destination.join("disk.qcow2");
        checked(
            Command::new(QEMU_IMG)
                .args(["convert", "-q", "-f", "qcow2", "-O", "qcow2", "-b"])
                .arg("base.qcow2")
                .args(["-F", "qcow2"])
                .arg(&source_disk)
                .arg(&disk)
                .current_dir(&destination),
        )
        .context("Could not create the portable machine disk")?;
        vm::restrict(&disk, 0o600)?;
        ensure!(
            disk_backing(&disk)?.as_deref() == Some("base.qcow2"),
            "The portable disk does not reference its packaged base image"
        );
        let config = serde_json::to_string_pretty(&machine.to_json())?;
        write_atomic(
            &destination.join("machine.json"),
            format!("{config}\n").as_bytes(),
            0o600,
        )?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&destination);
    }
    result?;

    Ok(json!({
        "output": format!(
            "Exported {name} to {}. Kiln's SSH private key is not included; guest disk contents are.",
            destination.display()
        ),
    }))
}

fn import_machine(args: &[String]) -> Result<Value> {
    ensure!(
        args.len() == 2,
        "Expected a machine package path and a new machine name"
    );
    let package_path = PathBuf::from(&args[0]);
    let name = &args[1];
    validate_name(name)?;
    ensure_native_arm()?;
    let (package, source, source_disk, package_image) = machine_package(&package_path)?;
    let root = ensure_machines_root()?;
    let _lock = Lock::acquire(&root)?;
    let dest = machine_dir(&root, name)?;
    match fs::symlink_metadata(&dest) {
        Ok(_) => bail!("A machine named {name} already exists"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not inspect the import destination"),
    }
    let port = choose_port(&used_ports(&root), can_bind)
        .context("No free SSH port in the Kiln range (55230-55329)")?;
    let machine = cloned_config(&source, name, port, timestamp());
    let image = install_package_image(&machine, &package_image)?;

    fs::create_dir(&dest).with_context(|| format!("Could not create imported machine {name}"))?;
    let result = (|| -> Result<()> {
        vm::restrict(&dest, 0o700)?;
        let disk = dest.join("disk.qcow2");
        checked(
            Command::new(QEMU_IMG)
                .args(["convert", "-q", "-f", "qcow2", "-O", "qcow2", "-b"])
                .arg(&image)
                .args(["-F", "qcow2"])
                .arg(&source_disk)
                .arg(&disk)
                .current_dir(&package),
        )
        .context("Could not install the imported machine disk")?;
        vm::restrict(&disk, 0o600)?;
        ensure!(
            disk_backing(&disk)?.as_deref().map(Path::new) == Some(image.as_path()),
            "The imported disk does not use the pinned local base image"
        );
        let public_key = generate_ssh_key(&dest, &machine)?;
        write_machine_support_files(&dest, &machine, &public_key, true)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&dest);
    }
    result?;

    Ok(json!({
        "items": [machine_item(&dest, &machine, "stopped")],
        "output": format!(
            "Imported {} as {name}. Kiln generated a new SSH identity; the guest identity refreshes on first boot. The machine is stopped.",
            source.name
        ),
    }))
}

fn validate_snapshot_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)),
        "Snapshot names may contain only letters, digits, '.', '_' and '-' (up to 64 characters)"
    );
    Ok(())
}

fn snapshot_names(raw: &str) -> Result<Vec<String>> {
    let info: Value = serde_json::from_str(raw).context("Unexpected qemu-img info format")?;
    let Some(snapshots) = info.get("snapshots") else {
        ensure!(
            info.get("format").and_then(Value::as_str) == Some("qcow2"),
            "qemu-img did not report disk snapshot metadata"
        );
        return Ok(Vec::new());
    };
    let snapshots = snapshots
        .as_array()
        .context("qemu-img reported invalid disk snapshot metadata")?;
    snapshots
        .iter()
        .map(|snapshot| {
            snapshot
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .context("qemu-img reported a snapshot without a name")
        })
        .collect()
}

fn machine_disk_paths(name: &str) -> Result<(PathBuf, PathBuf, PathBuf)> {
    validate_name(name)?;
    ensure_native_arm()?;
    let root = existing_root()?.context("Machine not found")?;
    let dir = machine_dir(&root, name)?;
    let metadata =
        fs::symlink_metadata(&dir).with_context(|| format!("Machine {name} was not found"))?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "Machine {name} is not a regular machine directory"
    );
    let disk = dir.join("disk.qcow2");
    let metadata = fs::symlink_metadata(&disk)
        .with_context(|| format!("Machine {name} is missing its disk"))?;
    ensure!(
        metadata.file_type().is_file(),
        "Refusing to manage snapshots for a disk that is not a regular file"
    );
    Ok((root, dir, disk))
}

fn validate_snapshot_disk(dir: &Path, disk: &Path) -> Result<()> {
    let machine = read_machine(dir)?;
    let image = verified_cached_image(&machine)?;
    let (backing, virtual_size) = disk_info(disk)?;
    ensure!(
        backing.as_deref().map(Path::new) == Some(image.as_path()),
        "The machine disk is not backed by its pinned base image"
    );
    ensure!(
        virtual_size == u64::from(machine.disk_gib) * 1024 * 1024 * 1024,
        "The machine disk size does not match machine.json"
    );
    Ok(())
}

fn list_snapshots(args: &[String]) -> Result<Value> {
    ensure!(args.len() == 1, "Expected exactly one machine name");
    let name = &args[0];
    let (root, dir, disk) = machine_disk_paths(name)?;
    let _lock = Lock::acquire(&root)?;
    ensure!(
        machine_state(&dir) == "stopped",
        "Stop the machine before managing disk snapshots"
    );
    validate_snapshot_disk(&dir, &disk)?;
    let raw = checked(
        Command::new(QEMU_IMG)
            .args(["info", "--output=json"])
            .arg(&disk),
    )?;
    let snapshots = snapshot_names(&raw)?;
    let items = snapshots
        .iter()
        .map(|snapshot| {
            json!({
                "key": snapshot,
                "name": snapshot,
                "source": "Disk snapshot",
                "state": "stopped",
                "detail": "Offline qcow2 snapshot",
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "items": items,
        "output": format!("{} disk snapshot(s) for {name}.", snapshots.len()),
    }))
}

fn manage_snapshot(args: &[String], operation: &str) -> Result<Value> {
    ensure!(
        args.len() == 2,
        "Expected a machine name and a snapshot name"
    );
    let name = &args[0];
    let snapshot = &args[1];
    validate_snapshot_name(snapshot)?;
    let (root, dir, disk) = machine_disk_paths(name)?;
    let _lock = Lock::acquire(&root)?;
    ensure!(
        machine_state(&dir) == "stopped",
        "Stop the machine before managing disk snapshots"
    );
    validate_snapshot_disk(&dir, &disk)?;
    let raw = checked(
        Command::new(QEMU_IMG)
            .args(["info", "--output=json"])
            .arg(&disk),
    )?;
    let snapshots = snapshot_names(&raw)?;
    match operation {
        "create" => {
            ensure!(
                !snapshots.iter().any(|existing| existing == snapshot),
                "A snapshot named {snapshot} already exists"
            );
            checked(
                Command::new(QEMU_IMG)
                    .args(["snapshot", "-c", snapshot])
                    .arg(&disk),
            )
            .context("Could not create the disk snapshot")?;
            Ok(json!({
                "output": format!("Created disk snapshot {snapshot} for {name}.")
            }))
        }
        "restore" => {
            ensure!(
                snapshots.iter().any(|existing| existing == snapshot),
                "Snapshot {snapshot} was not found"
            );
            checked(
                Command::new(QEMU_IMG)
                    .args(["snapshot", "-a", snapshot])
                    .arg(&disk),
            )
            .context("Could not restore the disk snapshot")?;
            Ok(json!({
                "output": format!("Restored {name} to disk snapshot {snapshot}.")
            }))
        }
        "delete" => {
            ensure!(
                snapshots.iter().any(|existing| existing == snapshot),
                "Snapshot {snapshot} was not found"
            );
            checked(
                Command::new(QEMU_IMG)
                    .args(["snapshot", "-d", snapshot])
                    .arg(&disk),
            )
            .context("Could not delete the disk snapshot")?;
            Ok(json!({
                "output": format!("Deleted disk snapshot {snapshot} for {name}.")
            }))
        }
        _ => bail!("Unsupported snapshot operation"),
    }
}

fn machine_devices() -> Result<Value> {
    let mut serial = Vec::new();
    if let Ok(entries) = fs::read_dir("/dev") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("cu.") {
                let path = format!("/dev/{name}");
                serial.push(path);
            }
        }
    }
    serial.sort();
    serial.retain(|path| {
        fs::symlink_metadata(path)
            .is_ok_and(|meta| meta.file_type().is_symlink() || meta.file_type().is_char_device())
    });

    Ok(json!({
        "serialDevices": serial,
        "usbDevices": [],
        "output": "Available host devices",
    }))
}

fn set_passthrough(args: &[String]) -> Result<Value> {
    ensure!(
        args.len() == 3,
        "Expected a machine name, USB vendor:product, and serial device path"
    );
    let name = &args[0];
    validate_name(name)?;
    ensure_native_arm()?;
    let root = existing_root()?.context("Machine not found")?;
    let dir = machine_dir(&root, name)?;
    let _lock = Lock::acquire(&root)?;
    let mut machine = read_machine(&dir)?;
    ensure!(
        machine_state(&dir) == "stopped",
        "Only a stopped machine can change device passthrough"
    );

    machine.usb_passthrough = if args[1].is_empty() {
        None
    } else {
        Some(validate_usb_passthrough(&args[1])?)
    };
    machine.serial_passthrough = if args[2].is_empty() {
        None
    } else {
        Some(validate_serial_passthrough(&args[2])?)
    };
    let config = serde_json::to_string_pretty(&machine.to_json())?;
    write_atomic(&config_path(&dir), format!("{config}\n").as_bytes(), 0o600)?;
    Ok(json!({
        "items": [machine_item(&dir, &machine, "stopped")],
        "output": "Device passthrough settings updated. They apply on the next start.",
    }))
}

fn set_resources(args: &[String]) -> Result<Value> {
    ensure!(
        args.len() == 3,
        "Expected a machine name, CPU count and memory in MiB"
    );
    let name = &args[0];
    validate_name(name)?;
    ensure_native_arm()?;
    let cpus = parse_number(&args[1], "CPU count")?;
    let memory_mib = parse_number(&args[2], "Memory")?;
    check_cpus(cpus, host_cpus())?;
    check_memory(memory_mib, host_memory_mib() / 2)?;

    let root = existing_root()?.context("Machine not found")?;
    let dir = machine_dir(&root, name)?;
    let _lock = Lock::acquire(&root)?;
    let mut machine = read_machine(&dir)?;
    ensure!(
        machine_state(&dir) == "stopped",
        "Only a stopped machine can change resource settings"
    );
    machine.cpus = cpus;
    machine.memory_mib = memory_mib;
    let config = serde_json::to_string_pretty(&machine.to_json())?;
    write_atomic(&config_path(&dir), format!("{config}\n").as_bytes(), 0o600)?;
    Ok(json!({
        "items": [machine_item(&dir, &machine, "stopped")],
        "output": format!(
            "Updated {name} to {cpus} CPU(s) and {memory_mib} MiB. Changes apply on the next start."
        ),
    }))
}

fn start(args: &[String]) -> Result<Value> {
    ensure!(args.len() == 1, "Expected exactly one machine name");
    let name = &args[0];
    validate_name(name)?;
    ensure_native_arm()?;
    let root = existing_root()?.context("Machine not found")?;
    let dir = machine_dir(&root, name)?;
    ensure!(dir.is_dir(), "Machine {name} was not found");
    let _lock = Lock::acquire(&root)?;
    let machine = read_machine(&dir)?;
    let state = machine_state(&dir);
    ensure!(state != "running", "{name} is already running");
    ensure!(
        state != "unreachable",
        "{name} is running but not answering QMP. Stop it first."
    );
    if pid_of(&dir).is_some_and(|pid| !vm::process_exists(pid)) {
        cleanup_runtime(&dir);
    }
    for required in ["disk.qcow2", "seed.iso", "id_ed25519"] {
        ensure!(
            dir.join(required).exists(),
            "Machine {name} is missing {required}"
        );
    }
    ensure!(
        can_bind(machine.ssh_port),
        "SSH port {} is in use",
        machine.ssh_port
    );
    let image = image_path(&machine)?;
    ensure!(
        image.is_file(),
        "The pinned base image is missing: {}. Create a new machine to download it.",
        image.display()
    );
    let actual = sha256_file(&image)?;
    ensure!(
        actual == machine.image_sha256,
        "checksum-mismatch: the base image does not match the pinned digest"
    );
    let backing = disk_backing(&dir.join("disk.qcow2"))?;
    ensure!(
        backing.as_deref().map(Path::new) == Some(image.as_path()),
        "The disk is not backed by the pinned image"
    );
    rotate_serial(&dir)?;
    spawn_qemu(&dir, &machine)?;
    if !wait_for_qmp(&dir, QMP_TIMEOUT) {
        bail!(
            "timeout: QEMU did not answer QMP within {} seconds. See {}.",
            QMP_TIMEOUT.as_secs(),
            dir.join("serial.log").display()
        );
    }
    Ok(json!({
        "output": format!("{name} is running. SSH may take a minute to become available."),
    }))
}

fn stop_locked(dir: &Path, machine: &Machine, force: bool) -> Result<String> {
    let name = &machine.name;
    let Some(pid) = pid_of(dir) else {
        cleanup_runtime(dir);
        return Ok(format!("{name} is stopped."));
    };
    if !vm::process_exists(pid) {
        cleanup_runtime(dir);
        return Ok(format!("{name} is stopped."));
    }
    if force {
        let _ = qmp(dir, &["quit"]);
    } else {
        let _ = qmp(dir, &["system_powerdown"]);
    }
    let mut exited = wait_for_pid(pid, if force { FORCE_TIMEOUT } else { STOP_TIMEOUT });
    if !exited {
        signal("-TERM", pid);
        exited = wait_for_pid(pid, TERM_TIMEOUT);
    }
    if !exited {
        signal("-KILL", pid);
        exited = wait_for_pid(pid, KILL_TIMEOUT);
    }
    ensure!(exited, "Could not stop {name}");
    cleanup_runtime(dir);
    Ok(format!("{name} is stopped."))
}

fn stop(args: &[String]) -> Result<Value> {
    ensure!(!args.is_empty(), "Expected a machine name");
    let name = &args[0];
    validate_name(name)?;
    let force = match &args[1..] {
        [] => false,
        [flag] if flag == "--force" => true,
        _ => bail!("Expected an optional --force"),
    };
    let root = existing_root()?.context("Machine not found")?;
    let dir = machine_dir(&root, name)?;
    ensure!(dir.is_dir(), "Machine {name} was not found");
    let _lock = Lock::acquire(&root)?;
    let machine = read_machine(&dir)?;
    let output = stop_locked(&dir, &machine, force)?;
    Ok(json!({ "output": output }))
}

fn delete(args: &[String]) -> Result<Value> {
    ensure!(!args.is_empty(), "Expected a machine name");
    let name = &args[0];
    validate_name(name)?;
    let force = match &args[1..] {
        [] => false,
        [flag] if flag == "--force" => true,
        _ => bail!("Expected an optional --force"),
    };
    let root = existing_root()?.context("Machine not found")?;
    let dir = machine_dir(&root, name)?;
    let meta =
        fs::symlink_metadata(&dir).with_context(|| format!("Machine {name} was not found"))?;
    ensure!(
        meta.is_dir() && !meta.file_type().is_symlink(),
        "Refusing to delete {} because it is not a real directory",
        dir.display()
    );
    let _lock = Lock::acquire(&root)?;
    let machine = read_machine(&dir)?;
    let state = machine_state(&dir);
    if state == "running" || state == "unreachable" {
        ensure!(
            force,
            "Machine {name} is running. Stop it first or pass --force."
        );
        stop_locked(&dir, &machine, true)?;
    }
    cleanup_runtime(&dir);
    let canonical_root = fs::canonicalize(&root)?;
    let canonical_dir = fs::canonicalize(&dir)?;
    ensure!(
        canonical_dir.parent() == Some(canonical_root.as_path()),
        "Refusing to delete a directory outside the machines root"
    );
    ensure!(
        canonical_dir.file_name().and_then(|n| n.to_str()) == Some(name.as_str()),
        "Refusing to delete a directory that does not match the machine name"
    );
    fs::remove_dir_all(&canonical_dir)?;
    Ok(json!({ "output": format!("Deleted {name} and its disk.") }))
}

fn ssh_config_action(args: &[String]) -> Result<Value> {
    ensure!(args.len() == 1, "Expected exactly one machine name");
    let name = &args[0];
    validate_name(name)?;
    let root = existing_root()?.context("Machine not found")?;
    let dir = machine_dir(&root, name)?;
    ensure!(dir.is_dir(), "Machine {name} was not found");
    let machine = read_machine(&dir)?;
    Ok(json!({ "output": ssh_config(&machine, &dir) }))
}

fn read_tail(path: &Path, max_bytes: usize) -> Result<String> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(max_bytes as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn tail_lines(text: &str, count: usize) -> String {
    let lines = text.lines().collect::<Vec<_>>();
    let start = lines.len().saturating_sub(count);
    let mut tail = lines[start..].join("\n");
    if !tail.is_empty() {
        tail.push('\n');
    }
    tail
}

fn logs(args: &[String]) -> Result<Value> {
    ensure!(!args.is_empty(), "Expected a machine name");
    ensure!(
        args.len() <= 2,
        "Expected a name and an optional line count"
    );
    let name = &args[0];
    validate_name(name)?;
    let count = match args.get(1) {
        Some(raw) => parse_number(raw, "Line count")?.clamp(1, 5000) as usize,
        None => LOG_TAIL_LINES,
    };
    let root = existing_root()?.context("Machine not found")?;
    let dir = machine_dir(&root, name)?;
    ensure!(dir.is_dir(), "Machine {name} was not found");
    let path = dir.join("serial.log");
    if !path.is_file() {
        return Ok(json!({ "output": format!("No serial log yet for {name}.") }));
    }
    let text = read_tail(&path, LOG_TAIL_BYTES)?;
    Ok(json!({ "output": tail_lines(&text, count) }))
}

/// Dispatch the `machine` provider. Every action returns the full JSON object
/// so `main` can print it unchanged.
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
    let m = message.to_ascii_lowercase();
    if m.contains("checksum-mismatch") {
        return "checksum-mismatch";
    }
    if m.contains("ssh port") || m.contains("no free ssh port") {
        return "port-in-use";
    }
    if m.contains("timed out") || m.contains("timeout:") {
        return "timeout";
    }
    if m.contains("already exists") || m.contains("in progress") {
        return "in-use";
    }
    if m.contains("is running") || m.contains("running but") {
        return "running";
    }
    if m.contains("not found") || m.contains("was not found") || m.contains("does not exist") {
        return "not-found";
    }
    super::error_code(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Machine {
        Machine {
            name: "dev".to_owned(),
            distro: "ubuntu".to_owned(),
            version: "24.04".to_owned(),
            arch: "arm64".to_owned(),
            image_sha256: UBUNTU.sha256.to_owned(),
            cpus: 2,
            memory_mib: 2048,
            disk_gib: 32,
            ssh_user: "ubuntu".to_owned(),
            ssh_host: "127.0.0.1".to_owned(),
            ssh_port: 55230,
            created_at: "2026-12-23T10:00:00Z".to_owned(),
            usb_passthrough: None,
            serial_passthrough: None,
        }
    }

    #[test]
    fn names_are_dns_labels() {
        for good in ["dev", "dev-1", "a", "a1", "kiln-check-20261223"] {
            assert!(validate_name(good).is_ok(), "{good}");
        }
        let longest = "a".repeat(63);
        assert!(validate_name(&longest).is_ok());
        for bad in [
            "",
            "-x",
            "x-",
            "Upper",
            "has space",
            "under_score",
            "_images",
            "dot.name",
            "a/b",
            "..",
        ] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_name(&"a".repeat(64)).is_err());
    }

    #[test]
    fn resources_respect_host_limits() {
        assert!(check_cpus(1, 10).is_ok());
        assert!(check_cpus(10, 10).is_ok());
        assert!(check_cpus(0, 10).is_err());
        assert!(check_cpus(11, 10).is_err());
        assert!(check_memory(1024, 8192).is_ok());
        assert!(check_memory(8192, 8192).is_ok());
        assert!(check_memory(1023, 8192).is_err());
        assert!(check_memory(8193, 8192).is_err());
    }

    #[test]
    fn ports_skip_used_and_busy() {
        let used = HashSet::from([55230, 55232]);
        let bindable = |port: u16| port != 55231;
        assert_eq!(choose_port(&used, bindable), Some(55233));
        let all_used = (PORT_FIRST..=PORT_LAST).collect::<HashSet<_>>();
        assert_eq!(choose_port(&all_used, |_| true), None);
        assert_eq!(choose_port(&HashSet::new(), |_| false), None);
    }

    #[test]
    fn machine_json_round_trips() {
        let machine = sample();
        let value = machine.to_json();
        assert_eq!(Machine::from_json(&value).unwrap(), machine);
        assert_eq!(value["image"], machine.image_filename());
        let mut wrong_schema = value.clone();
        wrong_schema["schema"] = json!(2);
        assert!(Machine::from_json(&wrong_schema).is_err());
        let mut wrong_arch = value;
        wrong_arch["arch"] = json!("x86_64");
        assert!(Machine::from_json(&wrong_arch).is_err());
    }

    #[test]
    fn cloning_keeps_machine_resources_but_assigns_a_new_identity() {
        let source = sample();
        let clone = cloned_config(
            &source,
            "dev-copy",
            55231,
            "2026-12-25T12:00:00Z".to_owned(),
        );
        assert_eq!(clone.name, "dev-copy");
        assert_eq!(clone.ssh_port, 55231);
        assert_ne!(clone.created_at, source.created_at);
        assert_eq!(clone.cpus, source.cpus);
        assert_eq!(clone.memory_mib, source.memory_mib);
        assert_eq!(clone.disk_gib, source.disk_gib);
        assert_eq!(clone.image_sha256, source.image_sha256);
        assert_eq!(source.name, "dev", "cloning does not rename the source");
    }

    #[test]
    fn clone_cloud_init_rotates_guest_identity_and_authorized_ssh_key() {
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA-test kiln-machine-dev-copy";
        let data = user_data(key, true);
        assert!(data.contains("cloud-init-per instance kiln-machine-identity"));
        assert!(data.contains("systemd-machine-id-setup"));
        assert!(data.contains("ssh-keygen -A"));
        assert!(data.contains("/home/ubuntu/.ssh/authorized_keys"));
        assert!(data.contains(key));
        assert!(data.contains("defer: true"));
        assert!(data.contains("final_message"));

        let regular = user_data(key, false);
        assert!(!regular.contains("kiln-machine-identity"));
        assert!(!regular.contains("/home/ubuntu/.ssh/authorized_keys"));
    }

    #[test]
    fn machine_packages_require_only_the_expected_regular_file_entries() {
        let valid = HashSet::from([
            "machine.json".to_owned(),
            "disk.qcow2".to_owned(),
            "base.qcow2".to_owned(),
            ".DS_Store".to_owned(),
        ]);
        assert!(validate_package_entries(&valid).is_ok());

        let missing_disk = HashSet::from(["machine.json".to_owned(), "base.qcow2".to_owned()]);
        assert!(validate_package_entries(&missing_disk).is_err());

        let unexpected = HashSet::from([
            "machine.json".to_owned(),
            "disk.qcow2".to_owned(),
            "base.qcow2".to_owned(),
            "../outside".to_owned(),
        ]);
        assert!(validate_package_entries(&unexpected).is_err());
    }

    #[test]
    fn snapshots_accept_safe_names_and_parse_qemu_metadata() {
        let longest = "a".repeat(64);
        for name in ["before-upgrade", "release_1.0", "123", longest.as_str()] {
            assert!(validate_snapshot_name(name).is_ok(), "{name}");
        }
        let too_long = "a".repeat(65);
        for name in ["", "-leading", "has space", "slash/name", too_long.as_str()] {
            assert!(validate_snapshot_name(name).is_err(), "{name:?}");
        }

        let raw = r#"{"filename":"disk.qcow2","snapshots":[{"name":"before-upgrade","date-sec":12},{"name":"release_1.0","date-sec":20}]}"#;
        assert_eq!(
            snapshot_names(raw).unwrap(),
            ["before-upgrade", "release_1.0"]
        );
        assert!(
            snapshot_names(r#"{"filename":"disk.qcow2","snapshots":[]}"#)
                .unwrap()
                .is_empty()
        );
        assert!(
            snapshot_names(r#"{"filename":"disk.qcow2","format":"qcow2"}"#)
                .unwrap()
                .is_empty()
        );
        assert!(snapshot_names(r#"{"filename":"disk.qcow2"}"#).is_err());
        assert!(snapshot_names(r#"{"snapshots":[{"date-sec":12}]}"#).is_err());
    }

    #[test]
    fn ssh_config_is_a_ready_host_block() {
        let dir = Path::new("/Users/me/.kiln/machines/dev");
        let config = ssh_config(&sample(), dir);
        assert!(config.starts_with("Host kiln-dev\n"));
        for line in [
            "  HostName 127.0.0.1",
            "  Port 55230",
            "  User ubuntu",
            "  IdentityFile /Users/me/.kiln/machines/dev/id_ed25519",
            "  IdentitiesOnly yes",
            "  StrictHostKeyChecking yes",
            "  UserKnownHostsFile /Users/me/.kiln/machines/dev/known_hosts",
        ] {
            assert!(config.contains(line), "{line} missing from {config}");
        }
        assert!(!config.contains("ForwardAgent"));
    }

    #[test]
    fn the_catalog_pin_is_arm64_dated_and_hashed() {
        validate_pin(&UBUNTU).unwrap();
        assert_eq!(UBUNTU.arch, "arm64");
        assert!(is_sha256(UBUNTU.sha256));
        assert!(UBUNTU.url.contains("20261215"));
        let all = format!(
            "{} {}",
            UBUNTU.url,
            image_filename("0".repeat(64).as_str(), "ubuntu", "24.04")
        );
        for rejected in ["rosetta", "x86_64", "amd64", "current", "latest"] {
            assert!(!all.to_ascii_lowercase().contains(rejected));
        }
        let pending = ImagePin {
            sha256: "PENDING",
            ..UBUNTU
        };
        assert!(validate_pin(&pending).is_err());
        let moving = ImagePin {
            url: "https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-arm64.img",
            ..UBUNTU
        };
        assert!(validate_pin(&moving).is_err());
    }

    #[test]
    fn image_paths_reject_homebrew_and_emulation() {
        assert!(validate_image_path(Path::new("/Users/me/.kiln/images/base.img")).is_ok());
        for bad in [
            "/opt/homebrew/share/base.img",
            "/tmp/rosetta/base.img",
            "/tmp/x86_64/base.img",
            "/tmp/amd64/base.img",
        ] {
            assert!(validate_image_path(Path::new(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn states_are_derived_never_stored() {
        assert_eq!(state_from(true, true), "running");
        assert_eq!(state_from(true, false), "unreachable");
        assert_eq!(state_from(false, true), "stopped");
        assert_eq!(state_from(false, false), "stopped");
    }

    #[test]
    fn qemu_arguments_are_loopback_only() {
        let args = qemu_args(&sample());
        let pairs = |flag: &str, value: &str| args.windows(2).any(|pair| pair == [flag, value]);
        assert!(pairs("-name", "kiln-dev"));
        assert!(pairs("-smp", "2"));
        assert!(pairs("-m", "2048"));
        assert!(pairs(
            "-netdev",
            "user,id=net0,hostfwd=tcp:127.0.0.1:55230-:22"
        ));
        assert!(pairs("-qmp", "unix:qmp.sock,server=on,wait=off"));
        assert!(pairs("-pidfile", "vm.pid"));
        assert!(pairs("-serial", "file:serial.log"));
        assert_eq!(args.last().map(String::as_str), Some("-daemonize"));
        for arg in &args {
            let lower = arg.to_ascii_lowercase();
            for rejected in ["rosetta", "x86_64", "amd64", "0.0.0.0", "mq=on"] {
                assert!(!lower.contains(rejected), "{arg}");
            }
            assert!(!arg.contains(char::is_whitespace), "{arg:?}");
        }
    }

    #[test]
    fn device_passthrough_arguments_are_explicit_and_validated() {
        let mut machine = sample();
        machine.usb_passthrough = Some(validate_usb_passthrough("046D:C534").unwrap());
        machine.serial_passthrough = Some("/dev/cu.usbserial-test".to_owned());
        let args = qemu_args(&machine);
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-device", "qemu-xhci,id=xhci,p2=4,p3=4"]));
        assert!(args.windows(2).any(|pair| pair
            == [
                "-device",
                "usb-host,bus=xhci.0,vendorid=0x046d,productid=0xc534"
            ]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-chardev", "serial,id=serial0,path=/dev/cu.usbserial-test"]));
        assert!(validate_usb_passthrough("123").is_err());
        assert!(validate_usb_passthrough("12345:6789").is_err());
        assert!(validate_serial_passthrough("../dev/cu.test").is_err());
    }

    #[test]
    fn the_log_tail_is_bounded() {
        let text = (0..500)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = tail_lines(&text, 200);
        assert!(tail.starts_with("line 300\n"));
        assert!(tail.ends_with("line 499\n"));
        assert_eq!(tail.lines().count(), 200);
        assert_eq!(tail_lines("only\n", 10), "only\n");
        assert_eq!(tail_lines("", 10), "");
    }

    #[test]
    fn machine_error_codes_are_specific() {
        assert_eq!(
            error_code("checksum-mismatch: bad image"),
            "checksum-mismatch"
        );
        assert_eq!(error_code("SSH port 55230 is in use"), "port-in-use");
        assert_eq!(error_code("Machine dev is running"), "running");
        assert_eq!(error_code("A machine named dev already exists"), "in-use");
        assert_eq!(error_code("Machine dev was not found"), "not-found");
        assert_eq!(error_code("timeout: QEMU did not answer"), "timeout");
    }
}
