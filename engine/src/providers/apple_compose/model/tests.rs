use super::*;
use crate::providers::apple_compose::yaml;

fn parse_text(text: &str) -> Result<ComposeFile> {
    let mut node = yaml::parse(text)?;
    interpolate(&mut node, &BTreeMap::new())?;
    parse(&node)
}

fn service<'a>(file: &'a ComposeFile, name: &str) -> &'a Service {
    file.services
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, service)| service)
        .unwrap()
}

#[test]
fn parses_a_full_service() {
    let file = parse_text(
        "\
services:
  web:
    image: nginx:1.25
    container_name: my-web
    command: [\"sh\", \"-c\", \"echo hi\"]
    entrypoint: /entry.sh
    environment:
      MODE: production
      EMPTY: ''
    ports:
      - 8080:80
      - 127.0.0.1:8443:443
    volumes:
      - ./site:/site:ro
      - data:/data
    networks: [front]
    depends_on: [db]
    working_dir: /app
    user: '1000:1000'
    labels:
      - com.example.role=web
    read_only: true
    init: true
    tmpfs: [/tmp]
    dns: [1.1.1.1]
    stop_grace_period: 10s
    platform: linux/arm64
  db:
    image: postgres
networks:
  front:
    internal: true
volumes:
  data:
",
    )
    .unwrap();
    let web = service(&file, "web");
    assert_eq!(web.image, "nginx:1.25");
    assert_eq!(web.container_name.as_deref(), Some("my-web"));
    assert_eq!(web.command, ["sh", "-c", "echo hi"]);
    assert_eq!(web.entrypoint.as_deref(), Some("/entry.sh"));
    assert_eq!(
        web.environment,
        [
            ("MODE".to_owned(), "production".to_owned()),
            ("EMPTY".to_owned(), String::new())
        ]
    );
    assert_eq!(
        web.ports[0],
        Port {
            host: 8080,
            container: 80
        }
    );
    assert_eq!(
        web.ports[1],
        Port {
            host: 8443,
            container: 443
        }
    );
    assert!(matches!(
        web.volumes[0],
        VolumeRef::Bind { readonly: true, .. }
    ));
    assert!(matches!(web.volumes[1], VolumeRef::Named { .. }));
    assert_eq!(web.networks, ["front"]);
    assert_eq!(web.depends_on[0].service, "db");
    assert_eq!(web.depends_on[0].condition, Condition::Started);
    assert_eq!(web.stop_grace, Some(10));
    assert!(web.read_only && web.init);
    assert!(file.networks[0].1.internal);
    assert_eq!(file.volumes[0].0, "data");
}

#[test]
fn rejects_unsupported_and_dangerous_keys() {
    for (text, needle) in [
        (
            "services:\n  web:\n    image: alpine\n    privileged: true\n",
            "privileged",
        ),
        (
            "services:\n  web:\n    image: alpine\n    network_mode: host\n",
            "network_mode",
        ),
        (
            "services:\n  web:\n    image: alpine\n    restart: always\n",
            "supervisor",
        ),
        (
            "services:\n  web:\n    image: alpine\n    platform: linux/amd64\n",
            "arm64",
        ),
        (
            "services:\n  web:\n    image: alpine\n    cap_add: [SYS_ADMIN]\n",
            "security boundary",
        ),
        (
            "services:\n  web:\n    image: alpine\nextra: 1\n",
            "Unsupported top-level",
        ),
        (
            "services:\n  web:\n    image: alpine\n    mystery: 1\n",
            "Unsupported service key",
        ),
    ] {
        let error = parse_text(text).unwrap_err();
        assert!(
            format!("{error:#}").contains(needle),
            "{text:?} => {error:#}"
        );
    }
}

#[test]
fn rejects_missing_or_ambiguous_values() {
    for (text, needle) in [
        ("services:\n  web:\n    container_name: x\n", "image or build"),
        ("services: {}\n", "no services"),
        ("services:\n  web:\n    image: alpine\n    environment:\n      KEY:\n", "has no value"),
        ("services:\n  web:\n    image: alpine\n    ports: [80]\n", "HOST:CONTAINER"),
        ("services:\n  web:\n    image: alpine\n    ports: [\"0.0.0.0:80:80\"]\n", "127.0.0.1"),
        ("services:\n  web:\n    image: alpine\n    ports: [\"80:80/udp\"]\n", "TCP"),
        ("services:\n  web:\n    image: alpine\n    volumes: [\":/data\"]\n", "Anonymous"),
        ("services:\n  web:\n    image: alpine\n    depends_on:\n      db:\n        condition: service_completed_successfully\n", "only service_started and service_healthy"),
        ("services:\n  web:\n    image: alpine\n    depends_on:\n      db:\n        condition: service_started\n        restart: true\n", "restart"),
        ("services:\n  web:\n    image: alpine\n    depends_on:\n      db:\n        condition: service_started\n        required: false\n", "required"),
    ] {
        let error = parse_text(text).unwrap_err();
        assert!(
            format!("{error:#}").contains(needle),
            "{text:?} => {error:#}"
        );
    }
}

#[test]
fn interpolation_is_explicit() {
    let mut env = BTreeMap::new();
    env.insert("TAG".to_owned(), "1.25".to_owned());
    env.insert("EMPTY".to_owned(), String::new());
    let mut node = yaml::parse(
        "image: nginx:${TAG}\ndefault: ${MISSING:-latest}\nempty: ${EMPTY:-fallback}\nmoney: $$5\n",
    )
    .unwrap();
    interpolate(&mut node, &env).unwrap();
    let Node::Map(entries) = node else { panic!() };
    assert_eq!(entries[0].1, Node::Scalar("nginx:1.25".into()));
    assert_eq!(entries[1].1, Node::Scalar("latest".into()));
    assert_eq!(entries[2].1, Node::Scalar("fallback".into()));
    assert_eq!(entries[3].1, Node::Scalar("$5".into()));

    for (text, needle) in [
        ("a: ${UNSET}\n", "not set"),
        ("a: $UNSET\n", "Unsupported interpolation"),
        ("a: ${X:?boom}\n", "not supported"),
        ("a: ${X-default}\n", "Unsupported interpolation"),
    ] {
        let mut node = yaml::parse(text).unwrap();
        let error = interpolate(&mut node, &env).unwrap_err();
        assert!(format!("{error:#}").contains(needle), "{text} => {error:#}");
    }
}

#[test]
fn command_strings_split_without_a_shell() {
    assert_eq!(
        split_command("sh -c 'echo $HOME' \"a b\" c\\ d").unwrap(),
        ["sh", "-c", "echo $HOME", "a b", "c d"]
    );
    assert!(split_command("'unterminated").is_err());
    assert!(split_command("\"unterminated").is_err());
    assert!(split_command("trailing\\").is_err());
}

#[test]
fn names_keep_paths_and_argv_safe() {
    for good in ["web", "db-1", "my_service", "a.b"] {
        assert!(validate_key(good, "service").is_ok(), "{good}");
    }
    for bad in ["", ".", "..", "-web", "a/b", "a b", "a:b", &"x".repeat(64)] {
        assert!(validate_key(bad, "service").is_err(), "{bad:?}");
    }
}

#[test]
fn duration_units() {
    let parse = |text: &str| duration(&Node::Scalar(text.into()), "t");
    assert_eq!(parse("30").unwrap(), 30);
    assert_eq!(parse("1m30s").unwrap(), 90);
    assert_eq!(parse("2m").unwrap(), 120);
    for bad in ["301", "6m", "10x", "1m30", ""] {
        assert!(parse(bad).is_err(), "{bad:?}");
    }
}

fn check(text: &str) -> Healthcheck {
    let file = parse_text(&format!(
        "services:\n  db:\n    image: alpine\n    healthcheck:\n{text}"
    ))
    .unwrap();
    service(&file, "db").healthcheck.clone().unwrap()
}

#[test]
fn parses_healthcheck_forms_and_defaults() {
    let defaults = check("      test: [\"CMD\", \"true\"]\n");
    assert_eq!(
        defaults,
        Healthcheck {
            test: Some(HealthTest::Cmd(vec!["true".into()])),
            interval: 30,
            timeout: 30,
            retries: 3,
            start_period: 0,
        }
    );
    assert_eq!(defaults.budget(), 180);

    assert_eq!(
        check("      test: [\"CMD-SHELL\", \"curl -f http://localhost || exit 1\"]\n").test,
        Some(HealthTest::CmdShell(
            "curl -f http://localhost || exit 1".into()
        ))
    );
    assert_eq!(
        check("      test: curl -f http://localhost\n").test,
        Some(HealthTest::CmdShell("curl -f http://localhost".into()))
    );
    assert_eq!(
        check("      test: [\"CMD\", \"curl\", \"-f\", \"http://localhost\"]\n").test,
        Some(HealthTest::Cmd(vec![
            "curl".into(),
            "-f".into(),
            "http://localhost".into()
        ]))
    );

    let tuned = check(
        "      test: [\"CMD\", \"true\"]\n      interval: 10s\n      timeout: 5s\n      retries: 4\n      start_period: 1m\n",
    );
    assert_eq!((tuned.interval, tuned.timeout, tuned.retries), (10, 5, 4));
    assert_eq!(tuned.start_period, 60);
    assert_eq!(tuned.budget(), 60 + 4 * 15);

    // NONE and disable both yield a check that is present but disabled.
    for text in [
        "      test: [\"NONE\"]\n",
        "      test: [\"CMD\", \"true\"]\n      disable: true\n",
        "      disable: true\n",
    ] {
        let parsed = check(text);
        assert!(!parsed.enabled(), "{text}");
    }
}

#[test]
fn rejects_bad_healthchecks() {
    for (text, needle) in [
        ("      test: []\n", "must not be empty"),
        ("      test: [\"CMD\"]\n", "at least one argument"),
        ("      test: [\"CMD-SHELL\", \"a\", \"b\"]\n", "exactly one"),
        ("      test: [\"NONE\", \"x\"]\n", "only element"),
        ("      test: [\"SHELL\", \"x\"]\n", "first element"),
        ("      test: [\"CMD\", \"true\"]\n      interval: 0\n", "between 1 and 300"),
        ("      test: [\"CMD\", \"true\"]\n      interval: 301\n", "between 1 and 300"),
        ("      test: [\"CMD\", \"true\"]\n      timeout: 0\n", "between 1 and 300"),
        ("      test: [\"CMD\", \"true\"]\n      retries: 0\n", "between 1 and 100"),
        ("      test: [\"CMD\", \"true\"]\n      retries: 101\n", "between 1 and 100"),
        ("      test: [\"CMD\", \"true\"]\n      start_period: 301\n", "at most 300"),
        ("      test: [\"CMD\", \"true\"]\n      start_interval: 1s\n", "start_interval"),
        ("      test: [\"CMD\", \"true\"]\n      mystery: 1\n", "Unsupported healthcheck key"),
        ("      interval: 1s\n", "needs a test or disable"),
        (
            "      test: [\"CMD\", \"true\"]\n      interval: 300\n      timeout: 300\n      retries: 3\n",
            "wait budget",
        ),
        (
            &format!("      test: [\"CMD\", \"{}\"]\n", "x".repeat(4097)),
            "argument is too long",
        ),
    ] {
        let text = format!("services:\n  db:\n    image: alpine\n    healthcheck:\n{text}");
        let error = parse_text(&text).unwrap_err();
        assert!(
            format!("{error:#}").contains(needle),
            "{needle:?} => {error:#}"
        );
    }
}

#[test]
fn parses_dependency_conditions() {
    let file = parse_text(
        "\
services:
  web:
    image: alpine
    depends_on:
      db:
        condition: service_healthy
      cache:
  plain:
    image: alpine
    depends_on: [db]
",
    )
    .unwrap();
    let web = service(&file, "web");
    assert_eq!(
        web.depends_on,
        [
            Dependency {
                service: "db".into(),
                condition: Condition::Healthy
            },
            Dependency {
                service: "cache".into(),
                condition: Condition::Started
            },
        ]
    );
    assert_eq!(
        service(&file, "plain").depends_on[0].condition,
        Condition::Started
    );
}
