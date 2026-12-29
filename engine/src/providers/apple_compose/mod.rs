//! Docker Compose projects on the Apple Container provider.
//!
//! Apple's runtime has no Compose of its own, so Kiln parses a strict subset,
//! plans `container`, `network` and `volume` commands, and records what it
//! created in `~/.kiln/compose/<project>.json`. Cleanup only touches resources
//! from that state: there is no prefix scan, no `--all` and no pruning.

pub(crate) mod model;
pub(crate) mod plan;
pub(crate) mod state;
pub(crate) mod yaml;

use self::model::{Condition, HealthTest, Healthcheck};
use crate::engine::output::{capture, checked};
use crate::providers::vm;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const VERBS: &[&str] = &["config", "up", "ps", "stop", "down"];
const MAX_PROJECT_NAME: usize = 63;
/// Per-service cap on a health gate, also enforced at parse time.
const MAX_HEALTH_WAIT: u64 = 600;
/// Hard deadline across one `up`, however many gates it runs.
const MAX_UP_HEALTH_WAIT: u64 = 900;

/// A project name is also a state file name, so it is a single safe path
/// component in addition to being usable as a container-name prefix.
pub fn validate_project(name: &str) -> Result<&str> {
    ensure!(!name.is_empty(), "Enter a Compose project name");
    ensure!(
        name.len() <= MAX_PROJECT_NAME,
        "The Compose project name is too long"
    );
    ensure!(
        name != "." && name != "..",
        "The Compose project name is not allowed"
    );
    let mut chars = name.chars();
    let first = chars.next().unwrap_or_default();
    ensure!(
        first.is_ascii_alphanumeric(),
        "A Compose project name must start with a letter or digit"
    );
    ensure!(
        chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')),
        "A Compose project name may only contain letters, digits, '_', '-' and '.'"
    );
    Ok(name)
}

fn compose_file(file: &str) -> Result<(PathBuf, String)> {
    let path = fs::canonicalize(file).with_context(|| format!("Could not open {file}"))?;
    ensure!(path.is_file(), "Select a Compose file");
    let text =
        fs::read_to_string(&path).with_context(|| format!("Could not read {}", path.display()))?;
    Ok((path, text))
}

/// Process environment plus an optional `.env` beside the Compose file. The
/// shell wins, exactly like Compose.
fn environment(directory: &Path) -> Result<BTreeMap<String, String>> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    let dotenv = directory.join(".env");
    let metadata = match fs::symlink_metadata(&dotenv) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(env),
        Err(error) => {
            return Err(error).with_context(|| format!("Could not read {}", dotenv.display()))
        }
    };
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "{} must be a regular file",
        dotenv.display()
    );
    let text = fs::read_to_string(&dotenv)
        .with_context(|| format!("Could not read {}", dotenv.display()))?;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .with_context(|| format!("{}:{}: write KEY=VALUE", dotenv.display(), index + 1))?;
        let key = key.trim();
        ensure!(
            !key.is_empty(),
            "{}:{}: an environment name is empty",
            dotenv.display(),
            index + 1
        );
        env.entry(key.to_owned())
            .or_insert_with(|| value.trim().to_owned());
    }
    Ok(env)
}

fn runtime(label: &str, args: &[String]) -> Result<String> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut command = super::command(false, &refs)?;
    checked(&mut command).with_context(|| format!("container {label}"))
}

fn is_missing(error: &anyhow::Error) -> bool {
    super::error_code(&format!("{error:#}")) == "not-found"
}

fn is_not_running(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}").to_ascii_lowercase();
    message.contains("not running")
        || message.contains("already stopped")
        || message.contains("is stopped")
}

pub fn run(file: &str, project: &str, verb: &str, extra: &[String]) -> Result<String> {
    let project = validate_project(project)?;
    ensure!(VERBS.contains(&verb), "Unsupported Compose action");
    let (path, text) = compose_file(file)?;
    let directory = path
        .parent()
        .context("Select a Compose file")?
        .to_path_buf();
    let mut node = yaml::parse(&text)?;
    let env = environment(&directory)?;
    model::interpolate(&mut node, &env)?;
    let compose = model::parse(&node)?;
    let home = vm::home()?;
    match verb {
        "config" => {
            let plan = plan::build(&compose, project, &directory, &home)?;
            config_json(&plan, &path)
        }
        "up" => {
            let plan = plan::build(&compose, project, &directory, &home)?;
            up(&plan, &home)
        }
        "ps" => ps(project, &home),
        "stop" => {
            let Some(mut current) = state::load(&home, project)? else {
                return Ok(format!("No Compose project {project}"));
            };
            let lines = stop_containers(&mut current)?;
            state::save(&home, &current)?;
            Ok(summary(project, "stopped", &lines))
        }
        "down" => down(project, &home, extra),
        _ => unreachable!("the verb was checked above"),
    }
}

fn summary(project: &str, done: &str, lines: &[String]) -> String {
    if lines.is_empty() {
        format!("Compose project {project} is {done}")
    } else {
        lines.join("\n")
    }
}

fn config_json(plan: &plan::Plan, file: &Path) -> Result<String> {
    let network_create: Vec<Value> = plan
        .networks
        .iter()
        .filter(|resource| !resource.external)
        .map(|resource| {
            json!({
                "name": resource.name,
                "argv": plan.network_create(resource),
            })
        })
        .collect();
    let volume_create: Vec<Value> = plan
        .volumes
        .iter()
        .filter(|resource| !resource.external)
        .map(|resource| {
            json!({
                "name": resource.name,
                "argv": plan.volume_create(resource),
            })
        })
        .collect();
    let container_create: Vec<Value> = plan
        .services
        .iter()
        .map(|service| {
            json!({
                "service": service.service,
                "name": service.name,
                "image": service.image,
                "dependsOn": service.depends_on,
                "dependsOnConditions": service.dependencies.iter().map(|dependency| json!({
                    "service": dependency.service,
                    "condition": dependency.condition.as_str(),
                })).collect::<Vec<_>>(),
                "healthcheck": service.healthcheck.as_ref().map(health_json),
                "ports": service.ports,
                "argv": service.create,
            })
        })
        .collect();
    let container_start: Vec<Value> = plan
        .services
        .iter()
        .map(|service| {
            json!({
                "service": service.service,
                "argv": plan.start(service),
            })
        })
        .collect();
    let value = json!({
        "project": plan.project,
        "file": file.display().to_string(),
        "configHash": plan.config_hash,
        "networks": plan.networks.iter().map(|resource| json!({
            "name": resource.name,
            "external": resource.external,
            "internal": resource.internal,
        })).collect::<Vec<_>>(),
        "volumes": plan.volumes.iter().map(|resource| json!({
            "name": resource.name,
            "external": resource.external,
        })).collect::<Vec<_>>(),
        "commands": {
            "networkCreate": network_create,
            "volumeCreate": volume_create,
            "containerCreate": container_create,
            "containerStart": container_start,
        }
    });
    Ok(serde_json::to_string_pretty(&value)?)
}

fn health_json(check: &Healthcheck) -> Value {
    let (mode, test) = match &check.test {
        Some(HealthTest::Cmd(argv)) => ("cmd", argv.clone()),
        Some(HealthTest::CmdShell(text)) => ("shell", vec![text.clone()]),
        None => ("none", Vec::new()),
    };
    json!({
        "mode": mode,
        "test": test,
        "interval": check.interval,
        "timeout": check.timeout,
        "retries": check.retries,
        "startPeriod": check.start_period,
    })
}

fn up(plan: &plan::Plan, home: &Path) -> Result<String> {
    let mut current = match state::load(home, &plan.project)? {
        Some(existing) => {
            ensure!(
                existing.config_hash == plan.config_hash,
                "Compose project {} already has state for a different configuration; run down first",
                plan.project
            );
            existing
        }
        None => state::State::new(&plan.project, &plan.config_hash),
    };
    let mut lines = Vec::new();
    for service in &plan.services {
        if let Some(argv) = &service.build {
            runtime("build", argv)?;
            lines.push(format!("build {}", service.image));
        }
    }
    for resource in plan.networks.iter().filter(|resource| !resource.external) {
        if current
            .networks
            .iter()
            .any(|entry| entry.name == resource.name)
        {
            continue;
        }
        runtime("network create", &plan.network_create(resource))?;
        current.networks.push(state::Resource {
            name: resource.name.clone(),
            external: false,
            created: true,
        });
        state::save(home, &current)?;
        lines.push(format!("network create {}", resource.name));
    }
    for resource in plan.volumes.iter().filter(|resource| !resource.external) {
        if current
            .volumes
            .iter()
            .any(|entry| entry.name == resource.name)
        {
            continue;
        }
        runtime("volume create", &plan.volume_create(resource))?;
        current.volumes.push(state::Resource {
            name: resource.name.clone(),
            external: false,
            created: true,
        });
        state::save(home, &current)?;
        lines.push(format!("volume create {}", resource.name));
    }
    // A service is waited on only when a later service needs it healthy,
    // matching `up -d` without `--wait`.
    let targets: BTreeSet<&str> = plan
        .services
        .iter()
        .flat_map(|service| service.dependencies.iter())
        .filter(|dependency| dependency.condition == Condition::Healthy)
        .map(|dependency| dependency.service.as_str())
        .collect();
    let project_deadline = Instant::now() + Duration::from_secs(MAX_UP_HEALTH_WAIT);
    for service in &plan.services {
        if !current
            .containers
            .iter()
            .any(|container| container.name == service.name)
        {
            let output = runtime("create", &service.create)?;
            let id = output
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("")
                .trim()
                .to_owned();
            current.containers.push(state::Container {
                service: service.service.clone(),
                name: service.name.clone(),
                id,
                status: "created".to_owned(),
                stop_grace: service.stop_grace,
                health: None,
            });
            state::save(home, &current)?;
            lines.push(format!("create {}", service.name));
        }
        let index = current
            .containers
            .iter()
            .position(|container| container.name == service.name)
            .context("A created container disappeared from state")?;
        if current.containers[index].status != "running" {
            runtime("start", &plan.start(service))?;
            current.containers[index].status = "running".to_owned();
            state::save(home, &current)?;
            lines.push(format!("start {}", service.name));
        }
        if targets.contains(service.service.as_str()) {
            // Deliberate choice: a failed gate does not roll back. Services
            // already started stay as they are, and the error names the
            // blocked dependents and asks for `down`, matching the existing
            // one-service-at-a-time behavior.
            let check = service
                .healthcheck
                .as_ref()
                .with_context(|| format!("Service {} needs a healthcheck", service.service))?;
            wait_healthy(
                plan,
                service,
                check,
                &mut current,
                index,
                home,
                &mut lines,
                project_deadline,
            )?;
        }
    }
    Ok(summary(&plan.project, "up", &lines))
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// The argv for one probe. Nothing is interpolated from the host, and the
/// container name is already a validated argv element.
fn probe_args(container: &str, test: &HealthTest) -> Vec<String> {
    let mut args = vec!["exec".to_owned(), container.to_owned()];
    match test {
        HealthTest::Cmd(argv) => args.extend(argv.iter().cloned()),
        HealthTest::CmdShell(text) => {
            args.push("sh".to_owned());
            args.push("-c".to_owned());
            args.push(text.clone());
        }
    }
    args
}

/// Keep progress bounded: the first three probes of each phase, then every
/// tenth, plus one final line.
fn should_log(seen: u32) -> bool {
    seen <= 3 || seen.is_multiple_of(10)
}

fn age(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h", seconds / 3600)
    }
}

fn health_cell(live: &str, recorded: Option<&state::Health>, now: u64) -> String {
    if live != "running" {
        return "-".to_owned();
    }
    match recorded {
        None => "-".to_owned(),
        Some(health) => format!(
            "{} ({} ago)",
            health.status,
            age(now.saturating_sub(health.checked_at))
        ),
    }
}

/// The last non-empty line of stderr (or stdout), stripped of control
/// characters and bounded to 200 characters.
fn snippet(stdout: &str, stderr: &str) -> String {
    let pick = |text: &str| {
        text.lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.trim().to_owned())
    };
    let raw = pick(stderr).or_else(|| pick(stdout)).unwrap_or_default();
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    if cleaned.chars().count() <= 200 {
        cleaned
    } else {
        let mut out: String = cleaned.chars().take(199).collect();
        out.push('…');
        out
    }
}

/// Services that transitively depend on `failed` and therefore never start.
fn blocked_dependents(plan: &plan::Plan, failed: &str) -> Vec<String> {
    let mut blocked: BTreeSet<String> = BTreeSet::new();
    blocked.insert(failed.to_owned());
    loop {
        let before = blocked.len();
        for service in &plan.services {
            if blocked.contains(&service.service) {
                continue;
            }
            if service
                .dependencies
                .iter()
                .any(|dependency| blocked.contains(&dependency.service))
            {
                blocked.insert(service.service.clone());
            }
        }
        if blocked.len() == before {
            break;
        }
    }
    plan.services
        .iter()
        .filter(|service| service.service != failed && blocked.contains(&service.service))
        .map(|service| service.service.clone())
        .collect()
}

fn blocked_sentence(dependents: &[String]) -> String {
    match dependents {
        [] => String::new(),
        [one] => format!("Service {one} was not started."),
        many => format!("Services {} were not started.", many.join(", ")),
    }
}

#[allow(clippy::too_many_arguments)]
fn wait_healthy(
    plan: &plan::Plan,
    service: &plan::ServicePlan,
    check: &Healthcheck,
    current: &mut state::State,
    index: usize,
    home: &Path,
    lines: &mut Vec<String>,
    project_deadline: Instant,
) -> Result<()> {
    let test = check.test.as_ref().context("A health gate needs a test")?;
    let start = Instant::now();
    let budget = Duration::from_secs(check.budget().min(MAX_HEALTH_WAIT));
    let service_deadline = start + budget;
    let container = service.name.clone();
    let dependents = blocked_dependents(plan, &service.service);

    current.containers[index].health = Some(state::Health {
        status: "starting".to_owned(),
        attempts: 0,
        last_exit: 0,
        checked_at: now_unix(),
    });
    state::save(home, current)?;
    let start_suffix = if check.start_period > 0 {
        format!(" (start period {}s)", check.start_period)
    } else {
        String::new()
    };
    lines.push(format!(
        "health {}: starting{start_suffix}",
        service.service
    ));

    let start_period = Duration::from_secs(u64::from(check.start_period));
    let interval = Duration::from_secs(u64::from(check.interval));
    let mut failures = 0u32;
    let mut start_probes = 0u32;
    let mut last_exit = 0u32;

    loop {
        let now = Instant::now();
        if now >= service_deadline || now >= project_deadline {
            let limit = if project_deadline <= service_deadline {
                format!("the {MAX_UP_HEALTH_WAIT}s project limit")
            } else {
                format!("the {MAX_HEALTH_WAIT}s service limit")
            };
            current.containers[index].health = Some(state::Health {
                status: "unhealthy".to_owned(),
                attempts: failures,
                last_exit,
                checked_at: now_unix(),
            });
            state::save(home, current)?;
            lines.push(format!(
                "health {}: unhealthy after {}s (attempt {}/{})",
                service.service,
                start.elapsed().as_secs(),
                failures,
                check.retries
            ));
            bail!(
                "Service {} ({container}) was still not healthy at {limit} after {} attempts (last exit {last_exit}).\n{} Run down to clean up the project.",
                service.service,
                failures,
                blocked_sentence(&dependents)
            );
        }

        let probe_start = Instant::now();
        let args = probe_args(&container, test);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut command = super::command(false, &refs)?;
        let probe_timeout = Duration::from_secs(u64::from(check.timeout));
        let captured = capture(&mut command, probe_timeout)?;
        let elapsed = start.elapsed().as_secs();
        let timed_out = captured.timed_out;
        last_exit = if timed_out {
            124
        } else {
            captured.code.map(|code| code.max(0) as u32).unwrap_or(137)
        };

        if !timed_out && captured.code == Some(0) {
            current.containers[index].health = Some(state::Health {
                status: "healthy".to_owned(),
                attempts: 0,
                last_exit: 0,
                checked_at: now_unix(),
            });
            state::save(home, current)?;
            lines.push(format!(
                "health {}: healthy after {elapsed}s (attempt {}/{})",
                service.service,
                failures + 1,
                check.retries
            ));
            return Ok(());
        }

        if let Some(code) = captured.code {
            if !timed_out && (code == 126 || code == 127) {
                let message = format!(
                    "Service {} healthcheck could not run (exit {code}); check that the command exists in the image. {}",
                    service.service,
                    blocked_sentence(&dependents)
                );
                return Err(anyhow::anyhow!(message));
            }
        }
        let stderr = captured.stderr.to_ascii_lowercase();
        let gone = [
            "no such container",
            "not found",
            "does not exist",
            "not running",
            "is stopped",
            "already stopped",
        ]
        .iter()
        .any(|needle| stderr.contains(needle));
        if gone {
            let message = format!(
                "Service {} ({container}) stopped while waiting for its healthcheck. {}",
                service.service,
                blocked_sentence(&dependents)
            );
            return Err(anyhow::anyhow!(message));
        }

        let in_start = start.elapsed() < start_period;
        let exit = if timed_out {
            format!("timed out after {}s", check.timeout)
        } else {
            format!("exit {last_exit}")
        };
        if in_start {
            start_probes += 1;
            if should_log(start_probes) {
                lines.push(format!(
                    "health {}: start period check failed after {elapsed}s ({exit})",
                    service.service
                ));
            }
        } else {
            failures += 1;
            if should_log(failures) {
                lines.push(format!(
                    "health {}: attempt {}/{} failed after {elapsed}s ({exit})",
                    service.service, failures, check.retries
                ));
            }
            if failures >= check.retries {
                current.containers[index].health = Some(state::Health {
                    status: "unhealthy".to_owned(),
                    attempts: failures,
                    last_exit,
                    checked_at: now_unix(),
                });
                state::save(home, current)?;
                lines.push(format!(
                    "health {}: unhealthy after {elapsed}s (attempt {}/{})",
                    service.service, failures, check.retries
                ));
                let last = if timed_out {
                    format!("(last attempt timed out after {}s)", check.timeout)
                } else {
                    format!("(last exit {last_exit})")
                };
                let output = snippet(&captured.stdout, &captured.stderr);
                let detail = if output.is_empty() {
                    String::new()
                } else {
                    format!("\nLast output: {output}")
                };
                bail!(
                    "Service {} ({container}) did not become healthy after {elapsed}s and {failures} attempts {last}.{detail}\n{} Run down to clean up the project.",
                    service.service,
                    blocked_sentence(&dependents)
                );
            }
        }

        let next = probe_start + interval;
        let now = Instant::now();
        if next > now {
            let wake = next.min(service_deadline).min(project_deadline);
            std::thread::sleep(wake.saturating_duration_since(now));
        }
    }
}

fn inspect_status(raw: &str) -> Option<String> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let object = value
        .as_array()
        .and_then(|items| items.first())
        .unwrap_or(&value);
    for pointer in ["/status/state", "/State/Status", "/State/status", "/state"] {
        if let Some(status) = object.pointer(pointer).and_then(Value::as_str) {
            return Some(status.to_owned());
        }
    }
    None
}

/// Map every container name the runtime knows to its state from one listing.
/// `ls --format json` reports the name as the top-level `id` (with the same
/// value under `configuration.id`) and the state under `status.state`.
fn listed_states(raw: &str) -> Option<Vec<(String, String)>> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let items = value.as_array()?;
    let mut states = Vec::with_capacity(items.len());
    for item in items {
        let name = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| item.pointer("/configuration/id").and_then(Value::as_str));
        let state = item.pointer("/status/state").and_then(Value::as_str);
        if let (Some(name), Some(state)) = (name, state) {
            states.push((name.to_owned(), state.to_owned()));
        }
    }
    Some(states)
}

fn ps(project: &str, home: &Path) -> Result<String> {
    let Some(current) = state::load(home, project)? else {
        return Ok(format!("No Compose project {project}"));
    };
    if current.containers.is_empty() {
        return Ok(format!("No Compose containers for project {project}"));
    }
    // One listing answers every container's state; a per-container `inspect`
    // would spawn one CLI process per service. If the listing shape is
    // unexpected, fall back to inspect below.
    let listed = runtime(
        "ls",
        &[
            "ls".to_owned(),
            "-a".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
        ],
    )
    .ok()
    .and_then(|raw| listed_states(&raw));
    let now = now_unix();
    let mut lines = vec!["SERVICE\tCONTAINER\tSTATUS\tHEALTH".to_owned()];
    let mut any_health = false;
    for container in &current.containers {
        let status = match &listed {
            Some(states) => states
                .iter()
                .find(|(name, _)| *name == container.name)
                .map(|(_, state)| state.clone())
                .unwrap_or_else(|| "missing".to_owned()),
            None => match runtime("inspect", &["inspect".to_owned(), container.name.clone()]) {
                Ok(raw) => inspect_status(&raw).unwrap_or_else(|| container.status.clone()),
                Err(error) if is_missing(&error) => "missing".to_owned(),
                Err(error) => return Err(error),
            },
        };
        let health = health_cell(&status, container.health.as_ref(), now);
        any_health |= health != "-";
        lines.push(format!(
            "{}\t{}\t{}\t{}",
            container.service, container.name, status, health
        ));
    }
    if any_health {
        lines.push("# health is from the last up and is not re-checked by ps".to_owned());
    }
    Ok(lines.join("\n"))
}

fn stop_containers(current: &mut state::State) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    // `stop` takes several containers, but `--time` applies to the whole
    // invocation, so containers are grouped by their own grace period.
    let mut groups: Vec<(Option<u32>, Vec<usize>)> = Vec::new();
    for (index, container) in current.containers.iter().enumerate() {
        if container.status != "running" && container.status != "created" {
            continue;
        }
        match groups
            .iter_mut()
            .find(|(grace, _)| *grace == container.stop_grace)
        {
            Some((_, indexes)) => indexes.push(index),
            None => groups.push((container.stop_grace, vec![index])),
        }
    }
    for (grace, indexes) in groups {
        let mut args = vec!["stop".to_owned()];
        if let Some(grace) = grace {
            args.push("--time".to_owned());
            args.push(grace.to_string());
        }
        args.extend(
            indexes
                .iter()
                .map(|index| current.containers[*index].name.clone()),
        );
        match runtime("stop", &args) {
            Ok(_) => {
                for index in &indexes {
                    let container = &mut current.containers[*index];
                    container.status = "stopped".to_owned();
                    lines.push(format!("stop {}", container.name));
                }
            }
            // One failure must not hide which container caused it, so the
            // batch falls back to the original per-container calls.
            Err(_) => {
                for index in &indexes {
                    let container = &mut current.containers[*index];
                    let mut args = vec!["stop".to_owned()];
                    if let Some(grace) = container.stop_grace {
                        args.push("--time".to_owned());
                        args.push(grace.to_string());
                    }
                    args.push(container.name.clone());
                    match runtime("stop", &args) {
                        Ok(_) => {
                            container.status = "stopped".to_owned();
                            lines.push(format!("stop {}", container.name));
                        }
                        Err(error) if is_missing(&error) || is_not_running(&error) => {
                            container.status = "stopped".to_owned();
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
        }
    }
    Ok(lines)
}

fn down_options(extra: &[String]) -> Result<bool> {
    let mut volumes = false;
    for option in extra {
        match option.as_str() {
            "--volumes" | "-v" => volumes = true,
            other => bail!("Unsupported down option {other}; only --volumes is accepted"),
        }
    }
    Ok(volumes)
}

fn down(project: &str, home: &Path, extra: &[String]) -> Result<String> {
    let volumes = down_options(extra)?;
    let Some(mut current) = state::load(home, project)? else {
        return Ok(format!("No Compose project {project}"));
    };
    let mut lines = stop_containers(&mut current)?;
    state::save(home, &current)?;
    // `delete` accepts several containers, so the common case is one process
    // instead of one per service. A batch failure is retried individually to
    // keep the exact missing-container handling.
    let names: Vec<String> = current
        .containers
        .iter()
        .map(|container| container.name.clone())
        .collect();
    if !names.is_empty() {
        let mut args = vec!["delete".to_owned()];
        args.extend(names.iter().cloned());
        match runtime("delete", &args) {
            Ok(_) => lines.extend(names.iter().map(|name| format!("delete {name}"))),
            Err(_) => {
                for name in &names {
                    let args = vec!["delete".to_owned(), name.clone()];
                    match runtime("delete", &args) {
                        Ok(_) => lines.push(format!("delete {name}")),
                        Err(error) if is_missing(&error) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
    }
    current.containers.clear();
    let networks: Vec<state::Resource> = current
        .networks
        .iter()
        .filter(|resource| resource.created && !resource.external)
        .cloned()
        .collect();
    for resource in networks {
        let args = vec![
            "network".to_owned(),
            "delete".to_owned(),
            resource.name.clone(),
        ];
        match runtime("network delete", &args) {
            Ok(_) => {
                current.networks.retain(|entry| entry.name != resource.name);
                lines.push(format!("network delete {}", resource.name));
            }
            Err(error) if is_missing(&error) => {
                current.networks.retain(|entry| entry.name != resource.name);
            }
            Err(error) => return Err(error),
        }
    }
    if volumes {
        let named: Vec<state::Resource> = current
            .volumes
            .iter()
            .filter(|resource| resource.created && !resource.external)
            .cloned()
            .collect();
        for resource in named {
            let args = vec![
                "volume".to_owned(),
                "delete".to_owned(),
                resource.name.clone(),
            ];
            match runtime("volume delete", &args) {
                Ok(_) => {
                    current.volumes.retain(|entry| entry.name != resource.name);
                    lines.push(format!("volume delete {}", resource.name));
                }
                Err(error) if is_missing(&error) => {
                    current.volumes.retain(|entry| entry.name != resource.name);
                }
                Err(error) => return Err(error),
            }
        }
    }
    let has_created = current.networks.iter().any(|entry| entry.created)
        || current.volumes.iter().any(|entry| entry.created);
    if has_created {
        state::save(home, &current)?;
    } else {
        state::remove(home, project)?;
    }
    let kept: Vec<&str> = current
        .volumes
        .iter()
        .filter(|entry| entry.created)
        .map(|entry| entry.name.as_str())
        .collect();
    if !kept.is_empty() {
        lines.push(format!("kept volumes: {}", kept.join(", ")));
    }
    Ok(summary(project, "down", &lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_names_are_single_safe_components() {
        for good in ["a", "9", "demo", "my-project", "a_b.c", "Kiln1"] {
            assert_eq!(validate_project(good).unwrap(), good);
        }
        for bad in [
            "",
            ".",
            "..",
            "-leading",
            "with space",
            "a/b",
            "../escape",
            "a\nb",
            &"x".repeat(MAX_PROJECT_NAME + 1),
        ] {
            assert!(validate_project(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn down_only_accepts_the_volumes_flag() {
        assert!(!down_options(&[]).unwrap());
        assert!(down_options(&["--volumes".into()]).unwrap());
        assert!(down_options(&["-v".into()]).unwrap());
        for bad in ["--force", "--all", "volumes", "--volumes --force"] {
            assert!(down_options(&[bad.to_owned()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn inspect_status_understands_both_shapes() {
        assert_eq!(
            inspect_status(r#"[{"status":{"state":"running"}}]"#),
            Some("running".to_owned())
        );
        assert_eq!(
            inspect_status(r#"{"State":{"Status":"exited"}}"#),
            Some("exited".to_owned())
        );
        assert_eq!(inspect_status("{}"), None);
        assert_eq!(inspect_status("not json"), None);
    }

    #[test]
    fn listed_states_reads_one_listing() {
        let raw = r#"[
          {"id":"api","configuration":{"id":"api"},"status":{"state":"running"}},
          {"configuration":{"id":"db"},"status":{"state":"exited"}},
          {"id":"broken"}
        ]"#;
        assert_eq!(
            listed_states(raw),
            Some(vec![
                ("api".to_owned(), "running".to_owned()),
                ("db".to_owned(), "exited".to_owned())
            ])
        );
        // Not an array: the caller falls back to inspect.
        assert_eq!(listed_states("{}"), None);
        assert_eq!(listed_states("not json"), None);
    }

    #[test]
    fn config_lists_every_planned_command() {
        use crate::providers::apple_compose::{plan, yaml};
        let home = std::env::temp_dir().join(format!("kiln-config-{}", std::process::id()));
        let _ = fs::create_dir_all(&home);
        let node =
            yaml::parse("services:\n  web:\n    image: nginx\n    ports: [\"8080:80\"]\n").unwrap();
        let compose = model::parse(&node).unwrap();
        let plan = plan::build(&compose, "demo", &home, &home).unwrap();
        let text = config_json(&plan, Path::new("/tmp/demo.yaml")).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["project"], "demo");
        assert_eq!(
            value["commands"]["networkCreate"][0]["argv"][4],
            "demo_default"
        );
        assert_eq!(value["commands"]["containerCreate"][0]["argv"][0], "create");
        assert_eq!(
            value["commands"]["containerStart"][0]["argv"],
            json!(["start", "demo-web-1"])
        );
        let _ = fs::remove_dir_all(&home);
    }

    fn health(status: &str, checked_at: u64) -> state::Health {
        state::Health {
            status: status.to_owned(),
            attempts: 2,
            last_exit: 1,
            checked_at,
        }
    }

    #[test]
    fn health_cells_only_show_for_a_running_container() {
        let recorded = health("healthy", 100);
        assert_eq!(
            health_cell("running", Some(&recorded), 112),
            "healthy (12s ago)"
        );
        assert_eq!(
            health_cell("running", Some(&recorded), 340),
            "healthy (4m ago)"
        );
        assert_eq!(
            health_cell("running", Some(&recorded), 100 + 7200),
            "healthy (2h ago)"
        );
        // A clock going backwards clamps at zero.
        assert_eq!(
            health_cell("running", Some(&recorded), 50),
            "healthy (0s ago)"
        );
        assert_eq!(health_cell("running", None, 112), "-");
        for live in ["created", "exited", "stopped", "missing"] {
            assert_eq!(health_cell(live, Some(&recorded), 112), "-", "{live}");
        }
        assert_eq!(age(59), "59s");
        assert_eq!(age(60), "1m");
        assert_eq!(age(3599), "59m");
        assert_eq!(age(3600), "1h");
    }

    #[test]
    fn progress_is_bounded_and_output_is_snippeted() {
        assert!(should_log(1) && should_log(3) && !should_log(4));
        assert!(should_log(10) && !should_log(11) && should_log(20));
        assert_eq!(
            probe_args(
                "demo-db-1",
                &HealthTest::Cmd(vec!["curl".into(), "-f".into()])
            ),
            ["exec", "demo-db-1", "curl", "-f"]
        );
        assert_eq!(
            probe_args("demo-db-1", &HealthTest::CmdShell("true || exit 1".into())),
            ["exec", "demo-db-1", "sh", "-c", "true || exit 1"]
        );
        assert_eq!(snippet("", "first\nFATAL: boom\n"), "FATAL: boom");
        assert_eq!(snippet("out only", ""), "out only");
        let long = format!("{}\n", "x".repeat(500));
        assert_eq!(snippet("", &long).chars().count(), 200);
        assert!(!snippet("", "a\u{1}b").contains('\u{1}'));
    }

    #[test]
    fn blocked_dependents_are_transitive() {
        let home = std::env::temp_dir().join(format!("kiln-blocked-{}", std::process::id()));
        let _ = fs::create_dir_all(&home);
        let node = yaml::parse(
            "\
services:
  db:
    image: alpine
    healthcheck:
      test: [\"CMD\", \"true\"]
  web:
    image: alpine
    depends_on:
      db:
        condition: service_healthy
  api:
    image: alpine
    depends_on:
      web:
        condition: service_started
  other:
    image: alpine
",
        )
        .unwrap();
        let planned = plan::build(&model::parse(&node).unwrap(), "demo", &home, &home).unwrap();
        assert_eq!(blocked_dependents(&planned, "db"), ["web", "api"]);
        assert_eq!(blocked_dependents(&planned, "other"), Vec::<String>::new());
        assert_eq!(
            blocked_sentence(&["web".into()]),
            "Service web was not started."
        );
        assert_eq!(
            blocked_sentence(&["web".into(), "api".into()]),
            "Services web, api were not started."
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn config_includes_health_and_conditions() {
        let home = std::env::temp_dir().join(format!("kiln-config-health-{}", std::process::id()));
        let _ = fs::create_dir_all(&home);
        let node = yaml::parse(
            "\
services:
  db:
    image: alpine
    healthcheck:
      test: [\"CMD-SHELL\", \"true\"]
      interval: 5s
      retries: 2
  web:
    image: alpine
    depends_on:
      db:
        condition: service_healthy
",
        )
        .unwrap();
        let planned = plan::build(&model::parse(&node).unwrap(), "demo", &home, &home).unwrap();
        let text = config_json(&planned, Path::new("/tmp/demo.yaml")).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        let services = &value["commands"]["containerCreate"];
        assert_eq!(services[0]["service"], "db");
        assert_eq!(services[0]["healthcheck"]["mode"], "shell");
        assert_eq!(services[0]["healthcheck"]["test"], json!(["true"]));
        assert_eq!(services[0]["healthcheck"]["interval"], 5);
        assert_eq!(services[0]["healthcheck"]["retries"], 2);
        assert_eq!(services[1]["dependsOn"], json!(["db"]));
        assert_eq!(
            services[1]["dependsOnConditions"],
            json!([{"service": "db", "condition": "service_healthy"}])
        );
        assert!(!text.contains("--rosetta"));
        let _ = fs::remove_dir_all(&home);
    }
}
