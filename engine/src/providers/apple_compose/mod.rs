//! Docker Compose projects on the Apple Container provider.
//!
//! Apple's runtime has no Compose of its own, so Kiln parses a strict subset,
//! plans `container`, `network` and `volume` commands, and records what it
//! created in `~/.kiln/compose/<project>.json`. Cleanup only touches resources
//! from that state: there is no prefix scan, no `--all` and no pruning.

mod health;
pub(crate) mod model;
pub(crate) mod plan;
pub(crate) mod state;
#[cfg(test)]
mod tests;
pub(crate) mod yaml;

#[cfg(test)]
use self::health::{age, blocked_dependents, blocked_sentence, probe_args, should_log, snippet};
use self::health::{health_cell, now_unix, wait_healthy, MAX_UP_HEALTH_WAIT};
use self::model::{Condition, HealthTest, Healthcheck};
use crate::engine::output::checked;
use crate::providers::vm;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const VERBS: &[&str] = &["config", "up", "ps", "stop", "down"];
const MAX_PROJECT_NAME: usize = 63;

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
    let message = format!("{error:#}");
    super::apple::contains_ascii_ci(&message, "not running")
        || super::apple::contains_ascii_ci(&message, "already stopped")
        || super::apple::contains_ascii_ci(&message, "is stopped")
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
    // Name -> position in `current.containers`, maintained as containers are
    // appended below, so each service lookup is O(log n) instead of two
    // linear scans (`any` plus `position`) over the containers so far.
    let mut container_index: BTreeMap<String, usize> = current
        .containers
        .iter()
        .enumerate()
        .map(|(index, container)| (container.name.clone(), index))
        .collect();
    for service in &plan.services {
        if !container_index.contains_key(service.name.as_str()) {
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
            container_index.insert(service.name.clone(), current.containers.len() - 1);
            state::save(home, &current)?;
            lines.push(format!("create {}", service.name));
        }
        let index = *container_index
            .get(service.name.as_str())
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
fn listed_states<'a>(value: &'a Value) -> Option<BTreeMap<&'a str, &'a str>> {
    let items = value.as_array()?;
    let mut states = BTreeMap::new();
    for item in items {
        let name = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| item.pointer("/configuration/id").and_then(Value::as_str));
        let state = item.pointer("/status/state").and_then(Value::as_str);
        if let (Some(name), Some(state)) = (name, state) {
            // First listing entry per name wins, matching the old linear
            // `find` over the returned Vec.
            states.entry(name).or_insert(state);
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
    let listing = runtime(
        "ls",
        &[
            "ls".to_owned(),
            "-a".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
        ],
    )
    .ok()
    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let listed = listing.as_ref().and_then(listed_states);
    let now = now_unix();
    // Build the table in one String (the old Vec<String> + join allocated a
    // String per row and then copied them all again into the joined text).
    let mut out = String::from("SERVICE\tCONTAINER\tSTATUS\tHEALTH");
    let mut any_health = false;
    for container in &current.containers {
        let status: std::borrow::Cow<'_, str> = match &listed {
            Some(states) => states
                .get(container.name.as_str())
                .map(|state| std::borrow::Cow::Borrowed(*state))
                .unwrap_or_else(|| std::borrow::Cow::Borrowed("missing")),
            None => match runtime("inspect", &["inspect".to_owned(), container.name.clone()]) {
                Ok(raw) => std::borrow::Cow::Owned(
                    inspect_status(&raw).unwrap_or_else(|| container.status.clone()),
                ),
                Err(error) if is_missing(&error) => std::borrow::Cow::Borrowed("missing"),
                Err(error) => return Err(error),
            },
        };
        let health = health_cell(&status, container.health.as_ref(), now);
        any_health |= health != "-";
        let _ = write!(
            out,
            "\n{}\t{}\t{}\t{}",
            container.service, container.name, status, health
        );
    }
    if any_health {
        out.push_str("\n# health is from the last up and is not re-checked by ps");
    }
    Ok(out)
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
