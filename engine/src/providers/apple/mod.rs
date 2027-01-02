mod launch;
#[cfg(test)]
mod tests;

pub(crate) use launch::launch;

use crate::{
    engine::{
        model::{human_bytes, target},
        output::checked,
    },
    providers::command,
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
/// ASCII case-insensitive substring test with no lowercased copy of the
/// haystack. Equivalent to searching a `to_ascii_lowercase()` copy because
/// the needles are ASCII and only ASCII bytes are folded.
pub(crate) fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return true;
    }
    needle.len() <= haystack.len()
        && haystack
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

pub(crate) fn rejects_json_format(message: &str) -> bool {
    contains_ascii_ci(message, "format")
        && [
            "unknown",
            "unsupported",
            "not supported",
            "unrecognized",
            "invalid",
        ]
        .iter()
        .any(|word| contains_ascii_ci(message, word))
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
    let mut rows = Vec::with_capacity(3);
    for (key, label) in [
        ("images", "Images"),
        ("containers", "Containers"),
        ("volumes", "Volumes"),
    ] {
        let Some(value) = object.get(key) else {
            continue;
        };
        let n = |field: &str| value.get(field).and_then(Value::as_u64).unwrap_or(0);
        let size = n("sizeInBytes");
        let reclaimable = n("reclaimable");
        rows.push(json!({
            "key": key,
            "name": label,
            "total": n("total"),
            "active": n("active"),
            "size": size,
            "reclaimable": reclaimable,
            "sizeText": human_bytes(size),
            "reclaimableText": human_bytes(reclaimable),
        }));
    }
    ensure!(!rows.is_empty(), "Unexpected runtime format");
    Ok(rows)
}

pub(crate) fn disk_summary(items: &[Value]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for (index, row) in items.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let name = row["name"].as_str().unwrap_or("");
        let size = row["size"].as_u64().unwrap_or(0);
        let reclaimable = row["reclaimable"].as_u64().unwrap_or(0);
        let _ = write!(
            out,
            "{name}: {} used · {} reclaimable",
            human_bytes(size),
            human_bytes(reclaimable)
        );
    }
    out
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
