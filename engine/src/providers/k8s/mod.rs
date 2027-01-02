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

mod cluster;
mod forward;
mod resources;
#[cfg(test)]
mod tests;

pub(crate) use cluster::stop_quietly;
use cluster::{disable, enable, kubeconfig, start, status, stop};
use forward::{forward_start, forward_stop};
use resources::{pod_logs, pods, services};
/// Pinned k3s release and the SHA-256 of its `k3s-arm64` asset. Bump both in
/// one commit: the hash is what guarantees the arm64 asset, never Rosetta.
pub(crate) const K3S_VERSION: &str = "v1.37.4+k3s1";
pub(crate) const K3S_SHA256_ARM64: &str =
    "01b36617b995c4f796072a711c52eb82631cb7340e0de07884b80ff6125118f0";
/// k3s serves the API here inside the guest.
pub(crate) const GUEST_API_PORT: u16 = 6443;
/// The loopback port the SSH tunnel exposes to the Mac.
pub(crate) const API_TUNNEL_PORT: u16 = 6445;

pub(super) const K8S_DIR: &str = "k8s";
pub(super) const ENABLED: &str = "enabled";
pub(super) const STATE: &str = "state.json";
pub(super) const KUBECONFIG: &str = "kubeconfig";
pub(super) const API_PID: &str = "api.pid";
pub(super) const API_LOG: &str = "api.log";
pub(super) const FORWARDS: &str = "forwards";
pub(super) const CONTEXT: &str = "kiln-docker";
pub(super) const MAX_ITEMS: usize = 500;
/// macOS `O_NOFOLLOW`.
pub(super) const O_NOFOLLOW: i32 = 0x0100;
pub(super) const READY_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const STOP_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const STEP: Duration = Duration::from_millis(100);

/// The guest-side helper. It runs as `sudo -n bash -s -- <action> [args]`, so
/// the script itself arrives on stdin and never becomes part of the remote
/// shell command line. It refuses anything but arm64 and never enables the
/// unit at boot.
pub(super) const K3S_SCRIPT: &str = r##"set -eu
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

pub(super) fn euid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

pub(super) fn k8s_dir() -> Result<PathBuf> {
    let dir = vm::root()?.join(K8S_DIR);
    fs::create_dir_all(&dir)?;
    vm::restrict(&dir, 0o700)?;
    Ok(dir)
}

/// The path without creating anything, for read-only actions.
pub(super) fn k8s_dir_readonly() -> Result<PathBuf> {
    Ok(vm::root()?.join(K8S_DIR))
}

pub(super) fn read_private(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.uid() != euid() || meta.mode() & 0o077 != 0 {
        return None;
    }
    fs::read_to_string(path).ok()
}

pub(super) fn open_private(path: &Path) -> Result<fs::File> {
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

pub(super) fn remove_private(path: &Path) -> Result<()> {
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

pub(super) fn write_private_atomic(dir: &Path, name: &str, content: &str) -> Result<PathBuf> {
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

pub(super) fn ensure_running() -> Result<()> {
    ensure!(vm::is_running(), "not-running: Start the Docker VM first");
    Ok(())
}

pub(super) fn remote_script(action: &str, args: &[&str]) -> String {
    let mut remote = String::with_capacity(
        21 + action.len() + args.iter().map(|arg| arg.len() + 3).sum::<usize>(),
    );
    remote.push_str("sudo -n bash -s -- ");
    push_quoted(&mut remote, action);
    for arg in args {
        remote.push(' ');
        push_quoted(&mut remote, arg);
    }
    remote
}

pub(super) fn script_command(action: &str, args: &[&str]) -> Result<Command> {
    let mut command = vm::ssh()?;
    command.arg(remote_script(action, args));
    Ok(command)
}

pub(super) fn run_script(action: &str, args: &[&str]) -> Result<String> {
    let mut command = script_command(action, args)?;
    checked_with_input(&mut command, K3S_SCRIPT.as_bytes()).with_context(|| format!("k3s {action}"))
}

pub(super) fn remote_kubectl(args: &[&str]) -> String {
    let mut remote =
        String::with_capacity(19 + args.iter().map(|arg| arg.len() + 3).sum::<usize>());
    remote.push_str("sudo -n k3s kubectl");
    for arg in args {
        remote.push(' ');
        push_quoted(&mut remote, arg);
    }
    remote
}

pub(super) fn kubectl(args: &[&str]) -> Result<Command> {
    let mut command = vm::ssh()?;
    command.arg(remote_kubectl(args));
    Ok(command)
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// DNS-1123 label: lowercase alphanumerics and `-`, starting and ending with an
/// alphanumeric. Namespaces, pod, service and container names share the rule.
pub(super) fn dns_label<'a>(value: &'a str, what: &str) -> Result<&'a str> {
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

pub(super) fn parse_port(value: &str, what: &str, min: u16) -> Result<u16> {
    let port: u16 = value
        .parse()
        .with_context(|| format!("invalid: {what} must be a number between 1 and 65535"))?;
    ensure!(port >= min, "invalid: {what} must be {min} or higher");
    Ok(port)
}

pub(super) fn local_port(value: &str) -> Result<u16> {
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

pub(super) fn remote_port(value: &str) -> Result<u16> {
    parse_port(value, "remote port", 1)
}

pub(super) fn namespace_args(args: &[String]) -> Result<Vec<String>> {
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
