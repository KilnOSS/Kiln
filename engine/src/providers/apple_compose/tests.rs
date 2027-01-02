use super::*;

#[test]
fn project_names_are_single_safe_components() {
    for good in ["a", "9", "demo", "my-project", "a_b.c", "Kiln1"] {
        assert_eq!(validate_project(good).unwrap(), good);
    }
    for bad in [
        "",
        ".",
        "..",
        "-leading",
        "with space",
        "a/b",
        "../escape",
        "a\nb",
        &"x".repeat(MAX_PROJECT_NAME + 1),
    ] {
        assert!(validate_project(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn down_only_accepts_the_volumes_flag() {
    assert!(!down_options(&[]).unwrap());
    assert!(down_options(&["--volumes".into()]).unwrap());
    assert!(down_options(&["-v".into()]).unwrap());
    for bad in ["--force", "--all", "volumes", "--volumes --force"] {
        assert!(down_options(&[bad.to_owned()]).is_err(), "{bad}");
    }
}

#[test]
fn inspect_status_understands_both_shapes() {
    assert_eq!(
        inspect_status(r#"[{"status":{"state":"running"}}]"#),
        Some("running".to_owned())
    );
    assert_eq!(
        inspect_status(r#"{"State":{"Status":"exited"}}"#),
        Some("exited".to_owned())
    );
    assert_eq!(inspect_status("{}"), None);
    assert_eq!(inspect_status("not json"), None);
}

#[test]
fn listed_states_reads_one_listing() {
    let raw = r#"[
      {"id":"api","configuration":{"id":"api"},"status":{"state":"running"}},
      {"configuration":{"id":"db"},"status":{"state":"exited"}},
      {"id":"broken"}
    ]"#;
    let value: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(
        listed_states(&value),
        Some(BTreeMap::from([("api", "running"), ("db", "exited")]))
    );
    // Not an array: the caller falls back to inspect.
    let object: Value = serde_json::from_str("{}").unwrap();
    assert_eq!(listed_states(&object), None);
}

#[test]
fn config_lists_every_planned_command() {
    use crate::providers::apple_compose::{plan, yaml};
    let home = std::env::temp_dir().join(format!("kiln-config-{}", std::process::id()));
    let _ = fs::create_dir_all(&home);
    let node =
        yaml::parse("services:\n  web:\n    image: nginx\n    ports: [\"8080:80\"]\n").unwrap();
    let compose = model::parse(&node).unwrap();
    let plan = plan::build(&compose, "demo", &home, &home).unwrap();
    let text = config_json(&plan, Path::new("/tmp/demo.yaml")).unwrap();
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["project"], "demo");
    assert_eq!(
        value["commands"]["networkCreate"][0]["argv"][4],
        "demo_default"
    );
    assert_eq!(value["commands"]["containerCreate"][0]["argv"][0], "create");
    assert_eq!(
        value["commands"]["containerStart"][0]["argv"],
        json!(["start", "demo-web-1"])
    );
    let _ = fs::remove_dir_all(&home);
}

fn health(status: &str, checked_at: u64) -> state::Health {
    state::Health {
        status: status.to_owned(),
        attempts: 2,
        last_exit: 1,
        checked_at,
    }
}

#[test]
fn health_cells_only_show_for_a_running_container() {
    let recorded = health("healthy", 100);
    assert_eq!(
        health_cell("running", Some(&recorded), 112),
        "healthy (12s ago)"
    );
    assert_eq!(
        health_cell("running", Some(&recorded), 340),
        "healthy (4m ago)"
    );
    assert_eq!(
        health_cell("running", Some(&recorded), 100 + 7200),
        "healthy (2h ago)"
    );
    // A clock going backwards clamps at zero.
    assert_eq!(
        health_cell("running", Some(&recorded), 50),
        "healthy (0s ago)"
    );
    assert_eq!(health_cell("running", None, 112), "-");
    for live in ["created", "exited", "stopped", "missing"] {
        assert_eq!(health_cell(live, Some(&recorded), 112), "-", "{live}");
    }
    assert_eq!(age(59), "59s");
    assert_eq!(age(60), "1m");
    assert_eq!(age(3599), "59m");
    assert_eq!(age(3600), "1h");
}

#[test]
fn progress_is_bounded_and_output_is_snippeted() {
    assert!(should_log(1) && should_log(3) && !should_log(4));
    assert!(should_log(10) && !should_log(11) && should_log(20));
    assert_eq!(
        probe_args(
            "demo-db-1",
            &HealthTest::Cmd(vec!["curl".into(), "-f".into()])
        ),
        ["exec", "demo-db-1", "curl", "-f"]
    );
    assert_eq!(
        probe_args("demo-db-1", &HealthTest::CmdShell("true || exit 1".into())),
        ["exec", "demo-db-1", "sh", "-c", "true || exit 1"]
    );
    assert_eq!(snippet("", "first\nFATAL: boom\n"), "FATAL: boom");
    assert_eq!(snippet("out only", ""), "out only");
    let long = format!("{}\n", "x".repeat(500));
    assert_eq!(snippet("", &long).chars().count(), 200);
    assert!(!snippet("", "a\u{1}b").contains('\u{1}'));
}

#[test]
fn blocked_dependents_are_transitive() {
    let home = std::env::temp_dir().join(format!("kiln-blocked-{}", std::process::id()));
    let _ = fs::create_dir_all(&home);
    let node = yaml::parse(
        "\
services:
  db:
    image: alpine
    healthcheck:
      test: [\"CMD\", \"true\"]
  web:
    image: alpine
    depends_on:
      db:
        condition: service_healthy
  api:
    image: alpine
    depends_on:
      web:
        condition: service_started
  other:
    image: alpine
",
    )
    .unwrap();
    let planned = plan::build(&model::parse(&node).unwrap(), "demo", &home, &home).unwrap();
    assert_eq!(blocked_dependents(&planned, "db"), ["web", "api"]);
    assert_eq!(blocked_dependents(&planned, "other"), Vec::<String>::new());
    assert_eq!(
        blocked_sentence(&["web".into()]),
        "Service web was not started."
    );
    assert_eq!(
        blocked_sentence(&["web".into(), "api".into()]),
        "Services web, api were not started."
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn config_includes_health_and_conditions() {
    let home = std::env::temp_dir().join(format!("kiln-config-health-{}", std::process::id()));
    let _ = fs::create_dir_all(&home);
    let node = yaml::parse(
        "\
services:
  db:
    image: alpine
    healthcheck:
      test: [\"CMD-SHELL\", \"true\"]
      interval: 5s
      retries: 2
  web:
    image: alpine
    depends_on:
      db:
        condition: service_healthy
",
    )
    .unwrap();
    let planned = plan::build(&model::parse(&node).unwrap(), "demo", &home, &home).unwrap();
    let text = config_json(&planned, Path::new("/tmp/demo.yaml")).unwrap();
    let value: Value = serde_json::from_str(&text).unwrap();
    let services = &value["commands"]["containerCreate"];
    assert_eq!(services[0]["service"], "db");
    assert_eq!(services[0]["healthcheck"]["mode"], "shell");
    assert_eq!(services[0]["healthcheck"]["test"], json!(["true"]));
    assert_eq!(services[0]["healthcheck"]["interval"], 5);
    assert_eq!(services[0]["healthcheck"]["retries"], 2);
    assert_eq!(services[1]["dependsOn"], json!(["db"]));
    assert_eq!(
        services[1]["dependsOnConditions"],
        json!([{"service": "db", "condition": "service_healthy"}])
    );
    assert!(!text.contains("--rosetta"));
    let _ = fs::remove_dir_all(&home);
}
