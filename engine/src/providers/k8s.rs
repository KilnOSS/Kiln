//! Opt-in Kubernetes (k3s) inside the Kiln Docker guest.
//!
//! Nothing here starts on its own: enabling installs the pinned arm64 k3s
//! binary and a systemd unit that stays disabled, starting is a separate
//! explicit action, and the API is reached only through a loopback SSH tunnel.
//! Kiln owns `~/.kiln/k8s`; the user's `~/.kube/config` is never touched.

use super::{push_quoted, vm};
use crate::engine::output::{checked, checked_with_input};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    net::{Ipv4Addr, TcpListener, TcpStream},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Pinned k3s release and the SHA-256 of its `k3s-arm64` asset. Bump both in
/// one commit: the hash is what guarantees the arm64 asset, never Rosetta.
pub(crate) const K3S_VERSION: &str = "v1.37.4+k3s1";
pub(crate) const K3S_SHA256_ARM64: &str =
    "01b36617b995c4f796072a711c52eb82631cb7340e0de07884b80ff6125118f0";
/// k3s serves the API here inside the guest.
pub(crate) const GUEST_API_PORT: u16 = 6443;
/// The loopback port the SSH tunnel exposes to the Mac.
pub(crate) const API_TUNNEL_PORT: u16 = 6445;

const K8S_DIR: &str = "k8s";
const ENABLED: &str = "enabled";
const STATE: &str = "state.json";
const KUBECONFIG: &str = "kubeconfig";
const API_PID: &str = "api.pid";
const API_LOG: &str = "api.log";
const FORWARDS: &str = "forwards";
const CONTEXT: &str = "kiln-docker";
const MAX_ITEMS: usize = 500;
/// macOS `O_NOFOLLOW`.
const O_NOFOLLOW: i32 = 0x0100;
const READY_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const STEP: Duration = Duration::from_millis(100);

/// The guest-side helper. It runs as `sudo -n bash -s -- <action> [args]`, so
/// the script itself arrives on stdin and never becomes part of the remote
/// shell command line. It refuses anything but arm64 and never enables the
/// unit at boot.
const K3S_SCRIPT: &str = r##"set -eu
umask 077
action=${1:-}
if [ $# -gt 0 ]; then shift; fi

K3S_BIN=/usr/local/bin/k3s
CONFIG_DIR=/etc/rancher/k3s
CONFIG=$CONFIG_DIR/config.yaml
UNIT=/etc/systemd/system/k3s.service
SYSCTL=/etc/sysctl.d/99-kiln-k8s.conf

fail() { printf '%s\n' "$1" >&2; exit 1; }
require_root() { [ "$(id -u)" = 0 ] || fail "invalid: must run as root"; }
installed() { [ -x "$K3S_BIN" ]; }

case "$action" in
install)
  version=${1:-}; sha=${2:-}
  require_root
  [ -n "$version" ] && [ -n "$sha" ] || fail "invalid: missing version or checksum"
  arch=$(uname -m)
  [ "$arch" = aarch64 ] || fail "unsupported: guest architecture is $arch; Kubernetes requires arm64 (no Rosetta)"
  free=$(df -Pm /var/lib | awk 'NR==2{print $4}')
  [ "${free:-0}" -ge 4096 ] || fail "invalid: less than 4 GiB free in the guest for k3s"
  [ -z "$(swapon --show 2>/dev/null)" ] || fail "invalid: swap is enabled; k3s kubelet requires swap off"
  command -v curl >/dev/null || fail "invalid: curl is required"
  command -v sha256sum >/dev/null || fail "invalid: sha256sum is required"
  for p in iptables conntrack; do
    if ! dpkg -s "$p" >/dev/null 2>&1; then
      apt-get update -qq >/dev/null 2>&1 || true
      apt-get install -y --no-install-recommends "$p" >/dev/null 2>&1 || fail "runtime: could not install $p"
    fi
  done
  url="https://github.com/k3s-io/k3s/releases/download/${version//+/%2B}/k3s-arm64"
  tmp=$(mktemp /var/tmp/k3s.XXXXXX)
  trap 'rm -f "$tmp"' EXIT
  curl -fsSL --retry 3 --connect-timeout 10 -o "$tmp" "$url" || fail "runtime: could not download $url"
  printf '%s  %s\n' "$sha" "$tmp" | sha256sum -c - >/dev/null 2>&1 || fail "conflict: k3s download did not match the pinned checksum"
  install -m 0755 "$tmp" "$K3S_BIN"
  ln -sf "$K3S_BIN" /usr/local/bin/kubectl
  ln -sf "$K3S_BIN" /usr/local/bin/crictl
  ln -sf "$K3S_BIN" /usr/local/bin/ctr
  install -d -m 0700 "$CONFIG_DIR"
  cat > "$CONFIG" <<'YAML'
write-kubeconfig-mode: "0600"
node-name: kiln-docker
tls-san:
  - "127.0.0.1"
YAML
  chmod 0600 "$CONFIG"
  cat > "$SYSCTL" <<'SYSCTL'
net.ipv4.ip_forward = 1
net.bridge.bridge-nf-call-iptables = 1
net.bridge.bridge-nf-call-ip6tables = 1
SYSCTL
  chmod 0644 "$SYSCTL"
  sysctl --system >/dev/null 2>&1 || true
  cat > "$UNIT" <<'UNIT'
[Unit]
Description=Lightweight Kubernetes (Kiln)
Documentation=https://k3s.io
Wants=network-online.target
After=network-online.target

[Install]
WantedBy=multi-user.target

[Service]
Type=notify
KillMode=mixed
Delegate=yes
LimitNOFILE=1048576
LimitNPROC=infinity
LimitCORE=infinity
TasksMax=infinity
TimeoutStartSec=0
TimeoutStopSec=90
Restart=no
ExecStartPre=-/sbin/modprobe br_netfilter
ExecStartPre=-/sbin/modprobe overlay
ExecStart=/usr/local/bin/k3s server
UNIT
  chmod 0644 "$UNIT"
  systemctl daemon-reload
  systemctl disable k3s >/dev/null 2>&1 || true
  [ "$(systemctl is-enabled k3s 2>/dev/null || true)" = disabled ] || fail "invalid: k3s must stay disabled until the user starts it"
  printf 'installed=%s\n' "$version"
  printf 'service=disabled\n'
  printf 'datastore=preserved\n'
  ;;
start)
  require_root
  installed || fail "not-running: Kubernetes is not installed. Run k8s-enable first."
  systemctl start k3s
  i=0
  while [ "$i" -lt 90 ]; do
    ready=$(k3s kubectl get node kiln-docker -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}' 2>/dev/null || true)
    if [ "$ready" = True ]; then printf 'node=Ready\n'; exit 0; fi
    systemctl is-active --quiet k3s || fail "runtime: k3s exited; see journalctl -u k3s"
    sleep 2
    i=$((i + 1))
  done
  fail "timeout: node did not become Ready within 180s"
  ;;
stop)
  require_root
  if installed; then systemctl stop k3s || true; fi
  printf 'service=stopped\n'
  ;;
status)
  if installed; then printf 'installed=yes\n'; else printf 'installed=no\n'; fi
  if systemctl is-active --quiet k3s 2>/dev/null; then printf 'active=yes\n'; else printf 'active=no\n'; fi
  if systemctl is-enabled --quiet k3s 2>/dev/null; then printf 'boot=yes\n'; else printf 'boot=no\n'; fi
  node=Absent
  version=-
  if installed; then
    version=$(k3s --version 2>/dev/null | awk 'NR==1{print $3}')
    [ -n "$version" ] || version=-
    if systemctl is-active --quiet k3s 2>/dev/null; then
      ready=$(k3s kubectl get node kiln-docker -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}' 2>/dev/null || true)
      if [ "$ready" = True ]; then node=Ready; else node=NotReady; fi
    fi
  fi
  printf 'node=%s\n' "$node"
  printf 'version=%s\n' "$version"
  printf 'mem_total_mib=%s\n' "$(free -m | awk 'NR==2{print $2}')"
  printf 'mem_available_mib=%s\n' "$(free -m | awk 'NR==2{print $7}')"
  printf 'k3s_rss_mib=%s\n' "$(ps -o rss= -C k3s,k3s-server 2>/dev/null | awk '{s+=$1} END{printf "%d", s/1024}')"
  ;;
kubeconfig)
  require_root
  installed || fail "not-running: Kubernetes is not installed. Run k8s-enable first."
  [ -f "$CONFIG_DIR/k3s.yaml" ] || fail "not-running: the kubeconfig does not exist yet. Start Kubernetes first."
  cat "$CONFIG_DIR/k3s.yaml"
  ;;
uninstall)
  require_root
  delete_data=no
  if [ "${1:-}" = "--delete-data" ]; then delete_data=yes; fi
  systemctl stop k3s >/dev/null 2>&1 || true
  rm -f "$UNIT" "$SYSCTL"
  systemctl daemon-reload >/dev/null 2>&1 || true
  rm -f /usr/local/bin/kubectl /usr/local/bin/crictl /usr/local/bin/ctr
  if [ "$delete_data" = yes ]; then
    if pgrep -af '^/usr/local/bin/k3s' >/dev/null 2>&1; then
      fail "conflict: k3s is still running; stop it before deleting data"
    fi
    rm -rf /var/lib/rancher/k3s "$CONFIG_DIR" /etc/rancher/node
    rmdir /etc/rancher 2>/dev/null || true
    rm -f "$K3S_BIN"
    printf 'datastore=deleted\n'
  else
    printf 'datastore=preserved\n'
  fi
  printf 'service=removed\n'
  ;;
*)
  fail "invalid: unknown k3s action"
  ;;
esac
"##;

// ---------------------------------------------------------------------------
// Paths and private files
// ---------------------------------------------------------------------------

fn euid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

fn k8s_dir() -> Result<PathBuf> {
    let dir = vm::root()?.join(K8S_DIR);
    fs::create_dir_all(&dir)?;
    vm::restrict(&dir, 0o700)?;
    Ok(dir)
}

/// The path without creating anything, for read-only actions.
fn k8s_dir_readonly() -> Result<PathBuf> {
    Ok(vm::root()?.join(K8S_DIR))
}

fn read_private(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.uid() != euid() || meta.mode() & 0o077 != 0 {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn open_private(path: &Path) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("Could not open {}", path.display()))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("Could not restrict {}", path.display()))?;
    Ok(file)
}

fn remove_private(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() && meta.uid() == euid() => {
            fs::remove_file(path)
                .with_context(|| format!("Could not remove {}", path.display()))?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn write_private_atomic(dir: &Path, name: &str, content: &str) -> Result<PathBuf> {
    let target = dir.join(name);
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    let mut file = open_private(&tmp)?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &target).with_context(|| format!("Could not write {}", target.display()))?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
    Ok(target)
}

// ---------------------------------------------------------------------------
// Guest commands
// ---------------------------------------------------------------------------

fn ensure_running() -> Result<()> {
    ensure!(vm::is_running(), "not-running: Start the Docker VM first");
    Ok(())
}

fn remote_script(action: &str, args: &[&str]) -> String {
    let mut remote = String::from("sudo -n bash -s -- ");
    push_quoted(&mut remote, action);
    for arg in args {
        remote.push(' ');
        push_quoted(&mut remote, arg);
    }
    remote
}

fn script_command(action: &str, args: &[&str]) -> Result<Command> {
    let mut command = vm::ssh()?;
    command.arg(remote_script(action, args));
    Ok(command)
}

fn run_script(action: &str, args: &[&str]) -> Result<String> {
    let mut command = script_command(action, args)?;
    checked_with_input(&mut command, K3S_SCRIPT.as_bytes()).with_context(|| format!("k3s {action}"))
}

fn remote_kubectl(args: &[&str]) -> String {
    let mut remote = String::from("sudo -n k3s kubectl");
    for arg in args {
        remote.push(' ');
        push_quoted(&mut remote, arg);
    }
    remote
}

fn kubectl(args: &[&str]) -> Result<Command> {
    let mut command = vm::ssh()?;
    command.arg(remote_kubectl(args));
    Ok(command)
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// DNS-1123 label: lowercase alphanumerics and `-`, starting and ending with an
/// alphanumeric. Namespaces, pod, service and container names share the rule.
fn dns_label<'a>(value: &'a str, what: &str) -> Result<&'a str> {
    ensure!(!value.is_empty(), "invalid: {what} is empty");
    ensure!(
        value.len() <= 63,
        "invalid: {what} must be at most 63 characters"
    );
    let bytes = value.as_bytes();
    ensure!(
        bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-'),
        "invalid: \"{value}\" is not a valid {what}"
    );
    ensure!(
        bytes[0].is_ascii_alphanumeric() && bytes[bytes.len() - 1].is_ascii_alphanumeric(),
        "invalid: \"{value}\" is not a valid {what}"
    );
    Ok(value)
}

fn parse_port(value: &str, what: &str, min: u16) -> Result<u16> {
    let port: u16 = value
        .parse()
        .with_context(|| format!("invalid: {what} must be a number between 1 and 65535"))?;
    ensure!(port >= min, "invalid: {what} must be {min} or higher");
    Ok(port)
}

fn local_port(value: &str) -> Result<u16> {
    let port = parse_port(value, "local port", 1024)?;
    ensure!(
        port != vm::SSH_PORT,
        "invalid: port {} is reserved for SSH",
        vm::SSH_PORT
    );
    ensure!(
        port != API_TUNNEL_PORT,
        "invalid: port {API_TUNNEL_PORT} is reserved for the Kubernetes API tunnel"
    );
    Ok(port)
}

fn remote_port(value: &str) -> Result<u16> {
    parse_port(value, "remote port", 1)
}

fn namespace_args(args: &[String]) -> Result<Vec<String>> {
    match args {
        [] => Ok(vec!["--namespace".to_owned(), "default".to_owned()]),
        [flag, namespace] if flag == "--namespace" => Ok(vec![
            "--namespace".to_owned(),
            dns_label(namespace, "namespace")?.to_owned(),
        ]),
        [flag] if flag == "--all-namespaces" => Ok(vec!["--all-namespaces".to_owned()]),
        _ => bail!("invalid: expected --namespace <name> or --all-namespaces"),
    }
}

// ---------------------------------------------------------------------------
// Kubeconfig: a strict extractor plus a fixed writer, never a YAML parser
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct KubeconfigFields {
    certificate_authority: String,
    client_certificate: String,
    client_key: String,
}

fn unquote(value: &str) -> &str {
    for quote in ['\'', '"'] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            return &value[1..value.len() - 1];
        }
    }
    value
}

fn extract(yaml: &str, key: &str) -> Result<String> {
    let mut found: Option<String> = None;
    for line in yaml.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let value = unquote(rest.trim());
        ensure!(!value.is_empty(), "invalid: kubeconfig {key} is empty");
        ensure!(found.is_none(), "invalid: kubeconfig has a duplicate {key}");
        found = Some(value.to_owned());
    }
    found.with_context(|| format!("invalid: kubeconfig is missing {key}"))
}

fn base64(value: &str) -> Result<&str> {
    ensure!(!value.is_empty(), "invalid: empty kubeconfig data");
    ensure!(
        value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')),
        "invalid: kubeconfig data is not base64"
    );
    ensure!(
        !value.trim_end_matches('=').contains('='),
        "invalid: kubeconfig data is not base64"
    );
    ensure!(
        value.len().is_multiple_of(4),
        "invalid: kubeconfig data is not base64"
    );
    Ok(value)
}

fn kubeconfig_fields(yaml: &str) -> Result<KubeconfigFields> {
    let server = extract(yaml, "server")?;
    ensure!(
        server == format!("https://127.0.0.1:{GUEST_API_PORT}"),
        "invalid: kubeconfig server is not https://127.0.0.1:{GUEST_API_PORT}"
    );
    Ok(KubeconfigFields {
        certificate_authority: base64(&extract(yaml, "certificate-authority-data")?)?.to_owned(),
        client_certificate: base64(&extract(yaml, "client-certificate-data")?)?.to_owned(),
        client_key: base64(&extract(yaml, "client-key-data")?)?.to_owned(),
    })
}

fn render_kubeconfig(fields: &KubeconfigFields) -> String {
    format!(
        "apiVersion: v1\n\
         kind: Config\n\
         clusters:\n\
         - name: {CONTEXT}\n\
         \x20 cluster:\n\
         \x20   server: https://127.0.0.1:{API_TUNNEL_PORT}\n\
         \x20   certificate-authority-data: {}\n\
         contexts:\n\
         - name: {CONTEXT}\n\
         \x20 context:\n\
         \x20   cluster: {CONTEXT}\n\
         \x20   user: {CONTEXT}\n\
         current-context: {CONTEXT}\n\
         users:\n\
         - name: {CONTEXT}\n\
         \x20 user:\n\
         \x20   client-certificate-data: {}\n\
         \x20   client-key-data: {}\n",
        fields.certificate_authority, fields.client_certificate, fields.client_key
    )
}

fn fetch_kubeconfig() -> Result<PathBuf> {
    ensure_running()?;
    let raw = run_script("kubeconfig", &[])?;
    let fields = kubeconfig_fields(&raw)?;
    let dir = k8s_dir()?;
    write_private_atomic(&dir, KUBECONFIG, &render_kubeconfig(&fields))
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq, Eq)]
struct GuestStatus {
    installed: bool,
    active: bool,
    boot: bool,
    node: String,
    version: String,
    mem_total_mib: u64,
    mem_available_mib: u64,
    k3s_rss_mib: u64,
}

fn parse_status(raw: &str) -> GuestStatus {
    let mut status = GuestStatus {
        node: "Absent".to_owned(),
        version: "-".to_owned(),
        ..GuestStatus::default()
    };
    for line in raw.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        match key {
            "installed" => status.installed = value == "yes",
            "active" => status.active = value == "yes",
            "boot" => status.boot = value == "yes",
            "node" => status.node = value.to_owned(),
            "version" => status.version = value.to_owned(),
            "mem_total_mib" => status.mem_total_mib = value.parse().unwrap_or(0),
            "mem_available_mib" => status.mem_available_mib = value.parse().unwrap_or(0),
            "k3s_rss_mib" => status.k3s_rss_mib = value.parse().unwrap_or(0),
            _ => {}
        }
    }
    status
}

fn status_item(
    vm_running: bool,
    enabled: bool,
    status: &GuestStatus,
    tunnel: bool,
    kubeconfig: bool,
) -> Value {
    let phase = if !vm_running {
        if enabled {
            "stopped"
        } else {
            "disabled"
        }
    } else if status.installed && status.active {
        if status.node == "Ready" {
            "running"
        } else {
            "starting"
        }
    } else if status.installed {
        "stopped"
    } else {
        "disabled"
    };
    let state = match phase {
        "running" => "Running",
        "starting" => "Starting",
        "stopped" => "Stopped",
        _ => "Not Set Up",
    };
    let source = if status.installed && status.version != "-" {
        format!("k3s {}", status.version)
    } else {
        "-".to_owned()
    };
    let detail = if !vm_running {
        "The Docker VM is not running. Kubernetes is opt-in and never starts with it.".to_owned()
    } else if !status.installed {
        "Kubernetes is not enabled. Setup is opt-in and uses extra memory.".to_owned()
    } else {
        let mut parts = vec![format!("Node {}", status.node)];
        if status.active {
            parts.push(format!("k3s {} MiB RSS", status.k3s_rss_mib));
        }
        parts.push(if tunnel {
            format!("API 127.0.0.1:{API_TUNNEL_PORT}")
        } else {
            "API tunnel stopped".to_owned()
        });
        if status.mem_total_mib > 0 {
            parts.push(format!(
                "Memory {}/{} MiB",
                status
                    .mem_total_mib
                    .saturating_sub(status.mem_available_mib),
                status.mem_total_mib
            ));
        }
        parts.join(" · ")
    };
    let mut meta = json!({
        "kind": "status",
        "context": CONTEXT,
        "phase": phase,
        "healthy": phase == "running",
        "tunnel": tunnel,
        "kubeconfig": kubeconfig,
    });
    if status.installed {
        meta["version"] = json!(status.version);
        meta["boot"] = json!(status.boot);
    }
    json!({
        "key": format!("{CONTEXT}/cluster"),
        "name": "Kiln Docker VM",
        "source": source,
        "state": state,
        "detail": detail,
        "limits": "",
        "localPorts": [],
        "k8s": meta,
    })
}

fn status() -> Result<Value> {
    let dir = k8s_dir_readonly()?;
    let enabled = dir.join(ENABLED).exists();
    let kubeconfig = dir.join(KUBECONFIG).exists();
    let tunnel = api_tunnel_pid(&dir)?.is_some();
    if !vm::is_running() {
        return Ok(json!({
            "items": [status_item(false, enabled, &GuestStatus::default(), tunnel, kubeconfig)]
        }));
    }
    let guest = parse_status(&run_script("status", &[])?);
    let mut items = vec![status_item(true, enabled, &guest, tunnel, kubeconfig)];
    if guest.installed && guest.active {
        items.push(json!({
            "key": format!("{CONTEXT}//node/kiln-docker"),
            "name": "kiln-docker",
            "source": format!("k3s {}", guest.version),
            "state": guest.node,
            "detail": if guest.node == "Ready" { "control-plane · arm64" } else { "not ready" },
            "limits": "",
            "localPorts": [],
            "k8s": {
                "kind": "node",
                "context": CONTEXT,
                "phase": if guest.node == "Ready" { "running" } else { "starting" },
            },
        }));
    }
    Ok(json!({ "items": items }))
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

fn enable() -> Result<Value> {
    ensure_running()?;
    let raw = run_script("install", &[K3S_VERSION, K3S_SHA256_ARM64])?;
    let dir = k8s_dir()?;
    write_private_atomic(&dir, ENABLED, "k3s\n")?;
    let state = json!({
        "provider": "docker",
        "k3s": K3S_VERSION,
        "guestApiPort": GUEST_API_PORT,
        "tunnelPort": API_TUNNEL_PORT,
        "context": CONTEXT,
        "enabledAt": now_secs(),
    });
    write_private_atomic(&dir, STATE, &state.to_string())?;
    let (cpus, memory) = vm::configured_resources();
    let mut output = raw.trim_end().to_owned();
    if memory < 4096 || cpus < 2 {
        output.push_str(&format!(
            "\nWarning: the Docker VM has {cpus} CPU(s) and {memory} MiB; Kubernetes recommends at least 2 CPUs and 4096 MiB. Edit ~/.kiln/vm.json and restart the VM to change it."
        ));
    }
    Ok(json!({ "output": output }))
}

fn start() -> Result<Value> {
    ensure_running()?;
    let raw = run_script("start", &[])?;
    let tunnel = ensure_api_tunnel()?;
    let path = fetch_kubeconfig()?;
    Ok(json!({
        "output": format!(
            "{}API: {tunnel}\nKubeconfig: {}",
            raw,
            path.display()
        )
    }))
}

fn stop() -> Result<Value> {
    let tunnel = stop_api_tunnel()?;
    let raw = if vm::is_running() {
        run_script("stop", &[])?
    } else {
        String::new()
    };
    Ok(json!({ "output": format!("{raw}API: {tunnel}") }))
}

fn disable_arguments(args: &[String]) -> Result<bool> {
    match args {
        [] => Ok(false),
        [flag] if flag == "--delete-data" => Ok(true),
        _ => bail!("invalid: expected no arguments or --delete-data"),
    }
}

fn disable(args: &[String]) -> Result<Value> {
    let delete_data = disable_arguments(args)?;
    let running = vm::is_running();
    ensure!(
        running || !delete_data,
        "not-running: Start the Docker VM to delete the Kubernetes datastore"
    );
    let tunnel = stop_api_tunnel()?;
    let forwards = stop_all_forwards()?;
    let raw = if running {
        if delete_data {
            run_script("uninstall", &["--delete-data"])?
        } else {
            run_script("uninstall", &[])?
        }
    } else {
        "guest=not-running\n".to_owned()
    };
    let dir = k8s_dir_readonly()?;
    if dir.exists() {
        for name in [ENABLED, STATE, KUBECONFIG, API_PID, API_LOG] {
            remove_private(&dir.join(name))?;
        }
        let forwards_dir = dir.join(FORWARDS);
        if forwards_dir.exists() {
            fs::remove_dir_all(&forwards_dir)
                .with_context(|| format!("Could not remove {}", forwards_dir.display()))?;
        }
        let _ = fs::remove_dir(&dir);
    }
    Ok(json!({
        "output": format!(
            "{raw}API: {tunnel}\nForwards: {forwards}\nHost state: removed (the global kubeconfig was never touched)"
        )
    }))
}

fn kubeconfig() -> Result<Value> {
    let path = fetch_kubeconfig()?;
    Ok(json!({
        "output": format!(
            "Wrote {}\nContext: {CONTEXT}\nServer: https://127.0.0.1:{API_TUNNEL_PORT}\nThe API port only answers through the SSH tunnel (k8s-start or k8s-forward-start {API_TUNNEL_PORT} {GUEST_API_PORT}).",
            path.display()
        )
    }))
}

/// Best-effort cleanup for VM shutdown: never block the poweroff, never signal
/// a process that is not ours.
pub(crate) fn stop_quietly() {
    let _ = stop_api_tunnel();
    let _ = stop_all_forwards();
}

// ---------------------------------------------------------------------------
// SSH tunnels (API and forwards)
// ---------------------------------------------------------------------------

fn forward_args(local: u16, host: &str, remote: u16) -> Vec<String> {
    let mut args = vm::ssh_options("4");
    for value in [
        "-N".to_owned(),
        "-o".to_owned(),
        "ExitOnForwardFailure=yes".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        "-o".to_owned(),
        "ControlMaster=no".to_owned(),
        "-o".to_owned(),
        "ControlPath=none".to_owned(),
        "-o".to_owned(),
        "LogLevel=ERROR".to_owned(),
        "-L".to_owned(),
        format!("127.0.0.1:{local}:{host}:{remote}"),
        "ubuntu@127.0.0.1".to_owned(),
    ] {
        args.push(value);
    }
    args
}

fn api_tunnel_args() -> Vec<String> {
    forward_args(API_TUNNEL_PORT, "127.0.0.1", GUEST_API_PORT)
}

fn ps_command(pid: u32) -> Option<String> {
    Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A pid is ours only when its command line names our ssh binary and the exact
/// loopback forward. A recycled pid therefore never authorizes a signal.
fn forward_command(command: &str, local: u16, host: &str, remote: u16) -> bool {
    command.contains("/usr/bin/ssh")
        && command.contains(&format!("-L 127.0.0.1:{local}:{host}:{remote}"))
}

fn is_our_forward(pid: u32, local: u16, host: &str, remote: u16) -> bool {
    ps_command(pid).is_some_and(|command| forward_command(&command, local, host, remote))
}

fn is_our_api_tunnel(pid: u32) -> bool {
    is_our_forward(pid, API_TUNNEL_PORT, "127.0.0.1", GUEST_API_PORT)
}

fn signal(pid: u32, signal: &str) {
    // Best effort: the process may exit between the check and the signal.
    let _ = Command::new("/bin/kill")
        .args([signal, &pid.to_string()])
        .stderr(Stdio::null())
        .status();
}

/// TERM, then KILL only after the grace period. Callers verify ownership
/// immediately before calling this.
fn terminate(pid: u32) {
    signal(pid, "-TERM");
    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        if !vm::process_exists(pid) {
            return;
        }
        std::thread::sleep(STEP);
    }
    if vm::process_exists(pid) {
        signal(pid, "-KILL");
    }
}

fn wait_listening(child: &mut Child, port: u16, label: &str) -> Result<()> {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            bail!("{label} exited ({status})");
        }
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "{label} did not listen on 127.0.0.1:{port} within {} seconds",
                READY_TIMEOUT.as_secs()
            );
        }
        std::thread::sleep(STEP);
    }
}

fn api_tunnel_pid(dir: &Path) -> Result<Option<u32>> {
    let Some(pid) = read_private(&dir.join(API_PID))
        .as_deref()
        .and_then(vm::parse_pid)
    else {
        return Ok(None);
    };
    Ok((vm::process_exists(pid) && is_our_api_tunnel(pid)).then_some(pid))
}

fn ensure_api_tunnel() -> Result<String> {
    let dir = k8s_dir()?;
    if let Some(pid) = api_tunnel_pid(&dir)? {
        return Ok(format!(
            "API tunnel already running (pid {pid}) on 127.0.0.1:{API_TUNNEL_PORT}"
        ));
    }
    remove_private(&dir.join(API_PID))?;
    let log = open_private(&dir.join(API_LOG))?;
    let mut child = Command::new("/usr/bin/ssh")
        .current_dir(vm::root()?)
        .args(api_tunnel_args())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .context("Could not start the Kubernetes API tunnel")?;
    let pid = child.id();
    let mut pidfile = open_private(&dir.join(API_PID))?;
    writeln!(pidfile, "{pid}")?;
    pidfile.sync_all()?;
    if let Err(error) = wait_listening(&mut child, API_TUNNEL_PORT, "The Kubernetes API tunnel") {
        terminate(pid);
        let _ = remove_private(&dir.join(API_PID));
        return Err(error);
    }
    // Detach: dropping the handle leaves ssh running after the engine exits.
    drop(child);
    Ok(format!(
        "API tunnel started (pid {pid}) on 127.0.0.1:{API_TUNNEL_PORT}"
    ))
}

fn stop_api_tunnel() -> Result<String> {
    let dir = k8s_dir_readonly()?;
    let pidfile = dir.join(API_PID);
    let Some(pid) = read_private(&pidfile).as_deref().and_then(vm::parse_pid) else {
        remove_private(&pidfile)?;
        return Ok("not running".to_owned());
    };
    if vm::process_exists(pid) && is_our_api_tunnel(pid) {
        terminate(pid);
        remove_private(&pidfile)?;
        Ok(format!("stopped (pid {pid})"))
    } else {
        remove_private(&pidfile)?;
        Ok("not running".to_owned())
    }
}

// ---------------------------------------------------------------------------
// Generic loopback forwards with a pidfile
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct ForwardMeta {
    pid: u32,
    local: u16,
    remote: u16,
    host: String,
}

fn parse_forward(raw: &str) -> Option<ForwardMeta> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let pid = u32::try_from(value.get("pid")?.as_u64()?).ok()?;
    let local = u16::try_from(value.get("localPort")?.as_u64()?).ok()?;
    let remote = u16::try_from(value.get("remotePort")?.as_u64()?).ok()?;
    let host = value.get("host")?.as_str()?;
    if pid == 0 || local < 1024 || remote == 0 || host.parse::<Ipv4Addr>().is_err() {
        return None;
    }
    Some(ForwardMeta {
        pid,
        local,
        remote,
        host: host.to_owned(),
    })
}

fn render_forward(meta: &ForwardMeta) -> String {
    json!({
        "provider": "docker",
        "pid": meta.pid,
        "localPort": meta.local,
        "remotePort": meta.remote,
        "host": meta.host,
    })
    .to_string()
}

fn read_forward(path: &Path) -> Result<Option<ForwardMeta>> {
    Ok(read_private(path).as_deref().and_then(parse_forward))
}

fn forwards_dir() -> Result<PathBuf> {
    let dir = k8s_dir()?.join(FORWARDS);
    fs::create_dir_all(&dir)?;
    vm::restrict(&dir, 0o700)?;
    Ok(dir)
}

fn forward_item(meta: &ForwardMeta, existing: bool) -> Value {
    json!({
        "key": format!("forward/127.0.0.1:{}", meta.local),
        "name": meta.local.to_string(),
        "source": format!("{}:{}", meta.host, meta.remote),
        "state": if existing { "Active" } else { "Started" },
        "detail": format!("127.0.0.1:{} → {}:{} · pid {}", meta.local, meta.host, meta.remote, meta.pid),
        "localPorts": [meta.local],
        "k8s": {
            "kind": "forward",
            "context": CONTEXT,
            "phase": "active",
            "localPort": meta.local,
            "remotePort": meta.remote,
            "target": meta.host,
            "healthy": true,
        },
    })
}

/// Resolve `svc/<name>` or `pod/<name>` in the guest to an IPv4 address. The
/// value is validated before it can become part of an `ssh -L` spec.
fn resolve_target(namespace: &str, target: &str) -> Result<String> {
    let (kind, name) = target
        .split_once('/')
        .context("invalid: target must be svc/<name> or pod/<name>")?;
    let name = dns_label(name, "target name")?;
    let (resource, pointer) = match kind {
        "svc" => ("service", "/spec/clusterIP"),
        "pod" => ("pod", "/status/podIP"),
        _ => bail!("invalid: target must be svc/<name> or pod/<name>"),
    };
    let raw = checked(&mut kubectl(&[
        "-n", namespace, "get", resource, name, "-o", "json",
    ])?)
    .with_context(|| format!("kubectl get {resource} {name}"))?;
    let value: Value = serde_json::from_str(&raw).context("Unexpected kubectl output")?;
    let raw = value.pointer(pointer).and_then(Value::as_str).unwrap_or("");
    let ip: Ipv4Addr = raw
        .parse()
        .with_context(|| format!("invalid: {target} has no usable IPv4 address"))?;
    ensure!(
        !ip.is_unspecified() && !ip.is_loopback(),
        "invalid: {target} resolves to {ip}, which a forward cannot reach"
    );
    Ok(ip.to_string())
}

fn forward_start(args: &[String]) -> Result<Value> {
    ensure!(
        args.len() == 4,
        "invalid: expected a namespace, a target, a local port and a remote port"
    );
    let namespace = dns_label(&args[0], "namespace")?;
    let local = local_port(&args[2])?;
    let remote = remote_port(&args[3])?;
    ensure_running()?;
    let host = resolve_target(namespace, &args[1])?;
    let dir = forwards_dir()?;
    let meta_path = dir.join(format!("{local}.json"));
    if let Some(meta) = read_forward(&meta_path)? {
        if vm::process_exists(meta.pid)
            && is_our_forward(meta.pid, meta.local, &meta.host, meta.remote)
        {
            return Ok(forward_item(&meta, true));
        }
    }
    remove_private(&meta_path)?;
    let listener = TcpListener::bind(("127.0.0.1", local))
        .with_context(|| format!("conflict: host port {local} is already in use"))?;
    drop(listener);
    let log = open_private(&dir.join(format!("{local}.log")))?;
    let mut child = Command::new("/usr/bin/ssh")
        .current_dir(vm::root()?)
        .args(forward_args(local, &host, remote))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .context("Could not start the Kubernetes forward")?;
    let meta = ForwardMeta {
        pid: child.id(),
        local,
        remote,
        host,
    };
    if let Err(error) = write_private_atomic(&dir, &format!("{local}.json"), &render_forward(&meta))
    {
        signal(meta.pid, "-TERM");
        return Err(error);
    }
    if let Err(error) = wait_listening(&mut child, local, "The Kubernetes forward") {
        terminate(meta.pid);
        let _ = remove_private(&meta_path);
        return Err(error);
    }
    drop(child);
    Ok(forward_item(&meta, false))
}

fn forward_stop(args: &[String]) -> Result<Value> {
    ensure!(args.len() == 1, "invalid: expected a local port");
    let local = parse_port(&args[0], "local port", 1024)?;
    ensure!(
        local != API_TUNNEL_PORT,
        "invalid: port {local} is the API tunnel; use k8s-stop"
    );
    let dir = k8s_dir_readonly()?.join(FORWARDS);
    let meta_path = dir.join(format!("{local}.json"));
    let Some(meta) = read_forward(&meta_path)? else {
        return Ok(json!({
            "output": format!("No Kiln forward is recorded on 127.0.0.1:{local}")
        }));
    };
    if vm::process_exists(meta.pid) {
        ensure!(
            is_our_forward(meta.pid, meta.local, &meta.host, meta.remote),
            "conflict: pid {} on 127.0.0.1:{local} is not Kiln's tunnel",
            meta.pid
        );
        terminate(meta.pid);
    }
    remove_private(&meta_path)?;
    let _ = remove_private(&dir.join(format!("{local}.log")));
    Ok(json!({ "output": format!("Stopped forward on 127.0.0.1:{local}") }))
}

fn stop_all_forwards() -> Result<usize> {
    let dir = k8s_dir_readonly()?.join(FORWARDS);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(0);
    };
    let mut stopped = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(meta) = read_forward(&path)? else {
            remove_private(&path)?;
            continue;
        };
        if vm::process_exists(meta.pid)
            && is_our_forward(meta.pid, meta.local, &meta.host, meta.remote)
        {
            terminate(meta.pid);
            stopped += 1;
        }
        remove_private(&path)?;
    }
    Ok(stopped)
}

// ---------------------------------------------------------------------------
// kubectl JSON normalization
// ---------------------------------------------------------------------------

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Seconds since the epoch for the `YYYY-MM-DDTHH:MM:SSZ` timestamps kubectl
/// emits. Anything else is ignored rather than guessed.
fn timestamp_secs(value: &str) -> Option<u64> {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = value.get(0..4)?.parse().ok()?;
    let month: i64 = value.get(5..7)?.parse().ok()?;
    let day: i64 = value.get(8..10)?.parse().ok()?;
    let hour: i64 = value.get(11..13)?.parse().ok()?;
    let minute: i64 = value.get(14..16)?.parse().ok()?;
    let second: i64 = value.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
    u64::try_from(seconds).ok()
}

fn format_age(seconds: u64) -> String {
    match seconds {
        s if s >= 86_400 => format!("{}d", s / 86_400),
        s if s >= 3600 => format!("{}h", s / 3600),
        s if s >= 60 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

fn age_of(created: Option<&str>, now: u64) -> (String, u64) {
    let seconds = created
        .and_then(timestamp_secs)
        .map(|then| now.saturating_sub(then))
        .unwrap_or(0);
    (format_age(seconds), seconds)
}

fn container_requests(pod: &Value) -> String {
    let Some(requests) = pod["spec"]["containers"]
        .as_array()
        .and_then(|containers| containers.first())
        .and_then(|container| container["resources"]["requests"].as_object())
    else {
        return String::new();
    };
    let mut parts = Vec::new();
    for key in ["cpu", "memory"] {
        if let Some(value) = requests.get(key).and_then(Value::as_str) {
            parts.push(format!("{key}={value}"));
        }
    }
    parts.join(" ")
}

fn pod_row(pod: &Value, now: u64) -> Value {
    let meta = &pod["metadata"];
    let name = meta["name"].as_str().unwrap_or("");
    let namespace = meta["namespace"].as_str().unwrap_or("");
    let (age, age_seconds) = age_of(meta["creationTimestamp"].as_str(), now);
    let phase = pod["status"]["phase"].as_str().unwrap_or("Unknown");
    let statuses = pod["status"]["containerStatuses"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let total = statuses
        .len()
        .max(pod["spec"]["containers"].as_array().map_or(0, Vec::len));
    let ready = statuses
        .iter()
        .filter(|container| container["ready"].as_bool().unwrap_or(false))
        .count();
    let restarts: u64 = statuses
        .iter()
        .filter_map(|container| container["restartCount"].as_u64())
        .sum();
    let waiting = statuses
        .iter()
        .filter_map(|container| container["state"]["waiting"]["reason"].as_str())
        .find(|reason| !reason.is_empty());
    let state = match waiting {
        Some(reason) => reason,
        None if phase == "Running" && ready < total => "Not Ready",
        None => phase,
    };
    let image = pod["spec"]["containers"]
        .as_array()
        .and_then(|containers| containers.first())
        .and_then(|container| container["image"].as_str())
        .unwrap_or("");
    let node = pod["spec"]["nodeName"].as_str().unwrap_or("");
    let ports: Vec<String> = pod["spec"]["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|container| container["ports"].as_array())
        .flatten()
        .filter_map(|port| {
            let number = port["containerPort"].as_u64()?;
            let protocol = port["protocol"].as_str().unwrap_or("TCP");
            Some(format!("{number}/{protocol}"))
        })
        .collect();
    let phase_token = match phase {
        "Running" => "running",
        "Pending" => "pending",
        "Failed" => "failed",
        "Succeeded" => "stopped",
        _ => "pending",
    };
    json!({
        "key": format!("{CONTEXT}/{namespace}/pod/{name}"),
        "name": name,
        "source": image,
        "state": state,
        "detail": format!("Ready {ready}/{total} · {restarts} restarts · {node} · {age}"),
        "limits": container_requests(pod),
        "localPorts": [],
        "k8s": {
            "kind": "pod",
            "context": CONTEXT,
            "namespace": namespace,
            "phase": phase_token,
            "ready": format!("{ready}/{total}"),
            "restarts": restarts,
            "node": node,
            "age": age,
            "ageSeconds": age_seconds,
            "image": image,
            "ports": ports,
        },
    })
}

fn service_row(service: &Value, now: u64) -> Value {
    let meta = &service["metadata"];
    let name = meta["name"].as_str().unwrap_or("");
    let namespace = meta["namespace"].as_str().unwrap_or("");
    let (age, age_seconds) = age_of(meta["creationTimestamp"].as_str(), now);
    let kind = service["spec"]["type"].as_str().unwrap_or("ClusterIP");
    let cluster_ip = service["spec"]["clusterIP"].as_str().unwrap_or("");
    let ports: Vec<String> = service["spec"]["ports"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|port| {
            let number = port["port"].as_u64().unwrap_or(0);
            let protocol = port["protocol"].as_str().unwrap_or("TCP");
            let target = port["targetPort"]
                .as_u64()
                .map(|target| target.to_string())
                .or_else(|| port["targetPort"].as_str().map(str::to_owned));
            match target {
                Some(target) => format!("{number}/{protocol} → {target}"),
                None => format!("{number}/{protocol}"),
            }
        })
        .collect();
    let selector = service["spec"]["selector"]
        .as_object()
        .map(|map| {
            map.iter()
                .map(|(key, value)| format!("{key}={}", value.as_str().unwrap_or("")))
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    let headless = cluster_ip == "None";
    let phase = if headless {
        "headless"
    } else if cluster_ip.is_empty() {
        "pending"
    } else {
        "active"
    };
    let state = match phase {
        "headless" => "Headless",
        "active" => "Active",
        _ => "Pending",
    };
    let mut detail = String::new();
    if !cluster_ip.is_empty() {
        detail.push_str(&format!("ClusterIP {cluster_ip}"));
    }
    if !ports.is_empty() {
        if !detail.is_empty() {
            detail.push_str(" · ");
        }
        detail.push_str(&ports.join(", "));
    }
    if detail.is_empty() {
        detail = kind.to_owned();
    }
    json!({
        "key": format!("{CONTEXT}/{namespace}/service/{name}"),
        "name": name,
        "source": kind,
        "state": state,
        "detail": detail,
        "limits": "",
        "localPorts": [],
        "k8s": {
            "kind": "service",
            "context": CONTEXT,
            "namespace": namespace,
            "phase": phase,
            "clusterIP": cluster_ip,
            "ports": ports,
            "selector": selector,
            "age": age,
            "ageSeconds": age_seconds,
        },
    })
}

fn capped(mut items: Vec<Value>) -> Value {
    if items.len() > MAX_ITEMS {
        items.truncate(MAX_ITEMS);
        items.push(json!({
            "key": "notice",
            "name": "Truncated",
            "source": "",
            "state": "Truncated",
            "detail": format!("Showing the first {MAX_ITEMS} items"),
            "limits": "",
            "localPorts": [],
            "k8s": { "kind": "notice", "context": CONTEXT, "phase": "error" },
        }));
    }
    json!({ "items": items })
}

fn pods(args: &[String]) -> Result<Value> {
    ensure_running()?;
    let namespace = namespace_args(args)?;
    let mut argv = vec!["get", "pods", "-o", "json"];
    argv.extend(namespace.iter().map(String::as_str));
    let raw = checked(&mut kubectl(&argv)?).context("kubectl get pods")?;
    let value: Value = serde_json::from_str(&raw).context("Unexpected kubectl output")?;
    let now = now_secs();
    let items = value["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|pod| pod_row(pod, now))
        .collect();
    Ok(capped(items))
}

fn services(args: &[String]) -> Result<Value> {
    ensure_running()?;
    let namespace = namespace_args(args)?;
    let mut argv = vec!["get", "services", "-o", "json"];
    argv.extend(namespace.iter().map(String::as_str));
    let raw = checked(&mut kubectl(&argv)?).context("kubectl get services")?;
    let value: Value = serde_json::from_str(&raw).context("Unexpected kubectl output")?;
    let now = now_secs();
    let items = value["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|service| service_row(service, now))
        .collect();
    Ok(capped(items))
}

fn pod_logs(args: &[String]) -> Result<Value> {
    ensure_running()?;
    ensure!(
        args.len() >= 2,
        "invalid: expected a namespace and a pod name"
    );
    let namespace = dns_label(&args[0], "namespace")?;
    let pod = dns_label(&args[1], "pod name")?;
    let mut container: Option<&str> = None;
    let mut lines = 500u32;
    let mut timestamps = false;
    let mut previous = false;
    let mut index = 2;
    while index < args.len() {
        match args[index].as_str() {
            "--container" => {
                let value = args
                    .get(index + 1)
                    .context("invalid: --container needs a value")?;
                container = Some(dns_label(value, "container name")?);
                index += 2;
            }
            "--lines" => {
                let value = args
                    .get(index + 1)
                    .context("invalid: --lines needs a value")?;
                lines = value
                    .parse()
                    .with_context(|| "invalid: --lines must be a number")?;
                ensure!(
                    (1..=5000).contains(&lines),
                    "invalid: --lines must be between 1 and 5000"
                );
                index += 2;
            }
            "--timestamps" => {
                timestamps = true;
                index += 1;
            }
            "--previous" => {
                previous = true;
                index += 1;
            }
            other => bail!("invalid: unexpected argument \"{other}\""),
        }
    }
    let lines = lines.to_string();
    let mut argv = vec!["logs", "-n", namespace, pod, "--tail", &lines];
    if let Some(container) = container {
        argv.extend(["--container", container]);
    }
    if timestamps {
        argv.push("--timestamps");
    }
    if previous {
        argv.push("--previous");
    }
    let output = checked(&mut kubectl(&argv)?).context("kubectl logs")?;
    Ok(json!({ "output": output }))
}

// ---------------------------------------------------------------------------
// Dispatcher
// ---------------------------------------------------------------------------

pub(crate) fn run(action: &str, args: &[String]) -> Result<Value> {
    match action {
        "k8s-status" => status(),
        "k8s-enable" => enable(),
        "k8s-start" => start(),
        "k8s-stop" => stop(),
        "k8s-disable" => disable(args),
        "k8s-kubeconfig" => kubeconfig(),
        "pods" => pods(args),
        "services" => services(args),
        "pod-logs" => pod_logs(args),
        "k8s-forward-start" => forward_start(args),
        "k8s-forward-stop" => forward_stop(args),
        _ => bail!("Unsupported action"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_are_well_formed() {
        assert_eq!(K3S_SHA256_ARM64.len(), 64);
        assert!(K3S_SHA256_ARM64.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(K3S_VERSION.starts_with('v'));
        assert!(K3S_VERSION.contains("+k3s"));
    }

    #[test]
    fn dns_labels_are_strict() {
        for ok in ["default", "kube-system", "nginx-1", "a", "0abc"] {
            assert!(dns_label(ok, "namespace").is_ok(), "{ok}");
        }
        let long = "a".repeat(64);
        for bad in [
            "",
            "-web",
            "web-",
            "Web",
            "web_1",
            "a.b",
            long.as_str(),
            "web;rm",
        ] {
            assert!(dns_label(bad, "namespace").is_err(), "{bad}");
        }
    }

    #[test]
    fn ports_are_validated() {
        assert_eq!(local_port("18080").unwrap(), 18080);
        assert_eq!(remote_port("80").unwrap(), 80);
        for bad in ["80", "0", "70000", "abc", "6445", "55229"] {
            assert!(local_port(bad).is_err(), "{bad}");
        }
        for bad in ["0", "70000", "abc"] {
            assert!(remote_port(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn namespace_arguments_are_validated() {
        assert_eq!(
            namespace_args(&[]).unwrap(),
            ["--namespace".to_owned(), "default".to_owned()]
        );
        assert_eq!(
            namespace_args(&["--namespace".to_owned(), "kube-system".to_owned()]).unwrap(),
            ["--namespace".to_owned(), "kube-system".to_owned()]
        );
        assert_eq!(
            namespace_args(&["--all-namespaces".to_owned()]).unwrap(),
            ["--all-namespaces".to_owned()]
        );
        for bad in [
            vec!["--namespace".to_owned(), "Bad".to_owned()],
            vec!["--namespace".to_owned(), "web;rm".to_owned()],
            vec!["--namespace".to_owned()],
            vec!["other".to_owned()],
        ] {
            assert!(namespace_args(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn disable_arguments_match_the_ui_contract() {
        let no_args: Vec<String> = Vec::new();
        assert!(!disable_arguments(&no_args).unwrap());
        assert!(disable_arguments(&["--delete-data".to_owned()]).unwrap());
        for bad in [
            vec!["--yes".to_owned()],
            vec!["--delete-data".to_owned(), "--yes".to_owned()],
        ] {
            assert!(disable_arguments(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn guest_commands_quote_every_value() {
        assert_eq!(
            remote_script("install", &[K3S_VERSION, "abc"]),
            "sudo -n bash -s -- 'install' 'v1.37.4+k3s1' 'abc'"
        );
        assert_eq!(
            remote_script("uninstall", &["--delete-data"]),
            "sudo -n bash -s -- 'uninstall' '--delete-data'"
        );
        assert_eq!(
            remote_kubectl(&["logs", "-n", "default", "web", "--tail", "5"]),
            "sudo -n k3s kubectl 'logs' '-n' 'default' 'web' '--tail' '5'"
        );
        // A quote in a value is spliced, never left to terminate the word.
        assert_eq!(remote_kubectl(&["a'b"]), "sudo -n k3s kubectl 'a'\"'\"'b'");
    }

    #[test]
    fn kubeconfig_is_extracted_and_rewritten() {
        let yaml = "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: Y2E=\n    server: https://127.0.0.1:6443\n  name: default\nusers:\n- name: default\n  user:\n    client-certificate-data: Y2VydA==\n    client-key-data: a2V5\n";
        let fields = kubeconfig_fields(yaml).unwrap();
        let out = render_kubeconfig(&fields);
        assert!(out.contains("server: https://127.0.0.1:6445"));
        assert!(out.contains("certificate-authority-data: Y2E="));
        assert!(out.contains("client-certificate-data: Y2VydA=="));
        assert!(out.contains("client-key-data: a2V5"));
        assert!(!out.contains("6443"));
        for bad in [
            yaml.replace("    server: https://127.0.0.1:6443\n", ""),
            format!("{yaml}    server: https://127.0.0.1:6443\n"),
            yaml.replace("https://127.0.0.1:6443", "https://10.0.0.1:6443"),
            yaml.replace("Y2E=", "not base64!"),
            yaml.replace("a2V5", ""),
        ] {
            assert!(kubeconfig_fields(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pods_are_normalized() {
        let now = 1_800_000_000;
        let pod = json!({
            "metadata": {"name": "web-1", "namespace": "default", "creationTimestamp": "2026-12-20T00:00:00Z"},
            "spec": {
                "nodeName": "kiln-docker",
                "containers": [{
                    "name": "web",
                    "image": "nginx:1.27",
                    "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}},
                    "ports": [{"containerPort": 80, "protocol": "TCP"}]
                }]
            },
            "status": {
                "phase": "Running",
                "containerStatuses": [{"ready": true, "restartCount": 2, "state": {}}]
            }
        });
        let row = pod_row(&pod, now);
        assert_eq!(row["name"], "web-1");
        assert_eq!(row["state"], "Running");
        assert_eq!(row["source"], "nginx:1.27");
        assert_eq!(row["k8s"]["namespace"], "default");
        assert_eq!(row["k8s"]["restarts"], 2);
        assert_eq!(row["k8s"]["ready"], "1/1");
        assert_eq!(row["k8s"]["ports"], json!(["80/TCP"]));
        assert_eq!(row["limits"], "cpu=100m memory=64Mi");
        assert_eq!(row["k8s"]["ageSeconds"], now - 1_797_724_800);
        assert!(row["detail"].as_str().unwrap().contains("2 restarts"));

        // A waiting reason wins over the phase for the display state.
        let crashing = json!({
            "metadata": {"name": "x", "namespace": "default"},
            "spec": {"containers": []},
            "status": {
                "phase": "Running",
                "containerStatuses": [{
                    "ready": false,
                    "restartCount": 5,
                    "state": {"waiting": {"reason": "CrashLoopBackOff"}}
                }]
            }
        });
        assert_eq!(pod_row(&crashing, now)["state"], "CrashLoopBackOff");
    }

    #[test]
    fn services_are_normalized() {
        let now = 1_800_000_000;
        let service = json!({
            "metadata": {"name": "web", "namespace": "default", "creationTimestamp": "2026-12-23T00:00:00Z"},
            "spec": {
                "type": "ClusterIP",
                "clusterIP": "10.43.0.10",
                "selector": {"app": "web"},
                "ports": [{"port": 80, "protocol": "TCP", "targetPort": 8080}]
            }
        });
        let row = service_row(&service, now);
        assert_eq!(row["name"], "web");
        assert_eq!(row["state"], "Active");
        assert_eq!(row["k8s"]["clusterIP"], "10.43.0.10");
        assert_eq!(row["k8s"]["ports"], json!(["80/TCP → 8080"]));
        assert_eq!(row["k8s"]["selector"], "app=web");
        assert_eq!(row["k8s"]["phase"], "active");
        let headless = json!({
            "metadata": {"name": "h", "namespace": "default"},
            "spec": {"clusterIP": "None", "ports": []}
        });
        assert_eq!(service_row(&headless, now)["k8s"]["phase"], "headless");
    }

    #[test]
    fn ages_are_compact() {
        assert_eq!(format_age(0), "0s");
        assert_eq!(format_age(59), "59s");
        assert_eq!(format_age(60), "1m");
        assert_eq!(format_age(3600), "1h");
        assert_eq!(format_age(86_400 * 3 + 5), "3d");
        assert_eq!(timestamp_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(timestamp_secs("2026-12-23T00:00:00Z"), Some(1_797_984_000));
        for bad in ["", "not a time", "2026-13-01T00:00:00Z", "2026-12-23"] {
            assert_eq!(timestamp_secs(bad), None, "{bad}");
        }
    }

    #[test]
    fn status_lines_are_parsed() {
        let status = parse_status(
            "installed=yes\nactive=yes\nboot=no\nnode=Ready\nversion=v1.37.4+k3s1\n\
             mem_total_mib=3900\nmem_available_mib=3000\nk3s_rss_mib=700\n",
        );
        assert!(status.installed);
        assert!(status.active);
        assert!(!status.boot);
        assert_eq!(status.node, "Ready");
        assert_eq!(status.version, "v1.37.4+k3s1");
        assert_eq!(status.mem_total_mib, 3900);
        assert_eq!(status.mem_available_mib, 3000);
        assert_eq!(status.k3s_rss_mib, 700);
        let empty = parse_status("garbage\n");
        assert!(!empty.installed);
        assert_eq!(empty.node, "Absent");
        assert_eq!(empty.version, "-");
    }

    #[test]
    fn forward_metadata_round_trips() {
        let meta = ForwardMeta {
            pid: 4242,
            local: 18080,
            remote: 8080,
            host: "10.43.0.10".to_owned(),
        };
        assert_eq!(parse_forward(&render_forward(&meta)), Some(meta));
        for bad in [
            "",
            "{}",
            r#"{"pid":0,"localPort":18080,"remotePort":80,"host":"10.43.0.10"}"#,
            r#"{"pid":1,"localPort":80,"remotePort":80,"host":"10.43.0.10"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":0,"host":"10.43.0.10"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":"not an ip"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80}"#,
        ] {
            assert_eq!(parse_forward(bad), None, "{bad}");
        }
        assert!(forward_command(
            "/usr/bin/ssh -N -L 127.0.0.1:18080:10.43.0.10:8080 ubuntu@127.0.0.1",
            18080,
            "10.43.0.10",
            8080
        ));
        assert!(!forward_command(
            "/usr/bin/ssh -N -L 127.0.0.1:18081:10.43.0.10:8080 ubuntu@127.0.0.1",
            18080,
            "10.43.0.10",
            8080
        ));
        assert!(!forward_command(
            "/usr/bin/ssh -N -L 127.0.0.1:18080:10.0.0.1:8080 ubuntu@127.0.0.1",
            18080,
            "10.43.0.10",
            8080
        ));
        assert!(!forward_command(
            "/bin/ssh -N -L 127.0.0.1:18080:10.43.0.10:8080 ubuntu@127.0.0.1",
            18080,
            "10.43.0.10",
            8080
        ));
    }

    #[test]
    fn tunnel_arguments_are_loopback_only() {
        let args = api_tunnel_args();
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-L", "127.0.0.1:6445:127.0.0.1:6443"]));
        assert!(args.iter().any(|arg| arg == "ExitOnForwardFailure=yes"));
        assert!(args.iter().any(|arg| arg == "ControlMaster=no"));
        assert!(args.iter().any(|arg| arg == "ControlPath=none"));
        assert!(!args.iter().any(|arg| arg.contains("0.0.0.0")));
    }

    fn sample_kubeconfig() -> String {
        [
            "apiVersion: v1",
            "clusters:",
            "- cluster:",
            "    certificate-authority-data: Y2E=",
            "    server: https://127.0.0.1:6443",
            "  name: default",
            "users:",
            "- name: default",
            "  user:",
            "    client-certificate-data: Y2VydA==",
            "    client-key-data: a2V5",
            "",
        ]
        .join("\n")
    }

    #[test]
    fn kubeconfig_accepts_quoted_fields_and_rejects_bad_base64() {
        let quoted = sample_kubeconfig()
            .replace(
                "server: https://127.0.0.1:6443",
                "server: \"https://127.0.0.1:6443\"",
            )
            .replace("Y2E=", "'Y2E='");
        let fields = kubeconfig_fields(&quoted).unwrap();
        assert_eq!(fields.certificate_authority, "Y2E=");
        assert_eq!(fields.client_certificate, "Y2VydA==");
        assert_eq!(fields.client_key, "a2V5");

        let base = sample_kubeconfig();
        for bad in [
            "Y2E",   // length is not a multiple of four
            "Y2E==", // still not a multiple of four
            "Y=E=",  // padding in the middle
            "Y2E!",  // outside the base64 alphabet
            "Y2 E",  // whitespace
            "",      // empty value
        ] {
            let yaml = base.replace("Y2E=", bad);
            assert!(kubeconfig_fields(&yaml).is_err(), "{bad:?}");
        }
        // A duplicate field is rejected even if both values are valid.
        let duplicate = base.replace("Y2E=", "Y2E=\n    certificate-authority-data: Y2E=");
        assert!(kubeconfig_fields(&duplicate).is_err());
        for key in [
            "certificate-authority-data",
            "client-certificate-data",
            "client-key-data",
        ] {
            let missing = base
                .lines()
                .filter(|line| !line.trim_start().starts_with(key))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(kubeconfig_fields(&missing).is_err(), "{key}");
        }
        assert!(kubeconfig_fields(&base.replace("6443", "6444")).is_err());
        assert!(kubeconfig_fields(&base.replace("https://", "http://")).is_err());
    }

    #[test]
    fn timestamp_components_are_bounded() {
        assert!(timestamp_secs("2024-02-29T12:34:56Z").is_some());
        assert!(timestamp_secs("2026-12-23T23:59:59Z").is_some());
        assert!(timestamp_secs("2026-01-01T00:00:60Z").is_some());
        for bad in [
            "",
            "2026-01-01T00:00:00",
            "2026-01-01 00:00:00Z",
            "2026/01/01T00:00:00Z",
            "abcd-01-01T00:00:00Z",
            "2026-00-01T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-01-00T00:00:00Z",
            "2026-01-32T00:00:00Z",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:60:00Z",
            "2026-01-01T00:00:61Z",
            "1969-12-31T23:59:59Z",
            "9999-99-99T99:99:99Z",
        ] {
            assert_eq!(timestamp_secs(bad), None, "{bad}");
        }
        // A future creation timestamp saturates instead of underflowing.
        assert_eq!(
            age_of(Some("2030-01-01T00:00:00Z"), 1_000),
            ("0s".to_owned(), 0)
        );
        assert_eq!(age_of(Some("garbage"), 1_000), ("0s".to_owned(), 0));
        assert_eq!(age_of(None, 1_000), ("0s".to_owned(), 0));
        assert_eq!(format_age(3599), "59m");
        assert_eq!(format_age(86_399), "23h");
    }

    #[test]
    fn status_item_phase_matrix_and_field_gating() {
        let ready = parse_status(
            "installed=yes\nactive=yes\nboot=yes\nnode=Ready\nversion=v1.37.4+k3s1\n\
             mem_total_mib=3900\nmem_available_mib=3000\nk3s_rss_mib=700\n",
        );
        let running = status_item(true, true, &ready, true, true);
        assert_eq!(running["name"], "Kiln Docker VM");
        assert_eq!(running["key"], "kiln-docker/cluster");
        assert_eq!(running["source"], "k3s v1.37.4+k3s1");
        assert_eq!(running["state"], "Running");
        let detail = running["detail"].as_str().unwrap();
        assert!(detail.contains("Node Ready"), "{detail}");
        assert!(detail.contains("k3s 700 MiB RSS"), "{detail}");
        assert!(detail.contains("Memory 900/3900 MiB"), "{detail}");
        assert!(detail.contains("API 127.0.0.1:6445"), "{detail}");
        assert_eq!(running["k8s"]["phase"], "running");
        assert_eq!(running["k8s"]["healthy"], true);
        assert_eq!(running["k8s"]["tunnel"], true);
        assert_eq!(running["k8s"]["kubeconfig"], true);
        assert_eq!(running["k8s"]["version"], "v1.37.4+k3s1");
        assert_eq!(running["k8s"]["boot"], true);

        let no_tunnel = status_item(true, true, &ready, false, false);
        assert!(no_tunnel["detail"]
            .as_str()
            .unwrap()
            .contains("API tunnel stopped"));
        assert_eq!(no_tunnel["k8s"]["tunnel"], false);
        assert_eq!(no_tunnel["k8s"]["kubeconfig"], false);

        let starting = parse_status(
            "installed=yes\nactive=yes\nboot=no\nnode=NotReady\nversion=v1.37.4+k3s1\n",
        );
        let starting_item = status_item(true, true, &starting, true, false);
        assert_eq!(starting_item["state"], "Starting");
        assert_eq!(starting_item["k8s"]["phase"], "starting");
        assert_eq!(starting_item["k8s"]["healthy"], false);
        assert!(starting_item["detail"]
            .as_str()
            .unwrap()
            .contains("Node NotReady"));
        assert!(starting_item["detail"]
            .as_str()
            .unwrap()
            .contains("k3s 0 MiB RSS"));

        let stopped = parse_status("installed=yes\nactive=no\nnode=Ready\nversion=v1.37.4+k3s1\n");
        let stopped_item = status_item(true, true, &stopped, true, false);
        assert_eq!(stopped_item["state"], "Stopped");
        assert_eq!(stopped_item["k8s"]["phase"], "stopped");
        assert_eq!(stopped_item["k8s"]["boot"], false);

        let disabled = parse_status("node=Absent\nversion=-\n");
        let disabled_item = status_item(true, false, &disabled, false, false);
        assert_eq!(disabled_item["state"], "Not Set Up");
        assert_eq!(disabled_item["source"], "-");
        assert_eq!(disabled_item["k8s"]["phase"], "disabled");
        assert!(disabled_item["detail"]
            .as_str()
            .unwrap()
            .contains("not enabled"));
        assert!(disabled_item["k8s"].get("version").is_none());
        assert!(disabled_item["k8s"].get("boot").is_none());

        // An installed cluster always reports version and boot, even when the
        // version/detail data is missing.
        let bare = parse_status("installed=yes\n");
        let bare_item = status_item(true, true, &bare, true, false);
        assert_eq!(bare_item["source"], "-");
        assert_eq!(bare_item["k8s"]["version"], "-");
        assert_eq!(bare_item["k8s"]["boot"], false);

        let vm_stopped = status_item(false, false, &disabled, false, false);
        assert_eq!(vm_stopped["state"], "Not Set Up");
        assert_eq!(vm_stopped["k8s"]["phase"], "disabled");
        assert!(vm_stopped["detail"]
            .as_str()
            .unwrap()
            .contains("Docker VM is not running"));
        let vm_stopped_enabled = status_item(false, true, &ready, false, true);
        assert_eq!(vm_stopped_enabled["state"], "Stopped");
        assert_eq!(vm_stopped_enabled["k8s"]["phase"], "stopped");
        assert!(vm_stopped_enabled["detail"]
            .as_str()
            .unwrap()
            .contains("Docker VM is not running"));
    }

    #[test]
    fn parse_status_ignores_invalid_values_and_last_line_wins() {
        let status = parse_status(
            "installed=Yes\nactive=true\nboot=no\n\
             mem_total_mib=abc\nmem_available_mib=-1\nk3s_rss_mib=12\nk3s_rss_mib=34\n\
             garbage line\nunknown=value\n",
        );
        assert!(!status.installed);
        assert!(!status.active);
        assert!(!status.boot);
        assert_eq!(status.mem_total_mib, 0);
        assert_eq!(status.mem_available_mib, 0);
        assert_eq!(status.k3s_rss_mib, 34);
        assert_eq!(status.node, "Absent");
        assert_eq!(status.version, "-");
    }

    #[test]
    fn service_rows_cover_pending_headless_and_port_shapes() {
        let now = 1_800_000_000;
        let pending = json!({
            "metadata": {"name": "api", "namespace": "default"},
            "spec": {"type": "NodePort"}
        });
        let row = service_row(&pending, now);
        assert_eq!(row["key"], "kiln-docker/default/service/api");
        assert_eq!(row["source"], "NodePort");
        assert_eq!(row["state"], "Pending");
        assert_eq!(row["detail"], "NodePort");
        assert_eq!(row["k8s"]["phase"], "pending");
        assert_eq!(row["k8s"]["clusterIP"], "");
        assert_eq!(row["k8s"]["selector"], "");
        assert_eq!(row["k8s"]["ports"], json!([]));
        assert_eq!(row["k8s"]["age"], "0s");
        assert_eq!(row["k8s"]["ageSeconds"], 0);

        let headless = json!({
            "metadata": {"name": "db", "namespace": "data", "creationTimestamp": "2026-12-23T00:00:00Z"},
            "spec": {
                "type": "ClusterIP",
                "clusterIP": "None",
                "selector": {"app": "web", "tier": "db"},
                "ports": [
                    {"port": 5432, "protocol": "TCP", "targetPort": "postgres"},
                    {"port": 53, "protocol": "UDP", "targetPort": 5353},
                    {"port": 0}
                ]
            }
        });
        let row = service_row(&headless, now);
        assert_eq!(row["state"], "Headless");
        assert_eq!(row["k8s"]["phase"], "headless");
        assert_eq!(
            row["k8s"]["ports"],
            json!(["5432/TCP → postgres", "53/UDP → 5353", "0/TCP"])
        );
        assert_eq!(row["k8s"]["selector"], "app=web,tier=db");
        assert_eq!(
            row["detail"],
            "ClusterIP None · 5432/TCP → postgres, 53/UDP → 5353, 0/TCP"
        );
        assert!(row["k8s"]["ageSeconds"].as_u64().unwrap() > 0);

        let active = json!({
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"clusterIP": "10.43.0.10", "selector": {"app": 1}}
        });
        let row = service_row(&active, now);
        assert_eq!(row["state"], "Active");
        assert_eq!(row["detail"], "ClusterIP 10.43.0.10");
        assert_eq!(row["k8s"]["selector"], "app=");
    }

    #[test]
    fn pod_rows_cover_readiness_phases_and_fallbacks() {
        let now = 1_800_000_000;
        let not_ready = json!({
            "metadata": {"name": "web", "namespace": "default", "creationTimestamp": "2030-01-01T00:00:00Z"},
            "spec": {
                "nodeName": "kiln-docker",
                "containers": [
                    {"name": "a", "image": "nginx:1", "resources": {"requests": {"memory": "64Mi", "cpu": 1}}},
                    {"name": "b", "image": "nginx:2", "ports": [{"containerPort": 80}, {"containerPort": 0, "protocol": "UDP"}, {}]}
                ]
            },
            "status": {
                "phase": "Running",
                "containerStatuses": [
                    {"ready": true, "restartCount": 2, "state": {"waiting": {"reason": ""}}},
                    {"ready": false, "restartCount": 1, "state": {"waiting": {"reason": "ImagePullBackOff"}}}
                ]
            }
        });
        let row = pod_row(&not_ready, now);
        assert_eq!(row["state"], "ImagePullBackOff");
        assert_eq!(row["k8s"]["ready"], "1/2");
        assert_eq!(row["k8s"]["restarts"], 3);
        assert_eq!(row["k8s"]["phase"], "running");
        assert_eq!(row["k8s"]["ports"], json!(["80/TCP", "0/UDP"]));
        assert_eq!(row["limits"], "memory=64Mi");
        assert_eq!(row["k8s"]["age"], "0s");
        assert_eq!(row["detail"], "Ready 1/2 · 3 restarts · kiln-docker · 0s");

        let not_ready_running = json!({
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"containers": [{"name": "a"}, {"name": "b"}]},
            "status": {
                "phase": "Running",
                "containerStatuses": [{"ready": true, "state": {}}]
            }
        });
        let row = pod_row(&not_ready_running, now);
        assert_eq!(row["state"], "Not Ready");
        assert_eq!(row["k8s"]["ready"], "1/2");
        assert_eq!(row["limits"], "");

        for (phase, token) in [
            ("Succeeded", "stopped"),
            ("Failed", "failed"),
            ("Pending", "pending"),
            ("SomethingElse", "pending"),
        ] {
            let pod = json!({
                "metadata": {"name": "p", "namespace": "default"},
                "status": {"phase": phase, "containerStatuses": []}
            });
            let row = pod_row(&pod, now);
            assert_eq!(row["state"], phase);
            assert_eq!(row["k8s"]["phase"], token);
        }

        let empty = pod_row(&json!({}), now);
        assert_eq!(empty["name"], "");
        assert_eq!(empty["source"], "");
        assert_eq!(empty["state"], "Unknown");
        assert_eq!(empty["limits"], "");
        assert_eq!(empty["k8s"]["ready"], "0/0");
        assert_eq!(empty["k8s"]["ports"], json!([]));
        assert_eq!(empty["k8s"]["ageSeconds"], 0);
        assert_eq!(empty["key"], "kiln-docker//pod/");
    }

    #[test]
    fn capped_keeps_exactly_the_limit_and_appends_a_notice() {
        let items = |count: usize| {
            (0..count)
                .map(|index| json!({"key": format!("item-{index}")}))
                .collect::<Vec<_>>()
        };
        let exact = capped(items(MAX_ITEMS));
        let exact_items = exact["items"].as_array().unwrap();
        assert_eq!(exact_items.len(), MAX_ITEMS);
        assert_eq!(exact_items[0]["key"], "item-0");
        assert!(exact_items.iter().all(|item| item["key"] != "notice"));

        let over = capped(items(MAX_ITEMS + 1));
        let over_items = over["items"].as_array().unwrap();
        assert_eq!(over_items.len(), MAX_ITEMS + 1);
        let last = format!("item-{}", MAX_ITEMS - 1);
        assert_eq!(over_items[MAX_ITEMS - 1]["key"], last.as_str());
        let notice = &over_items[MAX_ITEMS];
        assert_eq!(notice["key"], "notice");
        assert_eq!(notice["name"], "Truncated");
        assert_eq!(notice["state"], "Truncated");
        assert_eq!(notice["detail"], "Showing the first 500 items");
        assert_eq!(notice["k8s"]["kind"], "notice");
        assert_eq!(notice["k8s"]["phase"], "error");
    }

    #[test]
    fn forward_metadata_rejects_out_of_range_and_mistyped_fields() {
        let good =
            r#"{"pid":1,"localPort":1024,"remotePort":65535,"host":"10.43.0.10","extra":true}"#;
        assert_eq!(
            parse_forward(good),
            Some(ForwardMeta {
                pid: 1,
                local: 1024,
                remote: 65535,
                host: "10.43.0.10".to_owned(),
            })
        );
        let max_pid = format!(
            r#"{{"pid":{},"localPort":65535,"remotePort":1,"host":"127.0.0.1"}}"#,
            u32::MAX
        );
        assert!(parse_forward(&max_pid).is_some());
        for bad in [
            r#"{"pid":4294967296,"localPort":18080,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":-1,"localPort":18080,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1.5,"localPort":18080,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":"1","localPort":18080,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":true,"localPort":18080,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":1023,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":65536,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":-1,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":"18080","remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":65536,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":-1,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":"::1"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":"10.0.0.1 "}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":""}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":123}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":null}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80}"#,
            "[]",
            "null",
            "",
        ] {
            assert_eq!(parse_forward(bad), None, "{bad}");
        }

        let meta = ForwardMeta {
            pid: 4242,
            local: 18080,
            remote: 8080,
            host: "10.43.0.10".to_owned(),
        };
        let rendered = render_forward(&meta);
        assert!(rendered.contains(r#""provider":"docker""#));
        assert_eq!(parse_forward(&rendered), Some(meta.clone()));

        let active = forward_item(&meta, true);
        assert_eq!(active["key"], "forward/127.0.0.1:18080");
        assert_eq!(active["name"], "18080");
        assert_eq!(active["source"], "10.43.0.10:8080");
        assert_eq!(active["state"], "Active");
        assert_eq!(
            active["detail"],
            "127.0.0.1:18080 → 10.43.0.10:8080 · pid 4242"
        );
        assert_eq!(active["localPorts"], json!([18080]));
        assert_eq!(active["k8s"]["kind"], "forward");
        assert_eq!(active["k8s"]["phase"], "active");
        assert_eq!(active["k8s"]["localPort"], 18080);
        assert_eq!(active["k8s"]["remotePort"], 8080);
        assert_eq!(active["k8s"]["target"], "10.43.0.10");
        assert_eq!(active["k8s"]["healthy"], true);
        assert_eq!(forward_item(&meta, false)["state"], "Started");
    }

    #[test]
    fn resolve_target_rejects_bad_shapes_before_calling_kubectl() {
        for bad in [
            "web",
            "svc/",
            "svc/Bad_Name",
            "deploy/web",
            "/web",
            "svc/web/extra",
        ] {
            assert!(resolve_target("default", bad).is_err(), "{bad}");
        }
    }
}
