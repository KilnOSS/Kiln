mod context;
mod engine;
mod providers;

use crate::engine::model::{ports, publish, target, ListingReply};
use crate::engine::output::{checked, checked_to_file, checked_with_input};
use crate::providers::apple::{
    build_command, copy_paths, disk_rows, disk_summary, launch, log_command, rejects_json_format,
    stats_line, stop_time,
};
use crate::providers::{
    apple_compose, build, checkpoint, command, command_mounted, compose, devcontainer,
    ensure_context, forward, inspect_command, k8s, kill_command, machine, prune_command,
    push_quoted, remove_command, share, socket, vm,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{env, fs::File, path::Path, process::Stdio};

/// True only when Apple's runtime reports that its services are running.
fn runtime_running(status: &str) -> bool {
    status.contains("running") && !status.contains("not running")
}

fn dashboard_stats(docker: bool, raw: &str) -> Result<Value> {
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

fn dashboard_runtime_details(raw: &str) -> Result<Value> {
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

fn nonempty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn network_create_args(docker: bool, name: &str, options: &[String]) -> Result<Vec<String>> {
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
fn delete_target(args: &[String]) -> Result<(&str, &str)> {
    let kind = args.first().context("Missing resource type")?;
    let id = args.get(1).context("Missing resource id")?;
    Ok((target(kind)?, target(id)?))
}

/// A host path the user typed. Absolute, so it never depends on the engine's
/// working directory, and validated like any other argument.
fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    for (unit, threshold) in [("KiB", KIB), ("MiB", KIB * KIB), ("GiB", KIB * KIB * KIB)] {
        if value >= threshold {
            return format!("{:.1} {unit}", value / threshold);
        }
    }
    format!("{bytes} B")
}

fn host_path(path: &str) -> Result<&str> {
    let path = target(path)?;
    ensure!(
        Path::new(path).is_absolute(),
        "The file path must be absolute"
    );
    Ok(path)
}

fn checkpoint_name(name: &str) -> Result<&str> {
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

const MAX_CONTAINER_NAME: usize = 128;
const MAX_PASSWORD_BYTES: usize = 4096;

/// A new container name. Docker accepts letters, digits, '.', '_' and '-',
/// starting with a letter or digit. Rejecting flag-shaped names keeps a
/// value from ever being read as an option.
fn container_name(name: &str) -> Result<&str> {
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
fn resource_limits(cpus: &str, memory_mib: &str) -> Result<(u32, u32)> {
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

fn image_reference(value: &str) -> Result<&str> {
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

fn registry_server(server: &str) -> Result<&str> {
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

fn registry_username(username: &str) -> Result<&str> {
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
fn parse_password(mut bytes: Vec<u8>) -> Result<String> {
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

fn read_password() -> Result<String> {
    use std::io::Read;
    let mut bytes = Vec::with_capacity(64);
    std::io::stdin()
        .take((MAX_PASSWORD_BYTES + 2) as u64)
        .read_to_end(&mut bytes)
        .context("Could not read the password from standard input")?;
    parse_password(bytes)
}

fn registry_login_args<'a>(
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

fn add_docker_host_gateway(docker: bool, command: &mut Vec<&str>) {
    if docker {
        command.extend(["--add-host", "host.docker.internal:host-gateway"]);
    }
}

/// Apple Container has no `system prune`; its full cleanup is the four
/// non-interactive per-kind commands in this order. Volumes are limited to
/// anonymous ones, matching Docker's `system prune --volumes`.
const APPLE_PRUNE_STEPS: &[(&str, &[&str])] = &[
    ("container prune", &["prune"]),
    ("image prune", &["image", "prune", "--all"]),
    ("network prune", &["network", "prune"]),
    ("volume prune", &["volume", "prune"]),
];

/// Run cleanup steps in sequence, continuing after a failure so one locked
/// resource cannot keep the remaining kinds from being reclaimed. Returns the
/// combined non-empty output; if any step failed, the error lists every
/// failure after all steps have run.
fn run_steps<F>(steps: &[(&str, &[&str])], mut run_step: F) -> Result<String>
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
fn require_apple_subcommand(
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

fn apple_help(subcommand: &str) -> Result<String> {
    let mut cmd = command(false, &[subcommand, "--help"])?;
    checked(&mut cmd)
}

/// Error for capabilities Apple Container's CLI does not provide. The message
/// names the missing `container` subcommand, the installed CLI version when
/// it can be read, and both ways out: use the Docker VM or update Apple
/// Container if a newer release adds the command.
fn apple_missing_command_message(version: Option<&str>, feature: &str, command: &str) -> String {
    let cli = match version {
        Some(version) => format!("Apple Container CLI {version}"),
        None => "The installed Apple Container CLI".to_owned(),
    };
    format!(
        "unsupported: {feature} requires the Kiln Docker VM: {cli} has no `container {command}` command. Use the Kiln Docker VM, or update Apple Container if a newer release adds support."
    )
}

fn apple_missing_command(feature: &str, command: &str) -> anyhow::Error {
    let version = crate::providers::apple::cli_version();
    anyhow::anyhow!(apple_missing_command_message(
        version.as_deref(),
        feature,
        command
    ))
}

/// Parse `container ls --quiet` into container ids for `container clean`.
fn running_ids(raw: &str) -> Result<Vec<String>> {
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

/// A normal action returns the one-shot JSON reply; a streaming action has
/// already written its frames to stdout, so `main` must print nothing more.
enum Outcome {
    Reply(Value),
    /// A listing reply is serialized from typed rows instead of building a
    /// `serde_json::Value` tree per row.
    Listing(ListingReply),
    Streamed,
    /// An interactive session already wrote its frames; carry the child's
    /// exit status so `main` exits like the shell did and prints no JSON.
    Session(i32),
}

fn run(args: &[String]) -> Result<Outcome> {
    let [provider, action, rest @ ..] = args else {
        bail!("Expected engine and action")
    };
    // Machines are their own backend and are independent of the container
    // runtime picker, so they dispatch before the Apple/Docker boolean.
    if provider == "machine" {
        return machine::run(action, rest).map(Outcome::Reply);
    }
    // Dev Containers name their provider explicitly (Apple by default) and
    // report it back; there is no fallback between runtimes.
    if provider == "devcontainer" {
        return devcontainer::run(action, rest).map(Outcome::Reply);
    }
    let d = match provider.as_str() {
        "docker" => true,
        "apple" => false,
        _ => bail!("Unknown provider"),
    };
    let action = action.as_str();
    let arg = |n: usize| -> Result<&str> { target(rest.get(n).context("Missing argument")?) };
    let runtime = if d { "docker" } else { "container" };
    // Prefix runtime failures with the subcommand that failed while keeping
    // the original message intact.
    let call = |label: &str, args: &[&str]| -> Result<String> {
        command(d, args)
            .and_then(|mut c| checked(&mut c))
            .with_context(|| format!("{runtime} {label}"))
    };
    let text = match action {
        // Capability facts are read-only and never boot a runtime. The UI
        // uses them to disable unavailable Apple Container actions with an
        // accurate reason instead of launching them and showing an error.
        "capabilities" => {
            ensure!(rest.is_empty(), "Capabilities takes no arguments");
            return Ok(Outcome::Reply(json!({
                "capabilities": crate::providers::apple::capabilities(d),
            })));
        }
        "containers" | "images" | "networks" | "volumes" => {
            let mut cmd = match action {
                "containers" => vec!["ls", "-a"],
                "images" => vec!["image", "ls"],
                "networks" => vec!["network", "ls"],
                _ => vec!["volume", "ls"],
            };
            let label = match action {
                "containers" => "ls",
                "images" => "image ls",
                "networks" => "network ls",
                _ => "volume ls",
            };
            if d && action == "containers" {
                cmd.insert(0, "container");
            }
            cmd.extend(["--format", if d { "{{json .}}" } else { "json" }]);
            let raw = call(label, &cmd)?;
            // Docker prints one JSON object per line, so map each line to a row
            // as it is parsed instead of holding every parsed object at once.
            // Both paths stop projecting at MAX_ITEMS: a listing at the 512 KiB
            // cap can otherwise cost ~8 MiB of parsed rows.
            let mut items = Vec::new();
            let mut truncated = false;
            if d {
                for line in raw.lines().filter(|s| !s.is_empty()) {
                    let value: Value = serde_json::from_str(line)
                        .with_context(|| "Unexpected runtime format")?;
                    let row = crate::engine::model::row(&value, action, d)?;
                    if !crate::engine::model::push_capped(
                        &mut items,
                        row,
                        crate::engine::model::MAX_ITEMS,
                    ) {
                        truncated = true;
                        break;
                    }
                }
            } else {
                // Stream the array instead of materializing a full Value tree:
                // the raw text is capped, but its parsed form is ~10x larger.
                (items, truncated) = crate::engine::model::project_rows(&raw, action, d)?;
            }
            let shown = items.len();
            let output = crate::engine::model::truncation_note(shown, truncated);
            return Ok(Outcome::Listing(ListingReply { items, output }));
        }
        "boot" if d => vm::start()?,
        "boot" => {
            // Starting an already-running runtime re-registers launchd
            // services and pays several XPC round trips. Probe first.
            let status = checked(&mut command(false, &["system", "status"])?).unwrap_or_default();
            let mut output = if runtime_running(&status) {
                "Apple Container runtime is already running".to_owned()
            } else {
                // The kernel download is hundreds of megabytes; never hold
                // app startup (or a sidebar click) hostage to it. Start the
                // apiserver now and fetch the kernel detached below.
                call(
                    "system start",
                    &["system", "start", "--disable-kernel-install"],
                )?
            };
            let home = vm::home()?;
            if !crate::providers::apple::kernel_installed(&home) {
                let spawned = crate::providers::apple::start_kernel_install(&home)?;
                let state = if spawned {
                    "downloading Apple Container's default kernel in the background"
                } else {
                    "Apple Container default kernel download is already running"
                };
                output.push_str(&format!(
                    "\n{state}; containers can run once it finishes (log: {})",
                    home.join(".kiln/kernel-install.log").display()
                ));
            }
            output
        }
        "socket" if d => socket::start()?,
        "socket-stop" if d => socket::stop()?,
        "socket" | "socket-stop" => bail!("The Docker API socket is only available with Docker"),
        "context" if d => ensure_context(&vm::root()?)?,
        "context" => bail!("Docker contexts are only available with the Docker provider"),
        // Kubernetes is opt-in and Docker-only. The Apple runtime has no guest
        // to install k3s into, so it says so instead of pretending.
        "k8s-status" | "k8s-enable" | "k8s-start" | "k8s-stop" | "k8s-disable"
        | "k8s-kubeconfig" | "k8s-forward-start" | "k8s-forward-stop" | "pods" | "services"
        | "pod-logs"
            if d =>
        {
            return k8s::run(action, rest).map(Outcome::Reply);
        }
        "k8s-status" | "k8s-enable" | "k8s-start" | "k8s-stop" | "k8s-disable"
        | "k8s-kubeconfig" | "k8s-forward-start" | "k8s-forward-stop" | "pods" | "services"
        | "pod-logs" => bail!(
            "unsupported: Kubernetes requires the Kiln Docker VM: k3s runs inside the Docker VM and Apple Container has no Kubernetes cluster runtime."
        ),
        "shutdown" if d => {
            // Remove the tunnels before the guest goes away, so no socket or
            // listener is left pointing at a dead VM. Tunnel problems never
            // block the poweroff.
            socket::stop_quietly();
            k8s::stop_quietly();
            checked(vm::ssh()?.arg("sudo -n systemctl poweroff"))
                .with_context(|| format!("{runtime} systemctl poweroff"))?
        }
        "shutdown" => call("system stop", &["system", "stop"])?,
        "pull" => call("image pull", &["image", "pull", arg(0)?])?,
        // Tag and push work on both providers; each value is validated as a
        // reference (non-empty, no leading dash) before it reaches argv.
        "tag" => {
            ensure!(rest.len() == 2, "Expected a source and a target reference");
            let source = image_reference(rest[0].as_str())?;
            let target_ref = image_reference(rest[1].as_str())?;
            ensure!(
                source != target_ref,
                "Enter a different target image reference"
            );
            if d {
                call("tag", &["tag", source, target_ref])?
            } else {
                call("image tag", &["image", "tag", source, target_ref])?
            }
        }
        "push" => {
            ensure!(rest.len() == 1, "Expected an image reference");
            let reference = image_reference(rest[0].as_str())?;
            if d {
                call("push", &["push", reference])?
            } else {
                call("image push", &["image", "push", reference])?
            }
        }
        // Move an image archive between the Mac and the provider's store.
        // Docker streams it over SSH; the file side is always a host path.
        "image-save" => {
            ensure!(rest.len() == 2, "Expected an image reference and a file path");
            let reference = arg(0)?;
            let path = host_path(arg(1)?)?;
            if d {
                let mut cmd = command(true, &["image", "save", reference])?;
                checked_to_file(&mut cmd, Path::new(path))
                    .with_context(|| format!("{runtime} image save"))?;
                format!("Saved {reference} to {path}")
            } else {
                call("image save", &["image", "save", "-o", path, reference])?
            }
        }
        "image-load" => {
            let path = host_path(arg(0)?)?;
            if d {
                // The guest never sees the Mac path: ssh carries the file in.
                let input = File::open(path)
                    .with_context(|| format!("Could not open {path}"))?;
                let mut cmd = command(true, &["image", "load"])?;
                cmd.stdin(Stdio::from(input));
                checked(&mut cmd).with_context(|| format!("{runtime} image load"))?
            } else {
                call("image load", &["image", "load", "-i", path])?
            }
        }
        "container-export" => {
            ensure!(
                rest.len() == 2,
                "Expected a container ID and an output file path"
            );
            let id = target(arg(0)?)?;
            let path = host_path(arg(1)?)?;
            let result = if d {
                let mut cmd = command(true, &["export", id])?;
                checked_to_file(&mut cmd, Path::new(path))
                    .with_context(|| format!("{runtime} container export"))
            } else {
                call("container export", &["export", "--output", path, id]).map(|_| ())
            };
            if let Err(error) = result {
                let _ = std::fs::remove_file(path);
                return Err(error);
            }
            format!("Exported container filesystem to {path}")
        }
        "container-import" => {
            ensure!(
                rest.len() == 2,
                "Expected a filesystem archive path and an image reference"
            );
            ensure!(
                d,
                "Importing a container filesystem as an image is currently Docker-only. Apple Container supports OCI image archives with Load Image."
            );
            let path = host_path(arg(0)?)?;
            let reference = target(arg(1)?)?;
            let input = File::open(path).with_context(|| format!("Could not open {path}"))?;
            let mut cmd = command(true, &["import", "-", reference])?;
            cmd.stdin(Stdio::from(input));
            checked(&mut cmd).context("Docker container filesystem import")?
        }
        // Volume archives: the guest volume is a plain directory, so tar reads
        // or writes it through one SSH session with no helper image.
        "volume-export" | "volume-import" => {
            ensure!(rest.len() == 2, "Expected a volume name and a file path");
            let name = arg(0)?;
            let path = host_path(arg(1)?)?;
            ensure!(
                d,
                "Volume export and import are only available with the Kiln Docker VM"
            );
            let mut remote =
                String::from("mp=$(sudo -n docker volume inspect -f '{{.Mountpoint}}' ");
            push_quoted(&mut remote, name);
            remote.push_str(") && ");
            if action == "volume-export" {
                remote.push_str("sudo -n tar -cf - -C \"$mp\" .");
                let mut cmd = vm::ssh()?;
                cmd.arg(remote);
                let result = checked_to_file(&mut cmd, Path::new(path));
                if result.is_err() {
                    // Never leave a half-written archive that looks complete.
                    let _ = std::fs::remove_file(path);
                }
                result.with_context(|| format!("{runtime} volume export"))?;
                format!("Exported {name} to {path}")
            } else {
                let input =
                    File::open(path).with_context(|| format!("Could not open {path}"))?;
                remote.push_str("sudo -n tar -xf - -C \"$mp\"");
                let mut cmd = vm::ssh()?;
                cmd.arg(remote).stdin(Stdio::from(input));
                checked(&mut cmd).with_context(|| format!("{runtime} volume import"))?;
                format!("Imported {path} into {name}")
            }
        }
        "build" => {
            ensure!(
                (2..=3).contains(&rest.len()),
                "Expected a tag, a context and an optional Dockerfile"
            );
            if d {
                // Docker stages the context as a tar over SSH stdin; Apple's
                // builder reads the Mac directory itself.
                build::run(&rest[0], &rest[1], rest.get(2).map(String::as_str))?
            } else {
                let cmd = build_command(&rest[0], &rest[1], rest.get(2).map(String::as_str))?;
                call("build", &cmd.iter().map(String::as_str).collect::<Vec<_>>())?
            }
        }
        "create-network" => {
            let name = arg(0)?;
            let args = network_create_args(d, name, &rest[1..])?;
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            let mut command = vec!["network", "create"];
            command.extend(args);
            call("network create", &command)?
        }
        "create-volume" => call("volume create", &["volume", "create", arg(0)?])?,
        "launch" if !d => {
            let flags = launch(rest, &vm::home()?)?;
            call("run", &flags.iter().map(String::as_str).collect::<Vec<_>>())?
        }
        "usage" => call("stats", &["stats", "--no-stream"])?,
        "run" | "run-published" => {
            let name = arg(0)?;
            let image = arg(1)?;
            if action == "run-published" && d {
                // Host paths only exist on the Mac, so stage them into the 9p
                // export and hand Docker the guest path instead. Do this before
                // touching the forward ledger so a failure changes nothing.
                let (extra, mounts) =
                    share::rewrite_args(rest.get(3..).unwrap_or_default(), &vm::home()?)?;
                let (host, guest) = ports(arg(2)?)?;
                forward::validate_ports(host, guest)?;
                ensure!(vm::is_running(), "Start the Docker VM first");
                let home = vm::root()?;
                let mut ledger = forward::load(&home);
                forward::allocate(&ledger, host, guest, name)?;
                forward::ensure_host_port(host)?;
                forward::add_forward(host, guest)?;
                ledger.push(forward::Forward {
                    container: name.to_owned(),
                    container_id: String::new(),
                    host_port: host,
                    guest_port: guest,
                });
                if let Err(error) = forward::save(&home, &ledger) {
                    let _ = forward::remove_forward(host);
                    return Err(error);
                }
                // Docker must publish the guest port on the VM's external
                // interface so slirp can reach it; the container port is the
                // same number the UI typed.
                let published = format!("{guest}:{guest}");
                let (options, tail) = share::split_docker_args(&extra);
                let mut cmd = vec![
                    "run",
                    "-d",
                    "--name",
                    name,
                    "-p",
                    published.as_str(),
                ];
                // The guest's daemon maps this to slirp's host address.
                add_docker_host_gateway(d, &mut cmd);
                cmd.extend(options.iter().map(String::as_str));
                cmd.push(image);
                cmd.extend(tail.iter().map(String::as_str));
                // A shared run mounts 9p first in the same SSH session.
                let built = if mounts.any() {
                    command_mounted(&cmd, mounts)
                } else {
                    command(true, &cmd)
                };
                match built.and_then(|mut c| checked(&mut c)) {
                    Ok(text) => {
                        if let Some(entry) = ledger.last_mut() {
                            entry.container_id = text.trim().to_owned();
                        }
                        forward::save(&home, &ledger)?;
                        return Ok(Outcome::Reply(json!({
                            "items": [{
                                "container": name,
                                "hostPort": host,
                                "guestPort": guest,
                                "url": format!("http://127.0.0.1:{host}"),
                            }],
                            "output": text,
                        })));
                    }
                    Err(error) => {
                        let _ = forward::remove_forward(host);
                        ledger.retain(|entry| entry.host_port != host);
                        let _ = forward::save(&home, &ledger);
                        return Err(error).with_context(|| format!("{runtime} run"));
                    }
                }
            }
            let mut cmd = vec!["run", "-d", "--name", name];
            add_docker_host_gateway(d, &mut cmd);
            let mut offset = 2;
            let binding;
            if action == "run-published" {
                binding = publish(arg(2)?)?;
                cmd.extend(["-p", &binding]);
                offset += 1;
            }
            let extra = rest[offset..].to_vec();
            if d {
                let (rewritten, mounts) = share::rewrite_args(&extra, &vm::home()?)?;
                // Docker options must precede the image; the rest is the command.
                let (options, tail) = share::split_docker_args(&rewritten);
                cmd.extend(options.iter().map(String::as_str));
                cmd.push(image);
                cmd.extend(tail.iter().map(String::as_str));
                if mounts.any() {
                    // Mount 9p first in the same SSH session: one round trip.
                    command_mounted(&cmd, mounts)
                        .and_then(|mut c| checked(&mut c))
                        .with_context(|| format!("{runtime} run"))?
                } else {
                    call("run", &cmd)?
                }
            } else {
                cmd.push(image);
                cmd.extend(extra.iter().map(String::as_str));
                call("run", &cmd)?
            }
        }
        "stop" => {
            let id = arg(0)?;
            let text = match stop_time(&rest[1..])? {
                Some(seconds) => {
                    let seconds = seconds.to_string();
                    call("stop", &["stop", "--time", &seconds, id])?
                }
                None => call("stop", &["stop", id])?,
            };
            if d {
                forward::deactivate(id)?;
            }
            text
        }
        "start" => {
            let id = arg(0)?;
            let text = call("start", &["start", id])?;
            if d {
                forward::activate(id)?;
            }
            text
        }
        "inspect" => call("inspect", &["inspect", arg(0)?])?,
        "inspect-resource" => {
            ensure!(rest.len() == 2, "Expected a resource type and an id");
            let (label, args) = inspect_command(d, rest[0].as_str(), arg(1)?)?;
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            call(label, &args)?
        }
        "kill" => {
            ensure!(
                (1..=2).contains(&rest.len()),
                "Expected a container name and an optional signal"
            );
            let id = arg(0)?;
            let args = kill_command(id, rest.get(1).map(String::as_str))?;
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            let text = call("kill", &args)?;
            if d {
                forward::forget(id)?;
            }
            text
        }
        "delete" => {
            let (kind, id) = delete_target(rest)?;
            let (label, cmd) = remove_command(d, kind, id)?;
            let text = call(label, &cmd)?;
            if d && kind == "container" {
                forward::forget(id)?;
            }
            text
        }
        // Copy crosses the host/container boundary, so the Apple runtime is
        // the only provider that can do it here. Docker gets an explicit
        // error instead of quietly copying inside the guest VM.
        "copy" if d => bail!("Copy is only available with Apple Container"),
        "copy" => {
            ensure!(
                rest.len() == 3,
                "Expected a container, a source and a destination"
            );
            let (source, destination) =
                copy_paths(rest[0].as_str(), rest[1].as_str(), rest[2].as_str())?;
            call("copy", &["copy", &source, &destination])?
        }
        "disk" => {
            if rest.first().map(String::as_str) == Some("json") {
                ensure!(!d, "Disk JSON is only available with Apple Container");
                let raw = call("system df", &["system", "df", "--format", "json"])?;
                let items = disk_rows(&raw)?;
                let output = disk_summary(&items);
                return Ok(Outcome::Reply(json!({"items": items, "output": output})));
            }
            call("system df", &["system", "df"])?
        }
        // Discard blocks the guest no longer uses so the sparse qcow2 can
        // reuse them instead of only growing. Safe: fstrim only touches blocks
        // the filesystem already reports free.
        "trim" if d => {
            let mut cmd = vm::ssh()?;
            cmd.arg("sudo -n fstrim -av");
            checked(&mut cmd)?
        }
        "trim" => {
            ensure!(rest.is_empty(), "Trim disk takes no arguments");
            require_apple_subcommand(apple_help, "clean", "Trimming container disks", "1.4.1")?;
            let raw = call("ls", &["ls", "--quiet"])?;
            let ids = running_ids(&raw)?;
            if ids.is_empty() {
                "No running containers to trim.".to_owned()
            } else {
                let mut args = vec!["clean"];
                args.extend(ids.iter().map(String::as_str));
                call("clean", &args)?
            }
        }
        // Reclaim unused resources. `--volumes` is opt-in at the engine
        // boundary and the UI gates this behind an explicit destructive
        // confirmation, so a volume is never pruned by a routine refresh.
        "prune" if d => {
            ensure!(rest.is_empty(), "Docker prune takes no arguments");
            call("system prune", &["system", "prune", "-af", "--volumes"])?
        }
        "prune" => {
            ensure!(rest.is_empty(), "Apple Container prune takes no arguments");
            run_steps(APPLE_PRUNE_STEPS, |label, args| call(label, args))?
        }
        // Explicit per-kind cleanup available on both providers. The UI gates
        // each kind behind its own destructive confirmation.
        "prune-resource" => {
            ensure!(rest.len() == 1, "Expected a resource type");
            let (label, args) = prune_command(d, rest[0].as_str())?;
            call(label, &args)?
        }
        "prune-build-cache" if d => {
            ensure!(rest.is_empty(), "Docker build-cache prune takes no arguments");
            call("builder prune", &["builder", "prune", "-af"])?
        }
        "prune-build-cache" => {
            ensure!(rest.is_empty(), "Build-cache prune takes no arguments");
            // Deleting the builder container is Apple's cache reset. `--force`
            // is required when the shared builder is still running; the next
            // build recreates it.
            let output = call("builder delete", &["builder", "delete", "--force"])?;
            let output = output.trim();
            if output.is_empty() {
                "Removed the build cache and builder container. The builder is recreated on the next build.".to_owned()
            } else {
                output.to_owned()
            }
        }
        // Drop staged bind-mount caches. Content-addressed, so the next mount
        // re-stages on demand; nothing running is affected.
        "clean-shares" => {
            ensure!(rest.is_empty(), "Share cleanup takes no arguments");
            let home = vm::home()?;
            let (entries, bytes) = share::clean(&home)?;
            format!("Removed {entries} staged share(s), reclaimed {}.", human_bytes(bytes))
        }
        "restart" => {
            let id = arg(0)?;
            if d {
                // One SSH round trip: `docker restart` stops and starts the
                // container in the guest. The forwards are host-side (QMP),
                // so they still bracket it: drop the listener, restart,
                // restore it.
                forward::deactivate(id)?;
                let text = call("restart", &["restart", id])?;
                forward::activate(id)?;
                text
            } else {
                call("stop", &["stop", id])?;
                call("start", &["start", id])?
            }
        }
        // Freeze all processes without stopping the container. The port
        // forwards stay in place: connections queue until unpause.
        "pause" | "unpause" => {
            if !d {
                let feature = if action == "pause" {
                    "Pausing containers"
                } else {
                    "Unpausing containers"
                };
                return Err(apple_missing_command(feature, action));
            }
            ensure!(rest.len() == 1, "Expected a container name");
            let id = arg(0)?;
            call(action, &[action, id])?
        }
        "rename" => {
            if !d {
                return Err(apple_missing_command("Renaming containers", "rename"));
            }
            ensure!(rest.len() == 2, "Expected a container name and a new name");
            let id = arg(0)?;
            let new_name = container_name(rest[1].as_str())?;
            let output = call("rename", &["rename", id, new_name])?;
            // Keep the forward ledger addressable by the new name.
            forward::rename(id, new_name)?;
            output
        }
        "update-limits" => {
            if !d {
                return Err(apple_missing_command(
                    "Updating container resource limits",
                    "update",
                ));
            }
            ensure!(
                rest.len() == 3,
                "Expected a container name, CPU count and memory in MiB"
            );
            let id = arg(0)?;
            let (cpus, memory) = resource_limits(rest[1].as_str(), rest[2].as_str())?;
            let cpus = cpus.to_string();
            let memory = format!("{memory}m");
            call(
                "update",
                &["update", "--cpus", cpus.as_str(), "--memory", memory.as_str(), id],
            )?
        }
        "commit" => {
            ensure!(
                rest.len() == 2,
                "Expected a container name and an image reference"
            );
            let id = arg(0)?;
            let reference = image_reference(rest[1].as_str())?;
            if !d {
                require_apple_subcommand(
                    apple_help,
                    "commit",
                    "Committing a container to an image",
                    "1.6.0",
                )?;
            }
            let output = call("commit", &["commit", id, reference])?;
            let output = output.trim();
            if output.is_empty() {
                format!("Created image {reference} from {id}")
            } else {
                format!("Created image {reference} from {id}: {output}")
            }
        }
        // Registry credentials are read from stdin, never argv or output.
        // Docker keeps them in the guest; Apple Container keeps them in its
        // own credential store.
        "registry-login" => {
            ensure!(
                rest.len() == 2,
                "Expected a registry server and a username"
            );
            let server = registry_server(rest[0].as_str())?;
            let username = registry_username(rest[1].as_str())?;
            let password = read_password()?;
            let mut input = password.into_bytes();
            input.push(b'\n');
            let (label, args) = registry_login_args(d, server, username);
            let mut cmd = command(d, &args)?;
            checked_with_input(&mut cmd, &input)
                .with_context(|| format!("{runtime} {label}"))?
        }
        "registry-logout" => {
            ensure!(rest.len() == 1, "Expected a registry server");
            let server = registry_server(rest[0].as_str())?;
            if d {
                call("logout", &["logout", server])?
            } else {
                call("registry logout", &["registry", "logout", server])?
            }
        }
        "network-connect" | "network-disconnect" => {
            if !d {
                let (feature, subcommand) = if action == "network-connect" {
                    ("Connecting a container to a network", "network connect")
                } else {
                    (
                        "Disconnecting a container from a network",
                        "network disconnect",
                    )
                };
                return Err(apple_missing_command(feature, subcommand));
            }
            ensure!(
                rest.len() == 2,
                "Expected a network name and a container name"
            );
            let network = arg(0)?;
            let container = arg(1)?;
            let (label, subcommand) = if action == "network-connect" {
                ("network connect", "connect")
            } else {
                ("network disconnect", "disconnect")
            };
            call(label, &["network", subcommand, network, container])?
        }
        "checkpoint-list" => {
            if !d {
                return Err(apple_missing_command("Managing container checkpoints", "checkpoint"));
            }
            ensure!(rest.len() == 1, "Expected a container name");
            call("checkpoint ls", &["checkpoint", "ls", arg(0)?])?
        }
        "checkpoint-enable" if d => {
            ensure!(rest.is_empty(), "Checkpoint setup takes no arguments");
            checkpoint::enable()?
        }
        "checkpoint-enable" => {
            return Err(apple_missing_command("Managing container checkpoints", "checkpoint"));
        }
        "checkpoint-create" => {
            if !d {
                return Err(apple_missing_command("Managing container checkpoints", "checkpoint"));
            }
            ensure!(rest.len() == 2, "Expected a container and checkpoint name");
            let container = arg(0)?;
            let checkpoint = checkpoint_name(rest[1].as_str())?;
            let output = call(
                "checkpoint create",
                &["checkpoint", "create", container, checkpoint],
            )?;
            forward::deactivate(container)?;
            output
        }
        "checkpoint-restore" => {
            if !d {
                return Err(apple_missing_command("Managing container checkpoints", "checkpoint"));
            }
            ensure!(rest.len() == 2, "Expected a container and checkpoint name");
            let container = arg(0)?;
            let checkpoint = checkpoint_name(rest[1].as_str())?;
            forward::deactivate(container)?;
            let output = call(
                "checkpoint restore",
                &["start", "--checkpoint", checkpoint, container],
            )?;
            forward::activate(container)?;
            output
        }
        "logs" => {
            let cmd = log_command(d, rest)?;
            call("logs", &cmd.iter().map(String::as_str).collect::<Vec<_>>())?
        }
        // Long-lived follow: frames go straight to stdout and the action never
        // produces a one-shot reply, so it returns before the match's tail.
        "logs-follow" => {
            crate::engine::stream::logs(d, rest)?;
            return Ok(Outcome::Streamed);
        }
        "stats" if !d => {
            let id = arg(0)?;
            match call("stats", &["stats", "--no-stream", "--format", "json", id]) {
                Ok(raw) => stats_line(&raw)?,
                Err(error) if rejects_json_format(&format!("{error:#}")) => {
                    call("stats", &["stats", "--no-stream", id])?
                }
                Err(error) => return Err(error),
            }
        }
        "stats" => call("stats", &["stats", "--no-stream", arg(0)?])?,
        "dashboard" if !d => {
            let id = arg(0)?;
            let output = match call("stats", &["stats", "--no-stream", "--format", "json", id]) {
                Ok(raw) => serde_json::to_string(&dashboard_stats(false, &raw)?)?,
                Err(error) if rejects_json_format(&format!("{error:#}")) => {
                    let raw = call("stats", &["stats", "--no-stream", id])?;
                    serde_json::to_string(&json!({"summary": stats_line(&raw)?}))?
                }
                Err(error) => return Err(error),
            };
            output
        }
        "dashboard" => {
            let id = arg(0)?;
            let raw = call(
                "stats",
                &["stats", "--no-stream", "--format", "{{json .}}", id],
            )?;
            let inspect = call("inspect", &["inspect", id])?;
            let mut stats = dashboard_stats(true, &raw)?;
            let details = dashboard_runtime_details(&inspect)?;
            stats["health"] = details["health"].clone();
            stats["restartCount"] = details["restartCount"].clone();
            serde_json::to_string(&stats)?
        }
        "exec" => {
            // `exec -it <id> [command]` is the interactive form; every other
            // shape keeps the one-shot JSON contract below.
            if rest.first().map(String::as_str) == Some("-it") {
                let id = target(rest.get(1).context("Missing argument")?)?;
                let command = rest.get(2).map(String::as_str);
                ensure!(rest.len() <= 3, "Expected at most one command string");
                return Ok(Outcome::Session(crate::engine::pty::run(d, id, command)?));
            }
            ensure!(rest.len() == 2, "Expected exactly one command string");
            ensure!(!rest[1].trim().is_empty(), "Missing command");
            call("exec", &["exec", arg(0)?, "sh", "-c", rest[1].as_str()])?
        }
        // A shell into the Linux guest itself, for debugging Docker or the VM.
        "guest-shell" => {
            ensure!(
                d,
                "The guest shell is only available with the Kiln Docker VM"
            );
            let mut cmd = vm::ssh_tty()?;
            return Ok(Outcome::Session(crate::engine::pty::run_command(&mut cmd)?));
        }
        // Explicit alias for the interactive shell, so the UI does not have to
        // know that `exec` has a flag-shaped second form.
        "exec-shell" => {
            let id = arg(0)?;
            ensure!(rest.len() <= 2, "Expected at most one command string");
            let command = rest.get(1).map(String::as_str);
            return Ok(Outcome::Session(crate::engine::pty::run(d, id, command)?));
        }
        // Attach an ephemeral toolbox container sharing the target's network
        // and PID namespaces — useful for distroless or minimal containers.
        "debug-shell" => {
            let id = arg(0)?;
            ensure!(
                d,
                "Debug shell is currently available with the Kiln Docker VM only"
            );
            ensure!(
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.'),
                "Invalid container identifier"
            );
            let mut cmd = vm::ssh_tty()?;
            cmd.arg(format!(
                "{}run --rm -it --network container:{id} --pid container:{id} alpine:3.21 sh",
                vm::docker_prefix()
            ));
            return Ok(Outcome::Session(crate::engine::pty::run_command(&mut cmd)?));
        }
        "devcontainer-up" | "devcontainer-config" => {
            return devcontainer::run_for(d, action, rest).map(Outcome::Reply);
        }
        "compose" if d => {
            let file = rest.first().context("Select a Compose file")?;
            compose::run(file, arg(1)?, arg(2)?, rest.get(3..).unwrap_or_default())?
        }
        "compose" => {
            let file = rest.first().context("Select a Compose file")?;
            apple_compose::run(file, arg(1)?, arg(2)?, rest.get(3..).unwrap_or_default())?
        }
        _ => bail!("Unsupported action"),
    };
    Ok(Outcome::Reply(json!({"output":text})))
}

/// Write one JSON reply without first formatting it into a second buffer.
/// `Display` and `to_writer` produce identical bytes, but the writer path
/// avoids a full-size String copy of every reply.
fn print_json<T: serde::Serialize>(value: &T) {
    use std::io::{BufWriter, Write};
    let stdout = std::io::stdout();
    // One buffered writer per process keeps large listings from issuing a
    // write syscall for every field fragment.
    let mut out = BufWriter::with_capacity(64 * 1024, stdout.lock());
    if serde_json::to_writer(&mut out, value).is_ok() {
        let _ = out.write_all(b"\n");
    }
    let _ = out.flush();
}

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    match run(&args) {
        Ok(Outcome::Reply(v)) => print_json(&v),
        Ok(Outcome::Listing(v)) => print_json(&v),
        Ok(Outcome::Streamed) => {}
        Ok(Outcome::Session(code)) => std::process::exit(code),
        Err(e) => {
            let message = format!("{e:#}");
            let code = if args.first().map(String::as_str) == Some("machine") {
                crate::providers::machine::error_code(&message)
            } else {
                crate::providers::error_code(&message)
            };
            print_json(&json!({"error": message, "code": code}));
            std::process::exit(1)
        }
    }
}

#[cfg(test)]
mod tests {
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
}
