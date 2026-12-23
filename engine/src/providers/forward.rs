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

fn qmp(request: &Value) -> Result<Value> {
    let home = vm::root()?;
    let stream = connect(&home)?;
    stream.set_read_timeout(Some(QMP_TIMEOUT))?;
    stream.set_write_timeout(Some(QMP_TIMEOUT))?;
    let mut writer = stream.try_clone().context("Could not open QMP")?;
    let mut reader = BufReader::new(stream);
    let greeting = read_reply(&mut reader)?;
    ensure!(parse_reply(&greeting)?.is_none(), "Unexpected QMP greeting");
    exchange(&mut reader, &mut writer, &capabilities_request())?;
    exchange(&mut reader, &mut writer, request)
}

fn hmp(command_line: &str) -> Result<()> {
    let reply = qmp(&hmp_request(command_line))?;
    hmp_output(&reply).map(|_| ())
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
    if vm::is_running() {
        for entry in load(&home)
            .iter()
            .filter(|entry| owned_by(entry, container))
        {
            let _ = remove_forward(entry.host_port);
        }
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
    if vm::is_running() {
        for entry in &owned {
            let _ = remove_forward(entry.host_port);
        }
    }
    save(&home, &kept)
}

/// Re-add the listeners a stopped container still owns in the ledger.
pub(crate) fn activate(container: &str) -> Result<()> {
    let home = vm::root()?;
    if !vm::is_running() {
        return Ok(());
    }
    for entry in load(&home)
        .iter()
        .filter(|entry| owned_by(entry, container))
    {
        add_forward(entry.host_port, entry.guest_port)?;
    }
    Ok(())
}

/// Replay the ledger onto a freshly booted QEMU. A forward that can no longer
/// bind is stale and is dropped instead of failing the boot.
pub(crate) fn restore(home: &Path) -> Result<()> {
    let entries = load(home);
    if entries.is_empty() || !vm::is_running() {
        return Ok(());
    }
    let mut kept = Vec::with_capacity(entries.len());
    for entry in entries {
        if add_forward(entry.host_port, entry.guest_port).is_ok() {
            kept.push(entry);
        }
    }
    save(home, &kept)
}

fn live_containers() -> Option<Vec<String>> {
    let mut command = vm::ssh().ok()?;
    command.arg("sudo -n docker ps -a --format '{{.Names}}'");
    let output = crate::engine::output::checked(&mut command).ok()?;
    Some(
        output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// Remove ledger rows whose container no longer exists. On a running VM this
/// also tears down any listener the stale row still owns.
pub(crate) fn reconcile(home: &Path) -> Result<()> {
    let Some(names) = live_containers() else {
        return Ok(());
    };
    let entries = load(home);
    let (kept, stale): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|entry| names.iter().any(|name| name == &entry.container));
    if stale.is_empty() {
        return Ok(());
    }
    for entry in &stale {
        let _ = remove_forward(entry.host_port);
    }
    save(home, &kept)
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
    fn a_bound_host_port_is_reported() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        if port >= 1024 {
            assert!(ensure_host_port(port).is_err());
        }
        drop(listener);
    }
}
