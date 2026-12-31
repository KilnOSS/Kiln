use super::{
    add_docker_host_gateway, apple_missing_command_message, checkpoint_name, container_name,
    dashboard_runtime_details, dashboard_stats, delete_target, image_reference,
    network_create_args, parse_password, registry_login_args, registry_server,
    registry_username, require_apple_subcommand, resource_limits, run, run_steps, running_ids,
    runtime_running, Outcome, APPLE_PRUNE_STEPS, MAX_PASSWORD_BYTES,
};

#[test]
fn network_creation_supports_provider_specific_ipv6() {
    let docker = network_create_args(
        true,
        "dev",
        &["--ipv6".to_owned(), "fd00:1234::/64".to_owned()],
    )
    .unwrap();
    assert_eq!(docker, ["--ipv6", "--subnet", "fd00:1234::/64", "dev"]);

    let apple = network_create_args(
        false,
        "dev",
        &["--ipv6".to_owned(), "fd00:1234::/64".to_owned()],
    )
    .unwrap();
    assert_eq!(apple, ["--subnet-v6", "fd00:1234::/64", "dev"]);
    assert_eq!(
        network_create_args(true, "dev", &["--ipv6".to_owned()]).unwrap(),
        ["--ipv6", "dev"]
    );
}

#[test]
fn dashboard_stats_normalize_both_provider_shapes() {
    let apple = dashboard_stats(
        false,
        r#"[{"cpuUsageUsec":2500,"memoryUsageBytes":4096,"memoryLimitBytes":8192,"networkRxBytes":12,"networkTxBytes":34,"numProcesses":2}]"#,
    )
    .unwrap();
    assert_eq!(apple["cpu"], "2.5ms");
    assert_eq!(apple["memory"], "4 KiB / 8 KiB");
    assert_eq!(apple["networkRx"], "12 B");
    assert_eq!(apple["networkTx"], "34 B");
    assert_eq!(apple["processes"], "2");

    let docker = dashboard_stats(
        true,
        r#"{"CPUPerc":"12.50%","MemUsage":"4.1MiB / 1GiB","NetIO":"2.3kB / 1.1kB","PIDs":"7"}"#,
    )
    .unwrap();
    assert_eq!(docker["cpu"], "12.50%");
    assert_eq!(docker["memory"], "4.1MiB / 1GiB");
    assert_eq!(docker["networkRx"], "2.3kB");
    assert_eq!(docker["networkTx"], "1.1kB");
    assert_eq!(docker["processes"], "7");
}

#[test]
fn dashboard_stats_reject_unexpected_provider_shapes() {
    assert!(dashboard_stats(false, "not json").is_err());
    assert!(dashboard_stats(false, "[]").is_err());
    assert!(dashboard_stats(true, "not json").is_err());
}

#[test]
fn dashboard_runtime_details_extract_health_and_restart_count() {
    let details = dashboard_runtime_details(
        r#"[{"RestartCount":3,"State":{"Health":{"Status":"healthy"}}}]"#,
    )
    .unwrap();
    assert_eq!(details["health"], "healthy");
    assert_eq!(details["restartCount"], 3);

    let no_health = dashboard_runtime_details(r#"[{"RestartCount":0,"State":{}}]"#).unwrap();
    assert!(no_health["health"].is_null());
    assert_eq!(no_health["restartCount"], 0);
    assert!(dashboard_runtime_details("not json").is_err());
}

#[test]
fn network_creation_rejects_invalid_ipv6_options() {
    assert!(network_create_args(false, "dev", &["--ipv6".to_owned()]).is_err());
    for subnet in ["192.0.2.0/24", "fd00::/129", "fd00::/zero", "not-cidr"] {
        assert!(
            network_create_args(true, "dev", &["--ipv6".to_owned(), subnet.to_owned()])
                .is_err(),
            "accepted {subnet}"
        );
    }
    assert!(network_create_args(true, "dev", &["--subnet".to_owned()]).is_err());
}

#[test]
fn host_gateway_option_is_docker_only() {
    let mut apple = vec!["run"];
    add_docker_host_gateway(false, &mut apple);
    assert_eq!(apple, ["run"]);

    let mut docker = vec!["run"];
    add_docker_host_gateway(true, &mut docker);
    assert_eq!(
        docker,
        ["run", "--add-host", "host.docker.internal:host-gateway"]
    );
}

#[test]
fn runtime_status_is_parsed_conservatively() {
    assert!(runtime_running("apiserver is running"));
    assert!(!runtime_running(
        "apiserver is not running and not registered with launchd"
    ));
    assert!(!runtime_running(""));
}

#[test]
fn volume_transfers_are_validated() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // Apple volumes are ext4 images on the Mac, not directories to tar.
    assert!(run(&args(&["apple", "volume-export", "data", "/tmp/x.tar"])).is_err());
    assert!(run(&args(&["docker", "volume-export", "data", "relative.tar"])).is_err());
    // A missing archive fails on the host, before any SSH call.
    assert!(run(&args(&[
        "docker",
        "volume-import",
        "/tmp/kiln-missing-volume.tar"
    ]))
    .is_err());
    assert!(run(&args(&["docker", "volume-export"])).is_err());
}

#[test]
fn image_transfer_paths_are_validated() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // Host paths must be absolute and never flag-shaped.
    assert!(run(&args(&["apple", "image-save", "alpine", "relative.tar"])).is_err());
    assert!(run(&args(&["docker", "image-save", "-bad", "/tmp/x.tar"])).is_err());
    assert!(run(&args(&["apple", "image-load"])).is_err());
    assert!(run(&args(&[
        "apple",
        "container-export",
        "abc123",
        "relative.tar"
    ]))
    .is_err());
    assert!(run(&args(&[
        "docker",
        "container-export",
        "abc123",
        "relative.tar"
    ]))
    .is_err());
    assert!(run(&args(&[
        "apple",
        "container-import",
        "/tmp/rootfs.tar",
        "kiln/imported:latest"
    ]))
    .is_err());
    // A missing input file fails on the host, before any runtime call.
    assert!(run(&args(&[
        "docker",
        "image-load",
        "/tmp/kiln-missing-image.tar"
    ]))
    .is_err());
}

#[test]
fn tag_and_push_validate_references() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // A leading dash or an empty value is rejected before any CLI runs.
    assert!(run(&args(&["apple", "tag", "-bad", "ok"])).is_err());
    assert!(run(&args(&["docker", "tag", "ok", ""])).is_err());
    assert!(run(&args(&["apple", "tag", "only-one"])).is_err());
    assert!(run(&args(&["docker", "push", "-x"])).is_err());
    assert!(run(&args(&["apple", "tag", "same", "same"])).is_err());
    assert!(run(&args(&["docker", "push", "bad ref"])).is_err());
    assert!(run(&args(&["apple", "push", "one", "extra"])).is_err());
}

#[test]
fn inspect_kill_and_prune_validate_before_any_runtime_call() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let error = |list: &[&str]| {
        run(&args(list))
            .err()
            .map(|error| format!("{error:#}"))
            .unwrap_or_default()
    };
    for provider in ["apple", "docker"] {
        assert!(error(&[provider, "inspect-resource", "pod", "x"])
            .contains("Unsupported resource type"));
        assert!(error(&[provider, "inspect-resource", "image"])
            .contains("Expected a resource type and an id"));
        assert!(
            error(&[provider, "prune-resource", "pod"]).contains("Unsupported resource type")
        );
        assert!(error(&[provider, "prune-resource"]).contains("Expected a resource type"));
        assert!(error(&[provider, "kill"]).contains("Expected a container name"));
        assert!(error(&[provider, "kill", "web", "SIGBOGUS"]).contains("Signal must be one of"));
        assert!(error(&[provider, "kill", "web", "TERM", "extra"])
            .contains("Expected a container name"));
        assert!(error(&[provider, "kill", "-web"]).contains("Expected"));
    }
}

#[test]
fn delete_is_kind_first() {
    let args = ["container".to_owned(), "web".to_owned()];
    assert_eq!(delete_target(&args).unwrap(), ("container", "web"));
    assert!(delete_target(&[]).is_err());
    assert!(delete_target(&["container".to_owned()]).is_err());
}

#[test]
fn checkpoint_names_reject_flags_and_shell_metacharacters() {
    assert_eq!(
        checkpoint_name("before-upgrade_1").unwrap(),
        "before-upgrade_1"
    );
    for name in [
        "",
        "-latest",
        "with space",
        "bad/name",
        "x;id",
        &"x".repeat(65),
    ] {
        assert!(checkpoint_name(name).is_err(), "accepted {name:?}");
    }
}

#[test]
fn checkpoint_actions_are_docker_only_and_validate_arguments() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(run(&args(&["apple", "checkpoint-list", "web"])).is_err());
    assert!(run(&args(&["apple", "checkpoint-enable"])).is_err());
    assert!(run(&args(&["docker", "checkpoint-enable", "unexpected"])).is_err());
    assert!(run(&args(&["docker", "checkpoint-list"])).is_err());
    assert!(run(&args(&["docker", "checkpoint-create", "web", "-latest"])).is_err());
    assert!(run(&args(&["docker", "checkpoint-restore", "web", "bad name"])).is_err());
}

#[test]
fn container_names_follow_docker_rules() {
    assert_eq!(container_name("web-1_2.3").unwrap(), "web-1_2.3");
    for name in ["", "-web", "web name", "web/x", "web:1", &"x".repeat(129)] {
        assert!(container_name(name).is_err(), "accepted {name:?}");
    }
}

#[test]
fn resource_limits_are_bounded() {
    assert_eq!(resource_limits("2", "512").unwrap(), (2, 512));
    assert_eq!(resource_limits("64", "65536").unwrap(), (64, 65536));
    for (cpus, memory) in [
        ("0", "512"),
        ("65", "512"),
        ("-1", "512"),
        ("one", "512"),
        ("2", "0"),
        ("2", "15"),
        ("2", "65537"),
        ("2", "x"),
    ] {
        assert!(
            resource_limits(cpus, memory).is_err(),
            "accepted {cpus} {memory}"
        );
    }
}

#[test]
fn image_references_reject_flags_and_spaces() {
    assert_eq!(
        image_reference("kiln/app:latest").unwrap(),
        "kiln/app:latest"
    );
    for reference in [
        "",
        "-bad",
        "bad reference",
        "bad\nreference",
        &"x".repeat(257),
    ] {
        assert!(
            image_reference(reference).is_err(),
            "accepted {reference:?}"
        );
    }
}

#[test]
fn registry_inputs_and_passwords_are_validated() {
    assert_eq!(registry_server("ghcr.io").unwrap(), "ghcr.io");
    assert_eq!(registry_server("localhost:5000").unwrap(), "localhost:5000");
    for server in [
        "",
        "-bad",
        "https://ghcr.io",
        "ghcr.io/org",
        "bad host",
        "user@host",
    ] {
        assert!(registry_server(server).is_err(), "accepted {server:?}");
    }
    assert_eq!(registry_username("octocat").unwrap(), "octocat");
    for username in ["", "-bad", "bad user", "bad\nuser"] {
        assert!(
            registry_username(username).is_err(),
            "accepted {username:?}"
        );
    }
    assert_eq!(parse_password(b"secret\n".to_vec()).unwrap(), "secret");
    assert_eq!(parse_password(b"secret\r\n".to_vec()).unwrap(), "secret");
    assert_eq!(
        parse_password(b"with space".to_vec()).unwrap(),
        "with space"
    );
    for password in [
        b"".to_vec(),
        b"\n".to_vec(),
        b"a\nb".to_vec(),
        b"a\0b".to_vec(),
        vec![b'x'; MAX_PASSWORD_BYTES + 1],
    ] {
        assert!(
            parse_password(password).is_err(),
            "accepted invalid password"
        );
    }
    assert_eq!(
        registry_login_args(true, "ghcr.io", "me").1,
        vec!["login", "ghcr.io", "--username", "me", "--password-stdin"]
    );
    assert_eq!(
        registry_login_args(false, "ghcr.io", "me").1,
        vec![
            "registry",
            "login",
            "--password-stdin",
            "--username",
            "me",
            "ghcr.io"
        ]
    );
}

#[test]
fn container_operations_are_docker_only_and_validate_arguments() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let error = |list: &[&str]| {
        run(&args(list))
            .err()
            .map(|error| format!("{error:#}"))
            .unwrap_or_default()
    };
    for (action, command) in [
        ("pause", "pause"),
        ("unpause", "unpause"),
        ("rename", "rename"),
        ("update-limits", "update"),
        ("network-connect", "network connect"),
        ("network-disconnect", "network disconnect"),
    ] {
        let message = error(&["apple", action, "web"]);
        assert!(message.starts_with("unsupported:"), "{action}: {message}");
        assert!(message.contains("Kiln Docker VM"), "{action}: {message}");
        assert!(
            message.contains(&format!("`container {command}`")),
            "{action}: {message}"
        );
    }
    for action in ["checkpoint-list", "checkpoint-enable", "checkpoint-create"] {
        let message = error(&["apple", action, "web"]);
        assert!(message.starts_with("unsupported:"), "{action}: {message}");
        assert!(
            message.contains("`container checkpoint`"),
            "{action}: {message}"
        );
    }
    let kubernetes = error(&["apple", "pods"]);
    assert!(kubernetes.starts_with("unsupported:"), "{kubernetes}");
    assert!(kubernetes.contains("Docker VM"), "{kubernetes}");
    // Commit is available on Apple Container too, but invalid arguments
    // still fail before any runtime call.
    assert!(error(&["apple", "commit", "web"]).contains("Expected"));
    assert!(error(&["apple", "commit", "web", "-bad"]).contains("Expected"));
    assert!(error(&["apple", "commit", "-web", "image:tag"]).contains("Expected"));
    // Invalid Docker arguments fail before any SSH or runtime call.
    assert!(error(&["docker", "pause"]).contains("Expected"));
    assert!(error(&["docker", "pause", "web", "extra"]).contains("Expected"));
    assert!(error(&["docker", "rename", "web"]).contains("Expected"));
    assert!(error(&["docker", "rename", "web", "bad name"]).contains("Container name"));
    assert!(error(&["docker", "rename", "web", "-bad"]).contains("Container name"));
    assert!(error(&["docker", "update-limits", "web", "0", "512"]).contains("CPU limit"));
    assert!(error(&["docker", "update-limits", "web", "2", "8"]).contains("Memory limit"));
    assert!(error(&["docker", "commit", "web", "-bad"]).contains("Expected"));
    assert!(error(&["docker", "network-connect", "dev"]).contains("Expected"));
    assert!(error(&["docker", "network-connect", "-dev", "web"]).contains("Expected"));
    assert!(error(&["apple", "registry-login", "https://x", "me"])
        .contains("Enter a registry host"));
    assert!(error(&["docker", "registry-login", "ghcr.io", "bad user"]).contains("username"));
    assert!(error(&["apple", "registry-logout", "https://x"]).contains("Enter a registry host"));
    assert!(error(&["docker", "registry-logout"]).contains("Expected"));
}

#[test]
fn apple_missing_command_messages_name_the_cli_gap() {
    let known = apple_missing_command_message(Some("1.8.0"), "Pausing containers", "pause");
    assert!(known.starts_with("unsupported:"), "{known}");
    assert!(
        known.contains("Apple Container CLI 1.8.0 has no `container pause` command"),
        "{known}"
    );
    assert!(known.contains("Use the Kiln Docker VM"), "{known}");
    assert!(known.contains("update Apple Container"), "{known}");

    let unknown = apple_missing_command_message(None, "Renaming containers", "rename");
    assert!(
        unknown.contains("The installed Apple Container CLI has no `container rename` command"),
        "{unknown}"
    );
}

#[test]
fn capabilities_action_is_structured_for_both_providers() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    for (provider, expected_runtime) in [("apple", "apple"), ("docker", "docker")] {
        let outcome = run(&args(&[provider, "capabilities"])).unwrap();
        let Outcome::Reply(reply) = outcome else {
            panic!("capabilities should return one JSON reply");
        };
        assert_eq!(reply["capabilities"]["runtime"], expected_runtime);
        let features = reply["capabilities"]["features"]
            .as_object()
            .expect("features object");
        for key in [
            "kubernetes",
            "pause",
            "unpause",
            "rename",
            "updateLimits",
            "networkConnect",
            "networkDisconnect",
            "checkpoints",
        ] {
            assert!(features.contains_key(key), "{provider} missing {key}");
        }
        if provider == "apple" {
            assert_eq!(features["pause"]["available"], false);
            assert_eq!(features["kubernetes"]["available"], false);
        } else {
            assert_eq!(features["pause"]["available"], true);
        }
    }
    assert!(run(&args(&["apple", "capabilities", "extra"])).is_err());
}

#[test]
fn apple_prune_runs_every_kind_and_aggregates_failures() {
    assert_eq!(
        APPLE_PRUNE_STEPS,
        [
            ("container prune", &["prune"][..]),
            ("image prune", &["image", "prune", "--all"][..]),
            ("network prune", &["network", "prune"][..]),
            ("volume prune", &["volume", "prune"][..]),
        ]
    );
    let steps = [
        ("first", &["a"][..]),
        ("second", &["b"][..]),
        ("third", &["c"][..]),
    ];
    let mut called = Vec::new();
    let combined = run_steps(&steps, |label, _| {
        called.push(label.to_owned());
        Ok(match label {
            "first" => "removed a\n".to_owned(),
            _ => "  \n".to_owned(),
        })
    })
    .unwrap();
    assert_eq!(called, ["first", "second", "third"]);
    assert_eq!(combined, "first:\nremoved a");

    let empty = run_steps(&steps, |_, _| Ok(String::new())).unwrap();
    assert_eq!(empty, "Nothing to remove.");

    called.clear();
    let error = run_steps(&steps, |label, _| {
        called.push(label.to_owned());
        match label {
            "first" => Ok("removed a".to_owned()),
            "second" => Err(anyhow::anyhow!("image locked")),
            _ => Ok("removed c".to_owned()),
        }
    })
    .unwrap_err();
    assert_eq!(called, ["first", "second", "third"]);
    let message = format!("{error:#}");
    assert!(message.contains("Some cleanup steps failed"));
    assert!(message.contains("second: image locked"));
    assert!(!message.contains("removed c"));
}

#[test]
fn apple_subcommand_probe_reports_upgrade_requirement() {
    let mut probed = Vec::new();
    require_apple_subcommand(
        |name| {
            probed.push(name.to_owned());
            Ok(String::new())
        },
        "clean",
        "Trimming container disks",
        "1.4.1",
    )
    .unwrap();
    assert_eq!(probed, ["clean"]);

    let error = require_apple_subcommand(
        |_| Err(anyhow::anyhow!("Plugin 'container-commit' not found.")),
        "commit",
        "Committing a container to an image",
        "1.6.0",
    )
    .unwrap_err();
    let message = format!("{error:#}");
    assert!(message.starts_with("unsupported:"), "{message}");
    assert!(
        message.contains("Apple Container 1.6.0 or newer"),
        "{message}"
    );
    assert!(message.contains("`container commit`"), "{message}");
    assert!(message.contains("Kiln Docker VM"), "{message}");
}

#[test]
fn running_ids_parse_quiet_listing() {
    assert!(running_ids("").unwrap().is_empty());
    assert_eq!(
        running_ids("web\ndb\n\n").unwrap(),
        vec!["web".to_owned(), "db".to_owned()]
    );
    assert!(running_ids("-bad\n").is_err());
    assert!(running_ids("two words\n").is_err());
}
