use crate::engine::model::target;
use crate::engine::output::checked;
use crate::providers::command;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::path::Path;

/// True only when Apple's runtime reports that its services are running.
pub(crate) fn runtime_running(status: &str) -> bool {
    status.contains("running") && !status.contains("not running")
}

pub(crate) fn dashboard_stats(docker: bool, raw: &str) -> Result<Value> {
    let (cpu, memory, network_rx, network_tx, processes) = if docker {
        let value: Value = serde_json::from_str(raw).context("Unexpected stats format")?;
        let value = value
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(&value);
        let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("");
        let split = |key: &str| {
            let text = text(key);
            let (first, second) = text.split_once('/')?;
            Some((first.trim(), second.trim()))
        };
        let memory = split("MemUsage").map(|(used, limit)| format!("{used} / {limit}"));
        let (network_rx, network_tx) = split("NetIO").map_or((None, None), |(rx, tx)| {
            (Some(rx.to_owned()), Some(tx.to_owned()))
        });
        (
            nonempty(text("CPUPerc")),
            memory,
            network_rx,
            network_tx,
            nonempty(text("PIDs")),
        )
    } else {
        let data: Vec<Value> = serde_json::from_str(raw).context("Unexpected stats format")?;
        let stats = data.first().context("Unexpected stats format")?;
        let number = |key: &str| stats.get(key).and_then(Value::as_u64).unwrap_or(0);
        (
            Some(crate::providers::apple::cpu_time(number("cpuUsageUsec"))),
            Some(format!(
                "{} / {}",
                crate::engine::model::human_bytes(number("memoryUsageBytes")),
                crate::engine::model::human_bytes(number("memoryLimitBytes"))
            )),
            Some(crate::engine::model::human_bytes(number("networkRxBytes"))),
            Some(crate::engine::model::human_bytes(number("networkTxBytes"))),
            Some(number("numProcesses").to_string()),
        )
    };

    Ok(json!({
        "cpu": cpu,
        "memory": memory,
        "networkRx": network_rx,
        "networkTx": network_tx,
        "processes": processes,
        "health": Value::Null,
        "restartCount": Value::Null,
    }))
}

pub(crate) fn dashboard_runtime_details(raw: &str) -> Result<Value> {
    let value: Value = serde_json::from_str(raw).context("Unexpected inspect format")?;
    let container = value
        .as_array()
        .and_then(|items| items.first())
        .unwrap_or(&value);
    ensure!(container.is_object(), "Unexpected inspect format");
    let state = container.get("State").or_else(|| container.get("state"));
    let health = state
        .and_then(|state| state.get("Health").or_else(|| state.get("health")))
        .and_then(|health| health.get("Status").or_else(|| health.get("status")))
        .and_then(Value::as_str);
    let restart_count = container
        .get("RestartCount")
        .or_else(|| container.get("restartCount"))
        .and_then(Value::as_u64);
    Ok(json!({
        "health": health,
        "restartCount": restart_count,
    }))
}

pub(crate) fn nonempty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

pub(crate) fn network_create_args(
    docker: bool,
    name: &str,
    options: &[String],
) -> Result<Vec<String>> {
    let (ipv6, subnet) = match options {
        [] => (false, None),
        [flag] if flag == "--ipv6" => (true, None),
        [flag, subnet] if flag == "--ipv6" => (true, Some(subnet.as_str())),
        _ => bail!("Expected a network name and optional --ipv6 [subnet]"),
    };
    if let Some(subnet) = subnet {
        let (address, prefix) = subnet
            .split_once('/')
            .context("IPv6 subnet must use CIDR notation, for example fd00:1234::/64")?;
        address
            .parse::<std::net::Ipv6Addr>()
            .context("IPv6 subnet must contain an IPv6 address")?;
        let prefix = prefix
            .parse::<u8>()
            .context("IPv6 subnet prefix must be between 1 and 128")?;
        ensure!(
            (1..=128).contains(&prefix),
            "IPv6 subnet prefix must be between 1 and 128"
        );
    }

    let mut args = Vec::with_capacity(4);
    if docker {
        if ipv6 {
            args.push("--ipv6".to_owned());
            if let Some(subnet) = subnet {
                args.extend(["--subnet".to_owned(), subnet.to_owned()]);
            }
        }
    } else if ipv6 {
        let subnet = subnet.context("Apple Container requires an IPv6 subnet")?;
        args.extend(["--subnet-v6".to_owned(), subnet.to_owned()]);
    }
    args.push(name.to_owned());
    Ok(args)
}

/// Parse `delete <kind> <id>`. Kind first keeps the CLI consistent with the UI.
pub(crate) fn delete_target(args: &[String]) -> Result<(&str, &str)> {
    let kind = args.first().context("Missing resource type")?;
    let id = args.get(1).context("Missing resource id")?;
    Ok((target(kind)?, target(id)?))
}

/// A host path the user typed. Absolute, so it never depends on the engine's
/// working directory, and validated like any other argument.
pub(crate) fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    for (unit, threshold) in [("GiB", KIB * KIB * KIB), ("MiB", KIB * KIB), ("KiB", KIB)] {
        if value >= threshold {
            return format!("{:.1} {unit}", value / threshold);
        }
    }
    format!("{bytes} B")
}

pub(crate) fn host_path(path: &str) -> Result<&str> {
    let path = target(path)?;
    ensure!(
        Path::new(path).is_absolute(),
        "The file path must be absolute"
    );
    Ok(path)
}

pub(crate) fn checkpoint_name(name: &str) -> Result<&str> {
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
        "Checkpoint names may contain only letters, digits, '.', '_' and '-' (up to 64 characters)"
    );
    Ok(name)
}

pub(crate) const MAX_CONTAINER_NAME: usize = 128;
pub(crate) const MAX_PASSWORD_BYTES: usize = 4096;

/// A new container name. Docker accepts letters, digits, '.', '_' and '-',
/// starting with a letter or digit. Rejecting flag-shaped names keeps a
/// value from ever being read as an option.
pub(crate) fn container_name(name: &str) -> Result<&str> {
    ensure!(
        !name.is_empty()
            && name.len() <= MAX_CONTAINER_NAME
            && name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)),
        "Container name must start with a letter or digit and contain only letters, digits, '.', '_' and '-' (up to {MAX_CONTAINER_NAME} characters)"
    );
    Ok(name)
}

/// Validate the live resource-limit update. Whole CPUs keep the UI and engine
/// in agreement, and both ranges are deliberately conservative so a typo
/// cannot ask Docker for the whole host or a zero-byte container.
pub(crate) fn resource_limits(cpus: &str, memory_mib: &str) -> Result<(u32, u32)> {
    let cpus: u32 = cpus.parse().context("Enter a CPU limit in whole CPUs")?;
    ensure!(
        (1..=64).contains(&cpus),
        "CPU limit must be between 1 and 64"
    );
    let memory: u32 = memory_mib
        .parse()
        .context("Enter a memory limit in whole MiB")?;
    ensure!(
        (16..=65536).contains(&memory),
        "Memory limit must be between 16 and 65536 MiB"
    );
    Ok((cpus, memory))
}

pub(crate) fn image_reference(value: &str) -> Result<&str> {
    let value = target(value)?;
    ensure!(
        value.len() <= 256,
        "Image reference must be at most 256 characters"
    );
    ensure!(
        !value.contains(['\0', '\n', '\r']),
        "Image reference contains an invalid character"
    );
    Ok(value)
}

pub(crate) fn registry_server(server: &str) -> Result<&str> {
    ensure!(!server.is_empty(), "Enter a registry server");
    ensure!(
        server.len() <= 253,
        "Registry server must be at most 253 characters"
    );
    ensure!(
        !server.starts_with('-'),
        "Registry server must not start with '-'"
    );
    ensure!(
        !server.contains(char::is_whitespace) && !server.contains(char::is_control),
        "Registry server must not contain whitespace or control characters"
    );
    ensure!(
        !server.contains(['/', '\\', '@']),
        "Enter a registry host such as docker.io or registry.example.com:5000"
    );
    Ok(server)
}

pub(crate) fn registry_username(username: &str) -> Result<&str> {
    ensure!(!username.is_empty(), "Enter a registry username");
    ensure!(
        username.len() <= 256,
        "Registry username must be at most 256 characters"
    );
    ensure!(
        !username.starts_with('-'),
        "Registry username must not start with '-'"
    );
    ensure!(
        !username.contains(char::is_whitespace) && !username.contains(char::is_control),
        "Registry username must not contain whitespace or control characters"
    );
    Ok(username)
}

/// Parse a password from stdin. Stdin keeps the secret out of argv and the
/// process list. One trailing newline from a pipe is ignored; an embedded
/// newline is rejected so the value can never be truncated by a CLI reader.
pub(crate) fn parse_password(mut bytes: Vec<u8>) -> Result<String> {
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    ensure!(!bytes.is_empty(), "Enter a password or access token");
    ensure!(
        bytes.len() <= MAX_PASSWORD_BYTES,
        "The password is too long"
    );
    let password = String::from_utf8(bytes).context("The password must be valid UTF-8")?;
    ensure!(
        !password.contains(['\0', '\n', '\r']),
        "The password must not contain line breaks"
    );
    Ok(password)
}

pub(crate) fn read_password() -> Result<String> {
    use std::io::Read;
    let mut bytes = Vec::with_capacity(64);
    std::io::stdin()
        .take((MAX_PASSWORD_BYTES + 2) as u64)
        .read_to_end(&mut bytes)
        .context("Could not read the password from standard input")?;
    parse_password(bytes)
}

pub(crate) fn registry_login_args<'a>(
    docker: bool,
    server: &'a str,
    username: &'a str,
) -> (&'static str, Vec<&'a str>) {
    if docker {
        (
            "login",
            vec!["login", server, "--username", username, "--password-stdin"],
        )
    } else {
        (
            "registry login",
            vec![
                "registry",
                "login",
                "--password-stdin",
                "--username",
                username,
                server,
            ],
        )
    }
}

pub(crate) fn add_docker_host_gateway(docker: bool, command: &mut Vec<&str>) {
    if docker {
        command.extend(["--add-host", "host.docker.internal:host-gateway"]);
    }
}

/// Apple Container has no `system prune`; its full cleanup is the four
/// non-interactive per-kind commands in this order. Volumes are limited to
/// anonymous ones, matching Docker's `system prune --volumes`.
pub(crate) const APPLE_PRUNE_STEPS: &[(&str, &[&str])] = &[
    ("container prune", &["prune"]),
    ("image prune", &["image", "prune", "--all"]),
    ("network prune", &["network", "prune"]),
    ("volume prune", &["volume", "prune"]),
];

/// Run cleanup steps in sequence, continuing after a failure so one locked
/// resource cannot keep the remaining kinds from being reclaimed. Returns the
/// combined non-empty output; if any step failed, the error lists every
/// failure after all steps have run.
pub(crate) fn run_steps<F>(steps: &[(&str, &[&str])], mut run_step: F) -> Result<String>
where
    F: FnMut(&str, &[&str]) -> Result<String>,
{
    let mut output = Vec::new();
    let mut failures = Vec::new();
    for (label, args) in steps {
        match run_step(label, args) {
            Ok(text) => {
                let text = text.trim();
                if !text.is_empty() {
                    output.push(format!("{label}:\n{text}"));
                }
            }
            Err(error) => failures.push(format!("{label}: {error:#}")),
        }
    }
    ensure!(
        failures.is_empty(),
        "Some cleanup steps failed:\n{}",
        failures.join("\n")
    );
    Ok(if output.is_empty() {
        "Nothing to remove.".to_owned()
    } else {
        output.join("\n")
    })
}

/// Apple Container's `clean` (1.4.1) and `commit` (1.6.0) are absent from
/// older CLIs, where they surface as missing plugins. Probe `--help` before a
/// destructive or mutating command and explain that upgrading Apple Container
/// is the fix.
pub(crate) fn require_apple_subcommand(
    mut probe: impl FnMut(&str) -> Result<String>,
    subcommand: &str,
    feature: &str,
    minimum: &str,
) -> Result<()> {
    if probe(subcommand).is_err() {
        bail!(
            "unsupported: {feature} requires Apple Container {minimum} or newer (`container {subcommand}` is not available in the installed version). Upgrade Apple Container and try again, or use the Kiln Docker VM."
        );
    }
    Ok(())
}

pub(crate) fn apple_help(subcommand: &str) -> Result<String> {
    let mut cmd = command(false, &[subcommand, "--help"])?;
    checked(&mut cmd)
}

/// Error for capabilities Apple Container's CLI does not provide. The message
/// names the missing `container` subcommand, the installed CLI version when
/// it can be read, and both ways out: use the Docker VM or update Apple
/// Container if a newer release adds the command.
pub(crate) fn apple_missing_command_message(
    version: Option<&str>,
    feature: &str,
    command: &str,
) -> String {
    let cli = match version {
        Some(version) => format!("Apple Container CLI {version}"),
        None => "The installed Apple Container CLI".to_owned(),
    };
    format!(
        "unsupported: {feature} requires the Kiln Docker VM: {cli} has no `container {command}` command. Use the Kiln Docker VM, or update Apple Container if a newer release adds support."
    )
}

pub(crate) fn apple_missing_command(feature: &str, command: &str) -> anyhow::Error {
    let version = crate::providers::apple::cli_version();
    anyhow::anyhow!(apple_missing_command_message(
        version.as_deref(),
        feature,
        command
    ))
}

/// Parse `container ls --quiet` into container ids for `container clean`.
pub(crate) fn running_ids(raw: &str) -> Result<Vec<String>> {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            ensure!(
                !line.starts_with('-')
                    && !line.contains(char::is_whitespace)
                    && !line.contains('\0'),
                "Unexpected container id from the runtime"
            );
            Ok(line.to_owned())
        })
        .collect()
}
