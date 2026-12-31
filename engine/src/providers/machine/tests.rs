use super::*;
use super::actions::*;
use super::package::*;
use super::runtime::*;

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
