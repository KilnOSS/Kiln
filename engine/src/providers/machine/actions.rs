use super::runtime::*;
use super::*;

pub(super) fn machine_item(dir: &Path, machine: &Machine, state: &str) -> Value {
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

pub(super) fn list() -> Result<Value> {
    let Some(root) = existing_root()? else {
        return Ok(json!({ "items": [] }));
    };
    let mut items = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let dir = entry.path();
        if dir
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            || !dir.is_dir()
        {
            continue;
        }
        match read_machine(&dir) {
            Ok(machine) => {
                let state = machine_state(&dir);
                items.push(machine_item(&dir, &machine, state));
            }
            Err(_) => {
                let name = dir
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                items.push(json!({
                    "key": name,
                    "name": name,
                    "source": "Unknown",
                    "state": "unreachable",
                    "detail": "The machine configuration is invalid",
                }));
            }
        }
    }
    items.sort_by(|a, b| a["key"].as_str().cmp(&b["key"].as_str()));
    Ok(json!({ "items": items }))
}

pub(super) fn catalog() -> Value {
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

pub(super) fn parse_number(raw: &str, label: &str) -> Result<u32> {
    raw.parse::<u32>()
        .with_context(|| format!("{label} must be a whole number"))
}

pub(super) fn create(args: &[String]) -> Result<Value> {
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

pub(super) fn machine_devices() -> Result<Value> {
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

pub(super) fn set_passthrough(args: &[String]) -> Result<Value> {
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

pub(super) fn set_resources(args: &[String]) -> Result<Value> {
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

pub(super) fn start(args: &[String]) -> Result<Value> {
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

pub(super) fn stop_locked(dir: &Path, machine: &Machine, force: bool) -> Result<String> {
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

pub(super) fn stop(args: &[String]) -> Result<Value> {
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

pub(super) fn delete(args: &[String]) -> Result<Value> {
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

pub(super) fn ssh_config_action(args: &[String]) -> Result<Value> {
    ensure!(args.len() == 1, "Expected exactly one machine name");
    let name = &args[0];
    validate_name(name)?;
    let root = existing_root()?.context("Machine not found")?;
    let dir = machine_dir(&root, name)?;
    ensure!(dir.is_dir(), "Machine {name} was not found");
    let machine = read_machine(&dir)?;
    Ok(json!({ "output": ssh_config(&machine, &dir) }))
}

pub(super) fn read_tail(path: &Path, max_bytes: usize) -> Result<String> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(max_bytes as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((length - start) as usize);
    file.read_to_end(&mut bytes)?;
    // Valid UTF-8 (the normal serial-log case) reuses the buffer instead of
    // copying it into a second String; lossy conversion stays the fallback.
    Ok(match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    })
}

pub(super) fn tail_lines(text: &str, count: usize) -> String {
    let mut lines: Vec<&str> = text.lines().rev().take(count).collect();
    lines.reverse();
    let mut tail = lines.join("\n");
    if !tail.is_empty() {
        tail.push('\n');
    }
    tail
}

pub(super) fn logs(args: &[String]) -> Result<Value> {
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
