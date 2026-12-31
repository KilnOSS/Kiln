use super::{is_running, restrict, root, temp_file, SSH_PORT};
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub(super) const CONTROL_DIR: &str = "ssh";
pub(super) const CONTROL_PATH: &str = "ssh/%C";
pub(super) const CONTROL_PERSIST: &str = "yes";
pub(super) const SERVER_ALIVE_INTERVAL: &str = "15";

/// SSH options shared by every guest call, without the destination. A caller
/// that needs its own options before the destination (the API tunnel) can
/// append them itself. Each value stays its own argument, and `BatchMode`
/// guarantees a call never waits on an interactive prompt.
pub(crate) fn ssh_options(connect_timeout: &str) -> Vec<String> {
    let mut args = vec!["-F".to_owned(), "/dev/null".to_owned()];
    for option in [
        format!("ConnectTimeout={connect_timeout}"),
        "BatchMode=yes".to_owned(),
        "IdentitiesOnly=yes".to_owned(),
        "StrictHostKeyChecking=accept-new".to_owned(),
        "UserKnownHostsFile=known_hosts".to_owned(),
        format!("ServerAliveInterval={SERVER_ALIVE_INTERVAL}"),
    ] {
        args.push("-o".to_owned());
        args.push(option);
    }
    for value in [
        "-i".to_owned(),
        "id_ed25519".to_owned(),
        "-p".to_owned(),
        SSH_PORT.to_string(),
    ] {
        args.push(value);
    }
    args
}

/// [`ssh_options`] plus the connection multiplexing used by ordinary calls and
/// the destination.
pub(super) fn ssh_args(connect_timeout: &str) -> Vec<String> {
    let mut args = ssh_options(connect_timeout);
    for option in [
        "ControlMaster=auto".to_owned(),
        format!("ControlPath={CONTROL_PATH}"),
        format!("ControlPersist={CONTROL_PERSIST}"),
    ] {
        args.push("-o".to_owned());
        args.push(option);
    }
    args.push("ubuntu@127.0.0.1".to_owned());
    args
}

/// Create the multiplexing directory with owner-only access. `ControlPath` is
/// relative to the guest working directory (`~/.kiln`), so this is where the
/// socket lands.
pub(super) fn control_dir(home: &Path) -> Result<PathBuf> {
    let dir = home.join(CONTROL_DIR);
    fs::create_dir_all(&dir)?;
    restrict(home, 0o700)?;
    restrict(&dir, 0o700)?;
    Ok(dir)
}

pub(crate) fn ssh() -> Result<Command> {
    ssh_command(false)
}

/// Like [`ssh`], but asks the remote side for a TTY (needed for an interactive
/// shell). `-t` must precede the destination, so it is inserted before the
/// final host argument rather than appended.
pub(crate) fn ssh_tty() -> Result<Command> {
    ssh_command(true)
}

pub(super) fn ssh_command(tty: bool) -> Result<Command> {
    let home = root()?;
    control_dir(&home)?;
    let mut args = ssh_args("4");
    if tty {
        let host = args.pop().context("Missing SSH destination")?;
        args.push("-t".to_owned());
        args.push(host);
    }
    let mut cmd = Command::new("/usr/bin/ssh");
    cmd.current_dir(home).args(args);
    Ok(cmd)
}

/// A short, non-interactive probe: connect within two seconds and confirm the
/// Docker daemon actually answers. SSH alone goes up before `docker.service`,
/// so `true` would report ready too early; `docker info` is the real gate.
/// The remote command is bounded by `timeout` so a wedged daemon cannot hold
/// the probe open, and the SSH connect timeout stays at two seconds.
pub(super) fn probe_args() -> Vec<String> {
    let mut args = ssh_args("2");
    args.push("timeout 5 docker info".to_owned());
    args
}

/// One readiness probe outcome. `error` carries the last line SSH actually
/// printed so a still-starting or failed boot can say *why* (connection
/// refused by slirp, a wedged `docker info`, …) instead of a bare boolean.
pub(super) struct Probe {
    pub(super) ready: bool,
    pub(super) error: String,
}

/// The last non-empty line of `text`, capped so one chatty line cannot flood
/// an error message. Empty input reports that no error output was produced.
pub(super) fn last_error_line(text: &str) -> String {
    match text.lines().rfind(|line| !line.trim().is_empty()) {
        Some(line) => line.trim().chars().take(200).collect(),
        None => "no error output".to_owned(),
    }
}

/// Probe guest readiness once, keeping SSH's own error for the caller. The
/// probe itself stays bounded (connect timeout plus `timeout 5`), so its
/// output stays small.
pub(super) fn probe_ready(home: &Path) -> Probe {
    let _ = control_dir(home);
    match Command::new("/usr/bin/ssh")
        .current_dir(home)
        .args(probe_args())
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => Probe {
            ready: true,
            error: String::new(),
        },
        Ok(output) => Probe {
            ready: false,
            error: last_error_line(&String::from_utf8_lossy(&output.stderr)),
        },
        Err(error) => Probe {
            ready: false,
            error: format!("could not run ssh: {error}"),
        },
    }
}

/// True only when SSH to the guest succeeds right now. Any failure (refused,
/// timed out, host key not yet known) simply means "not ready".
pub(super) fn ready(home: &Path) -> bool {
    probe_ready(home).ready
}

/// Recorded result of the one-time probe for whether the default user can run
/// `docker` without sudo. Guests that predate the docker group have no file,
/// or the sudo value, so they keep the old behaviour.
pub(super) const DOCKER_PREFIX_FILE: &str = "docker-prefix";
pub(super) const DOCKER_PLAIN: &str = "docker";
pub(super) const DOCKER_SUDO: &str = "sudo -n docker";

/// Map a cached marker to a prefix. Anything unrecognized is a miss, so a
/// truncated or edited file can only cause a fresh probe, never a wrong guess.
pub(super) fn cached_prefix(raw: Option<&str>) -> Option<&'static str> {
    match raw.map(str::trim) {
        Some(DOCKER_PLAIN) => Some(DOCKER_PLAIN),
        Some(DOCKER_SUDO) => Some(DOCKER_SUDO),
        _ => None,
    }
}

/// Docker's permission error, not a connection failure. Only the former means
/// the guest is up and the fallback is worth caching.
pub(super) fn permission_denied(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr)
        .to_ascii_lowercase()
        .contains("permission denied")
}

/// The prefix for guest Docker commands: plain `docker` once the default user
/// is in the docker group, otherwise the sudo fallback that always worked.
///
/// The choice is probed at most once per guest and cached in
/// `~/.kiln/docker-prefix`, so the hot path is one small file read. A probe
/// that cannot reach the guest is never cached: the next call retries.
pub(crate) fn docker_prefix() -> &'static str {
    let Ok(home) = root() else {
        return DOCKER_SUDO;
    };
    let marker = home.join(DOCKER_PREFIX_FILE);
    let raw = fs::read_to_string(&marker).ok();
    if let Some(prefix) = cached_prefix(raw.as_deref()) {
        return prefix;
    }
    // Do not spend a connect timeout when the VM is down: the command that
    // follows would fail at SSH anyway.
    if !is_running() {
        return DOCKER_SUDO;
    }
    let _ = control_dir(&home);
    let output = Command::new("/usr/bin/ssh")
        .current_dir(&home)
        .args(ssh_args("2"))
        .args([DOCKER_PLAIN, "version"])
        .stdin(Stdio::null())
        .output();
    let (prefix, cache) = match &output {
        Ok(output) if output.status.success() => (DOCKER_PLAIN, true),
        Ok(output) if permission_denied(&output.stderr) => (DOCKER_SUDO, true),
        _ => (DOCKER_SUDO, false),
    };
    if cache {
        let _ = fs::write(&marker, format!("{prefix}\n"));
        let _ = restrict(&marker, 0o600);
    }
    prefix
}

