use super::*;

pub(super) fn machines_root() -> Result<PathBuf> {
    Ok(vm::root()?.join("machines"))
}

/// Read-only verbs never create the machines root.
pub(super) fn existing_root() -> Result<Option<PathBuf>> {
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

pub(super) fn ensure_machines_root() -> Result<PathBuf> {
    let root = machines_root()?;
    fs::create_dir_all(&root)?;
    vm::restrict(&root, 0o700)?;
    Ok(root)
}

pub(super) fn machine_dir(root: &Path, name: &str) -> Result<PathBuf> {
    validate_name(name)?;
    Ok(root.join(name))
}

pub(super) fn config_path(dir: &Path) -> PathBuf {
    dir.join("machine.json")
}

pub(super) fn read_machine(dir: &Path) -> Result<Machine> {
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

pub(super) fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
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
pub(super) struct Lock {
    path: PathBuf,
}

impl Lock {
    pub(super) fn acquire(root: &Path) -> Result<Self> {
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

pub(super) fn sha256_file(path: &Path) -> Result<String> {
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
pub(super) fn ensure_image(machine: &Machine) -> Result<PathBuf> {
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

pub(super) fn verified_cached_image(machine: &Machine) -> Result<PathBuf> {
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

pub(super) fn user_data(public_key: &str, refresh_identity: bool) -> String {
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

pub(super) fn write_seed(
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

pub(super) fn ssh_config(machine: &Machine, dir: &Path) -> String {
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
pub(super) fn qemu_args(machine: &Machine) -> Vec<String> {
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

pub(super) fn pid_of(dir: &Path) -> Option<u32> {
    fs::read_to_string(dir.join("vm.pid"))
        .ok()
        .as_deref()
        .and_then(vm::parse_pid)
}

/// A live pid without QMP is `unreachable`, never a stuck `running`.
pub(super) fn state_from(pid_alive: bool, qmp: bool) -> &'static str {
    if pid_alive && qmp {
        "running"
    } else if pid_alive {
        "unreachable"
    } else {
        "stopped"
    }
}

pub(super) fn machine_state(dir: &Path) -> &'static str {
    let pid_alive = pid_of(dir).is_some_and(vm::process_exists);
    // A dead pid is `stopped` whatever the socket says, so only a live pid
    // pays for the QMP connect.
    let qmp = pid_alive && UnixStream::connect(dir.join("qmp.sock")).is_ok();
    state_from(pid_alive, qmp)
}

pub(super) fn cleanup_runtime(dir: &Path) {
    for name in ["qmp.sock", "vm.pid"] {
        let _ = fs::remove_file(dir.join(name));
    }
}

pub(super) fn wait_for_pid(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !vm::process_exists(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(200));
    }
    !vm::process_exists(pid)
}

pub(super) fn signal(signal: &str, pid: u32) {
    let _ = Command::new("/bin/kill")
        .args([signal, &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Send QMP commands, skipping asynchronous events. Used for a graceful
/// powerdown and for the explicit force path; never for a normal stop's exit.
pub(super) fn qmp(dir: &Path, commands: &[&str]) -> Result<()> {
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

pub(super) fn wait_for_qmp(dir: &Path, timeout: Duration) -> bool {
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

pub(super) fn rotate_serial(dir: &Path) -> Result<()> {
    let log = dir.join("serial.log");
    if log.exists() {
        let old = dir.join("serial.log.1");
        let _ = fs::remove_file(&old);
        fs::rename(&log, &old)?;
        vm::restrict(&old, 0o600)?;
    }
    Ok(())
}

pub(super) fn spawn_qemu(dir: &Path, machine: &Machine) -> Result<()> {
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

pub(super) fn disk_backing(disk: &Path) -> Result<Option<String>> {
    Ok(disk_info(disk)?.0)
}

pub(super) fn disk_info_raw(disk: &Path) -> Result<String> {
    checked(
        Command::new(QEMU_IMG)
            .args(["info", "--output=json"])
            .arg(disk),
    )
}

pub(super) fn disk_info(disk: &Path) -> Result<(Option<String>, u64)> {
    disk_info_from_raw(&disk_info_raw(disk)?)
}

pub(super) fn disk_info_from_raw(output: &str) -> Result<(Option<String>, u64)> {
    let value: Value = serde_json::from_str(output).context("Unexpected qemu-img output")?;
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

pub(super) fn timestamp() -> String {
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

pub(super) fn build_machine(dir: &Path, machine: &Machine) -> Result<()> {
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

pub(super) fn generate_ssh_key(dir: &Path, machine: &Machine) -> Result<String> {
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

pub(super) fn write_machine_support_files(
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

pub(super) fn used_ports(root: &Path) -> HashSet<u16> {
    let mut used = HashSet::new();
    let Ok(entries) = fs::read_dir(root) else {
        return used;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if dir
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            || !dir.is_dir()
        {
            continue;
        }
        if let Ok(machine) = read_machine(&dir) {
            used.insert(machine.ssh_port);
        }
    }
    used
}
