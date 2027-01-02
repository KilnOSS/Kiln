use super::*;

// ---------------------------------------------------------------------------
// kubectl JSON normalization
// ---------------------------------------------------------------------------

pub(super) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub(super) fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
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
pub(super) fn timestamp_secs(value: &str) -> Option<u64> {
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

pub(super) fn format_age(seconds: u64) -> String {
    match seconds {
        s if s >= 86_400 => format!("{}d", s / 86_400),
        s if s >= 3600 => format!("{}h", s / 3600),
        s if s >= 60 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

pub(super) fn age_of(created: Option<&str>, now: u64) -> (String, u64) {
    let seconds = created
        .and_then(timestamp_secs)
        .map(|then| now.saturating_sub(then))
        .unwrap_or(0);
    (format_age(seconds), seconds)
}

pub(super) fn container_requests(container: Option<&Value>) -> String {
    let Some(requests) =
        container.and_then(|container| container["resources"]["requests"].as_object())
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

pub(super) fn pod_row(pod: &Value, now: u64) -> Value {
    let meta = &pod["metadata"];
    let name = meta["name"].as_str().unwrap_or("");
    let namespace = meta["namespace"].as_str().unwrap_or("");
    let (age, age_seconds) = age_of(meta["creationTimestamp"].as_str(), now);
    let phase = pod["status"]["phase"].as_str().unwrap_or("Unknown");
    let containers = pod["spec"]["containers"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let statuses = pod["status"]["containerStatuses"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let total = statuses.len().max(containers.len());
    let mut ready = 0usize;
    let mut restarts = 0u64;
    let mut waiting: Option<&str> = None;
    for container in statuses {
        if container["ready"].as_bool().unwrap_or(false) {
            ready += 1;
        }
        restarts += container["restartCount"].as_u64().unwrap_or(0);
        if waiting.is_none() {
            waiting = container["state"]["waiting"]["reason"]
                .as_str()
                .filter(|reason| !reason.is_empty());
        }
    }
    let state = match waiting {
        Some(reason) => reason,
        None if phase == "Running" && ready < total => "Not Ready",
        None => phase,
    };
    let image = containers
        .first()
        .and_then(|container| container["image"].as_str())
        .unwrap_or("");
    let node = pod["spec"]["nodeName"].as_str().unwrap_or("");
    let ports: Vec<String> = containers
        .iter()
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
        "limits": container_requests(containers.first()),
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

pub(super) fn service_row(service: &Value, now: u64) -> Value {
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
            match port["targetPort"].as_u64() {
                Some(target) => format!("{number}/{protocol} → {target}"),
                None => match port["targetPort"].as_str() {
                    Some(target) => format!("{number}/{protocol} → {target}"),
                    None => format!("{number}/{protocol}"),
                },
            }
        })
        .collect();
    let mut selector = String::new();
    if let Some(map) = service["spec"]["selector"].as_object() {
        for (index, (key, value)) in map.iter().enumerate() {
            if index > 0 {
                selector.push(',');
            }
            selector.push_str(key);
            selector.push('=');
            selector.push_str(value.as_str().unwrap_or(""));
        }
    }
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
        for (index, port) in ports.iter().enumerate() {
            if index > 0 {
                detail.push_str(", ");
            }
            detail.push_str(port);
        }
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

pub(super) fn capped(mut items: Vec<Value>) -> Value {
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

pub(super) fn pods(args: &[String]) -> Result<Value> {
    ensure_running()?;
    let namespace = namespace_args(args)?;
    let mut argv = vec!["get", "pods", "-o", "json"];
    argv.extend(namespace.iter().map(String::as_str));
    let raw = checked(&mut kubectl(&argv)?).context("kubectl get pods")?;
    let value: Value = serde_json::from_str(&raw).context("Unexpected kubectl output")?;
    let now = now_secs();
    // One past the cap is enough to know truncation happened; building rows
    // for every pod in a large cluster would be wasted work.
    let items = value["items"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_ITEMS + 1)
        .map(|pod| pod_row(pod, now))
        .collect();
    Ok(capped(items))
}

pub(super) fn services(args: &[String]) -> Result<Value> {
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
        .take(MAX_ITEMS + 1)
        .map(|service| service_row(service, now))
        .collect();
    Ok(capped(items))
}

pub(super) fn pod_logs(args: &[String]) -> Result<Value> {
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
