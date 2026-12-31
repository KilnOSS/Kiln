use super::actions::machine_item;
use super::runtime::*;
use super::*;

pub(super) fn cloned_config(
    source: &Machine,
    name: &str,
    ssh_port: u16,
    created_at: String,
) -> Machine {
    Machine {
        name: name.to_owned(),
        ssh_port,
        created_at,
        ..source.clone()
    }
}

pub(super) fn clone_machine(args: &[String]) -> Result<Value> {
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

pub(super) fn validate_package_entries(names: &HashSet<String>) -> Result<()> {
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

pub(super) fn machine_package(package_path: &Path) -> Result<(PathBuf, Machine, PathBuf, PathBuf)> {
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

pub(super) fn install_package_image(machine: &Machine, package_image: &Path) -> Result<PathBuf> {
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

pub(super) fn export_machine(args: &[String]) -> Result<Value> {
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

pub(super) fn import_machine(args: &[String]) -> Result<Value> {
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

pub(super) fn validate_snapshot_name(name: &str) -> Result<()> {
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

pub(super) fn snapshot_names(raw: &str) -> Result<Vec<String>> {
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

pub(super) fn machine_disk_paths(name: &str) -> Result<(PathBuf, PathBuf, PathBuf)> {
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

pub(super) fn validate_snapshot_disk(dir: &Path, disk: &Path) -> Result<()> {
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

pub(super) fn list_snapshots(args: &[String]) -> Result<Value> {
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

pub(super) fn manage_snapshot(args: &[String], operation: &str) -> Result<Value> {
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
