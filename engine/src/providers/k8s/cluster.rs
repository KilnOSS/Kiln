use super::*;
use super::forward::{api_tunnel_pid, ensure_api_tunnel, stop_all_forwards, stop_api_tunnel};
use super::resources::now_secs;

// ---------------------------------------------------------------------------
// Kubeconfig: a strict extractor plus a fixed writer, never a YAML parser
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub(super) struct KubeconfigFields {
    pub(super) certificate_authority: String,
    pub(super) client_certificate: String,
    pub(super) client_key: String,
}

pub(super) fn unquote(value: &str) -> &str {
    for quote in ['\'', '"'] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            return &value[1..value.len() - 1];
        }
    }
    value
}

pub(super) fn extract(yaml: &str, key: &str) -> Result<String> {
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

pub(super) fn base64(value: &str) -> Result<&str> {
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

pub(super) fn kubeconfig_fields(yaml: &str) -> Result<KubeconfigFields> {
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

pub(super) fn render_kubeconfig(fields: &KubeconfigFields) -> String {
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

pub(super) fn fetch_kubeconfig() -> Result<PathBuf> {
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
pub(super) struct GuestStatus {
    pub(super) installed: bool,
    pub(super) active: bool,
    pub(super) boot: bool,
    pub(super) node: String,
    pub(super) version: String,
    pub(super) mem_total_mib: u64,
    pub(super) mem_available_mib: u64,
    pub(super) k3s_rss_mib: u64,
}

pub(super) fn parse_status(raw: &str) -> GuestStatus {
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

pub(super) fn status_item(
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

pub(super) fn status() -> Result<Value> {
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

pub(super) fn enable() -> Result<Value> {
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

pub(super) fn start() -> Result<Value> {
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

pub(super) fn stop() -> Result<Value> {
    let tunnel = stop_api_tunnel()?;
    let raw = if vm::is_running() {
        run_script("stop", &[])?
    } else {
        String::new()
    };
    Ok(json!({ "output": format!("{raw}API: {tunnel}") }))
}

pub(super) fn disable_arguments(args: &[String]) -> Result<bool> {
    match args {
        [] => Ok(false),
        [flag] if flag == "--delete-data" => Ok(true),
        _ => bail!("invalid: expected no arguments or --delete-data"),
    }
}

pub(super) fn disable(args: &[String]) -> Result<Value> {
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

pub(super) fn kubeconfig() -> Result<Value> {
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

