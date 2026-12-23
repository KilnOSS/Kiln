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

use crate::engine::output::checked;
use crate::providers::vm;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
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

fn ps(project: &str, home: &Path) -> Result<String> {
    let Some(current) = state::load(home, project)? else {
        return Ok(format!("No Compose project {project}"));
    };
    if current.containers.is_empty() {
        return Ok(format!("No Compose containers for project {project}"));
    }
    let mut lines = vec!["SERVICE\tCONTAINER\tSTATUS".to_owned()];
    for container in &current.containers {
        let status = match runtime("inspect", &["inspect".to_owned(), container.name.clone()]) {
            Ok(raw) => inspect_status(&raw).unwrap_or_else(|| container.status.clone()),
            Err(error) if is_missing(&error) => "missing".to_owned(),
            Err(error) => return Err(error),
        };
        lines.push(format!(
            "{}\t{}\t{}",
            container.service, container.name, status
        ));
    }
    Ok(lines.join("\n"))
}

fn stop_containers(current: &mut state::State) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    for container in &mut current.containers {
        if container.status != "running" && container.status != "created" {
            continue;
        }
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
    for container in &current.containers {
        let args = vec!["delete".to_owned(), container.name.clone()];
        match runtime("delete", &args) {
            Ok(_) => lines.push(format!("delete {}", container.name)),
            Err(error) if is_missing(&error) => {}
            Err(error) => return Err(error),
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
}
