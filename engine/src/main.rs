use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env,
    fmt::Write as _,
    fs::File,
    io::{ErrorKind, Read},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
mod vm;

/// Keep a bounded amount of runtime output in memory so a chatty command
/// cannot exhaust the engine, while still draining the pipe so the child
/// never blocks on a full buffer.
const OUTPUT_CAP: usize = 512 * 1024;
/// Upper bound for one runtime command. Image pulls and VM-less boot can be
/// slow, but nothing should hang the UI forever.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(600);

fn drain<R: Read>(mut r: R, cap: usize) -> Vec<u8> {
    // Most replies are a few KiB; grow only when a chatty command needs it.
    let mut kept = Vec::with_capacity(cap.min(16 * 1024));
    let mut buf = [0u8; 16 * 1024];
    let mut truncated = false;
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
                truncated |= n > room;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if truncated {
        kept.extend_from_slice(b"\n[output truncated by Kiln]\n");
    }
    kept
}

/// Convert child output without copying valid UTF-8.
fn text(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

fn checked(cmd: &mut Command) -> Result<String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Could not launch {:?}", cmd.get_program()))?;
    let out = child.stdout.take().context("Missing runtime output")?;
    let err = child.stderr.take().context("Missing runtime errors")?;
    let out = thread::spawn(move || drain(out, OUTPUT_CAP));
    let err = thread::spawn(move || drain(err, OUTPUT_CAP));
    let start = Instant::now();
    let mut waited = Duration::ZERO;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > COMMAND_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "Runtime command timed out after {} seconds",
                COMMAND_TIMEOUT.as_secs()
            );
        }
        // Most runtime calls finish in tens of milliseconds, so poll finely
        // at first, then back off to keep long pulls quiet.
        let step = if waited < Duration::from_millis(50) {
            Duration::from_millis(1)
        } else if waited < Duration::from_secs(2) {
            Duration::from_millis(5)
        } else {
            Duration::from_millis(25)
        };
        thread::sleep(step);
        waited += step;
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    ensure!(
        status.success(),
        "{} {}",
        status,
        String::from_utf8_lossy(&stderr).trim()
    );
    Ok(text(stdout))
}

/// Append `s` to `out` as one POSIX shell word. Each embedded single quote
/// closes the word, splices an escaped quote, and reopens it.
fn push_quoted(out: &mut String, s: &str) {
    out.push('\'');
    for (i, part) in s.split('\'').enumerate() {
        if i > 0 {
            out.push_str("'\"'\"'");
        }
        out.push_str(part);
    }
    out.push('\'');
}
fn command(docker: bool, args: &[&str]) -> Result<Command> {
    if docker {
        let mut c = vm::ssh()?;
        // Quote straight into the remote command so each argument does not
        // allocate its own String only to be joined and dropped.
        const PREFIX: &str = "sudo -n docker";
        let mut remote =
            String::with_capacity(PREFIX.len() + args.iter().map(|a| a.len() + 3).sum::<usize>());
        remote.push_str(PREFIX);
        for arg in args {
            remote.push(' ');
            push_quoted(&mut remote, arg);
        }
        c.arg(remote);
        Ok(c)
    } else {
        let mut c = Command::new("/usr/local/bin/container");
        c.args(args);
        Ok(c)
    }
}
fn field<'a>(v: &'a Value, path: &str) -> &'a str {
    v.pointer(path).and_then(Value::as_str).unwrap_or("")
}
fn row(v: &Value, k: &str, d: bool) -> Result<Value> {
    let f = |p| field(v, p);
    let (id, name, source, status, detail) = match (d, k) {
        (false, "containers") => (
            f("/id"),
            f("/id"),
            f("/configuration/image/reference"),
            f("/status/state"),
            f("/status/networks/0/ipv4Address"),
        ),
        (false, "images") => (
            f("/id"),
            f("/configuration/name"),
            f("/variants/0/config/architecture"),
            "",
            f("/configuration/creationDate"),
        ),
        (false, "networks") => (
            f("/id"),
            f("/id"),
            f("/configuration/mode"),
            "",
            f("/status/ipv4Subnet"),
        ),
        (false, "volumes") => (
            f("/id"),
            f("/configuration/name"),
            f("/configuration/format"),
            "",
            f("/configuration/creationDate"),
        ),
        (true, "containers") => (f("/ID"), f("/Names"), f("/Image"), f("/State"), f("/Ports")),
        (true, "images") => (f("/ID"), f("/Repository"), f("/Tag"), "", f("/Size")),
        (true, "networks") => (f("/ID"), f("/Name"), f("/Driver"), "", f("/Scope")),
        (true, "volumes") => (f("/Name"), f("/Name"), f("/Driver"), "", f("/Scope")),
        _ => bail!("Unsupported resource"),
    };
    ensure!(!id.is_empty(), "Unexpected runtime format");
    let mut local_ports = Vec::new();
    let mut detail = detail.to_owned();
    if !d && k == "containers" {
        if let Some(ports) = v
            .pointer("/configuration/publishedPorts")
            .and_then(Value::as_array)
        {
            let mut published = String::new();
            for p in ports {
                if p["hostAddress"] == "127.0.0.1" && p["proto"] == "tcp" {
                    if let Some(port) = p["hostPort"].as_u64().and_then(|p| u16::try_from(p).ok()) {
                        if port > 0 {
                            local_ports.push(port);
                        }
                    }
                }
                if let (Some(host), Some(host_port), Some(port)) = (
                    p["hostAddress"].as_str(),
                    p["hostPort"].as_u64(),
                    p["containerPort"].as_u64(),
                ) {
                    if !published.is_empty() {
                        published.push_str(", ");
                    }
                    let _ = write!(published, "{host}:{host_port} → {port}");
                }
            }
            if !published.is_empty() {
                detail = published;
            }
        }
    }
    Ok(
        json!({"key":id,"name":name,"source":source,"state":status,"detail":detail,"limits":limits(v),"localPorts":local_ports}),
    )
}
fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}
fn tail(limit: Option<&str>) -> Result<u32> {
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
fn stop_time<S: AsRef<str>>(args: &[S]) -> Result<Option<u32>> {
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
fn log_options<S: AsRef<str>>(args: &[S], docker: bool) -> Result<(u32, bool)> {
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
fn log_command<S: AsRef<str>>(docker: bool, args: &[S]) -> Result<Vec<String>> {
    let id = target(args.first().context("Missing argument")?.as_ref())?;
    let (lines, timestamps) = log_options(&args[1..], docker)?;
    let mut cmd = vec!["logs".to_owned(), "-n".to_owned(), lines.to_string()];
    if timestamps {
        cmd.push("--timestamps".to_owned());
    }
    cmd.push(id.to_owned());
    Ok(cmd)
}

/// Map runtime stderr to a stable code so the UI can choose copy without
/// parsing provider text. Pure: the result depends only on the message.
fn error_code(message: &str) -> &'static str {
    let m = message.to_ascii_lowercase();
    let any = |needles: &[&str]| needles.iter().any(|n| m.contains(n));
    if m.contains("timed out") {
        return "timeout";
    }
    if any(&[
        "no such container",
        "no such image",
        "no such network",
        "no such volume",
        "no such object",
        "not found",
        "does not exist",
        "unable to find",
        "unknown container",
        "no container with",
    ]) {
        return "not-found";
    }
    if any(&[
        "is in use",
        "in use by",
        "already in use",
        "being used",
        "is using",
        "active endpoints",
        "has dependent",
        "dependent container",
        "referenced by",
    ]) {
        return "in-use";
    }
    if any(&[
        "running container",
        "container is running",
        "is running",
        "stop the container before",
        "must be stopped",
    ]) {
        return "running";
    }
    if any(&[
        "expected",
        "missing",
        "must be",
        "must not",
        "enter a",
        "choose a",
        "only available",
        "invalid",
        "unknown",
        "unsupported",
        "unrecognized",
    ]) {
        return "invalid";
    }
    "runtime"
}
fn cpu_time(usec: u64) -> String {
    if usec >= 1_000_000 {
        format!("{:.1}s", usec as f64 / 1_000_000.0)
    } else {
        format!("{:.1}ms", usec as f64 / 1000.0)
    }
}
/// Render Apple's JSON stats into one compact line. A reply that is not the
/// JSON shape we understand is an error: sampling the runtime again would
/// cost another full sample without telling us anything new.
fn stats_line(raw: &str) -> Result<String> {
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
fn rejects_json_format(message: &str) -> bool {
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
fn limits(v: &Value) -> String {
    let Some(r) = v.pointer("/configuration/resources") else {
        return String::new();
    };
    let cpus = r["cpus"].as_u64().unwrap_or(0);
    let memory = r["memoryInBytes"].as_u64().unwrap_or(0);
    match (cpus, memory) {
        (0, 0) => String::new(),
        (c, 0) => format!("{c} CPU"),
        (0, m) => human_bytes(m),
        (c, m) => format!("{c} CPU · {}", human_bytes(m)),
    }
}
fn target(s: &str) -> Result<&str> {
    ensure!(
        !s.is_empty() && !s.starts_with('-') && !s.contains(char::is_whitespace),
        "Expected an image or resource name"
    );
    Ok(s)
}
fn publish(spec: &str) -> Result<String> {
    let (host, guest) = spec.split_once(':').context("Enter host:container ports")?;
    let (host, guest) = (host.parse::<u16>()?, guest.parse::<u16>()?);
    ensure!(host > 0 && guest > 0, "Ports must be between 1 and 65535");
    Ok(format!("127.0.0.1:{host}:{guest}"))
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
fn copy_paths(container: &str, source: &str, destination: &str) -> Result<(String, String)> {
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
fn disk_rows(raw: &str) -> Result<Vec<Value>> {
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

fn disk_summary(items: &[Value]) -> String {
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

/// Provider-specific words for removing one resource, plus a stable label
/// used in error messages. Never forces removal: a running container fails.
fn remove_command<'a>(d: bool, kind: &str, id: &'a str) -> Result<(&'static str, Vec<&'a str>)> {
    let (label, mut args) = match (d, kind) {
        (false, "container") => ("container delete", vec!["delete"]),
        (false, "image") => ("image delete", vec!["image", "delete"]),
        (false, "network") => ("network delete", vec!["network", "delete"]),
        (false, "volume") => ("volume delete", vec!["volume", "delete"]),
        (true, "container") => ("container rm", vec!["container", "rm"]),
        (true, "image") => ("image rm", vec!["image", "rm"]),
        (true, "network") => ("network rm", vec!["network", "rm"]),
        (true, "volume") => ("volume rm", vec!["volume", "rm"]),
        _ => bail!("Unsupported resource type"),
    };
    args.push(id);
    Ok((label, args))
}

fn launch<S: AsRef<str>>(args: &[S]) -> Result<Vec<String>> {
    let [name, image, profile, port, network, volume, folder, command @ ..] = args else {
        bail!("Missing launch settings")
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
        ensure!(!volume.contains([',', '/']), "Enter a named volume");
        cmd.extend([
            "--mount".into(),
            format!("type=volume,source={},target=/data", target(volume)?),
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
    cmd.push(target(image.as_ref())?.into());
    cmd.extend(command.iter().map(|s| s.as_ref().to_owned()));
    Ok(cmd)
}

fn run(args: &[String]) -> Result<Value> {
    let [provider, action, rest @ ..] = args else {
        bail!("Expected engine and action")
    };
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
            let items = if d {
                raw.lines()
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        serde_json::from_str(s)
                            .with_context(|| "Unexpected runtime format")
                            .and_then(|v| row(&v, action, d))
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                let data: Vec<Value> = serde_json::from_str(&raw)?;
                data.iter()
                    .map(|v| row(v, action, d))
                    .collect::<Result<Vec<_>>>()?
            };
            return Ok(json!({"items": items}));
        }
        "boot" if d => vm::start()?,
        "boot" => call(
            "system start",
            &["system", "start", "--enable-kernel-install"],
        )?,
        "shutdown" if d => checked(vm::ssh()?.arg("sudo -n systemctl poweroff"))
            .with_context(|| format!("{runtime} systemctl poweroff"))?,
        "shutdown" => call("system stop", &["system", "stop"])?,
        "pull" => call("image pull", &["image", "pull", arg(0)?])?,
        "create-volume" => call("volume create", &["volume", "create", arg(0)?])?,
        "create-network" => call("network create", &["network", "create", arg(0)?])?,
        "launch" if !d => {
            let flags = launch(rest)?;
            call("run", &flags.iter().map(String::as_str).collect::<Vec<_>>())?
        }
        "usage" => call("stats", &["stats", "--no-stream"])?,
        "run" | "run-published" => {
            let mut cmd = vec!["run", "-d", "--name", arg(0)?];
            let mut offset = 2;
            let binding;
            if action == "run-published" {
                ensure!(!d, "Host publishing is only available with Apple Container");
                binding = publish(arg(2)?)?;
                cmd.extend(["-p", &binding]);
                offset += 1;
            }
            cmd.push(arg(1)?);
            cmd.extend(rest[offset..].iter().map(String::as_str));
            call("run", &cmd)?
        }
        "stop" => {
            let id = arg(0)?;
            match stop_time(&rest[1..])? {
                Some(seconds) => {
                    let seconds = seconds.to_string();
                    call("stop", &["stop", "--time", &seconds, id])?
                }
                None => call("stop", &["stop", id])?,
            }
        }
        "start" | "inspect" | "kill" => call(action, &[action, arg(0)?])?,
        "delete" => {
            let (label, cmd) = remove_command(d, arg(0)?, arg(1)?)?;
            call(label, &cmd)?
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
                return Ok(json!({"items": items, "output": output}));
            }
            call("system df", &["system", "df"])?
        }
        "restart" => {
            let id = arg(0)?;
            call("stop", &["stop", id])?;
            call("start", &["start", id])?
        }
        "logs" => {
            let cmd = log_command(d, rest)?;
            call("logs", &cmd.iter().map(String::as_str).collect::<Vec<_>>())?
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
        "exec" => {
            ensure!(rest.len() == 2, "Expected exactly one command string");
            ensure!(!rest[1].trim().is_empty(), "Missing command");
            call("exec", &["exec", arg(0)?, "sh", "-c", rest[1].as_str()])?
        }
        "compose" if d => {
            let file = File::open(rest.first().context("Select a Compose file")?)?;
            let project = arg(1)?;
            let verb = arg(2)?;
            ensure!(
                matches!(verb, "up" | "stop" | "ps" | "config"),
                "Unsupported Compose action"
            );
            let mut cmd = vec!["compose", "-p", project, "-f", "-", verb];
            if verb == "up" {
                cmd.push("-d")
            }
            checked(command(true, &cmd)?.stdin(file)).with_context(|| "docker compose")?
        }
        _ => bail!("Unsupported action"),
    };
    Ok(json!({"output":text}))
}
fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    match run(&args) {
        Ok(v) => println!("{v}"),
        Err(e) => {
            let message = format!("{e:#}");
            let code = error_code(&message);
            println!("{}", json!({"error": message, "code": code}));
            std::process::exit(1)
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn quote(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        push_quoted(&mut out, s);
        out
    }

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
    fn apple() {
        let r=row(&json!({"id":"api","configuration":{"image":{"reference":"redis"}},"status":{"state":"running"}}),"containers",false).unwrap();
        assert_eq!(r["source"], "redis");
        assert_eq!(r["state"], "running");
    }
    #[test]
    fn docker() {
        let r = row(
            &json!({"ID":"abc","Names":"db","State":"exited"}),
            "containers",
            true,
        )
        .unwrap();
        assert_eq!(r["name"], "db");
    }
    #[test]
    fn port_details() {
        let data = json!({"id":"web","configuration":{"publishedPorts":[{"hostAddress":"127.0.0.1","hostPort":8080,"containerPort":80}]}});
        assert_eq!(
            row(&data, "containers", false).unwrap()["detail"],
            "127.0.0.1:8080 → 80"
        );
    }
    #[test]
    fn ports() {
        assert_eq!(publish("8080:80").unwrap(), "127.0.0.1:8080:80");
        for bad in ["80", "0:80", "0.0.0.0:80:80", "65536:80"] {
            assert!(publish(bad).is_err());
        }
    }
    #[test]
    fn removal_commands() {
        assert_eq!(
            remove_command(false, "container", "web").unwrap(),
            ("container delete", vec!["delete", "web"])
        );
        assert_eq!(
            remove_command(false, "image", "nginx").unwrap(),
            ("image delete", vec!["image", "delete", "nginx"])
        );
        assert_eq!(
            remove_command(false, "network", "dev").unwrap(),
            ("network delete", vec!["network", "delete", "dev"])
        );
        assert_eq!(
            remove_command(true, "volume", "data").unwrap(),
            ("volume rm", vec!["volume", "rm", "data"])
        );
        assert_eq!(
            remove_command(true, "container", "db").unwrap(),
            ("container rm", vec!["container", "rm", "db"])
        );
        for kind in ["runtime", "", "--force"] {
            assert!(remove_command(false, kind, "x").is_err());
        }
    }
    #[test]
    fn rows_for_each_resource() {
        let image = row(
            &json!({"id":"sha256:1","configuration":{"name":"alpine:3.22","creationDate":"2026-01-01"}}),
            "images",
            false,
        )
        .unwrap();
        assert_eq!(image["name"], "alpine:3.22");
        let network = row(
            &json!({"id":"dev","configuration":{"mode":"nat"},"status":{"ipv4Subnet":"192.168.64.0/24"}}),
            "networks",
            false,
        )
        .unwrap();
        assert_eq!(network["detail"], "192.168.64.0/24");
        let volume = row(
            &json!({"id":"data","configuration":{"name":"data","format":"ext4"}}),
            "volumes",
            false,
        )
        .unwrap();
        assert_eq!(volume["source"], "ext4");
        let docker_volume = row(
            &json!({"Name":"cache","Driver":"local","Scope":"local"}),
            "volumes",
            true,
        )
        .unwrap();
        assert_eq!(docker_volume["name"], "cache");
    }
    #[test]
    fn multiple_ports() {
        let data = json!({"id":"web","configuration":{"publishedPorts":[
            {"hostAddress":"127.0.0.1","hostPort":8080,"containerPort":80,"proto":"tcp"},
            {"hostAddress":"127.0.0.1","hostPort":8443,"containerPort":443,"proto":"tcp"},
            {"hostAddress":"0.0.0.0","hostPort":9000,"containerPort":9000,"proto":"tcp"}
        ]}});
        let r = row(&data, "containers", false).unwrap();
        assert_eq!(
            r["detail"],
            "127.0.0.1:8080 → 80, 127.0.0.1:8443 → 443, 0.0.0.0:9000 → 9000"
        );
        assert_eq!(r["localPorts"], json!([8080, 8443]));
    }
    #[test]
    fn resource_limits() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512 * 1024 * 1024), "512 MiB");
        assert_eq!(human_bytes(1_073_741_824), "1 GiB");
        assert_eq!(
            limits(&json!({"configuration":{"resources":{"cpus":2,"memoryInBytes":536870912}}})),
            "2 CPU · 512 MiB"
        );
        assert_eq!(
            limits(&json!({"configuration":{"resources":{"cpus":1}}})),
            "1 CPU"
        );
        assert_eq!(limits(&json!({"configuration":{}})), "");
        let r = row(&json!({"id":"web","configuration":{"resources":{"cpus":4,"memoryInBytes":1073741824},"publishedPorts":[{"hostAddress":"127.0.0.1","hostPort":8080,"containerPort":80}]}}),"containers",false).unwrap();
        assert_eq!(r["detail"], "127.0.0.1:8080 → 80");
        assert_eq!(r["limits"], "4 CPU · 1 GiB");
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
    fn error_codes() {
        for (message, code) in [
            (
                "Error response from daemon: No such container: web",
                "not-found",
            ),
            ("Error: no such image: nginx", "not-found"),
            (
                "You cannot remove a running container abc. Stop the container before attempting removal or force remove",
                "running",
            ),
            ("Container 'web' is running", "running"),
            (
                "conflict: unable to delete abc (must force) - image is being used by running container def",
                "in-use",
            ),
            (
                "remove data: volume is in use - [abc]",
                "in-use",
            ),
            ("network dev has active endpoints", "in-use"),
            ("Runtime command timed out after 600 seconds", "timeout"),
            ("invalid reference format", "invalid"),
            ("something odd happened", "runtime"),
        ] {
            assert_eq!(error_code(message), code, "{message}");
        }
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
    #[test]
    fn lossless_text() {
        assert_eq!(text(b"hello".to_vec()), "hello");
        assert!(text(vec![0xff, b'a']).contains('\u{fffd}'));
    }
    #[test]
    fn bounded_output() {
        use std::io::Cursor;
        let small = drain(Cursor::new(b"hello"), 16);
        assert_eq!(small, b"hello");
        let big = vec![b'x'; 64];
        let kept = drain(Cursor::new(big), 16);
        assert!(kept.starts_with(b"xxxxxxxxxxxxxxxx"));
        assert!(String::from_utf8_lossy(&kept).contains("truncated"));
    }
    #[test]
    fn validation() {
        assert!(target("--privileged").is_err());
        assert!(target("").is_err());
        assert!(row(&json!({}), "containers", false).is_err());
        assert_eq!(quote("it's"), "'it'\"'\"'s'");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("'"), "''\"'\"''");
    }
    #[test]
    fn apple_command_arguments() {
        let cmd = command(false, &["ls", "-a"]).unwrap();
        assert_eq!(cmd.get_program(), "/usr/local/bin/container");
        assert_eq!(
            cmd.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["ls", "-a"]
        );
    }
}
