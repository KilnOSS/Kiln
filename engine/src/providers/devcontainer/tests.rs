use super::{
    config::{
        container_name_for, discover_config, parse_config_text, strip_jsonc, substitute,
        validate_container_path, Discovered,
    },
    fields::{
        parse_features, parse_forward_ports, parse_lifecycle, validate_run_args, FeatureId,
        MountSource,
    },
    plan::{build_plan, Plan},
    run, run_for,
    runtime::{
        down_stop_args, feature_metadata_env, parse_oci_ref, record_docker_container_id,
        register_docker_ports, rollback_docker_ports,
    },
    Provider, MAX_CONFIG_BYTES,
};
use crate::providers::{forward, share};
use anyhow::Result;
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = env::temp_dir().join(format!(
        "kiln-devcontainer-{}-{label}-{counter}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

/// A home with a project `proj` inside it, with `config` written to
/// `.devcontainer/devcontainer.json`.
fn project_with_config(label: &str, config: &str) -> (PathBuf, PathBuf, Discovered) {
    let home = temp_home(label);
    let project = home.join("proj");
    fs::create_dir_all(project.join(".devcontainer")).unwrap();
    fs::create_dir_all(project.join("extra")).unwrap();
    fs::write(project.join(".devcontainer/devcontainer.json"), config).unwrap();
    let discovered = discover_config(project.to_str().unwrap()).unwrap();
    (home, project, discovered)
}

fn plan_for(
    config_text: &str,
    provider: Provider,
    home: &Path,
    discovered: &Discovered,
) -> Result<Plan> {
    let config = parse_config_text(config_text, discovered)?;
    build_plan(config, discovered, provider, home)
}

fn fixture(home: &Path) -> (PathBuf, PathBuf, Discovered) {
    let project = home.join("proj");
    fs::create_dir_all(project.join(".devcontainer")).unwrap();
    fs::write(project.join(".devcontainer/devcontainer.json"), "{}\n").unwrap();
    let discovered = discover_config(project.to_str().unwrap()).unwrap();
    (home.to_path_buf(), project, discovered)
}

const IMAGE_FIXTURE: &str = r#"{
        // a JSONC comment
        "name": "My App!",
        "image": "mcr.example.com/dev/node:20",
        "workspaceFolder": "/workspaces/app",
        "mounts": [
            "cache-data:/cache",
            "type=bind,source=${localWorkspaceFolder}/extra,target=/extra,readonly",
            "${localWorkspaceFolder}:/workspaces/app",
        ],
        "forwardPorts": [3000, "18080:8080", "127.0.0.1:15432:5432"],
        "containerEnv": {"EDITOR": "vim", "RETRIES": 3},
        "runArgs": ["--env", "EXTRA=1", "--label", "team=app", "--init"],
        "remoteUser": "node",
        "customizations": {"vscode": {"extensions": ["x"]}},
        "features": {"ghcr.io/devcontainers/features/node:1": {}},
        "postStartCommand": "echo ignored",
        "postCreateCommand": "npm install && npm run build",
    }"#;

#[test]
fn discovery_finds_both_locations_and_rejects_ambiguity() {
    let home = temp_home("discover");
    let project = fixture(&home).1;
    let discovered = discover_config(project.to_str().unwrap()).unwrap();
    assert_eq!(discovered.workspace, fs::canonicalize(&project).unwrap());
    assert!(discovered
        .config_path
        .ends_with(".devcontainer/devcontainer.json"));

    // The config file itself, and the `.devcontainer` folder, both work.
    let by_file = discover_config(discovered.config_path.to_str().unwrap()).unwrap();
    assert_eq!(by_file.workspace, discovered.workspace);
    let by_dir = discover_config(project.join(".devcontainer").to_str().unwrap()).unwrap();
    assert_eq!(by_dir.config_path, discovered.config_path);

    // `.devcontainer.json` at the workspace root.
    let flat = home.join("flat");
    fs::create_dir_all(&flat).unwrap();
    fs::write(flat.join(".devcontainer.json"), "{}\n").unwrap();
    let flat_found = discover_config(flat.to_str().unwrap()).unwrap();
    assert_eq!(flat_found.workspace, fs::canonicalize(&flat).unwrap());
    assert!(flat_found.config_path.ends_with(".devcontainer.json"));

    // Both present is refused rather than guessed.
    fs::write(flat.join(".devcontainer.json"), "{}").unwrap();
    fs::create_dir_all(flat.join(".devcontainer")).unwrap();
    fs::write(flat.join(".devcontainer/devcontainer.json"), "{}").unwrap();
    let error = discover_config(flat.to_str().unwrap()).unwrap_err();
    assert!(format!("{error:#}").contains("Both"), "{error:#}");

    // Missing config, relative paths, and unrelated files are refused.
    let empty = home.join("empty");
    fs::create_dir_all(&empty).unwrap();
    assert!(discover_config(empty.to_str().unwrap()).is_err());
    assert!(discover_config("relative/proj").is_err());
    assert!(discover_config("/definitely/missing/proj").is_err());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn jsonc_comments_and_trailing_commas_are_tolerated() {
    let text = r#"{
            // line comment with "quotes" and /* nested-looking text
            "image": "alpine/*not a comment*/:latest", /* block
            comment */ "mounts": ["a:/a",],
        }"#;
    let stripped = strip_jsonc(text).unwrap();
    let value: Value = serde_json::from_str(&stripped).unwrap();
    assert_eq!(value["image"], "alpine/*not a comment*/:latest");
    assert_eq!(value["mounts"][0], "a:/a");
    assert!(strip_jsonc("/* unterminated").is_err());
}

#[test]
fn image_fixture_parses_the_supported_subset() {
    let home = temp_home("parse");
    let (_, _, discovered) = fixture(&home);
    let config = parse_config_text(IMAGE_FIXTURE, &discovered).unwrap();
    assert_eq!(config.display_name.as_deref(), Some("My App!"));
    assert_eq!(config.image.as_deref(), Some("mcr.example.com/dev/node:20"));
    assert_eq!(config.workspace_folder, "/workspaces/app");
    assert_eq!(config.ports, [(3000, 3000), (18080, 8080), (15432, 5432)]);
    assert_eq!(
        config.container_env,
        [
            ("EDITOR".to_owned(), "vim".to_owned()),
            ("RETRIES".to_owned(), "3".to_owned())
        ]
    );
    assert_eq!(config.user.as_deref(), Some("node"));
    assert_eq!(
        config.post_create,
        [vec![
            "sh".to_owned(),
            "-lc".to_owned(),
            "npm install && npm run build".to_owned()
        ]]
    );
    // Ignored-but-reported fields surface as warnings, never silently.
    // Features are supported now: parsed, not warned about as ignored.
    let joined = config.warnings.join("\n");
    assert!(joined.contains("customizations"), "{joined}");
    assert!(!joined.contains("features were ignored"), "{joined}");
    assert!(joined.contains("postStartCommand"), "{joined}");
    assert_eq!(config.features.len(), 1);
    assert_eq!(
        config.features[0].id.label(),
        "ghcr.io/devcontainers/features/node:1"
    );
    assert!(config.features[0].options.is_empty());
    // The exact duplicate of the workspace mount is kept at parse time
    // and deduplicated in the plan (checked below).
    assert_eq!(config.mounts.len(), 3);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn build_fixture_resolves_context_and_dockerfile() {
    let home = temp_home("build-parse");
    let (home, project, discovered) = fixture(&home);
    fs::write(project.join(".devcontainer/Dockerfile"), "FROM alpine\n").unwrap();
    let text = r#"{"build": {"context": "..", "dockerfile": ".devcontainer/Dockerfile"}, "postCreateCommand": ["make", "setup"]}"#;
    let plan = plan_for(text, Provider::Apple, &home, &discovered).unwrap();
    let build = plan.build.as_ref().expect("build plan");
    assert_eq!(build.context, fs::canonicalize(&project).unwrap());
    assert!(build.dockerfile.ends_with(".devcontainer/Dockerfile"));
    assert_eq!(build.tag, format!("{}:latest", plan.container));
    assert_eq!(
        plan.post_create,
        [vec!["make".to_owned(), "setup".to_owned()]]
    );
    // Apple argv comes from the existing build machinery, arm64-pinned.
    let argv = plan.apple_build_args().unwrap();
    assert_eq!(&argv[..3], ["build", "--platform", "linux/arm64"]);
    assert!(argv.contains(&"-t".to_owned()));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn config_shape_errors_are_clear() {
    let home = temp_home("shape");
    let (_, _, discovered) = fixture(&home);
    for (text, needle) in [
        (
            r#"{"image": "alpine", "build": {"context": "."}}"#,
            "both image and build",
        ),
        (r#"{"name": "x"}"#, "must declare an image or a build"),
        (r#"{"image": 3}"#, "must be a string"),
        (r#"{"image": "-bad"}"#, "invalid"),
        (r#"{"image": "has space"}"#, "invalid"),
        (r#"{"image": "${localEnv:IMAGE}"}"#, "invalid character"),
        (
            r#"{"image": "alpine", "initializeCommand": "make"}"#,
            "initializeCommand",
        ),
        (
            r#"{"image": "alpine", "workspaceMount": "type=bind,source=x,target=/y"}"#,
            "workspaceMount",
        ),
        (
            r#"{"image": "alpine", "build": {"args": {"A": "1"}}}"#,
            "build.args",
        ),
        (
            r#"{"build": {"context": ".", "target": "base"}}"#,
            "build.target",
        ),
        (
            r#"{"build": {"context": ".", "cacheFrom": ["x"]}}"#,
            "build.cacheFrom",
        ),
        (
            r#"{"image": "alpine", "overrideCommand": "yes"}"#,
            "boolean",
        ),
        ("not json", "parse"),
        ("[1, 2]", "object"),
        (
            r#"{"image": "alpine", "workspaceFolder": "relative"}"#,
            "workspaceFolder",
        ),
        (
            r#"{"image": "alpine", "workspaceFolder": "/proc/self"}"#,
            "workspaceFolder",
        ),
        (
            r#"{"image": "alpine", "workspaceFolder": "/a/../b"}"#,
            "workspaceFolder",
        ),
        (
            r#"{"image": "alpine", "workspaceFolder": "${containerWorkspaceFolder}/x"}"#,
            "containerWorkspaceFolder",
        ),
        (
            r#"{"image": "alpine", "workspaceFolder": "${localEnv:HOME}/x"}"#,
            "unsupported",
        ),
        (
            r#"{"image": "alpine", "mounts": "${localWorkspaceFolder}:/x"}"#,
            "mounts",
        ),
        (
            r#"{"image": "alpine", "containerEnv": {"1BAD": "x"}}"#,
            "environment name",
        ),
        (
            r#"{"image": "alpine", "containerEnv": {"OK": {"nested": 1}}}"#,
            "must be a string, number or boolean",
        ),
        (
            r#"{"image": "alpine", "remoteUser": "-root"}"#,
            "remoteUser",
        ),
    ] {
        let error = parse_config_text(text, &discovered).unwrap_err();
        assert!(
            format!("{error:#}").contains(needle),
            "{text}: expected {needle:?} in {error:#}"
        );
    }
    // An oversized config is refused before parsing.
    let big = format!("{{\"image\": \"{}\"}}", "a".repeat(MAX_CONFIG_BYTES));
    assert!(parse_config_text(&big, &discovered).is_err());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn container_paths_reject_unsafe_targets() {
    for good in ["/workspaces/app", "/home/vscode/project", "/a b/c-d_e"] {
        assert!(
            validate_container_path(good, "workspaceFolder").is_ok(),
            "{good}"
        );
    }
    for bad in [
        "",
        "relative",
        "/",
        "/proc",
        "/proc/self",
        "/sys/kernel",
        "/dev/null",
        "/mnt/kiln",
        "/mnt/kiln-rw/x",
        "/a//b",
        "/a/./b",
        "/a/../b",
        "/a/",
        "/a,b",
        "/a:b",
    ] {
        assert!(
            validate_container_path(bad, "workspaceFolder").is_err(),
            "{bad}"
        );
    }
}

#[test]
fn variable_substitution_is_allowlisted() {
    let workspace = Path::new("/Users/me/proj");
    assert_eq!(
        substitute("${localWorkspaceFolder}/x", workspace, None, "mounts").unwrap(),
        "/Users/me/proj/x"
    );
    assert_eq!(
        substitute("${localWorkspaceFolderBasename}", workspace, None, "mounts").unwrap(),
        "proj"
    );
    assert_eq!(
        substitute(
            "${containerWorkspaceFolder}/sub",
            workspace,
            Some("/workspaces/proj"),
            "mounts"
        )
        .unwrap(),
        "/workspaces/proj/sub"
    );
    for bad in [
        "${localEnv:HOME}",
        "${evil}",
        "${localWorkspaceFolder",
        "${}",
    ] {
        assert!(
            substitute(bad, workspace, Some("/w"), "mounts").is_err(),
            "{bad}"
        );
    }
    assert!(substitute(
        "${containerWorkspaceFolder}",
        workspace,
        None,
        "workspaceFolder"
    )
    .is_err());
}

#[test]
fn mount_forms_are_validated() {
    let home = temp_home("mounts");
    let (_, project, discovered) = fixture(&home);
    fs::create_dir_all(project.join("extra")).unwrap();
    let plan = plan_for(
        r#"{"image": "alpine", "mounts": [
                "cache:/cache:ro",
                "./extra:/extra",
                "type=volume,source=data,target=/data,readonly",
                "${localWorkspaceFolder}:/workspaces/proj"
            ]}"#,
        Provider::Apple,
        &home,
        &discovered,
    )
    .unwrap();
    // Workspace mount + 3 (the explicit workspace mount deduplicates).
    assert_eq!(plan.mounts.len(), 4);
    assert_eq!(plan.mounts[0].target, "/workspaces/proj");
    assert!(matches!(&plan.mounts[0].source, MountSource::Host(_)));
    assert_eq!(
        plan.mounts[1].source,
        MountSource::Volume("cache".to_owned())
    );
    assert!(plan.mounts[1].read_only);
    match &plan.mounts[2].source {
        MountSource::Host(host) => {
            assert!(host.ends_with("extra"), "{}", host.display());
        }
        other => panic!("expected a resolved host path, got {other:?}"),
    }
    assert_eq!(
        plan.mounts[3].source,
        MountSource::Volume("data".to_owned())
    );
    assert!(plan.mounts[3].read_only);

    for (mounts, needle) in [
        (r#"["cache:/cache:z"]"#, "mount option"),
        (r#"["type=tmpfs,target=/tmp"]"#, "mount type"),
        (r#"["~/secret:/secret"]"#, "'~'"),
        (r#"["onlysource"]"#, "Mounts must use"),
        (r#"["a:/a", "b:/a/b"]"#, "overlap"),
        (r#"["a:relative"]"#, "mount target"),
        (r#"["${localEnv:HOME}:/x"]"#, "unsupported"),
    ] {
        let text = format!(r#"{{"image": "alpine", "mounts": {mounts}}}"#);
        let error = plan_for(&text, Provider::Apple, &home, &discovered).unwrap_err();
        assert!(
            format!("{error:#}").contains(needle),
            "{mounts}: expected {needle:?} in {error:#}"
        );
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn forward_ports_accept_loopback_forms_only() {
    let value = serde_json::json!([3000, "5173", "18080:80", "127.0.0.1:15432:5432"]);
    assert_eq!(
        parse_forward_ports(&value).unwrap(),
        [(3000, 3000), (5173, 5173), (18080, 80), (15432, 5432)]
    );
    for bad in [
        serde_json::json!(["0.0.0.0:8080:80"]),
        serde_json::json!([0]),
        serde_json::json!(["99999"]),
        serde_json::json!(["8080:80:extra:more"]),
        serde_json::json!([8080, "8080:81"]),
        serde_json::json!([8080.5]),
        serde_json::json!([{"port": 8080}]),
        serde_json::json!("8080"),
    ] {
        assert!(parse_forward_ports(&bad).is_err(), "{bad}");
    }
}

#[test]
fn docker_plans_enforce_the_forward_ledger_port_policy() {
    let home = temp_home("docker-ports");
    let (_, _, discovered) = fixture(&home);
    let text = r#"{"image": "alpine", "forwardPorts": [80]}"#;
    assert!(plan_for(text, Provider::Docker, &home, &discovered).is_err());
    // Apple publishing has no such floor (loopback -p only).
    assert!(plan_for(text, Provider::Apple, &home, &discovered).is_ok());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn run_args_are_allowlisted_and_normalized() {
    let raw: Vec<String> = [
        "--init",
        "--env=EXTRA=1",
        "-e",
        "PLAIN=2",
        "--label",
        "team=app",
        "-lowner=me",
        "--user",
        "node",
        "-w",
        "/workspaces/app",
        "--dns",
        "1.1.1.1",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(
        validate_run_args(&raw).unwrap(),
        [
            "--init",
            "--env",
            "EXTRA=1",
            "--env",
            "PLAIN=2",
            "--label",
            "team=app",
            "--label",
            "owner=me",
            "--user",
            "node",
            "--workdir",
            "/workspaces/app",
            "--dns",
            "1.1.1.1",
        ]
    );

    for bad in [
        vec!["--privileged"],
        vec!["--privileged=true"],
        vec!["-v", "/:/host"],
        vec!["--volume=/:/host"],
        vec!["-p", "8080:80"],
        vec!["--network", "host"],
        vec!["--network=host"],
        vec!["--cap-add", "SYS_ADMIN"],
        vec!["--device", "/dev/fuse"],
        vec!["--entrypoint", "sh"],
        vec!["--name", "evil"],
        vec!["--env", "HOST_ONLY"],
        vec!["--env", "1BAD=1"],
        vec!["--label", "com.kiln.devcontainer=true"],
        vec!["--label", "noequals"],
        vec!["--workdir", "relative"],
        vec!["--user", "-root"],
        vec!["--dns", "not-an-ip"],
        vec!["--unknown-flag"],
        vec!["sleep"],
        vec!["--env"],
        vec!["--env", "A=one\ntwo"],
    ] {
        let raw: Vec<String> = bad.iter().map(|s| s.to_string()).collect();
        assert!(validate_run_args(&raw).is_err(), "accepted {bad:?}");
    }
}

#[test]
fn lifecycle_forms_normalize_to_argv() {
    let shell =
        parse_lifecycle(&serde_json::json!("echo hi && make"), "postCreateCommand").unwrap();
    assert_eq!(
        shell,
        [vec![
            "sh".to_owned(),
            "-lc".to_owned(),
            "echo hi && make".to_owned()
        ]]
    );
    let argv =
        parse_lifecycle(&serde_json::json!(["npm", "install"]), "postCreateCommand").unwrap();
    assert_eq!(argv, [vec!["npm".to_owned(), "install".to_owned()]]);
    let sequence = parse_lifecycle(
        &serde_json::json!([["make", "setup"], ["echo", "a b"]]),
        "postCreateCommand",
    )
    .unwrap();
    assert_eq!(sequence.len(), 2);
    assert_eq!(sequence[1], ["echo".to_owned(), "a b".to_owned()]);
    assert!(parse_lifecycle(&serde_json::json!([]), "postCreateCommand")
        .unwrap()
        .is_empty());

    for bad in [
        serde_json::json!(""),
        serde_json::json!("   "),
        serde_json::json!([[]]),
        serde_json::json!(["make", ["nested"]]),
        serde_json::json!([1, 2]),
        serde_json::json!([["ok"], [3]]),
        serde_json::json!(true),
    ] {
        assert!(
            parse_lifecycle(&bad, "postCreateCommand").is_err(),
            "accepted {bad}"
        );
    }
}

#[test]
fn container_names_are_slugified_and_unique_per_workspace() {
    let one = Path::new("/Users/me/My App!");
    let two = Path::new("/Users/me/other/my-app");
    let a = container_name_for(Some("My App! v2"), one);
    let b = container_name_for(Some("My App! v2"), one);
    let c = container_name_for(Some("My App! v2"), two);
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert!(a.starts_with("kiln-dev-my-app-v2-"), "{a}");
    assert!(a.len() <= 63, "{a}");
    let unnamed = container_name_for(None, one);
    assert!(unnamed.starts_with("kiln-dev-my-app-"), "{unnamed}");
    let fallback = container_name_for(Some("!!!"), Path::new("/tmp/@@@"));
    assert!(fallback.starts_with("kiln-dev-project-"), "{fallback}");
}

#[test]
fn apple_run_argv_publishes_loopback_and_mounts_the_workspace() {
    let home = temp_home("apple-argv");
    let (_, project, discovered) = fixture(&home);
    fs::create_dir_all(project.join("extra")).unwrap();
    let plan = plan_for(IMAGE_FIXTURE, Provider::Apple, &home, &discovered).unwrap();
    let argv = plan.apple_run_args();
    let text = argv.join(" ");
    assert!(text.contains("-p 127.0.0.1:18080:8080"), "{text}");
    assert!(text.contains("-p 127.0.0.1:3000:3000"), "{text}");
    assert!(!text.contains("0.0.0.0"), "{text}");
    assert!(text.contains("-w /workspaces/app"), "{text}");
    assert!(text.contains("--user node"), "{text}");
    assert!(text.contains("com.kiln.devcontainer=true"), "{text}");
    assert!(text.contains("type=volume,source=cache-data"), "{text}");
    // The workspace bind is read-write; the staged extra mount is ro.
    let workspace = fs::canonicalize(&project).unwrap();
    assert!(
        text.contains(&format!(
            "type=bind,source={},target=/workspaces/app",
            workspace.display()
        )),
        "{text}"
    );
    assert!(text.contains(",target=/extra,readonly"), "{text}");
    assert!(text.contains("--env EDITOR=vim"), "{text}");
    assert!(text.contains("--label team=app"), "{text}");
    // A featured image is built locally from the base, so the run tail
    // is the generated features tag, then the keep-alive command.
    assert_eq!(
        &argv[argv.len() - 3..],
        [plan.features_tag().as_str(), "sleep", "infinity"]
    );
    assert_ne!(plan.features_tag(), "mcr.example.com/dev/node:20");
    // postCreate runs through exec with the container id as one element.
    assert_eq!(
        plan.exec_args(&plan.post_create[0]),
        [
            "exec",
            plan.container.as_str(),
            "sh",
            "-lc",
            "npm install && npm run build"
        ]
    );
    assert_eq!(plan.provider.name(), "apple");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn override_command_false_keeps_the_image_command() {
    let home = temp_home("override");
    let (_, _, discovered) = fixture(&home);
    let text = r#"{"image": "alpine", "overrideCommand": false}"#;
    let plan = plan_for(text, Provider::Apple, &home, &discovered).unwrap();
    let argv = plan.apple_run_args();
    assert_eq!(argv.last().unwrap(), "alpine");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn docker_run_argv_rewrites_binds_through_the_share_machinery() {
    let home = temp_home("docker-argv");
    let (_, project, discovered) = fixture(&home);
    fs::create_dir_all(project.join("extra")).unwrap();
    let plan = plan_for(IMAGE_FIXTURE, Provider::Docker, &home, &discovered).unwrap();
    // Only the mount argv goes through the rewrite, exactly like a
    // `run-published` launch.
    let (rewritten, mounts) = share::rewrite_args(&plan.docker_mount_args(), &home).unwrap();
    assert!(mounts.read_only, "{mounts:?}");
    let argv = plan.docker_run_args(&rewritten);
    let text = argv.join(" ");
    // Guest-side publication; the Mac loopback listener is the ledger.
    assert!(text.contains("-p 8080:8080"), "{text}");
    assert!(text.contains("-p 3000:3000"), "{text}");
    assert!(text.contains("host.docker.internal:host-gateway"), "{text}");
    assert!(text.contains("/mnt/kiln/"), "{text}");
    assert!(!text.contains("/workspaces/app:/workspaces/app"), "{text}");
    assert_eq!(plan.provider.name(), "docker");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn config_action_is_pure_and_names_the_provider() {
    let (home, project, _) = project_with_config("config-action", IMAGE_FIXTURE);
    let path = project.to_str().unwrap();
    for (rest, expected) in [
        (vec![path.to_owned()], "apple"),
        (vec![path.to_owned(), "docker".to_owned()], "docker"),
    ] {
        let reply = run("config", &rest).unwrap();
        assert_eq!(reply["items"][0]["provider"], expected);
        assert_eq!(reply["items"][0]["containerPort"], Value::Null);
        assert_eq!(reply["items"][0]["ports"][1]["hostPort"], 18080);
        assert_eq!(reply["items"][0]["postCreateCommands"], 1);
        assert_eq!(
            reply["items"][0]["features"][0]["id"],
            "ghcr.io/devcontainers/features/node:1"
        );
        assert_eq!(reply["items"][0]["features"][0]["local"], false);
        assert_eq!(reply["items"][0]["built"], true);
        let output = reply["output"].as_str().unwrap();
        assert!(
            output.contains(&format!("provider: {expected}")),
            "{output}"
        );
    }
    // The explicit-provider spelling honors the selected provider.
    let reply = run_for(true, "devcontainer-config", &[path.to_owned()]).unwrap();
    assert_eq!(reply["items"][0]["provider"], "docker");
    let reply = run_for(false, "config", &[path.to_owned()]).unwrap();
    assert_eq!(reply["items"][0]["provider"], "apple");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn dispatch_validates_before_any_runtime_call() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(run("bogus", &args(&["/tmp"])).is_err());
    assert!(run("up", &args(&[])).is_err());
    assert!(run("up", &args(&["/tmp", "podman"])).is_err());
    assert!(run("up", &args(&["relative/path"])).is_err());
    assert!(run("up", &args(&["/definitely/missing/proj"])).is_err());
    assert!(run("config", &args(&["/definitely/missing/proj", "docker"])).is_err());
    assert!(run_for(false, "devcontainer-up", &args(&[])).is_err());
    assert!(run_for(false, "devcontainer-up", &args(&["/tmp", "extra"])).is_err());
    assert!(run_for(true, "bogus", &args(&["/tmp"])).is_err());
    assert!(run("down", &args(&[])).is_err());
    assert!(run("down", &args(&["/tmp", "podman"])).is_err());
    assert!(run("down", &args(&["/definitely/missing/proj"])).is_err());
    assert!(run_for(false, "devcontainer-down", &args(&[])).is_err());
    assert!(run_for(true, "devcontainer-down", &args(&["/tmp", "docker"])).is_err());
}

#[test]
fn forward_ledger_helpers_roll_back_without_a_vm() {
    // Registration needs QMP, so only the pure ledger rollback shape is
    // exercised here: parsing an empty plan rollout is a no-op.
    let home = temp_home("ledger");
    let root = home.join(".kiln");
    fs::create_dir_all(&root).unwrap();
    let (_, _, discovered) = fixture(&home);
    let plan = plan_for(
        r#"{"image": "alpine"}"#,
        Provider::Docker,
        &home,
        &discovered,
    )
    .unwrap();
    register_docker_ports(&plan, &root).unwrap();
    rollback_docker_ports(&plan, &root);
    record_docker_container_id(&plan, &root, "abc123\n").unwrap();
    assert!(forward::load(&root).is_empty());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn feature_forms_parse_and_disable() {
    let workspace = Path::new("/tmp/proj");
    let config_dir = Path::new("/tmp/proj/.devcontainer");
    let value = serde_json::json!({
        "ghcr.io/devcontainers/features/node:1": {"version": "20", "extra": true},
        "ghcr.io/devcontainers/features/git:1": true,
        "ghcr.io/devcontainers/features/none:1": false,
        "./local-feat": "latest",
        "${localWorkspaceFolder}/abs-feat": {},
    });
    let features = parse_features(Some(&value), workspace, config_dir).unwrap();
    // `false` drops the entry; the string form means `version`.
    assert_eq!(features.len(), 4);
    let node = features
        .iter()
        .find(|f| f.id.label().contains("node"))
        .unwrap();
    assert!(matches!(node.id, FeatureId::Oci(_)));
    assert_eq!(
        node.options,
        [
            ("extra".to_owned(), "true".to_owned()),
            ("version".to_owned(), "20".to_owned()),
        ]
    );
    let local = features
        .iter()
        .find(|f| f.id.label().ends_with("local-feat"))
        .unwrap();
    assert_eq!(local.id.label(), "/tmp/proj/.devcontainer/./local-feat");
    assert_eq!(local.options, [("version".to_owned(), "latest".to_owned())]);

    for bad in [
        serde_json::json!(["ghcr.io/devcontainers/features/node:1"]),
        serde_json::json!({"bareword": {}}),
        serde_json::json!({"ghcr.io/devcontainers/features/node:1": {"v": {"nested": 1}}}),
        serde_json::json!({"ghcr.io/devcontainers/features/node:1": 3}),
        serde_json::json!({"has space/x": {}}),
        serde_json::json!({"-leading/x": {}}),
    ] {
        assert!(
            parse_features(Some(&bad), workspace, config_dir).is_err(),
            "{bad}"
        );
    }
    assert!(parse_features(None, workspace, config_dir)
        .unwrap()
        .is_empty());
    assert!(parse_features(Some(&Value::Null), workspace, config_dir)
        .unwrap()
        .is_empty());
}

#[test]
fn local_feature_resolution_requires_install_sh() {
    let home = temp_home("local-feature");
    let (home, project, discovered) = fixture(&home);
    fs::create_dir_all(project.join(".devcontainer/myfeat")).unwrap();
    fs::write(
        project.join(".devcontainer/myfeat/install.sh"),
        "#!/bin/sh\n",
    )
    .unwrap();
    let text = r#"{"image": "alpine", "features": {"./myfeat": {}}}"#;
    let plan = plan_for(text, Provider::Apple, &home, &discovered).unwrap();
    assert_eq!(plan.features.len(), 1);
    assert!(matches!(&plan.features[0].id, FeatureId::Local(p) if p.ends_with("myfeat")));
    // Missing folder and missing install.sh are plan errors, not skips.
    let missing = r#"{"image": "alpine", "features": {"./nope": {}}}"#;
    assert!(plan_for(missing, Provider::Apple, &home, &discovered).is_err());
    fs::create_dir_all(project.join(".devcontainer/emptyfeat")).unwrap();
    let empty = r#"{"image": "alpine", "features": {"./emptyfeat": {}}}"#;
    let error = plan_for(empty, Provider::Apple, &home, &discovered).unwrap_err();
    assert!(format!("{error:#}").contains("install.sh"), "{error:#}");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn features_dockerfile_layers_install_scripts_on_the_base() {
    let home = temp_home("features-dockerfile");
    let (_, _, discovered) = fixture(&home);
    let text = r#"{"image": "alpine:3.22", "remoteUser": "dev user", "features": {
        "ghcr.io/devcontainers/features/node:1": {"version": "20 lts", "cmd": "echo 'x'"},
        "./mine": true
    }}"#;
    // `./mine` is local and would need a real folder at plan time, so
    // exercise the two-feature Dockerfile via the remote fixture plan
    // plus a metadata env entry instead.
    let remote_only = r#"{"image": "alpine:3.22", "remoteUser": "vscode", "features": {
        "ghcr.io/devcontainers/features/node:1": {"version": "20 lts", "cmd": "echo 'x'"}
    }}"#;
    let plan = plan_for(remote_only, Provider::Apple, &home, &discovered).unwrap();
    let _ = text;
    let dockerfile = plan.features_dockerfile(
        "alpine:3.22",
        &[
            ("PATH".to_owned(), "/opt/node/bin:${PATH}".to_owned()),
            ("NVM_DIR".to_owned(), "/usr/local/share/nvm".to_owned()),
        ],
    );
    assert!(
        dockerfile.starts_with("# Generated by Kiln"),
        "{dockerfile}"
    );
    assert!(
        dockerfile.contains("FROM alpine:3.22\nUSER root\n"),
        "{dockerfile}"
    );
    assert!(
        dockerfile.contains("COPY features/0 /tmp/kiln-devcontainer-features/0\n"),
        "{dockerfile}"
    );
    // Option values are shell-quoted as single words, names upper-cased.
    assert!(dockerfile.contains("VERSION='20 lts'"), "{dockerfile}");
    assert_eq!(
        dockerfile.contains("CMD='echo '\"'\"'x'\"'\"''"),
        true,
        "{dockerfile}"
    );
    assert!(dockerfile.contains("_REMOTE_USER='vscode'"), "{dockerfile}");
    assert!(
        dockerfile.contains("_CONTAINER_USER='vscode'"),
        "{dockerfile}"
    );
    assert!(
        dockerfile.contains("./install.sh && rm -rf /tmp/kiln-devcontainer-features/0"),
        "{dockerfile}"
    );
    assert!(
        dockerfile.contains("ENV PATH=\"/opt/node/bin:${PATH}\"\n"),
        "{dockerfile}"
    );
    assert!(
        dockerfile.contains("ENV NVM_DIR=\"/usr/local/share/nvm\"\n"),
        "{dockerfile}"
    );
    // The featured tag replaces the pulled base reference.
    assert_eq!(plan.image_ref(), plan.features_tag());
    assert_ne!(plan.image_ref(), "alpine:3.22");
    assert!(plan.reply(&[])["items"][0]["built"].as_bool().unwrap());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn oci_feature_refs_split_registry_repo_and_tag() {
    assert_eq!(
        parse_oci_ref("ghcr.io/devcontainers/features/node:1").unwrap(),
        (
            "ghcr.io".to_owned(),
            "devcontainers/features/node".to_owned(),
            "1".to_owned()
        )
    );
    assert_eq!(
        parse_oci_ref("node").unwrap(),
        (
            "registry-1.docker.io".to_owned(),
            "library/node".to_owned(),
            "latest".to_owned()
        )
    );
    assert_eq!(
        parse_oci_ref("owner/repo").unwrap(),
        (
            "registry-1.docker.io".to_owned(),
            "owner/repo".to_owned(),
            "latest".to_owned()
        )
    );
    assert_eq!(
        parse_oci_ref("localhost:5000/x/y:2").unwrap(),
        (
            "localhost:5000".to_owned(),
            "x/y".to_owned(),
            "2".to_owned()
        )
    );
    let digest = format!("ghcr.io/a/b@sha256:{}", "a".repeat(64));
    let (_, repo, token) = parse_oci_ref(&digest).unwrap();
    assert_eq!(repo, "a/b");
    assert!(token.starts_with("sha256:aaa"));
    assert!(parse_oci_ref("ghcr.io/a/b@sha256:not-hex").is_err());
    assert!(parse_oci_ref("ghcr.io/").is_err());
}

#[test]
fn feature_metadata_container_env_is_extracted() {
    let metadata = serde_json::json!({
        "id": "node",
        "containerEnv": {"PATH": "/opt/bin:${PATH}", "COUNT": 2, "ON": true}
    })
    .to_string();
    let manifest = serde_json::json!({
        "annotations": {"dev.containers.metadata": metadata}
    });
    assert_eq!(
        feature_metadata_env(&manifest).unwrap(),
        [
            ("COUNT".to_owned(), "2".to_owned()),
            ("ON".to_owned(), "true".to_owned()),
            ("PATH".to_owned(), "/opt/bin:${PATH}".to_owned()),
        ]
    );
    assert!(feature_metadata_env(&serde_json::json!({}))
        .unwrap()
        .is_empty());
    let bad = serde_json::json!({"annotations": {"dev.containers.metadata": "{\"containerEnv\":{\"1BAD\":\"x\"}}"}});
    assert!(feature_metadata_env(&bad).is_err());
}

#[test]
fn down_stop_argv_is_provider_independent() {
    assert_eq!(
        down_stop_args("kiln-dev-app-abc123"),
        ["stop", "kiln-dev-app-abc123"]
    );
}
