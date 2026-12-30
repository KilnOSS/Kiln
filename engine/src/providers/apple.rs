use crate::{
    engine::{
        model::{human_bytes, publish, target},
        output::checked,
    },
    providers::{command, share},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Map, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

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

/// Feature keys reported by the Apple provider's `capabilities` action. The
/// UI matches these exact spellings to disable actions that Apple Container's
/// CLI does not expose instead of letting them fail after the fact.
const CAPABILITY_FEATURES: [&str; 8] = [
    "kubernetes",
    "pause",
    "unpause",
    "rename",
    "updateLimits",
    "networkConnect",
    "networkDisconnect",
    "checkpoints",
];

/// Parse the version out of `container --version`, which prints a line like
/// `container CLI version 1.8.0 (build: release, commit: 762220b)`. Returns
/// None for unexpected output so a UI hint never echoes arbitrary text.
pub(crate) fn parse_cli_version(raw: &str) -> Option<String> {
    let line = raw.lines().next()?.trim();
    let mut tokens = line.split_whitespace();
    while let Some(token) = tokens.next() {
        if !token.eq_ignore_ascii_case("version") {
            continue;
        }
        if let Some(candidate) = tokens.next() {
            let candidate = candidate.trim_matches(|c: char| {
                !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+')
            });
            if !candidate.is_empty()
                && candidate.len() <= 32
                && candidate.chars().any(|c| c.is_ascii_digit())
            {
                return Some(candidate.to_owned());
            }
        }
    }
    None
}

/// Installed Apple Container CLI version, or None when the binary is missing
/// or prints an unexpected format. Capability reporting stays usable without
/// it; only the wording of the explanation becomes more general.
pub(crate) fn cli_version() -> Option<String> {
    let mut cmd = command(false, &["--version"]).ok()?;
    checked(&mut cmd)
        .ok()
        .and_then(|raw| parse_cli_version(&raw))
}

fn cli_label(version: Option<&str>) -> String {
    match version {
        Some(version) => format!("Apple Container CLI {version}"),
        None => "The installed Apple Container CLI".to_owned(),
    }
}

/// Runtime feature availability. Every entry names the missing `container`
/// subcommand so the UI can explain the gap accurately instead of only
/// saying "Docker only".
pub(crate) fn capabilities(docker: bool) -> Value {
    capabilities_with_version(docker, if docker { None } else { cli_version() })
}

pub(crate) fn capabilities_with_version(docker: bool, version: Option<String>) -> Value {
    let mut features = Map::new();
    if docker {
        for key in CAPABILITY_FEATURES {
            features.insert(key.to_owned(), json!({"available": true}));
        }
        return json!({
            "runtime": "docker",
            "cliVersion": Value::Null,
            "features": features,
        });
    }

    let cli = cli_label(version.as_deref());
    let missing = |command: &str, detail: &str| {
        json!({
            "available": false,
            "reason": format!(
                "{cli} has no `container {command}` command{detail}. Use the Kiln Docker VM."
            ),
        })
    };
    features.insert("kubernetes".to_owned(), json!({
        "available": false,
        "reason": "Kubernetes (k3s) runs only in the Kiln Docker VM; Apple Container has no Kubernetes cluster runtime.",
    }));
    features.insert("pause".to_owned(), missing("pause", ""));
    features.insert("unpause".to_owned(), missing("unpause", ""));
    features.insert("rename".to_owned(), missing("rename", ""));
    features.insert(
        "updateLimits".to_owned(),
        missing("update", " for live CPU and memory limit changes"),
    );
    features.insert(
        "networkConnect".to_owned(),
        missing(
            "network connect",
            " for attaching a container; networks can only be chosen when a container is created",
        ),
    );
    features.insert(
        "networkDisconnect".to_owned(),
        missing(
            "network disconnect",
            " for detaching a container; networks can only be chosen when a container is created",
        ),
    );
    features.insert(
        "checkpoints".to_owned(),
        json!({
            "available": false,
            "reason": format!(
                "{cli} has no `container checkpoint` commands and does not support CRIU checkpoint/restore. Use the Kiln Docker VM."
            ),
        }),
    );
    json!({
        "runtime": "apple",
        "cliVersion": version,
        "features": features,
    })
}

/// Maximum number of host folders one Apple container can bind-mount.
pub(crate) const MAX_SHARES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShareAccess {
    ReadOnly,
    ReadWrite,
}

impl ShareAccess {
    /// Apple's mount option is `readonly` for read-only binds and absent for
    /// read-write binds, matching the Compose planner.
    fn mount_flag(self) -> &'static str {
        match self {
            Self::ReadOnly => ",readonly",
            Self::ReadWrite => "",
        }
    }
}

struct Share {
    host: String,
    target: String,
    access: ShareAccess,
}

/// Validate one `KEY=value` environment pair. Names are limited to the
/// portable uppercase form; values cannot contain line breaks.
fn env_assignment(assignment: &str) -> Result<&str> {
    let (key, value) = assignment
        .split_once('=')
        .context("Environment values must use KEY=value format")?;
    ensure!(
        !key.is_empty()
            && key.bytes().enumerate().all(|(index, byte)| {
                byte == b'_' || byte.is_ascii_uppercase() || (index > 0 && byte.is_ascii_digit())
            }),
        "Environment variable names must use uppercase letters, digits and underscores"
    );
    ensure!(
        !value.contains(['\n', '\r']),
        "Environment values cannot contain line breaks"
    );
    Ok(assignment)
}

/// Container-side mount point rules, matching the Docker share contract:
/// absolute, normalized, not `/`, and never over the runtime's own mounts.
fn validate_share_target(target: &str) -> Result<()> {
    let hint = "Share targets must be absolute container paths without commas, colons, '.' or '..' components";
    ensure!(
        target.starts_with('/') && !target.contains([',', ':', '\n', '\r', '\0']),
        "{hint}"
    );
    ensure!(target != "/", "Choose a target inside the container, not /");
    let mut parts = target.split('/');
    ensure!(parts.next() == Some(""), "{hint}");
    for part in parts {
        ensure!(!part.is_empty() && part != "." && part != "..", "{hint}");
    }
    for reserved in ["/proc", "/sys", "/dev", "/mnt/kiln", "/mnt/kiln-rw"] {
        ensure!(
            target != reserved && !target.starts_with(&format!("{reserved}/")),
            "Cannot mount a share over {reserved} or its contents"
        );
    }
    Ok(())
}

/// Parse `--share <host>:<target>:<ro|rw>`. Split from the right so a colon
/// inside a macOS host path stays part of the host.
fn share_spec(spec: &str) -> Result<(&str, &str, ShareAccess)> {
    let hint = "Use --share <host>:<target>:<ro|rw>";
    let mut parts = spec.rsplitn(3, ':');
    let access = match parts.next().context(hint)? {
        "ro" => ShareAccess::ReadOnly,
        "rw" => ShareAccess::ReadWrite,
        other => bail!("Share access must be ro or rw, not {other:?}"),
    };
    let target = parts.next().context(hint)?;
    let host = parts.next().context(hint)?;
    ensure!(!host.is_empty(), "Choose a folder to share");
    validate_share_target(target)?;
    Ok((host, target, access))
}

/// Resolve a host folder through the same validation as Docker shares, so
/// `$HOME`, its ancestors, volume roots and `~/.kiln` are never mounted.
fn resolve_share(host: &str, target: &str, access: ShareAccess, home: &Path) -> Result<Share> {
    let canonical = share::validate_source(host, home)?;
    ensure!(canonical.is_dir(), "Choose a folder to share, not a file");
    if access == ShareAccess::ReadWrite {
        for relative in [
            ".ssh",
            ".gnupg",
            ".aws",
            ".config/gcloud",
            "Library/Keychains",
        ] {
            ensure!(
                !canonical.starts_with(home.join(relative)),
                "Sensitive folders such as ~/{relative} cannot be shared read-write"
            );
        }
    }
    let host = canonical
        .to_str()
        .context("The shared folder path is not valid UTF-8")?
        .to_owned();
    Ok(Share {
        host,
        target: target.to_owned(),
        access,
    })
}

pub(crate) fn launch<S: AsRef<str>>(args: &[S], home: &Path) -> Result<Vec<String>> {
    let [name, image, profile, port, network, volume, rest @ ..] = args else {
        bail!("Missing launch settings")
    };
    ensure!(!rest.is_empty(), "Missing launch settings");
    let name = target(name.as_ref())?;
    let image = target(image.as_ref())?;
    let mut environment = Vec::new();
    let mut shares: Vec<Share> = Vec::new();
    let command: &[S];

    if rest[0].as_ref().starts_with('-') {
        // Option form: `--share` and `--env` pairs ending at a mandatory `--`.
        let mut index = 0;
        loop {
            let value = rest
                .get(index)
                .context("Launch options must end with --")?
                .as_ref();
            if value == "--" {
                index += 1;
                break;
            }
            let argument = rest
                .get(index + 1)
                .with_context(|| format!("{value} needs an argument"))?
                .as_ref();
            match value {
                "--share" => {
                    ensure!(
                        shares.len() < MAX_SHARES,
                        "At most {MAX_SHARES} shared folders are supported"
                    );
                    let (host, target_path, access) = share_spec(argument)?;
                    for share in &shares {
                        let overlaps = share.target == target_path
                            || target_path.starts_with(&format!("{}/", share.target))
                            || share.target.starts_with(&format!("{target_path}/"));
                        ensure!(
                            !overlaps,
                            "Share targets cannot overlap: {} and {target_path}",
                            share.target
                        );
                    }
                    shares.push(resolve_share(host, target_path, access, home)?);
                }
                "--env" => environment.push(env_assignment(argument)?.to_owned()),
                other => bail!("Unsupported launch option {other}"),
            }
            index += 2;
        }
        command = &rest[index..];
    } else {
        // Legacy seventh positional: the folder (or empty string) mounted
        // read-only at /workspace. A following --env block keeps its old form.
        let folder = rest[0].as_ref();
        if !folder.is_empty() {
            shares.push(resolve_share(
                folder,
                "/workspace",
                ShareAccess::ReadOnly,
                home,
            )?);
        }
        let tail = &rest[1..];
        if tail.first().is_some_and(|arg| arg.as_ref() == "--env") {
            let separator = tail
                .iter()
                .position(|arg| arg.as_ref() == "--")
                .context("Environment options must end with --")?;
            let options = &tail[..separator];
            ensure!(
                options.len() % 2 == 0,
                "Each --env option needs a KEY=value argument"
            );
            for pair in options.as_chunks::<2>().0 {
                ensure!(pair[0].as_ref() == "--env", "Unsupported launch option");
                environment.push(env_assignment(pair[1].as_ref())?.to_owned());
            }
            command = &tail[separator + 1..];
        } else {
            command = tail;
        }
    }

    let mut cmd = vec!["run".into(), "-d".into(), "--name".into(), name.into()];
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
    for share in &shares {
        cmd.extend([
            "--mount".into(),
            format!(
                "type=bind,source={},target={}{}",
                share.host,
                share.target,
                share.access.mount_flag()
            ),
        ]);
    }
    for value in &environment {
        cmd.extend(["--env".into(), value.clone()]);
    }
    cmd.push(image.into());
    cmd.extend(command.iter().map(|s| s.as_ref().to_owned()));
    Ok(cmd)
}

const KERNEL_FILE: &str = "default.kernel-arm64";
// `--force` lets an interrupted earlier download be repaired: the CLI fails
// with "file exists" when the kernel binary landed but the default symlink
// was never configured. We only spawn this when the default kernel is
// missing, so overwriting a half-installed copy is safe.
const KERNEL_INSTALL_ARGS: [&str; 5] = ["system", "kernel", "set", "--recommended", "--force"];

pub(crate) fn kernel_path(home: &Path) -> PathBuf {
    home.join("Library/Application Support/com.apple.container/kernels")
        .join(KERNEL_FILE)
}

pub(crate) fn kernel_installed(home: &Path) -> bool {
    kernel_path(home).exists()
}

fn kernel_install_running(pid_file: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(pid_file) else {
        return false;
    };
    let Ok(pid) = raw.trim().parse::<u32>() else {
        return false;
    };
    // A stale pidfile may point at a recycled PID; only treat it as our
    // installer when the process really is `container` (or its helper).
    let output = match Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return false,
    };
    String::from_utf8_lossy(&output.stdout).contains("container")
}

/// Download Apple's recommended default kernel in a detached process.
/// `container system start --enable-kernel-install` bundles the same download
/// (hundreds of megabytes) and blocks until it finishes, which would freeze
/// startup for minutes on a first run. Returns true when a new installer was
/// spawned; false when the kernel already exists or an installer is running.
pub(crate) fn start_kernel_install(home: &Path) -> Result<bool> {
    if kernel_installed(home) {
        return Ok(false);
    }
    let root = home.join(".kiln");
    fs::create_dir_all(&root).with_context(|| format!("Could not create {}", root.display()))?;
    let pid_file = root.join("kernel-install.pid");
    if kernel_install_running(&pid_file) {
        return Ok(false);
    }
    let log_path = root.join("kernel-install.log");
    let log = fs::File::create(&log_path)
        .with_context(|| format!("Could not create {}", log_path.display()))?;
    let errors = log.try_clone()?;
    let child = Command::new("/usr/local/bin/container")
        .args(KERNEL_INSTALL_ARGS)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(errors))
        .spawn()
        .context("Could not start the Apple Container kernel installer")?;
    fs::write(&pid_file, child.id().to_string())?;
    Ok(true)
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
    use std::time::{SystemTime, UNIX_EPOCH};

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
}
