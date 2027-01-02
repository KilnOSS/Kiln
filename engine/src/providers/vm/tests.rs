use super::config::*;
use super::process::*;
use super::ssh::*;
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
    // Boundary at the cap: exactly MAX_RW_SHARES real, non-overlapping
    // roots validate, and one more is refused by the count check (which
    // runs before any root is canonicalized) with the cap named.
    let cap_roots: Vec<PathBuf> = (0..MAX_RW_SHARES)
        .map(|index| home.join(format!("cap-root-{index}")))
        .collect();
    for root in &cap_roots {
        std::fs::create_dir_all(root).unwrap();
    }
    assert_eq!(
        rw_share_roots(&home, None, &cap_roots).unwrap().len(),
        MAX_RW_SHARES
    );
    let extra = home.join("cap-root-extra");
    std::fs::create_dir_all(&extra).unwrap();
    let mut too_many_roots = cap_roots.clone();
    too_many_roots.push(extra);
    let error = rw_share_roots(&home, None, &too_many_roots)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&format!(
            "At most {MAX_RW_SHARES} live read-write folders can be configured"
        )),
        "{error}"
    );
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
fn borrowed_ssh_refs_match_the_owned_arguments() {
    let port = SSH_PORT.to_string();
    let plain = ssh_refs("ConnectTimeout=4", &port, false);
    let owned_strings = ssh_args("4");
    let owned: Vec<&str> = owned_strings.iter().map(String::as_str).collect();
    assert_eq!(plain, owned);
    // The TTY form is the plain form with `-t` before the destination.
    let tty = ssh_refs("ConnectTimeout=4", &port, true);
    assert_eq!(tty.len(), plain.len() + 1);
    assert_eq!(&tty[..tty.len() - 2], &plain[..plain.len() - 1]);
    assert_eq!(tty[tty.len() - 2], "-t");
    assert_eq!(tty.last(), plain.last());
    // The probe's borrowed form is `ssh_args("2")` plus its remote command.
    let mut probe = ssh_refs("ConnectTimeout=2", &port, false);
    probe.push("timeout 5 docker info");
    let owned_probe_strings = probe_args();
    let owned_probe: Vec<&str> = owned_probe_strings.iter().map(String::as_str).collect();
    assert_eq!(probe, owned_probe);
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

#[test]
fn vm_state_distinguishes_hung_qemu_from_stopped() {
    assert_eq!(classify_state(true, true), VmState::Running);
    // Live pid without QMP is unreachable, never a licence to boot a
    // second QEMU over the same disk.
    assert_eq!(classify_state(true, false), VmState::Unreachable);
    assert_eq!(classify_state(false, true), VmState::Stopped);
    assert_eq!(classify_state(false, false), VmState::Stopped);
}

#[test]
fn stale_cleanup_removes_only_runtime_leftovers() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let home = std::env::temp_dir().join(format!(
        "kiln-vm-stale-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let ssh_dir = home.join("ssh");
    std::fs::create_dir_all(ssh_dir.join("keep-dir")).unwrap();
    for name in [
        "disk.qcow2",
        "boot.log",
        "vm.json",
        "qmp.sock",
        "vm.pid",
        "id_ed25519",
    ] {
        std::fs::write(home.join(name), b"x").unwrap();
    }
    std::fs::write(ssh_dir.join("control-sock"), b"x").unwrap();
    std::fs::write(ssh_dir.join("keep-dir/nested"), b"x").unwrap();

    cleanup_stale_runtime(&home).unwrap();

    for gone in ["qmp.sock", "vm.pid"] {
        assert!(!home.join(gone).exists(), "{gone} should be removed");
    }
    assert!(!ssh_dir.join("control-sock").exists());
    // Guest disk, boot log, config, keys and unrelated files survive:
    // recovery must never delete user data to make a restart work.
    for kept in ["disk.qcow2", "boot.log", "vm.json", "id_ed25519"] {
        assert!(home.join(kept).exists(), "{kept} must survive cleanup");
    }
    assert!(ssh_dir.join("keep-dir/nested").exists());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn resources_are_validated_against_host_capacity() {
    let config = |cpus, memory_mib| VmConfig {
        cpus,
        memory_mib,
        share_rw: None,
        share_rws: Vec::new(),
    };
    // Within both the fixed ranges and the host cap (half of 16 GiB).
    assert!(validate_resources(&config(8, 8192), 8, Some(16384)).is_ok());
    assert!(validate_resources(&config(4, 4096), 8, Some(16384)).is_ok());
    // Unknown host RAM imposes no invented cap.
    assert!(validate_resources(&config(8, 8192), 8, None).is_ok());
    // Past the physical CPUs or past half the host RAM refuses, naming
    // the host numbers, instead of booting into a thrashing QEMU.
    let cpu_error = validate_resources(&config(8, 2048), 4, Some(16384)).unwrap_err();
    assert!(
        format!("{cpu_error:#}").contains("this Mac has 4"),
        "{cpu_error:#}"
    );
    let mem_error = validate_resources(&config(2, 8192), 8, Some(8192)).unwrap_err();
    let mem_message = format!("{mem_error:#}");
    assert!(mem_message.contains("8192 MiB"), "{mem_message}");
    assert!(mem_message.contains("cap 4096 MiB"), "{mem_message}");
    // Configs outside the absolute ranges refuse even on a huge host.
    assert!(validate_resources(&config(0, 2048), 16, Some(65536)).is_err());
    assert!(validate_resources(&config(2, 512), 16, Some(65536)).is_err());
}

#[test]
fn sysctl_values_parse_by_width() {
    assert_eq!(parse_sysctl_value(&8i32.to_ne_bytes()), Some(8));
    assert_eq!(
        parse_sysctl_value(&17_179_869_184i64.to_ne_bytes()),
        Some(17_179_869_184)
    );
    assert_eq!(parse_sysctl_value(&(-1i32).to_ne_bytes()), None);
    assert_eq!(parse_sysctl_value(&(-1i64).to_ne_bytes()), None);
    assert_eq!(parse_sysctl_value(&[]), None);
    assert_eq!(parse_sysctl_value(&[1, 2, 3]), None);
    // The in-process lookup answers for a key this Mac always has.
    assert!(sysctl_u64("hw.ncpu").is_some_and(|value| value > 0));
}

#[test]
fn boot_tail_and_error_lines_are_bounded() {
    let log = (0..20)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(tail_lines(&log, 3), "line 17\nline 18\nline 19");
    assert_eq!(tail_lines("", 3), "");
    let long_line = "x".repeat(5000);
    assert_eq!(
        tail_lines(&long_line, 12).chars().count(),
        BOOT_LOG_TAIL_CHARS
    );
    assert_eq!(last_error_line("first\n  \n last error \n\n"), "last error");
    assert_eq!(last_error_line(""), "no error output");
    assert_eq!(last_error_line(&"y".repeat(500)).chars().count(), 200);
}

#[test]
fn boot_log_tail_reads_only_the_window_on_long_logs() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let home = std::env::temp_dir().join(format!(
        "kiln-vm-bootlog-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&home).unwrap();
    assert_eq!(boot_log_tail(&home), "(no boot.log)");

    // Many lines past the read window: the result is still the true tail.
    let mut log = String::new();
    for index in 0..5000 {
        log.push_str(&format!("line {index}\n"));
    }
    std::fs::write(home.join("boot.log"), &log).unwrap();
    let tail = boot_log_tail(&home);
    assert!(tail.starts_with("line 4988\n"), "{tail}");
    assert!(tail.ends_with("line 4999"), "{tail}");

    // One huge line past the window falls back to the whole log, which
    // `tail_lines` then caps to its last 2048 characters.
    std::fs::write(home.join("boot.log"), "x".repeat(40_000)).unwrap();
    assert_eq!(boot_log_tail(&home).chars().count(), BOOT_LOG_TAIL_CHARS);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn lock_holder_staleness_fails_closed() {
    assert!(lock_holder_is_stale(Some(7), |_| false));
    assert!(!lock_holder_is_stale(Some(7), |_| true));
    assert!(!lock_holder_is_stale(None, |_| false));
    assert!(!lock_holder_is_stale(Some(0), |_| false));
}

#[test]
fn start_lock_replaces_dead_holder_and_releases_on_drop() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let home = std::env::temp_dir().join(format!(
        "kiln-vm-lock-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&home).unwrap();
    let lock_path = home.join("vm-start.lock");

    // A live holder (this test process) blocks a second start.
    std::fs::write(&lock_path, format!("{}\n", std::process::id())).unwrap();
    assert!(StartLock::acquire(&home).is_err());
    assert!(lock_path.exists());
    let _ = std::fs::remove_file(&lock_path);

    // A dead holder is stale and replaced; dropping releases the lock.
    let mut child = Command::new("/usr/bin/true").spawn().unwrap();
    let dead_pid = child.id();
    child.wait().unwrap();
    std::fs::write(&lock_path, format!("{dead_pid}\n")).unwrap();
    {
        let _lock = StartLock::acquire(&home).unwrap();
        assert!(lock_path.exists());
    }
    assert!(!lock_path.exists());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn own_process_is_not_mistaken_for_qemu() {
    // The pid-reuse guard must be able to say "not QEMU" for a process
    // that plainly is not, or a reused pid would block recovery forever.
    assert!(!process_looks_like_qemu(std::process::id()));
}
