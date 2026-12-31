use super::*;

// ---------------------------------------------------------------------------
// SSH tunnels (API and forwards)
// ---------------------------------------------------------------------------

pub(super) fn forward_args(local: u16, host: &str, remote: u16) -> Vec<String> {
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

pub(super) fn api_tunnel_args() -> Vec<String> {
    forward_args(API_TUNNEL_PORT, "127.0.0.1", GUEST_API_PORT)
}

pub(super) fn ps_command(pid: u32) -> Option<String> {
    Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A pid is ours only when its command line names our ssh binary and the exact
/// loopback forward. A recycled pid therefore never authorizes a signal.
pub(super) fn forward_command(command: &str, local: u16, host: &str, remote: u16) -> bool {
    command.contains("/usr/bin/ssh")
        && command.contains(&format!("-L 127.0.0.1:{local}:{host}:{remote}"))
}

pub(super) fn is_our_forward(pid: u32, local: u16, host: &str, remote: u16) -> bool {
    ps_command(pid).is_some_and(|command| forward_command(&command, local, host, remote))
}

pub(super) fn is_our_api_tunnel(pid: u32) -> bool {
    is_our_forward(pid, API_TUNNEL_PORT, "127.0.0.1", GUEST_API_PORT)
}

pub(super) fn signal(pid: u32, signal: &str) {
    // Best effort: the process may exit between the check and the signal.
    let _ = Command::new("/bin/kill")
        .args([signal, &pid.to_string()])
        .stderr(Stdio::null())
        .status();
}

/// TERM, then KILL only after the grace period. Callers verify ownership
/// immediately before calling this.
pub(super) fn terminate(pid: u32) {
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

pub(super) fn wait_listening(child: &mut Child, port: u16, label: &str) -> Result<()> {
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

pub(super) fn api_tunnel_pid(dir: &Path) -> Result<Option<u32>> {
    let Some(pid) = read_private(&dir.join(API_PID))
        .as_deref()
        .and_then(vm::parse_pid)
    else {
        return Ok(None);
    };
    Ok((vm::process_exists(pid) && is_our_api_tunnel(pid)).then_some(pid))
}

pub(super) fn ensure_api_tunnel() -> Result<String> {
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

pub(super) fn stop_api_tunnel() -> Result<String> {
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
pub(super) struct ForwardMeta {
    pub(super) pid: u32,
    pub(super) local: u16,
    pub(super) remote: u16,
    pub(super) host: String,
}

pub(super) fn parse_forward(raw: &str) -> Option<ForwardMeta> {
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

pub(super) fn render_forward(meta: &ForwardMeta) -> String {
    json!({
        "provider": "docker",
        "pid": meta.pid,
        "localPort": meta.local,
        "remotePort": meta.remote,
        "host": meta.host,
    })
    .to_string()
}

pub(super) fn read_forward(path: &Path) -> Result<Option<ForwardMeta>> {
    Ok(read_private(path).as_deref().and_then(parse_forward))
}

pub(super) fn forwards_dir() -> Result<PathBuf> {
    let dir = k8s_dir()?.join(FORWARDS);
    fs::create_dir_all(&dir)?;
    vm::restrict(&dir, 0o700)?;
    Ok(dir)
}

pub(super) fn forward_item(meta: &ForwardMeta, existing: bool) -> Value {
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
pub(super) fn resolve_target(namespace: &str, target: &str) -> Result<String> {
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

pub(super) fn forward_start(args: &[String]) -> Result<Value> {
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

pub(super) fn forward_stop(args: &[String]) -> Result<Value> {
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

pub(super) fn stop_all_forwards() -> Result<usize> {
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

