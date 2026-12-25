use crate::engine::model::{human_bytes, publish, target};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

/// Build a local image with Apple's runtime. The platform is pinned to
/// arm64 so x86 emulation can never be requested.
pub(crate) fn build_command(
    tag: &str,
    context: &str,
    dockerfile: Option<&str>,
) -> Result<Vec<String>> {
    let tag = target(tag)?;
    let context_path = std::path::Path::new(context);
    ensure!(
        context_path.is_dir(),
        "Choose an existing build context directory"
    );
    let mut cmd = vec![
        "build".to_owned(),
        "--platform".to_owned(),
        "linux/arm64".to_owned(),
        "-t".to_owned(),
        tag.to_owned(),
    ];
    if let Some(file) = dockerfile {
        let file_path = std::path::Path::new(file);
        ensure!(file_path.is_file(), "Choose an existing Dockerfile");
        cmd.push("-f".to_owned());
        cmd.push(file_path.display().to_string());
    }
    cmd.push(context_path.display().to_string());
    Ok(cmd)
}

pub(crate) fn tail(limit: Option<&str>) -> Result<u32> {
    let Some(raw) = limit else {
        return Ok(200);
    };
    let n: u32 = raw.parse().context("Enter a log line count")?;
    ensure!(
        (1..=5000).contains(&n),
        "Log line count must be between 1 and 5000"
    );
    Ok(n)
}

/// Parse an optional stop grace period. Mirrors the runtime flag: whole
/// seconds, 0..=300. Accepts either a bare value or `--time <seconds>`.
pub(crate) fn stop_time<S: AsRef<str>>(args: &[S]) -> Result<Option<u32>> {
    let raw = match args {
        [] => return Ok(None),
        [raw] => raw.as_ref(),
        [flag, raw] if matches!(flag.as_ref(), "--time" | "-t") => raw.as_ref(),
        _ => bail!("Expected a stop timeout in seconds"),
    };
    let seconds: u32 = raw.parse().context("Enter a stop timeout in seconds")?;
    ensure!(
        seconds <= 300,
        "Stop timeout must be between 0 and 300 seconds"
    );
    Ok(Some(seconds))
}

/// Parse the logs tail and the optional timestamps flag. Timestamps are a
/// Docker-only runtime feature; Apple's CLI has no equivalent.
pub(crate) fn log_options<S: AsRef<str>>(args: &[S], docker: bool) -> Result<(u32, bool)> {
    let mut lines = None;
    let mut timestamps = false;
    for value in args {
        match value.as_ref() {
            "--timestamps" | "-t" | "timestamps" => {
                ensure!(!timestamps, "Duplicate logs option");
                timestamps = true;
            }
            other if lines.is_none() => lines = Some(other),
            _ => bail!("Unsupported logs option"),
        }
    }
    ensure!(
        !timestamps || docker,
        "Log timestamps are only available with Docker"
    );
    Ok((tail(lines)?, timestamps))
}

/// Build the logs command for either provider. The container id is required
/// before options are sliced, so a missing id stays a clean error.
pub(crate) fn log_command<S: AsRef<str>>(docker: bool, args: &[S]) -> Result<Vec<String>> {
    let id = target(args.first().context("Missing argument")?.as_ref())?;
    let (lines, timestamps) = log_options(&args[1..], docker)?;
    let mut cmd = vec!["logs".to_owned(), "-n".to_owned(), lines.to_string()];
    if timestamps {
        cmd.push("--timestamps".to_owned());
    }
    cmd.push(id.to_owned());
    Ok(cmd)
}

pub(crate) fn cpu_time(usec: u64) -> String {
    if usec >= 1_000_000 {
        format!("{:.1}s", usec as f64 / 1_000_000.0)
    } else {
        format!("{:.1}ms", usec as f64 / 1000.0)
    }
}

/// Render Apple's JSON stats into one compact line. A reply that is not the
/// JSON shape we understand is an error: sampling the runtime again would
/// cost another full sample without telling us anything new.
pub(crate) fn stats_line(raw: &str) -> Result<String> {
    let data: Vec<Value> = serde_json::from_str(raw).context("Unexpected stats format")?;
    let s = data.first().context("Unexpected stats format")?;
    let n = |key: &str| s.get(key).and_then(Value::as_u64).unwrap_or(0);
    Ok(format!(
        "CPU {} · {} / {} · net rx {} tx {} · {} proc",
        cpu_time(n("cpuUsageUsec")),
        human_bytes(n("memoryUsageBytes")),
        human_bytes(n("memoryLimitBytes")),
        human_bytes(n("networkRxBytes")),
        human_bytes(n("networkTxBytes")),
        n("numProcesses"),
    ))
}

/// Whether a failed stats call failed on the `--format json` flag itself, the
/// only case where retrying with the table format can succeed. A missing
/// container, a timeout or a reply we could not parse must not trigger a
/// second sample.
pub(crate) fn rejects_json_format(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("format")
        && [
            "unknown",
            "unsupported",
            "not supported",
            "unrecognized",
            "invalid",
        ]
        .iter()
        .any(|word| m.contains(word))
}

/// Validate one side of a copy. Values are passed as separate arguments, but
/// reject anything that could be mistaken for a runtime flag, embedded line
/// breaks that would corrupt logs, and relative host paths whose meaning would
/// depend on the engine's hidden working directory.
fn path_value<'a>(label: &str, value: &'a str, host: bool) -> Result<&'a str> {
    ensure!(!value.is_empty(), "Missing {label}");
    ensure!(!value.starts_with('-'), "{label} must not start with '-'");
    ensure!(
        !value.contains(['\n', '\r', '\0']),
        "{label} contains an invalid character"
    );
    if host {
        ensure!(
            std::path::Path::new(value).is_absolute(),
            "{label} must be absolute"
        );
    }
    Ok(value)
}

/// Resolve `container copy` operands. Exactly one side must be written as
/// `container:<path>`; it is replaced with `<id>:<path>` so the caller never
/// has to splice an id into a path itself. Only the Apple runtime offers copy,
/// so this is never used for Docker.
pub(crate) fn copy_paths(
    container: &str,
    source: &str,
    destination: &str,
) -> Result<(String, String)> {
    let id = target(container)?;
    ensure!(!id.contains(':'), "Unexpected container name");
    let from_container = source.starts_with("container:");
    let to_container = destination.starts_with("container:");
    ensure!(
        from_container ^ to_container,
        "Mark exactly one side as container:<path>"
    );
    let resolve = |value: &str, in_container: bool| -> Result<String> {
        if in_container {
            let path = value
                .strip_prefix("container:")
                .context("Mark container paths as container:<path>")?;
            Ok(format!(
                "{id}:{}",
                path_value("container path", path, false)?
            ))
        } else {
            Ok(path_value("host path", value, true)?.to_owned())
        }
    };
    Ok((
        resolve(source, from_container)?,
        resolve(destination, to_container)?,
    ))
}

/// Normalize `container system df --format json` into stable rows. Apple
/// groups usage under images, containers and volumes with the same field
/// names, so the order is fixed here instead of relying on map iteration.
pub(crate) fn disk_rows(raw: &str) -> Result<Vec<Value>> {
    let data: Value = serde_json::from_str(raw).context("Unexpected runtime format")?;
    let object = data.as_object().context("Unexpected runtime format")?;
    let mut rows = Vec::new();
    for (key, label) in [
        ("images", "Images"),
        ("containers", "Containers"),
        ("volumes", "Volumes"),
    ] {
        let Some(value) = object.get(key) else {
            continue;
        };
        let n = |field: &str| value.get(field).and_then(Value::as_u64).unwrap_or(0);
        rows.push(json!({
            "key": key,
            "name": label,
            "total": n("total"),
            "active": n("active"),
            "size": n("sizeInBytes"),
            "reclaimable": n("reclaimable"),
            "sizeText": human_bytes(n("sizeInBytes")),
            "reclaimableText": human_bytes(n("reclaimable")),
        }));
    }
    ensure!(!rows.is_empty(), "Unexpected runtime format");
    Ok(rows)
}

pub(crate) fn disk_summary(items: &[Value]) -> String {
    items
        .iter()
        .map(|row| {
            let name = row["name"].as_str().unwrap_or("");
            let size = row["size"].as_u64().unwrap_or(0);
            let reclaimable = row["reclaimable"].as_u64().unwrap_or(0);
            format!(
                "{name}: {} used · {} reclaimable",
                human_bytes(size),
                human_bytes(reclaimable)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn launch<S: AsRef<str>>(args: &[S]) -> Result<Vec<String>> {
    let [name, image, profile, port, network, volume, folder, command @ ..] = args else {
        bail!("Missing launch settings")
    };
    let (environment, command) = if command.first().is_some_and(|arg| arg.as_ref() == "--env") {
        let separator = command
            .iter()
            .position(|arg| arg.as_ref() == "--")
            .context("Environment options must end with --")?;
        let options = &command[..separator];
        ensure!(
            options.len() % 2 == 0,
            "Each --env option needs a KEY=value argument"
        );
        let mut environment = Vec::with_capacity(options.len() / 2);
        for pair in options.as_chunks::<2>().0 {
            ensure!(pair[0].as_ref() == "--env", "Unsupported launch option");
            let assignment = pair[1].as_ref();
            let (key, value) = assignment
                .split_once('=')
                .context("Environment values must use KEY=value format")?;
            ensure!(
                !key.is_empty()
                    && key.bytes().enumerate().all(|(index, byte)| {
                        byte == b'_'
                            || byte.is_ascii_uppercase()
                            || (index > 0 && byte.is_ascii_digit())
                    }),
                "Environment variable names must use uppercase letters, digits and underscores"
            );
            ensure!(
                !value.contains(['\n', '\r']),
                "Environment values cannot contain line breaks"
            );
            environment.push(assignment.to_owned());
        }
        (environment, &command[separator + 1..])
    } else {
        (Vec::new(), command)
    };
    let mut cmd = vec![
        "run".into(),
        "-d".into(),
        "--name".into(),
        target(name.as_ref())?.into(),
    ];
    let limits = match profile.as_ref() {
        "small" => Some(("1", "256M")),
        "balanced" => Some(("2", "512M")),
        "default" => None,
        _ => bail!("Unknown resource preset"),
    };
    if let Some((cpu, memory)) = limits {
        cmd.extend(["--cpus", cpu, "--memory", memory].map(String::from));
    }
    let port = port.as_ref();
    if !port.is_empty() {
        cmd.extend(["-p".into(), publish(port)?]);
    }
    let network = network.as_ref();
    if !network.is_empty() {
        ensure!(!network.contains(','), "Enter a single network name");
        cmd.extend(["--network".into(), target(network)?.into()]);
    }
    let volume = volume.as_ref();
    if !volume.is_empty() {
        let (source, target_path) = volume
            .split_once(':')
            .map_or((volume, "/data"), |(source, target)| (source, target));
        ensure!(!source.contains([',', '/', ':']), "Enter a named volume");
        let source = target(source)?;
        ensure!(
            target_path.starts_with('/') && !target_path.contains([',', '\n', '\r', ':']),
            "Enter an absolute volume mount path"
        );
        cmd.extend([
            "--mount".into(),
            format!("type=volume,source={source},target={target_path}"),
        ]);
    }
    let folder = folder.as_ref();
    if !folder.is_empty() {
        let path = std::path::Path::new(folder);
        ensure!(
            path.is_absolute() && path.is_dir() && !folder.contains([',', '\n', '\r']),
            "Choose a local folder without commas or line breaks"
        );
        cmd.extend([
            "--mount".into(),
            format!("type=bind,source={folder},target=/workspace,readonly"),
        ]);
    }
    for value in &environment {
        cmd.extend(["--env".into(), value.to_owned()]);
    }
    cmd.push(target(image.as_ref())?.into());
    cmd.extend(command.iter().map(|s| s.as_ref().to_owned()));
    Ok(cmd)
}

#[cfg(test)]
mod tests {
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
    use super::*;

    #[test]
    fn presets() {
        let mut args = [
            "demo", "alpine", "small", "8000:80", "dev", "files", "/tmp", "sleep", "30",
        ];
        assert_eq!(
            launch(&args).unwrap(),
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
                "type=bind,source=/tmp,target=/workspace,readonly",
                "alpine",
                "sleep",
                "30"
            ]
        );
        args[4] = "dev,mtu=123";
        assert!(launch(&args).is_err());
        assert_eq!(
            launch(&["web", "nginx", "default", "", "", "", ""]).unwrap(),
            ["run", "-d", "--name", "web", "nginx"]
        );
        assert!(launch(&["web", "--privileged", "balanced", "", "", "", ""]).is_err());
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
        let command = launch(&args).unwrap();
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
        assert!(launch(&bad_environment).is_err());

        let mut bad_mount = base.to_vec();
        bad_mount[5] = "kiln-data:relative";
        assert!(launch(&bad_mount).is_err());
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
}
