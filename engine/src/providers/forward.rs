//! Host port forwarding for the Docker guest.
//!
//! QEMU's slirp netdev owns every host listener, so forwards are added and
//! removed through the QMP monitor rather than by Kiln binding the port
//! itself. The ledger at `~/.kiln/forwards.json` is the durable record: it
//! survives VM restarts, while the slirp entries do not.

use super::vm;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::{fs::OpenOptionsExt, net::UnixStream},
    path::Path,
    time::Duration,
};

const LEDGER: &str = "forwards.json";
const PROTO: &str = "tcp";
const QMP_TIMEOUT: Duration = Duration::from_secs(5);
/// One QMP reply line is a few hundred bytes; anything larger is a broken peer
/// and must not grow the engine without bound.
const MAX_REPLY: u64 = 64 * 1024;
/// QEMU may still be creating `qmp.sock` right after `-daemonize` returns.
const CONNECT_ATTEMPTS: usize = 20;
const CONNECT_DELAY: Duration = Duration::from_millis(50);

/// One published port. `container` is the Docker name and `container_id` the
/// id Docker returned, so a stop/delete by either identifier finds the row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Forward {
    pub container: String,
    pub container_id: String,
    pub host_port: u16,
    pub guest_port: u16,
}

/// Reject ports that must never become host listeners. Loopback is a
/// constant elsewhere; this only guards the numbers.
pub(crate) fn validate_ports(host: u16, guest: u16) -> Result<()> {
    ensure!(
        host >= 1024,
        "Host ports must be 1024 or higher (got {host})"
    );
    ensure!(
        guest >= 1024,
        "Guest ports must be 1024 or higher (got {guest})"
    );
    ensure!(
        host != vm::SSH_PORT,
        "Host port {} is reserved for SSH",
        vm::SSH_PORT
    );
    ensure!(
        !matches!(guest, 2375 | 2376),
        "Guest port {guest} is reserved for the Docker API"
    );
    Ok(())
}

/// A short-lived bind is the cheapest way to report a host conflict before
/// QEMU tries and fails with a vaguer monitor error. It is racy by nature, so
/// the QMP error is still authoritative.
pub(crate) fn ensure_host_port(host: u16) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", host))
        .with_context(|| format!("Host port {host} is already in use"))?;
    drop(listener);
    Ok(())
}

/// Reserve `host` for a container unless another container already owns it.
pub(crate) fn allocate(entries: &[Forward], host: u16, guest: u16, container: &str) -> Result<()> {
    validate_ports(host, guest)?;
    if let Some(owner) = entries.iter().find(|entry| {
        entry.host_port == host && !(entry.container == container && entry.guest_port == guest)
    }) {
        bail!("Host port {host} is already in use by {}", owner.container);
    }
    Ok(())
}

fn valid_container(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-') && !value.contains(char::is_whitespace)
}

/// Parse the ledger, dropping any row that could not safely become a host
/// listener. A corrupt file therefore degrades to "no forwards" instead of
/// failing every VM action.
pub(crate) fn parse_ledger(raw: &str) -> Vec<Forward> {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(rows) = value.get("forwards").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut entries: Vec<Forward> = Vec::new();
    for row in rows {
        let container = row.get("container").and_then(Value::as_str).unwrap_or("");
        if !valid_container(container) {
            continue;
        }
        if row.get("proto").and_then(Value::as_str) != Some(PROTO) {
            continue;
        }
        let id = row.get("containerId").and_then(Value::as_str).unwrap_or("");
        let (Some(host), Some(guest)) = (
            row.get("hostPort").and_then(Value::as_u64),
            row.get("guestPort").and_then(Value::as_u64),
        ) else {
            continue;
        };
        let (Ok(host), Ok(guest)) = (u16::try_from(host), u16::try_from(guest)) else {
            continue;
        };
        if validate_ports(host, guest).is_err() {
            continue;
        }
        // One owner per host port, and one row per container port.
        if entries.iter().any(|entry| entry.host_port == host)
            || entries
                .iter()
                .any(|entry| entry.container == container && entry.guest_port == guest)
        {
            continue;
        }
        entries.push(Forward {
            container: container.to_owned(),
            container_id: id.to_owned(),
            host_port: host,
            guest_port: guest,
        });
    }
    entries
}

pub(crate) fn render_ledger(entries: &[Forward]) -> String {
    let forwards: Vec<Value> = entries
        .iter()
        .map(|entry| {
            json!({
                "provider": "docker",
                "container": entry.container,
                "containerId": entry.container_id,
                "hostPort": entry.host_port,
                "guestPort": entry.guest_port,
                "proto": PROTO,
            })
        })
        .collect();
    json!({ "forwards": forwards }).to_string()
}

pub(crate) fn load(home: &Path) -> Vec<Forward> {
    fs::read_to_string(home.join(LEDGER))
        .map(|raw| parse_ledger(&raw))
        .unwrap_or_default()
}

/// Write the ledger atomically enough for a single-user app: create with
/// `0600`, force the mode even on an existing file, then flush to disk.
pub(crate) fn save(home: &Path, entries: &[Forward]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = home.join(LEDGER);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("Could not write {}", path.display()))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(render_ledger(entries).as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

fn owned_by(entry: &Forward, container: &str) -> bool {
    entry.container == container
        || (!entry.container_id.is_empty()
            && (entry.container_id == container
                || entry.container_id.starts_with(container)
                || container.starts_with(&entry.container_id)))
}

// ---------------------------------------------------------------------------
// QMP
// ---------------------------------------------------------------------------

/// HMP is the only stable way to mutate slirp forwards. Every value below is
/// an integer or a constant, so no user text reaches the monitor language.
pub(crate) fn hmp_add(netdev: &str, host: u16, guest: u16) -> String {
    format!("hostfwd_add {netdev} tcp:127.0.0.1:{host}-:{guest}")
}

pub(crate) fn hmp_remove(netdev: &str, host: u16) -> String {
    format!("hostfwd_remove {netdev} tcp:127.0.0.1:{host}")
}

pub(crate) fn capabilities_request() -> Value {
    json!({ "execute": "qmp_capabilities" })
}

pub(crate) fn hmp_request(command_line: &str) -> Value {
    json!({
        "execute": "human-monitor-command",
        "arguments": { "command-line": command_line },
    })
}

/// Parse one QMP line. `Ok(None)` means a greeting or an asynchronous event,
/// which callers skip; `Ok(Some(_))` is the command's `return`; an `error`
/// object becomes the error, verbatim.
pub(crate) fn parse_reply(line: &str) -> Result<Option<Value>> {
    let line = line.trim();
    ensure!(!line.is_empty(), "Empty QMP reply");
    let value: Value = serde_json::from_str(line).context("Unexpected QMP reply")?;
    if value.get("QMP").is_some() || value.get("event").is_some() {
        return Ok(None);
    }
    if let Some(error) = value.get("error") {
        let message = error
            .get("desc")
            .and_then(Value::as_str)
            .or_else(|| error.get("class").and_then(Value::as_str))
            .unwrap_or("QMP command failed");
        bail!("{message}");
    }
    value
        .get("return")
        .cloned()
        .map(Some)
        .context("Unexpected QMP reply")
}

/// HMP reports failures as non-empty text in the `return` field, with an empty
/// string on success.
pub(crate) fn hmp_output(value: &Value) -> Result<&str> {
    let text = value.as_str().context("Unexpected QMP monitor reply")?;
    ensure!(text.trim().is_empty(), "{}", text.trim());
    Ok(text)
}

fn connect(home: &Path) -> Result<UnixStream> {
    let path = home.join("qmp.sock");
    let mut last = None;
    for attempt in 0..CONNECT_ATTEMPTS {
        match UnixStream::connect(&path) {
            Ok(stream) => return Ok(stream),
            Err(error) => {
                last = Some(error);
                if attempt + 1 < CONNECT_ATTEMPTS {
                    std::thread::sleep(CONNECT_DELAY);
                }
            }
        }
    }
    let error = last.context("QMP is unavailable")?;
    Err(error).with_context(|| "Start the Docker VM first")
}

fn read_reply<R: BufRead>(reader: &mut R) -> Result<String> {
    let mut line = String::new();
    let read = reader
        .by_ref()
        .take(MAX_REPLY)
        .read_line(&mut line)
        .context("Could not read QMP reply")?;
    ensure!(read > 0, "QMP closed the connection");
    ensure!(
        line.ends_with('\n') || line.len() < MAX_REPLY as usize,
        "QMP reply is too large"
    );
    Ok(line)
}

fn write_request<W: Write>(writer: &mut W, request: &Value) -> Result<()> {
    let mut line = serde_json::to_string(request)?;
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .context("Could not write QMP request")?;
    writer.flush().context("Could not write QMP request")?;
    Ok(())
}

fn exchange<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    request: &Value,
) -> Result<Value> {
    write_request(writer, request)?;
    loop {
        let line = read_reply(reader)?;
        if let Some(value) = parse_reply(&line)? {
            return Ok(value);
        }
    }
}

fn hmp(command_line: &str) -> Result<()> {
    // One command through the shared session path: same connect, greeting,
    // capabilities exchange and reply check as the batched callers, instead
    // of a second hand-rolled handshake that could drift from it.
    let mut results = hmp_session(&[command_line.to_owned()], true)?;
    match results.pop() {
        Some(result) => result,
        None => bail!("QMP session returned no outcome"),
    }
}

/// Send HMP commands over one QMP session, one outcome per command. Opening
/// the monitor costs a socket, a greeting and a capabilities exchange, so a
/// container with several forwards must not pay that once per port.
///
/// The outer error means no command could be attempted (connect, greeting or
/// capabilities failed); an inner error is that command's own HMP failure.
/// `stop_on_error` ends the session at the first failure, so no later command
/// changes the guest when a caller needs all-or-nothing ordering.
pub(crate) fn add_forwards(ports: &[(u16, u16)]) -> Result<()> {
    if ports.is_empty() {
        return Ok(());
    }
    let commands: Vec<String> = ports
        .iter()
        .map(|(host, guest)| format!("hostfwd_add tcp:127.0.0.1:{host}-:{guest}"))
        .collect();
    let results = hmp_session(&commands, true)?;
    for result in results {
        result?;
    }
    Ok(())
}

pub(crate) fn remove_forwards(host_ports: &[u16]) {
    if host_ports.is_empty() {
        return;
    }
    let commands: Vec<String> = host_ports
        .iter()
        .map(|host| format!("hostfwd_remove tcp:127.0.0.1:{host}"))
        .collect();
    let _ = hmp_session(&commands, false);
}

fn hmp_session(commands: &[String], stop_on_error: bool) -> Result<Vec<Result<()>>> {
    if commands.is_empty() {
        return Ok(Vec::new());
    }
    let home = vm::root()?;
    let stream = connect(&home)?;
    stream.set_read_timeout(Some(QMP_TIMEOUT))?;
    stream.set_write_timeout(Some(QMP_TIMEOUT))?;
    let mut writer = stream.try_clone().context("Could not open QMP")?;
    let mut reader = BufReader::new(stream);
    let greeting = read_reply(&mut reader)?;
    ensure!(parse_reply(&greeting)?.is_none(), "Unexpected QMP greeting");
    exchange(&mut reader, &mut writer, &capabilities_request())?;
    let mut results = Vec::with_capacity(commands.len());
    for command in commands {
        let result = exchange(&mut reader, &mut writer, &hmp_request(command))
            .and_then(|reply| hmp_output(&reply).map(|_| ()));
        let failed = result.is_err();
        results.push(result);
        if failed && stop_on_error {
            break;
        }
    }
    Ok(results)
}

/// Run several HMP commands over one session. `strict` stops at the first
/// failure; otherwise every command is attempted and the first error is
/// returned at the end (the caller may ignore it for best-effort teardown).
fn hmp_many(commands: &[String], strict: bool) -> Result<()> {
    let mut first_error = None;
    for result in hmp_session(commands, strict)? {
        match result {
            Ok(()) => {}
            Err(error) if strict => return Err(error),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// One HMP line per forward, adding when `add` and removing otherwise.
fn forward_commands(entries: &[Forward], add: bool) -> Vec<String> {
    entries
        .iter()
        .map(|entry| {
            if add {
                hmp_add(vm::NETDEV, entry.host_port, entry.guest_port)
            } else {
                hmp_remove(vm::NETDEV, entry.host_port)
            }
        })
        .collect()
}

pub(crate) fn add_forward(host: u16, guest: u16) -> Result<()> {
    validate_ports(host, guest)?;
    hmp(&hmp_add(vm::NETDEV, host, guest))
}

pub(crate) fn remove_forward(host: u16) -> Result<()> {
    hmp(&hmp_remove(vm::NETDEV, host))
}

// ---------------------------------------------------------------------------
// Ledger + slirp lifecycle
// ---------------------------------------------------------------------------

/// Drop the host listener but keep the assignment, so a later start reuses the
/// same port.
pub(crate) fn deactivate(container: &str) -> Result<()> {
    let home = vm::root()?;
    let owned: Vec<Forward> = load(&home)
        .into_iter()
        .filter(|entry| owned_by(entry, container))
        .collect();
    // Nothing to tear down is the common case, and it must not pay for a QMP
    // probe (a socket connect plus a liveness check) just to learn that.
    if owned.is_empty() || !vm::is_running() {
        return Ok(());
    }
    let _ = hmp_many(&forward_commands(&owned, false), false);
    Ok(())
}

/// Keep ledger rows addressable after a rename. Rows can be matched by either
/// the old name or container id, mirroring `owned_by`. Returns whether the
/// ledger changed so callers can skip rewriting a clean file.
pub(crate) fn rename_entries(entries: &mut [Forward], old: &str, new: &str) -> bool {
    let mut changed = false;
    for entry in entries.iter_mut().filter(|entry| owned_by(entry, old)) {
        if entry.container != new {
            entry.container = new.to_owned();
            changed = true;
        }
    }
    changed
}

/// Rename a container's rows in the forward ledger. The host listeners stay
/// untouched; only the name used for later activate/forget calls changes.
pub(crate) fn rename(container: &str, new_name: &str) -> Result<()> {
    let home = vm::root()?;
    let mut entries = load(&home);
    if rename_entries(&mut entries, container, new_name) {
        save(&home, &entries)?;
    }
    Ok(())
}

/// Forget a container entirely: remove its listeners and its ledger rows.
pub(crate) fn forget(container: &str) -> Result<()> {
    let home = vm::root()?;
    let entries = load(&home);
    let (owned, kept): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|entry| owned_by(entry, container));
    if owned.is_empty() {
        return Ok(());
    }
    if vm::is_running() {
        let _ = hmp_many(&forward_commands(&owned, false), false);
    }
    save(&home, &kept)
}

/// Re-add the listeners a stopped container still owns in the ledger.
pub(crate) fn activate(container: &str) -> Result<()> {
    let home = vm::root()?;
    let owned: Vec<Forward> = load(&home)
        .into_iter()
        .filter(|entry| owned_by(entry, container))
        .collect();
    if owned.is_empty() || !vm::is_running() {
        return Ok(());
    }
    hmp_many(&forward_commands(&owned, true), true)
}

/// Replay the ledger onto a freshly booted QEMU. A forward that can no longer
/// bind is stale and is dropped instead of failing the boot.
pub(crate) fn restore(home: &Path) -> Result<()> {
    let entries = load(home);
    if entries.is_empty() || !vm::is_running() {
        return Ok(());
    }
    // One monitor session for the whole ledger. A row whose add fails (the
    // port no longer binds) is dropped; a dead session drops all of them,
    // matching the old per-row best-effort behaviour.
    let kept = match hmp_session(&forward_commands(&entries, true), false) {
        Ok(results) => keep_restored(entries, results),
        Err(_) => Vec::new(),
    };
    save(home, &kept)
}

/// Pair ledger rows with one HMP outcome each and keep the rows that were
/// re-added. Split out so the pairing is testable without a live monitor.
fn keep_restored(entries: Vec<Forward>, results: Vec<Result<()>>) -> Vec<Forward> {
    entries
        .into_iter()
        .zip(results)
        .filter_map(|(entry, result)| result.ok().map(|()| entry))
        .collect()
}

/// Container names and Compose project names currently known to the guest.
/// A ledger row is live when it names either: standalone containers use the
/// container name, Compose forwards use the project name.
fn live_owners() -> Option<(Vec<String>, Vec<String>)> {
    let mut command = vm::ssh().ok()?;
    command.arg(
        r#"sudo -n docker ps -a --format '{{.Names}}|{{.Label "com.docker.compose.project"}}'"#,
    );
    let output = crate::engine::output::checked(&mut command).ok()?;
    let mut names = Vec::new();
    let mut projects = Vec::new();
    for line in output.lines() {
        let (name, project) = line.trim().split_once('|').unwrap_or((line.trim(), ""));
        if !name.is_empty() {
            names.push(name.to_owned());
        }
        if !project.is_empty() {
            projects.push(project.to_owned());
        }
    }
    Some((names, projects))
}

/// Remove ledger rows whose container or Compose project no longer exists. On
/// a running VM this also tears down any listener the stale row still owns.
///
/// Returns whether the guest answered the listing: when it did, the caller
/// already knows Docker is up and needs no second SSH probe.
pub(crate) fn reconcile(home: &Path) -> Result<bool> {
    let Some((names, projects)) = live_owners() else {
        return Ok(false);
    };
    let entries = load(home);
    let (kept, stale): (Vec<_>, Vec<_>) = entries.into_iter().partition(|entry| {
        names.iter().any(|name| name == &entry.container)
            || projects.iter().any(|project| project == &entry.container)
    });
    if stale.is_empty() {
        return Ok(true);
    }
    // Best effort: a failed removal is ignored, as it was per row before.
    let _ = hmp_session(&forward_commands(&stale, false), false);
    save(home, &kept)?;
    Ok(true)
}

/// Plan the host-port assignments for one Compose project.
///
/// A row that already forwards a still-published guest port keeps its host
/// port, so an `up` never moves a URL that already worked. A new guest port
/// prefers its own number when that is free and falls back to `fallback`.
/// Rows for guest ports that are no longer published are returned separately
/// so the caller can tear their listeners down.
pub(crate) fn plan_project(
    entries: &[Forward],
    project: &str,
    published: &[u16],
    mut is_free: impl FnMut(u16) -> bool,
    mut fallback: impl FnMut() -> Result<u16>,
) -> Result<(Vec<Forward>, Vec<Forward>)> {
    let mut planned: Vec<Forward> = Vec::new();
    let mut stale: Vec<Forward> = Vec::new();
    for entry in entries.iter().filter(|entry| entry.container == project) {
        if published.contains(&entry.guest_port)
            && !planned
                .iter()
                .any(|kept| kept.guest_port == entry.guest_port)
        {
            planned.push(entry.clone());
        } else {
            stale.push(entry.clone());
        }
    }
    for &guest in published {
        if planned.iter().any(|entry| entry.guest_port == guest) {
            continue;
        }
        let host = if is_free(guest) && !planned.iter().any(|entry| entry.host_port == guest) {
            guest
        } else {
            let mut chosen = None;
            for _ in 0..100 {
                let candidate = fallback()?;
                if !planned.iter().any(|entry| entry.host_port == candidate) {
                    chosen = Some(candidate);
                    break;
                }
            }
            chosen.context("Could not allocate a host port for the Compose project")?
        };
        validate_ports(host, guest)
            .with_context(|| format!("Cannot forward published port {guest}"))?;
        planned.push(Forward {
            container: project.to_owned(),
            container_id: String::new(),
            host_port: host,
            guest_port: guest,
        });
    }
    Ok((planned, stale))
}

/// A free loopback port the kernel hands out, used when the guest port itself
/// is taken.
fn ephemeral_host_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).context("Could not allocate a host port")?;
    let port = listener
        .local_addr()
        .context("Could not allocate a host port")?
        .port();
    Ok(port)
}

/// Bring the ledger and slirp forwards in line with a Compose project's
/// currently published ports. New listeners are added before stale ones are
/// removed, and a failure rolls back only the listeners this call added.
pub(crate) fn sync_project(home: &Path, project: &str, published: &[u16]) -> Result<Vec<Forward>> {
    if !vm::is_running() {
        return Ok(Vec::new());
    }
    let entries = load(home);
    let (planned, stale) = plan_project(
        &entries,
        project,
        published,
        |port| ensure_host_port(port).is_ok(),
        ephemeral_host_port,
    )?;
    let missing: Vec<&Forward> = planned
        .iter()
        .filter(|entry| {
            !entries.iter().any(|old| {
                old.container == project
                    && old.host_port == entry.host_port
                    && old.guest_port == entry.guest_port
            })
        })
        .collect();
    let commands: Vec<String> = missing
        .iter()
        .map(|entry| hmp_add(vm::NETDEV, entry.host_port, entry.guest_port))
        .collect();
    // Stop at the first failed add and roll back only the listeners this call
    // added, exactly as the per-port loop did.
    let mut added: Vec<Forward> = Vec::new();
    for (entry, result) in missing.into_iter().zip(hmp_session(&commands, true)?) {
        if let Err(error) = result {
            let _ = hmp_session(&forward_commands(&added, false), false);
            return Err(error);
        }
        added.push(entry.clone());
    }
    // Only after every new listener exists: tear down ports the project no
    // longer publishes. A stale row whose host port was just reused is kept
    // out of this so the new forward is not removed by mistake.
    let stale: Vec<Forward> = stale
        .into_iter()
        .filter(|entry| !planned.iter().any(|new| new.host_port == entry.host_port))
        .collect();
    let _ = hmp_session(&forward_commands(&stale, false), false);
    let mut ledger: Vec<Forward> = entries
        .into_iter()
        .filter(|entry| entry.container != project)
        .collect();
    ledger.extend(planned.iter().cloned());
    save(home, &ledger)?;
    Ok(planned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn entry(container: &str, host: u16, guest: u16) -> Forward {
        Forward {
            container: container.to_owned(),
            container_id: format!("{container}-id"),
            host_port: host,
            guest_port: guest,
        }
    }

    fn temp_home(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "kiln-forward-{}-{label}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ports_are_guarded() {
        assert!(validate_ports(1024, 1024).is_ok());
        for (host, guest) in [
            (80, 8080),
            (8080, 80),
            (vm::SSH_PORT, 8080),
            (8080, 2375),
            (8080, 2376),
        ] {
            assert!(
                validate_ports(host, guest).is_err(),
                "{host}:{guest} should be rejected"
            );
        }
    }

    #[test]
    fn allocation_refuses_a_taken_host_port() {
        let entries = [entry("web", 18080, 8080)];
        assert!(allocate(&entries, 18080, 9090, "db").is_err());
        assert!(allocate(&entries, 18080, 8080, "web").is_ok());
        assert!(allocate(&entries, 18081, 9090, "db").is_ok());
        assert!(allocate(&entries, 80, 8080, "db").is_err());
    }

    #[test]
    fn ledger_round_trips_and_filters_bad_rows() {
        let entries = [entry("web", 18080, 8080), entry("db", 18081, 5432)];
        let raw = render_ledger(&entries);
        assert_eq!(parse_ledger(&raw), entries);
        assert!(raw.contains("\"proto\":\"tcp\""));
        assert!(raw.contains("\"provider\":\"docker\""));

        let mixed = json!({"forwards": [
            {"container":"ok","hostPort":18082,"guestPort":8080,"proto":"tcp"},
            {"container":"udp","hostPort":18083,"guestPort":8080,"proto":"udp"},
            {"container":"low","hostPort":80,"guestPort":8080,"proto":"tcp"},
            {"container":"zero","hostPort":0,"guestPort":8080,"proto":"tcp"},
            {"container":"dupe","hostPort":18082,"guestPort":9090,"proto":"tcp"},
            {"container":"-flag","hostPort":18084,"guestPort":8080,"proto":"tcp"},
            {"container":"wide","hostPort":70000,"guestPort":8080,"proto":"tcp"}
        ]});
        let parsed = parse_ledger(&mixed.to_string());
        assert_eq!(
            parsed,
            [Forward {
                container: "ok".to_owned(),
                container_id: String::new(),
                host_port: 18082,
                guest_port: 8080,
            }]
        );
        assert!(parse_ledger("not json").is_empty());
        assert!(parse_ledger("{}").is_empty());
    }

    #[test]
    fn ledger_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_home("mode");
        save(&home, &[entry("web", 18080, 8080)]).unwrap();
        let mode = fs::metadata(home.join(LEDGER))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(load(&home), [entry("web", 18080, 8080)]);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn rename_updates_ledger_rows_by_name_or_id() {
        let mut entries = [
            entry("web", 18080, 8080),
            entry("db", 18081, 5432),
            Forward {
                container: "api".to_owned(),
                container_id: "abc123def".to_owned(),
                host_port: 18082,
                guest_port: 8080,
            },
        ];
        assert!(rename_entries(&mut entries, "web", "frontend"));
        assert_eq!(entries[0].container, "frontend");
        assert_eq!(entries[1].container, "db");
        assert!(!rename_entries(&mut entries, "missing", "other"));
        assert!(rename_entries(&mut entries, "abc123", "gateway"));
        assert_eq!(entries[2].container, "gateway");
        assert_eq!(entries[2].container_id, "abc123def");
        assert!(!rename_entries(&mut entries, "frontend", "frontend"));
    }

    #[test]
    fn qmp_request_and_reply_helpers() {
        assert_eq!(
            hmp_add("net0", 18080, 8080),
            "hostfwd_add net0 tcp:127.0.0.1:18080-:8080"
        );
        assert_eq!(
            hmp_remove("net0", 18080),
            "hostfwd_remove net0 tcp:127.0.0.1:18080"
        );
        assert_eq!(
            capabilities_request(),
            json!({"execute": "qmp_capabilities"})
        );
        assert_eq!(
            hmp_request("hostfwd_add net0 tcp:127.0.0.1:1-:2"),
            json!({
                "execute": "human-monitor-command",
                "arguments": {"command-line": "hostfwd_add net0 tcp:127.0.0.1:1-:2"},
            })
        );

        assert_eq!(parse_reply(r#"{"QMP":{"version":{}}}"#).unwrap(), None);
        assert_eq!(parse_reply(r#"{"event":"STOP"}"#).unwrap(), None);
        assert_eq!(parse_reply(r#"{"return":""}"#).unwrap(), Some(json!("")));
        let error = parse_reply(r#"{"error":{"class":"GenericError","desc":"boom"}}"#)
            .unwrap_err()
            .to_string();
        assert!(error.contains("boom"));
        for bad in ["", "not json", r#"{"unexpected":true}"#] {
            assert!(parse_reply(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn hmp_output_treats_text_as_failure() {
        assert_eq!(hmp_output(&json!("")).unwrap(), "");
        assert!(hmp_output(&json!("   ")).is_ok());
        for value in [
            json!("Could not set up host forwarding rule"),
            json!(1),
            json!(null),
        ] {
            assert!(hmp_output(&value).is_err(), "{value}");
        }
    }

    #[test]
    fn forward_batches_build_one_line_per_port() {
        let entries = [entry("web", 18080, 8080), entry("web", 18081, 8081)];
        assert_eq!(
            forward_commands(&entries, true),
            [
                "hostfwd_add net0 tcp:127.0.0.1:18080-:8080",
                "hostfwd_add net0 tcp:127.0.0.1:18081-:8081",
            ]
        );
        assert_eq!(
            forward_commands(&entries, false),
            [
                "hostfwd_remove net0 tcp:127.0.0.1:18080",
                "hostfwd_remove net0 tcp:127.0.0.1:18081",
            ]
        );
        assert!(forward_commands(&[], true).is_empty());
    }

    #[test]
    fn restored_rows_keep_only_successful_adds() {
        let entries = vec![
            entry("web", 18080, 8080),
            entry("db", 18081, 5432),
            entry("api", 18082, 9090),
        ];
        let kept = keep_restored(
            entries,
            vec![
                Ok(()),
                Err(anyhow::anyhow!("host port 18081 is taken")),
                Ok(()),
            ],
        );
        assert_eq!(kept, [entry("web", 18080, 8080), entry("api", 18082, 9090)]);
        assert!(keep_restored(Vec::new(), Vec::new()).is_empty());
    }

    #[test]
    fn a_bound_host_port_is_reported() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        if port >= 1024 {
            assert!(ensure_host_port(port).is_err());
        }
        drop(listener);
    }

    fn project_entry(project: &str, host: u16, guest: u16) -> Forward {
        Forward {
            container: project.to_owned(),
            container_id: String::new(),
            host_port: host,
            guest_port: guest,
        }
    }

    #[test]
    fn project_forwards_reuse_prefer_and_release() {
        let existing = [
            entry("kiln-check", 18080, 8080),
            entry("kiln-check", 18081, 9090),
            entry("other", 18082, 7070),
        ];
        // 8080 stays published and keeps its host port; 9090 is gone; 9091 is
        // new and free, so its own number is used; 8081 is taken on the host,
        // so the fallback is allocated.
        let (planned, stale) = plan_project(
            &existing,
            "kiln-check",
            &[8080, 9091, 8081],
            |port| port != 8081,
            || Ok(40000),
        )
        .unwrap();
        assert_eq!(
            planned,
            [
                // The kept row is the original, id included.
                entry("kiln-check", 18080, 8080),
                project_entry("kiln-check", 9091, 9091),
                project_entry("kiln-check", 40000, 8081),
            ]
        );
        assert_eq!(stale, [entry("kiln-check", 18081, 9090)]);
        // Another project's rows are never touched.
        assert!(planned
            .iter()
            .chain(&stale)
            .all(|row| row.container != "other"));
    }

    #[test]
    fn project_forwards_retry_a_taken_fallback() {
        let mut candidates = [40000u16, 40001].into_iter();
        let (planned, stale) = plan_project(
            &[project_entry("p", 40000, 8080)],
            "p",
            &[8080, 8081],
            |_| false,
            || Ok(candidates.next().unwrap()),
        )
        .unwrap();
        assert!(stale.is_empty());
        assert_eq!(
            planned,
            [
                project_entry("p", 40000, 8080),
                project_entry("p", 40001, 8081),
            ]
        );
    }

    #[test]
    fn privileged_published_ports_are_refused() {
        // 80 would be the preferred host port, but both sides must be >= 1024.
        let error = plan_project(&[], "p", &[80], |_| true, || Ok(40000)).unwrap_err();
        assert!(format!("{error:#}").contains("1024"), "{error:#}");
        // The guest side is guarded even when the host side is ephemeral.
        let error = plan_project(&[], "p", &[80], |_| false, || Ok(40000)).unwrap_err();
        assert!(format!("{error:#}").contains("1024"), "{error:#}");
        // The SSH port is reserved on both sides.
        assert!(plan_project(&[], "p", &[vm::SSH_PORT], |_| true, || Ok(40000)).is_err());
    }
}
