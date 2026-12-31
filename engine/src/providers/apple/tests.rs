use super::*;
use super::launch::MAX_SHARES;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn build_arguments() {
    assert_eq!(
        build_command("kiln-check:1", "/tmp", None).unwrap(),
        [
            "build",
            "--platform",
            "linux/arm64",
            "-t",
            "kiln-check:1",
            "/tmp"
        ]
    );
    assert!(build_command("--bad", "/tmp", None).is_err());
    assert!(build_command("x", "/definitely/missing", None).is_err());
    assert!(build_command("x", "/tmp", Some("/definitely/missing/Dockerfile")).is_err());
}

fn temp_home(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("kiln-apple-{}-{label}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

fn fake_home() -> &'static Path {
    Path::new("/nonexistent/kiln-test-home")
}

#[test]
fn presets() {
    let home = temp_home("presets");
    let project = home.join("project");
    fs::create_dir_all(&project).unwrap();
    let folder = project.to_str().unwrap();
    let mut args = [
        "demo", "alpine", "small", "8000:80", "dev", "files", folder, "sleep", "30",
    ];
    let mount = format!("type=bind,source={folder},target=/workspace,readonly");
    assert_eq!(
        launch(&args, &home)
            .unwrap()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "run",
            "-d",
            "--name",
            "demo",
            "--cpus",
            "1",
            "--memory",
            "256M",
            "-p",
            "127.0.0.1:8000:80",
            "--network",
            "dev",
            "--mount",
            "type=volume,source=files,target=/data",
            "--mount",
            mount.as_str(),
            "alpine",
            "sleep",
            "30"
        ]
    );
    args[4] = "dev,mtu=123";
    assert!(launch(&args, &home).is_err());
    assert_eq!(
        launch(&["web", "nginx", "default", "", "", "", ""], &home).unwrap(),
        ["run", "-d", "--name", "web", "nginx"]
    );
    assert!(launch(&["web", "--privileged", "balanced", "", "", "", ""], &home).is_err());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn launch_supports_read_write_and_repeatable_shares() {
    let home = temp_home("rw");
    let project = home.join("project");
    let other = home.join("other");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&other).unwrap();
    let folder = project.to_str().unwrap();
    let other_folder = other.to_str().unwrap();
    let read_write = format!("{folder}:/work:rw");
    let read_only = format!("{other_folder}:/config:ro");
    let args = [
        "demo",
        "alpine",
        "default",
        "",
        "",
        "",
        "--share",
        read_write.as_str(),
        "--share",
        read_only.as_str(),
        "--env",
        "APP_ENV=dev",
        "--",
        "sleep",
        "5",
    ];
    let command = launch(&args, &home).unwrap();
    let expected_rw = format!("type=bind,source={folder},target=/work");
    let expected_ro = format!("type=bind,source={other_folder},target=/config,readonly");
    assert!(command.contains(&expected_rw), "{command:?}");
    assert!(command.contains(&expected_ro), "{command:?}");
    assert_eq!(
        command
            .iter()
            .map(String::as_str)
            .rev()
            .take(3)
            .collect::<Vec<_>>(),
        ["5", "sleep", "alpine"]
    );
    assert!(command
        .windows(2)
        .any(|pair| pair[0] == "--env" && pair[1] == "APP_ENV=dev"));

    // Option form with no command after the separator is valid.
    let bare = [
        "demo",
        "alpine",
        "default",
        "",
        "",
        "",
        "--share",
        read_write.as_str(),
        "--",
    ];
    assert_eq!(
        launch(&bare, &home).unwrap().last().map(String::as_str),
        Some("alpine")
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn launch_rejects_unsafe_or_malformed_shares() {
    let home = temp_home("share-errors");
    let project = home.join("project");
    fs::create_dir_all(&project).unwrap();
    let folder = project.to_str().unwrap();
    let file = home.join("file.txt");
    fs::write(&file, "x").unwrap();
    let spec = |host: &str, target: &str, access: &str| format!("{host}:{target}:{access}");

    let rw = spec(folder, "/work", "rw");
    let base = ["demo", "alpine", "default", "", "", "", "--share"];
    let mut missing_separator = base.to_vec();
    missing_separator.push(rw.as_str());
    assert!(launch(&missing_separator, &home).is_err());

    for (host, target, access) in [
        (folder.to_owned(), "/work".to_owned(), "rx".to_owned()),
        (
            "relative/path".to_owned(),
            "/work".to_owned(),
            "rw".to_owned(),
        ),
        (
            file.to_str().unwrap().to_owned(),
            "/work".to_owned(),
            "rw".to_owned(),
        ),
        (
            home.to_str().unwrap().to_owned(),
            "/work".to_owned(),
            "rw".to_owned(),
        ),
        (
            home.join(".kiln").to_str().unwrap().to_owned(),
            "/work".to_owned(),
            "rw".to_owned(),
        ),
        (folder.to_owned(), "work".to_owned(), "rw".to_owned()),
        (folder.to_owned(), "/wo,rk".to_owned(), "rw".to_owned()),
        (folder.to_owned(), "/work".to_owned(), "rw:extra".to_owned()),
    ] {
        let bad = spec(&host, &target, &access);
        let args = [
            "demo",
            "alpine",
            "default",
            "",
            "",
            "",
            "--share",
            bad.as_str(),
            "--",
        ];
        assert!(
            launch(&args, &home).is_err(),
            "accepted --share {bad} at {home:?}"
        );
    }

    // Container-side target rules reject root, runtime mounts and paths
    // that are not normalized.
    for target in [
        "/",
        "/proc",
        "/proc/self",
        "/sys",
        "/dev",
        "/mnt/kiln",
        "/mnt/kiln/abc",
        "/mnt/kiln-rw",
        "/work/../etc",
        "/work/./etc",
        "/work//etc",
        "/work/",
        "work",
    ] {
        let bad = spec(folder, target, "rw");
        let args = [
            "demo",
            "alpine",
            "default",
            "",
            "",
            "",
            "--share",
            bad.as_str(),
            "--",
        ];
        assert!(launch(&args, &home).is_err(), "accepted target {target}");
    }

    // Duplicate and nested targets are rejected.
    let first = spec(folder, "/work", "ro");
    for second_target in ["/work", "/work/sub", "/"] {
        let second = spec(folder, second_target, "ro");
        let args = [
            "demo",
            "alpine",
            "default",
            "",
            "",
            "",
            "--share",
            first.as_str(),
            "--share",
            second.as_str(),
            "--",
        ];
        assert!(launch(&args, &home).is_err(), "accepted {second_target}");
    }
    // A mount at /workspace/foo overlaps a first mount at /workspace.
    let workspace = spec(folder, "/workspace", "ro");
    let nested = spec(folder, "/workspace/data", "rw");
    let args = [
        "demo",
        "alpine",
        "default",
        "",
        "",
        "",
        "--share",
        workspace.as_str(),
        "--share",
        nested.as_str(),
        "--",
    ];
    assert!(launch(&args, &home).is_err());

    // Sensitive directories can still be shared read-only, never rw.
    let ssh = home.join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    let ssh_path = ssh.to_str().unwrap();
    let ssh_rw = spec(ssh_path, "/keys", "rw");
    let args = [
        "demo",
        "alpine",
        "default",
        "",
        "",
        "",
        "--share",
        ssh_rw.as_str(),
        "--",
    ];
    assert!(launch(&args, &home).is_err());
    let ssh_ro = spec(ssh_path, "/keys", "ro");
    let args = [
        "demo",
        "alpine",
        "default",
        "",
        "",
        "",
        "--share",
        ssh_ro.as_str(),
        "--",
    ];
    assert!(launch(&args, &home).is_ok());

    // Legacy positional folder applies the same validation.
    let legacy_home = [
        "demo",
        "alpine",
        "default",
        "",
        "",
        "",
        home.to_str().unwrap(),
    ];
    assert!(launch(&legacy_home, &home).is_err());
    let legacy_file = [
        "demo",
        "alpine",
        "default",
        "",
        "",
        "",
        file.to_str().unwrap(),
    ];
    assert!(launch(&legacy_file, &home).is_err());

    // A ninth --share is rejected before touching the runtime.
    let rw = spec(folder, "/work", "rw");
    let mut too_many = ["demo", "alpine", "default", "", "", "", "--share"].to_vec();
    let mut option_count = 0;
    while option_count < MAX_SHARES + 1 {
        too_many.extend([rw.as_str(), "--share"]);
        option_count += 1;
    }
    too_many.pop();
    too_many.push("--");
    assert!(launch(&too_many, &home).is_err());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn launch_adds_database_volume_and_environment_before_image() {
    let args = [
        "database",
        "postgres:17-alpine",
        "balanced",
        "15432:5432",
        "",
        "kiln-database-data:/var/lib/postgresql/data",
        "",
        "--env",
        "POSTGRES_USER=kiln",
        "--env",
        "POSTGRES_PASSWORD=local-secret",
        "--",
    ];
    let command = launch(&args, fake_home()).unwrap();
    let mount = command
        .iter()
        .position(|arg| {
            arg == "type=volume,source=kiln-database-data,target=/var/lib/postgresql/data"
        })
        .unwrap();
    let first_environment = command
        .iter()
        .position(|arg| arg == "POSTGRES_USER=kiln")
        .unwrap();
    let second_environment = command
        .iter()
        .position(|arg| arg == "POSTGRES_PASSWORD=local-secret")
        .unwrap();
    let image = command
        .iter()
        .position(|arg| arg == "postgres:17-alpine")
        .unwrap();

    assert!(mount < first_environment && first_environment < second_environment);
    assert!(second_environment < image);
    assert!(command
        .windows(2)
        .any(|pair| pair[0] == "--env" && pair[1] == "POSTGRES_USER=kiln"));
}

#[test]
fn launch_rejects_invalid_database_environment_and_mount_paths() {
    let base = ["db", "postgres:17-alpine", "balanced", "", "", "", ""];
    let mut bad_environment = base.to_vec();
    bad_environment.extend(["--env", "password=unsafe", "--"]);
    assert!(launch(&bad_environment, fake_home()).is_err());

    let mut bad_mount = base.to_vec();
    bad_mount[5] = "kiln-data:relative";
    assert!(launch(&bad_mount, fake_home()).is_err());
}

#[test]
fn log_tail() {
    assert_eq!(tail(None).unwrap(), 200);
    assert_eq!(tail(Some("1")).unwrap(), 1);
    assert_eq!(tail(Some("5000")).unwrap(), 5000);
    for bad in ["0", "5001", "-1", "many"] {
        assert!(tail(Some(bad)).is_err(), "{bad} should be rejected");
    }
}

#[test]
fn stop_timeout() {
    assert_eq!(stop_time::<&str>(&[]).unwrap(), None);
    assert_eq!(stop_time(&["0"]).unwrap(), Some(0));
    assert_eq!(stop_time(&["300"]).unwrap(), Some(300));
    assert_eq!(stop_time(&["--time", "10"]).unwrap(), Some(10));
    assert_eq!(stop_time(&["-t", "5"]).unwrap(), Some(5));
    for bad in [
        &["301"][..],
        &["-1"],
        &["many"],
        &["--time"],
        &["--time", "301"],
        &["1", "2"],
    ] {
        assert!(stop_time(bad).is_err(), "{bad:?} should be rejected");
    }
}

#[test]
fn log_options_validation() {
    assert_eq!(log_options::<&str>(&[], true).unwrap(), (200, false));
    assert_eq!(log_options(&["50"], false).unwrap(), (50, false));
    assert_eq!(
        log_options(&["50", "timestamps"], true).unwrap(),
        (50, true)
    );
    assert_eq!(log_options(&["--timestamps"], true).unwrap(), (200, true));
    assert!(log_options(&["--timestamps"], false).is_err());
    for bad in [&["0"][..], &["1", "2"], &["1", "timestamps", "timestamps"]] {
        assert!(
            log_options(bad, true).is_err(),
            "{bad:?} should be rejected"
        );
    }
}

#[test]
fn log_command_building() {
    assert_eq!(
        log_command(false, &["web"]).unwrap(),
        ["logs", "-n", "200", "web"]
    );
    assert_eq!(
        log_command(true, &["db", "50", "timestamps"]).unwrap(),
        ["logs", "-n", "50", "--timestamps", "db"]
    );
    assert!(log_command::<&str>(false, &[]).is_err());
    assert!(log_command(false, &["--bad"]).is_err());
}

#[test]
fn stats() {
    let raw = r#"[{"blockReadBytes":3989504,"cpuUsageUsec":2435,"id":"x","memoryLimitBytes":1073741824,"memoryUsageBytes":4321280,"networkRxBytes":3694,"networkTxBytes":516,"numProcesses":1}]"#;
    assert_eq!(
        stats_line(raw).unwrap(),
        "CPU 2.4ms · 4 MiB / 1 GiB · net rx 4 KiB tx 516 B · 1 proc"
    );
    assert_eq!(cpu_time(2_500_000), "2.5s");
    assert!(stats_line("not json").is_err());
    assert!(stats_line("[]").is_err());
}

#[test]
fn stats_retries_only_for_a_rejected_format() {
    for message in [
        "container stats: Error: unknown flag: --format",
        "Error: invalid argument \"json\" for \"--format\" flag",
        "stats: unsupported format json",
    ] {
        assert!(rejects_json_format(message), "{message}");
    }
    for message in [
        "container stats: Error: no such container: web",
        "Runtime command timed out after 600 seconds",
        "Unexpected stats format",
        "container stats: exit status 1",
    ] {
        assert!(!rejects_json_format(message), "{message}");
    }
}

#[test]
fn copy_paths_validation() {
    assert_eq!(
        copy_paths("web", "container:/etc/hosts", "/tmp/hosts").unwrap(),
        ("web:/etc/hosts".to_owned(), "/tmp/hosts".to_owned())
    );
    assert_eq!(
        copy_paths("web", "/tmp/app", "container:/workspace/app").unwrap(),
        ("/tmp/app".to_owned(), "web:/workspace/app".to_owned())
    );
    for (container, source, destination) in [
        ("web", "/tmp/a", "/tmp/b"),
        ("web", "container:/a", "container:/b"),
        ("web", "container:", "/tmp/a"),
        ("web", "container:/a", "relative"),
        ("web", "container:/a", "-rf"),
        ("-x", "container:/a", "/tmp/a"),
        ("web:1", "container:/a", "/tmp/a"),
    ] {
        assert!(
            copy_paths(container, source, destination).is_err(),
            "{container} {source} {destination} should be rejected"
        );
    }
}

#[test]
fn cli_version_parses_apple_output_and_rejects_noise() {
    assert_eq!(
        parse_cli_version("container CLI version 1.8.0 (build: release, commit: 762220b)\n"),
        Some("1.8.0".to_owned())
    );
    assert_eq!(
        parse_cli_version("container CLI version 1.9.0-rc1"),
        Some("1.9.0-rc1".to_owned())
    );
    assert_eq!(parse_cli_version(""), None);
    assert_eq!(parse_cli_version("unknown output"), None);
    assert_eq!(parse_cli_version("version not-a-number"), None);
    assert_eq!(
        parse_cli_version(&format!("version {}", "9".repeat(64))),
        None
    );
}

#[test]
fn capabilities_report_missing_apple_commands() {
    let apple = capabilities_with_version(false, Some("1.8.0".to_owned()));
    assert_eq!(apple["runtime"], "apple");
    assert_eq!(apple["cliVersion"], "1.8.0");
    for (key, command) in [
        ("pause", "container pause"),
        ("unpause", "container unpause"),
        ("rename", "container rename"),
        ("updateLimits", "container update"),
        ("networkConnect", "container network connect"),
        ("networkDisconnect", "container network disconnect"),
        ("checkpoints", "container checkpoint"),
    ] {
        let feature = &apple["features"][key];
        assert_eq!(feature["available"], false, "{key}");
        let reason = feature["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("Apple Container CLI 1.8.0"),
            "{key}: {reason}"
        );
        assert!(reason.contains(command), "{key}: {reason}");
        assert!(reason.contains("Kiln Docker VM"), "{key}: {reason}");
    }
    let kubernetes = &apple["features"]["kubernetes"];
    assert_eq!(kubernetes["available"], false);
    assert!(kubernetes["reason"]
        .as_str()
        .unwrap_or_default()
        .contains("Docker VM"));

    let unknown = capabilities_with_version(false, None);
    assert!(unknown["cliVersion"].is_null());
    assert!(unknown["features"]["pause"]["reason"]
        .as_str()
        .unwrap_or_default()
        .contains("The installed Apple Container CLI"));

    let docker = capabilities_with_version(true, None);
    assert_eq!(docker["runtime"], "docker");
    for key in CAPABILITY_FEATURES {
        assert_eq!(docker["features"][key]["available"], true, "{key}");
    }
}

#[test]
fn kernel_install_is_skipped_when_present() {
    let dir = std::env::temp_dir().join(format!("kiln-kernel-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let kernel = super::kernel_path(&dir);
    assert!(!super::kernel_installed(&dir));
    std::fs::create_dir_all(kernel.parent().unwrap()).unwrap();
    std::fs::write(&kernel, b"kernel").unwrap();
    assert!(super::kernel_installed(&dir));
    assert!(!super::start_kernel_install(&dir).unwrap());
    assert_eq!(
        super::KERNEL_INSTALL_ARGS,
        ["system", "kernel", "set", "--recommended", "--force"]
    );
    assert!(!super::kernel_install_running(Path::new(
        "/nonexistent/kiln-pid-file"
    )));
    let pid_file = dir.join("kernel-install.pid");
    std::fs::write(&pid_file, "not-a-pid").unwrap();
    assert!(!super::kernel_install_running(&pid_file));
    // Even a live PID is not ours unless its command is `container`.
    std::fs::write(&pid_file, std::process::id().to_string()).unwrap();
    assert!(!super::kernel_install_running(&pid_file));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disk_json() {
    let raw = r#"{"containers":{"active":0,"reclaimable":10,"sizeInBytes":20,"total":2},"images":{"active":1,"reclaimable":30,"sizeInBytes":40,"total":3},"volumes":{"active":1,"reclaimable":0,"sizeInBytes":50,"total":1}}"#;
    let rows = disk_rows(raw).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["key"], "images");
    assert_eq!(rows[0]["size"], 40);
    assert_eq!(rows[0]["sizeText"], "40 B");
    assert_eq!(rows[1]["key"], "containers");
    assert_eq!(rows[2]["key"], "volumes");
    assert!(disk_summary(&rows).contains("Images: 40 B used"));
    assert!(disk_rows("not json").is_err());
    assert!(disk_rows("{}").is_err());
}
