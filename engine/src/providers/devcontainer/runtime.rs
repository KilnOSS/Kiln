//! Runtime execution for devcontainers: image pull/build, Docker port
//! forwarding ledger management, detached container launch, and
//! `postCreateCommand` execution.

use super::{
    config::{discover_config, load_config_text, parse_config_text},
    plan::{build_plan, Plan},
    Provider,
};
use crate::{
    engine::output::{capture, checked, checked_tail},
    providers::{build, command, command_mounted, forward, share, vm},
};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{path::Path, time::Duration};

fn runtime_checked(docker: bool, label: &str, args: &[String]) -> Result<String> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut cmd = command(docker, &refs)?;
    checked(&mut cmd)
        .with_context(|| format!("{} {label}", if docker { "docker" } else { "container" }))
}

fn runtime_pull(docker: bool, image: &str) -> Result<String> {
    let args = ["image".to_owned(), "pull".to_owned(), image.to_owned()];
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut cmd = command(docker, &refs)?;
    checked_tail(&mut cmd)
        .with_context(|| format!("{} image pull", if docker { "docker" } else { "container" }))
}

/// Whether the provider already has the image. A failed probe (including a
/// missing binary) is treated as "not present" and the pull reports the real
/// error.
fn image_present(docker: bool, image: &str) -> bool {
    let args = ["image", "inspect", image];
    let Ok(mut cmd) = command(docker, &args) else {
        return false;
    };
    match capture(&mut cmd, Duration::from_secs(30)) {
        Ok(captured) => captured.code == Some(0),
        Err(_) => false,
    }
}

/// Register Docker forwards for every published port. Any failure rolls the
/// QMP listeners and ledger rows back, so a half-registered devcontainer
/// never leaves a stray listener behind.
pub(super) fn register_docker_ports(plan: &Plan, root: &Path) -> Result<()> {
    if plan.ports.is_empty() {
        return Ok(());
    }
    let mut ledger = forward::load(root);
    let mut added: Vec<u16> = Vec::new();
    let rollback = |added: &[u16], ledger: &[forward::Forward]| {
        for host in added {
            let _ = forward::remove_forward(*host);
        }
        let mut ledger = ledger.to_vec();
        ledger.retain(|entry| entry.container != plan.container);
        let _ = forward::save(root, &ledger);
    };
    for (host, guest) in &plan.ports {
        let step = (|| -> Result<()> {
            forward::validate_ports(*host, *guest)?;
            forward::ensure_host_port(*host)?;
            forward::allocate(&ledger, *host, *guest, &plan.container)?;
            forward::add_forward(*host, *guest)?;
            Ok(())
        })();
        if let Err(error) = step {
            rollback(&added, &ledger);
            return Err(error);
        }
        added.push(*host);
        ledger.push(forward::Forward {
            container: plan.container.clone(),
            container_id: String::new(),
            host_port: *host,
            guest_port: *guest,
        });
    }
    if let Err(error) = forward::save(root, &ledger) {
        rollback(&added, &ledger);
        return Err(error);
    }
    Ok(())
}

pub(super) fn rollback_docker_ports(plan: &Plan, root: &Path) {
    for (host, _) in &plan.ports {
        let _ = forward::remove_forward(*host);
    }
    let mut ledger = forward::load(root);
    ledger.retain(|entry| entry.container != plan.container);
    let _ = forward::save(root, &ledger);
}

pub(super) fn record_docker_container_id(plan: &Plan, root: &Path, output: &str) -> Result<()> {
    if plan.ports.is_empty() {
        return Ok(());
    }
    let id = output
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_owned();
    let mut ledger = forward::load(root);
    for entry in ledger
        .iter_mut()
        .filter(|entry| entry.container == plan.container)
    {
        entry.container_id = id.clone();
    }
    forward::save(root, &ledger)
}

fn load_plan(provider: Provider, input: &str) -> Result<Plan> {
    let discovered = discover_config(input)?;
    let home = vm::home()?;
    let text = load_config_text(&discovered)?;
    let config = parse_config_text(&text, &discovered)?;
    build_plan(config, &discovered, provider, &home)
}

pub(super) fn run_config(provider: Provider, input: &str) -> Result<Value> {
    let plan = load_plan(provider, input)?;
    let mut lines = vec![format!(
        "Devcontainer plan for provider {} (no runtime calls were made):",
        provider.name()
    )];
    lines.extend(plan.plan_lines());
    if provider.docker() && plan.has_bind_mounts() {
        lines.push(
            "warning: Docker bind mounts are staged into the guest at run time; a mount outside a configured live read-write share is a read-only snapshot, not a live view of the Mac folder"
                .to_owned(),
        );
    }
    Ok(plan.reply(&lines))
}

pub(super) fn run_up(provider: Provider, input: &str) -> Result<Value> {
    let plan = load_plan(provider, input)?;
    let docker = provider.docker();
    if docker {
        ensure!(
            vm::is_running(),
            "not-running: Start the Docker VM first (devcontainer provider docker was selected explicitly; Kiln does not fall back to Apple Container)"
        );
    }
    let mut lines = vec![format!(
        "Devcontainer {} via provider {}:",
        plan.container,
        provider.name()
    )];
    lines.extend(plan.plan_lines());

    // Image: pulled only when the provider does not already have it.
    if let Some(build_plan) = &plan.build {
        if docker {
            build::run(
                &build_plan.tag,
                &build_plan.context.display().to_string(),
                Some(&build_plan.dockerfile.display().to_string()),
            )
            .context("docker build (Docker VM)")?;
            lines.push(format!("built image {}", build_plan.tag));
        } else {
            let argv = plan.apple_build_args()?;
            runtime_checked(false, "build (Apple Container)", &argv)?;
            lines.push(format!("built image {}", build_plan.tag));
        }
    } else if image_present(docker, plan.image_ref()) {
        lines.push(format!(
            "image {} is already present; pull skipped",
            plan.image_ref()
        ));
    } else {
        runtime_pull(docker, plan.image_ref())?;
        lines.push(format!("pulled image {}", plan.image_ref()));
    }

    let root = vm::root()?;
    if docker {
        register_docker_ports(&plan, &root)?;
    }

    // Run detached with the workspace mounted at workspaceFolder. Docker
    // mounts are rewritten to staged/live guest paths by the existing share
    // machinery over the mount argv only, so no user token is reinterpreted.
    let run_result = if docker {
        let (mount_args, mounts) = share::rewrite_args(&plan.docker_mount_args(), &vm::home()?)?;
        if mounts.read_only {
            lines.push(
                "warning: at least one Docker bind mount was staged as a read-only snapshot"
                    .to_owned(),
            );
        }
        let argv = plan.docker_run_args(&mount_args);
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let built = if mounts.any() {
            command_mounted(&refs, mounts)
        } else {
            command(true, &refs)
        };
        built
            .and_then(|mut cmd| checked(&mut cmd))
            .with_context(|| format!("docker run for {}", plan.container))
    } else {
        let argv = plan.apple_run_args();
        runtime_checked(false, "run", &argv)
            .with_context(|| format!("container run for {}", plan.container))
    };
    let run_output = match run_result {
        Ok(output) => output,
        Err(error) => {
            if docker {
                rollback_docker_ports(&plan, &root);
            }
            return Err(error);
        }
    };
    let started_id = run_output
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    if started_id.is_empty() {
        lines.push(format!("started container {} (detached)", plan.container));
    } else {
        lines.push(format!(
            "started container {} via {} ({started_id})",
            plan.container,
            provider.name()
        ));
    }
    if docker {
        record_docker_container_id(&plan, &root, &run_output)?;
    }

    // Lifecycle: postCreateCommand steps run in order through exec, each
    // argv element quoted separately at the SSH boundary for Docker. A
    // failure leaves the container (and any Docker forwards) running so the
    // user can inspect and fix it; nothing is auto-deleted.
    let total = plan.post_create.len();
    for (index, step) in plan.post_create.iter().enumerate() {
        let argv = plan.exec_args(step);
        runtime_checked(docker, "exec", &argv).with_context(|| {
            format!(
                "postCreateCommand step {}/{} failed via {} exec for {}; the container was left running",
                index + 1,
                total,
                provider.name(),
                plan.container
            )
        })?;
        lines.push(format!("postCreateCommand step {}/{} ok", index + 1, total));
    }

    Ok(plan.reply(&lines))
}
