mod context;
mod engine;
mod providers;

use crate::engine::model::{ports, publish, target, ListingReply};
use crate::engine::output::{checked, checked_to_file, checked_with_input};
use crate::providers::apple::{
    build_command, copy_paths, disk_rows, disk_summary, launch, log_command, rejects_json_format,
    stats_line, stop_time,
};
use crate::providers::{
    apple_compose, build, checkpoint, command, command_mounted, compose, devcontainer,
    ensure_context, forward, inspect_command, k8s, kill_command, machine, prune_command,
    push_quoted, remove_command, share, socket, vm,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{env, fs::File, path::Path, process::Stdio};

mod cli_helpers;
use cli_helpers::*;

/// A normal action returns the one-shot JSON reply; a streaming action has
/// already written its frames to stdout, so `main` must print nothing more.
enum Outcome {
    Reply(Value),
    /// A listing reply is serialized from typed rows instead of building a
    /// `serde_json::Value` tree per row.
    Listing(ListingReply),
    Streamed,
    /// An interactive session already wrote its frames; carry the child's
    /// exit status so `main` exits like the shell did and prints no JSON.
    Session(i32),
}

fn run(args: &[String]) -> Result<Outcome> {
    let [provider, action, rest @ ..] = args else {
        bail!("Expected engine and action")
    };
    // Machines are their own backend and are independent of the container
    // runtime picker, so they dispatch before the Apple/Docker boolean.
    if provider == "machine" {
        return machine::run(action, rest).map(Outcome::Reply);
    }
    // Dev Containers name their provider explicitly (Apple by default) and
    // report it back; there is no fallback between runtimes.
    if provider == "devcontainer" {
        return devcontainer::run(action, rest).map(Outcome::Reply);
    }
    let d = match provider.as_str() {
        "docker" => true,
        "apple" => false,
        _ => bail!("Unknown provider"),
    };
    let action = action.as_str();
    let arg = |n: usize| -> Result<&str> { target(rest.get(n).context("Missing argument")?) };
    let runtime = if d { "docker" } else { "container" };
    // Prefix runtime failures with the subcommand that failed while keeping
    // the original message intact.
    let call = |label: &str, args: &[&str]| -> Result<String> {
        command(d, args)
            .and_then(|mut c| checked(&mut c))
            .with_context(|| format!("{runtime} {label}"))
    };
    let text = match action {
        // Capability facts are read-only and never boot a runtime. The UI
        // uses them to disable unavailable Apple Container actions with an
        // accurate reason instead of launching them and showing an error.
        "capabilities" => {
            ensure!(rest.is_empty(), "Capabilities takes no arguments");
            return Ok(Outcome::Reply(json!({
                "capabilities": crate::providers::apple::capabilities(d),
            })));
        }
        "containers" | "images" | "networks" | "volumes" => {
            let mut cmd = match action {
                "containers" => vec!["ls", "-a"],
                "images" => vec!["image", "ls"],
                "networks" => vec!["network", "ls"],
                _ => vec!["volume", "ls"],
            };
            let label = match action {
                "containers" => "ls",
                "images" => "image ls",
                "networks" => "network ls",
                _ => "volume ls",
            };
            if d && action == "containers" {
                cmd.insert(0, "container");
            }
            cmd.extend(["--format", if d { "{{json .}}" } else { "json" }]);
            let raw = call(label, &cmd)?;
            // Docker prints one JSON object per line, so map each line to a row
            // as it is parsed instead of holding every parsed object at once.
            // Both paths stop projecting at MAX_ITEMS: a listing at the 512 KiB
            // cap can otherwise cost ~8 MiB of parsed rows.
            let mut items = Vec::new();
            let mut truncated = false;
            if d {
                for line in raw.lines().filter(|s| !s.is_empty()) {
                    let value: Value = serde_json::from_str(line)
                        .with_context(|| "Unexpected runtime format")?;
                    let row = crate::engine::model::row(&value, action, d)?;
                    if !crate::engine::model::push_capped(
                        &mut items,
                        row,
                        crate::engine::model::MAX_ITEMS,
                    ) {
                        truncated = true;
                        break;
                    }
                }
            } else {
                // Stream the array instead of materializing a full Value tree:
                // the raw text is capped, but its parsed form is ~10x larger.
                (items, truncated) = crate::engine::model::project_rows(&raw, action, d)?;
            }
            let shown = items.len();
            let output = crate::engine::model::truncation_note(shown, truncated);
            return Ok(Outcome::Listing(ListingReply { items, output }));
        }
        "boot" if d => vm::start()?,
        "boot" => {
            // Starting an already-running runtime re-registers launchd
            // services and pays several XPC round trips. Probe first.
            let status = checked(&mut command(false, &["system", "status"])?).unwrap_or_default();
            let mut output = if runtime_running(&status) {
                "Apple Container runtime is already running".to_owned()
            } else {
                // The kernel download is hundreds of megabytes; never hold
                // app startup (or a sidebar click) hostage to it. Start the
                // apiserver now and fetch the kernel detached below.
                call(
                    "system start",
                    &["system", "start", "--disable-kernel-install"],
                )?
            };
            let home = vm::home()?;
            if !crate::providers::apple::kernel_installed(&home) {
                let spawned = crate::providers::apple::start_kernel_install(&home)?;
                let state = if spawned {
                    "downloading Apple Container's default kernel in the background"
                } else {
                    "Apple Container default kernel download is already running"
                };
                output.push_str(&format!(
                    "\n{state}; containers can run once it finishes (log: {})",
                    home.join(".kiln/kernel-install.log").display()
                ));
            }
            output
        }
        "socket" if d => socket::start()?,
        "socket-stop" if d => socket::stop()?,
        "socket" | "socket-stop" => bail!("The Docker API socket is only available with Docker"),
        "context" if d => ensure_context(&vm::root()?)?,
        "context" => bail!("Docker contexts are only available with the Docker provider"),
        // Kubernetes is opt-in and Docker-only. The Apple runtime has no guest
        // to install k3s into, so it says so instead of pretending.
        "k8s-status" | "k8s-enable" | "k8s-start" | "k8s-stop" | "k8s-disable"
        | "k8s-kubeconfig" | "k8s-forward-start" | "k8s-forward-stop" | "pods" | "services"
        | "pod-logs"
            if d =>
        {
            return k8s::run(action, rest).map(Outcome::Reply);
        }
        "k8s-status" | "k8s-enable" | "k8s-start" | "k8s-stop" | "k8s-disable"
        | "k8s-kubeconfig" | "k8s-forward-start" | "k8s-forward-stop" | "pods" | "services"
        | "pod-logs" => bail!(
            "unsupported: Kubernetes requires the Kiln Docker VM: k3s runs inside the Docker VM and Apple Container has no Kubernetes cluster runtime."
        ),
        "shutdown" if d => {
            // Remove the tunnels before the guest goes away, so no socket or
            // listener is left pointing at a dead VM. Tunnel problems never
            // block the poweroff.
            socket::stop_quietly();
            k8s::stop_quietly();
            checked(vm::ssh()?.arg("sudo -n systemctl poweroff"))
                .with_context(|| format!("{runtime} systemctl poweroff"))?
        }
        "shutdown" => call("system stop", &["system", "stop"])?,
        "pull" => call("image pull", &["image", "pull", arg(0)?])?,
        // Tag and push work on both providers; each value is validated as a
        // reference (non-empty, no leading dash) before it reaches argv.
        "tag" => {
            ensure!(rest.len() == 2, "Expected a source and a target reference");
            let source = image_reference(rest[0].as_str())?;
            let target_ref = image_reference(rest[1].as_str())?;
            ensure!(
                source != target_ref,
                "Enter a different target image reference"
            );
            if d {
                call("tag", &["tag", source, target_ref])?
            } else {
                call("image tag", &["image", "tag", source, target_ref])?
            }
        }
        "push" => {
            ensure!(rest.len() == 1, "Expected an image reference");
            let reference = image_reference(rest[0].as_str())?;
            if d {
                call("push", &["push", reference])?
            } else {
                call("image push", &["image", "push", reference])?
            }
        }
        // Move an image archive between the Mac and the provider's store.
        // Docker streams it over SSH; the file side is always a host path.
        "image-save" => {
            ensure!(rest.len() == 2, "Expected an image reference and a file path");
            let reference = arg(0)?;
            let path = host_path(arg(1)?)?;
            if d {
                let mut cmd = command(true, &["image", "save", reference])?;
                checked_to_file(&mut cmd, Path::new(path))
                    .with_context(|| format!("{runtime} image save"))?;
                format!("Saved {reference} to {path}")
            } else {
                call("image save", &["image", "save", "-o", path, reference])?
            }
        }
        "image-load" => {
            let path = host_path(arg(0)?)?;
            if d {
                // The guest never sees the Mac path: ssh carries the file in.
                let input = File::open(path)
                    .with_context(|| format!("Could not open {path}"))?;
                let mut cmd = command(true, &["image", "load"])?;
                cmd.stdin(Stdio::from(input));
                checked(&mut cmd).with_context(|| format!("{runtime} image load"))?
            } else {
                call("image load", &["image", "load", "-i", path])?
            }
        }
        "container-export" => {
            ensure!(
                rest.len() == 2,
                "Expected a container ID and an output file path"
            );
            let id = target(arg(0)?)?;
            let path = host_path(arg(1)?)?;
            let result = if d {
                let mut cmd = command(true, &["export", id])?;
                checked_to_file(&mut cmd, Path::new(path))
                    .with_context(|| format!("{runtime} container export"))
            } else {
                call("container export", &["export", "--output", path, id]).map(|_| ())
            };
            if let Err(error) = result {
                let _ = std::fs::remove_file(path);
                return Err(error);
            }
            format!("Exported container filesystem to {path}")
        }
        "container-import" => {
            ensure!(
                rest.len() == 2,
                "Expected a filesystem archive path and an image reference"
            );
            ensure!(
                d,
                "Importing a container filesystem as an image is currently Docker-only. Apple Container supports OCI image archives with Load Image."
            );
            let path = host_path(arg(0)?)?;
            let reference = target(arg(1)?)?;
            let input = File::open(path).with_context(|| format!("Could not open {path}"))?;
            let mut cmd = command(true, &["import", "-", reference])?;
            cmd.stdin(Stdio::from(input));
            checked(&mut cmd).context("Docker container filesystem import")?
        }
        // Volume archives: the guest volume is a plain directory, so tar reads
        // or writes it through one SSH session with no helper image.
        "volume-export" | "volume-import" => {
            ensure!(rest.len() == 2, "Expected a volume name and a file path");
            let name = arg(0)?;
            let path = host_path(arg(1)?)?;
            ensure!(
                d,
                "Volume export and import are only available with the Kiln Docker VM"
            );
            let mut remote =
                String::from("mp=$(sudo -n docker volume inspect -f '{{.Mountpoint}}' ");
            push_quoted(&mut remote, name);
            remote.push_str(") && ");
            if action == "volume-export" {
                remote.push_str("sudo -n tar -cf - -C \"$mp\" .");
                let mut cmd = vm::ssh()?;
                cmd.arg(remote);
                let result = checked_to_file(&mut cmd, Path::new(path));
                if result.is_err() {
                    // Never leave a half-written archive that looks complete.
                    let _ = std::fs::remove_file(path);
                }
                result.with_context(|| format!("{runtime} volume export"))?;
                format!("Exported {name} to {path}")
            } else {
                let input =
                    File::open(path).with_context(|| format!("Could not open {path}"))?;
                remote.push_str("sudo -n tar -xf - -C \"$mp\"");
                let mut cmd = vm::ssh()?;
                cmd.arg(remote).stdin(Stdio::from(input));
                checked(&mut cmd).with_context(|| format!("{runtime} volume import"))?;
                format!("Imported {path} into {name}")
            }
        }
        "build" => {
            ensure!(
                (2..=3).contains(&rest.len()),
                "Expected a tag, a context and an optional Dockerfile"
            );
            if d {
                // Docker stages the context as a tar over SSH stdin; Apple's
                // builder reads the Mac directory itself.
                build::run(&rest[0], &rest[1], rest.get(2).map(String::as_str))?
            } else {
                let cmd = build_command(&rest[0], &rest[1], rest.get(2).map(String::as_str))?;
                call("build", &cmd.iter().map(String::as_str).collect::<Vec<_>>())?
            }
        }
        "create-network" => {
            let name = arg(0)?;
            let args = network_create_args(d, name, &rest[1..])?;
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            let mut command = vec!["network", "create"];
            command.extend(args);
            call("network create", &command)?
        }
        "create-volume" => call("volume create", &["volume", "create", arg(0)?])?,
        "launch" if !d => {
            let flags = launch(rest, &vm::home()?)?;
            call("run", &flags.iter().map(String::as_str).collect::<Vec<_>>())?
        }
        "usage" => call("stats", &["stats", "--no-stream"])?,
        "run" | "run-published" => {
            let name = arg(0)?;
            let image = arg(1)?;
            if action == "run-published" && d {
                // Host paths only exist on the Mac, so stage them into the 9p
                // export and hand Docker the guest path instead. Do this before
                // touching the forward ledger so a failure changes nothing.
                let (extra, mounts) =
                    share::rewrite_args(rest.get(3..).unwrap_or_default(), &vm::home()?)?;
                let (host, guest) = ports(arg(2)?)?;
                forward::validate_ports(host, guest)?;
                ensure!(vm::is_running(), "Start the Docker VM first");
                let home = vm::root()?;
                let mut ledger = forward::load(&home);
                forward::allocate(&ledger, host, guest, name)?;
                forward::ensure_host_port(host)?;
                forward::add_forward(host, guest)?;
                ledger.push(forward::Forward {
                    container: name.to_owned(),
                    container_id: String::new(),
                    host_port: host,
                    guest_port: guest,
                });
                if let Err(error) = forward::save(&home, &ledger) {
                    let _ = forward::remove_forward(host);
                    return Err(error);
                }
                // Docker must publish the guest port on the VM's external
                // interface so slirp can reach it; the container port is the
                // same number the UI typed.
                let published = format!("{guest}:{guest}");
                let (options, tail) = share::split_docker_args(&extra);
                let mut cmd = vec![
                    "run",
                    "-d",
                    "--name",
                    name,
                    "-p",
                    published.as_str(),
                ];
                // The guest's daemon maps this to slirp's host address.
                add_docker_host_gateway(d, &mut cmd);
                cmd.extend(options.iter().map(String::as_str));
                cmd.push(image);
                cmd.extend(tail.iter().map(String::as_str));
                // A shared run mounts 9p first in the same SSH session.
                let built = if mounts.any() {
                    command_mounted(&cmd, mounts)
                } else {
                    command(true, &cmd)
                };
                match built.and_then(|mut c| checked(&mut c)) {
                    Ok(text) => {
                        if let Some(entry) = ledger.last_mut() {
                            entry.container_id = text.trim().to_owned();
                        }
                        forward::save(&home, &ledger)?;
                        return Ok(Outcome::Reply(json!({
                            "items": [{
                                "container": name,
                                "hostPort": host,
                                "guestPort": guest,
                                "url": format!("http://127.0.0.1:{host}"),
                            }],
                            "output": text,
                        })));
                    }
                    Err(error) => {
                        let _ = forward::remove_forward(host);
                        ledger.retain(|entry| entry.host_port != host);
                        let _ = forward::save(&home, &ledger);
                        return Err(error).with_context(|| format!("{runtime} run"));
                    }
                }
            }
            let mut cmd = vec!["run", "-d", "--name", name];
            add_docker_host_gateway(d, &mut cmd);
            let mut offset = 2;
            let binding;
            if action == "run-published" {
                binding = publish(arg(2)?)?;
                cmd.extend(["-p", &binding]);
                offset += 1;
            }
            let extra = rest[offset..].to_vec();
            if d {
                let (rewritten, mounts) = share::rewrite_args(&extra, &vm::home()?)?;
                // Docker options must precede the image; the rest is the command.
                let (options, tail) = share::split_docker_args(&rewritten);
                cmd.extend(options.iter().map(String::as_str));
                cmd.push(image);
                cmd.extend(tail.iter().map(String::as_str));
                if mounts.any() {
                    // Mount 9p first in the same SSH session: one round trip.
                    command_mounted(&cmd, mounts)
                        .and_then(|mut c| checked(&mut c))
                        .with_context(|| format!("{runtime} run"))?
                } else {
                    call("run", &cmd)?
                }
            } else {
                cmd.push(image);
                cmd.extend(extra.iter().map(String::as_str));
                call("run", &cmd)?
            }
        }
        "stop" => {
            let id = arg(0)?;
            let text = match stop_time(&rest[1..])? {
                Some(seconds) => {
                    let seconds = seconds.to_string();
                    call("stop", &["stop", "--time", &seconds, id])?
                }
                None => call("stop", &["stop", id])?,
            };
            if d {
                forward::deactivate(id)?;
            }
            text
        }
        "start" => {
            let id = arg(0)?;
            let text = call("start", &["start", id])?;
            if d {
                forward::activate(id)?;
            }
            text
        }
        "inspect" => call("inspect", &["inspect", arg(0)?])?,
        "inspect-resource" => {
            ensure!(rest.len() == 2, "Expected a resource type and an id");
            let (label, args) = inspect_command(d, rest[0].as_str(), arg(1)?)?;
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            call(label, &args)?
        }
        "kill" => {
            ensure!(
                (1..=2).contains(&rest.len()),
                "Expected a container name and an optional signal"
            );
            let id = arg(0)?;
            let args = kill_command(id, rest.get(1).map(String::as_str))?;
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            let text = call("kill", &args)?;
            if d {
                forward::forget(id)?;
            }
            text
        }
        "delete" => {
            let (kind, id) = delete_target(rest)?;
            let (label, cmd) = remove_command(d, kind, id)?;
            let text = call(label, &cmd)?;
            if d && kind == "container" {
                forward::forget(id)?;
            }
            text
        }
        // Copy crosses the host/container boundary, so the Apple runtime is
        // the only provider that can do it here. Docker gets an explicit
        // error instead of quietly copying inside the guest VM.
        "copy" if d => bail!("Copy is only available with Apple Container"),
        "copy" => {
            ensure!(
                rest.len() == 3,
                "Expected a container, a source and a destination"
            );
            let (source, destination) =
                copy_paths(rest[0].as_str(), rest[1].as_str(), rest[2].as_str())?;
            call("copy", &["copy", &source, &destination])?
        }
        "disk" => {
            if rest.first().map(String::as_str) == Some("json") {
                ensure!(!d, "Disk JSON is only available with Apple Container");
                let raw = call("system df", &["system", "df", "--format", "json"])?;
                let items = disk_rows(&raw)?;
                let output = disk_summary(&items);
                return Ok(Outcome::Reply(json!({"items": items, "output": output})));
            }
            call("system df", &["system", "df"])?
        }
        // Discard blocks the guest no longer uses so the sparse qcow2 can
        // reuse them instead of only growing. Safe: fstrim only touches blocks
        // the filesystem already reports free.
        "trim" if d => {
            let mut cmd = vm::ssh()?;
            cmd.arg("sudo -n fstrim -av");
            checked(&mut cmd)?
        }
        "trim" => {
            ensure!(rest.is_empty(), "Trim disk takes no arguments");
            require_apple_subcommand(apple_help, "clean", "Trimming container disks", "1.4.1")?;
            let raw = call("ls", &["ls", "--quiet"])?;
            let ids = running_ids(&raw)?;
            if ids.is_empty() {
                "No running containers to trim.".to_owned()
            } else {
                let mut args = vec!["clean"];
                args.extend(ids.iter().map(String::as_str));
                call("clean", &args)?
            }
        }
        // Reclaim unused resources. `--volumes` is opt-in at the engine
        // boundary and the UI gates this behind an explicit destructive
        // confirmation, so a volume is never pruned by a routine refresh.
        "prune" if d => {
            ensure!(rest.is_empty(), "Docker prune takes no arguments");
            call("system prune", &["system", "prune", "-af", "--volumes"])?
        }
        "prune" => {
            ensure!(rest.is_empty(), "Apple Container prune takes no arguments");
            run_steps(APPLE_PRUNE_STEPS, |label, args| call(label, args))?
        }
        // Explicit per-kind cleanup available on both providers. The UI gates
        // each kind behind its own destructive confirmation.
        "prune-resource" => {
            ensure!(rest.len() == 1, "Expected a resource type");
            let (label, args) = prune_command(d, rest[0].as_str())?;
            call(label, &args)?
        }
        "prune-build-cache" if d => {
            ensure!(rest.is_empty(), "Docker build-cache prune takes no arguments");
            call("builder prune", &["builder", "prune", "-af"])?
        }
        "prune-build-cache" => {
            ensure!(rest.is_empty(), "Build-cache prune takes no arguments");
            // Deleting the builder container is Apple's cache reset. `--force`
            // is required when the shared builder is still running; the next
            // build recreates it.
            let output = call("builder delete", &["builder", "delete", "--force"])?;
            let output = output.trim();
            if output.is_empty() {
                "Removed the build cache and builder container. The builder is recreated on the next build.".to_owned()
            } else {
                output.to_owned()
            }
        }
        // Drop staged bind-mount caches. Content-addressed, so the next mount
        // re-stages on demand; nothing running is affected.
        "clean-shares" => {
            ensure!(rest.is_empty(), "Share cleanup takes no arguments");
            let home = vm::home()?;
            let (entries, bytes) = share::clean(&home)?;
            format!("Removed {entries} staged share(s), reclaimed {}.", human_bytes(bytes))
        }
        "restart" => {
            let id = arg(0)?;
            if d {
                // One SSH round trip: `docker restart` stops and starts the
                // container in the guest. The forwards are host-side (QMP),
                // so they still bracket it: drop the listener, restart,
                // restore it.
                forward::deactivate(id)?;
                let text = call("restart", &["restart", id])?;
                forward::activate(id)?;
                text
            } else {
                call("stop", &["stop", id])?;
                call("start", &["start", id])?
            }
        }
        // Freeze all processes without stopping the container. The port
        // forwards stay in place: connections queue until unpause.
        "pause" | "unpause" => {
            if !d {
                let feature = if action == "pause" {
                    "Pausing containers"
                } else {
                    "Unpausing containers"
                };
                return Err(apple_missing_command(feature, action));
            }
            ensure!(rest.len() == 1, "Expected a container name");
            let id = arg(0)?;
            call(action, &[action, id])?
        }
        "rename" => {
            if !d {
                return Err(apple_missing_command("Renaming containers", "rename"));
            }
            ensure!(rest.len() == 2, "Expected a container name and a new name");
            let id = arg(0)?;
            let new_name = container_name(rest[1].as_str())?;
            let output = call("rename", &["rename", id, new_name])?;
            // Keep the forward ledger addressable by the new name.
            forward::rename(id, new_name)?;
            output
        }
        "update-limits" => {
            if !d {
                return Err(apple_missing_command(
                    "Updating container resource limits",
                    "update",
                ));
            }
            ensure!(
                rest.len() == 3,
                "Expected a container name, CPU count and memory in MiB"
            );
            let id = arg(0)?;
            let (cpus, memory) = resource_limits(rest[1].as_str(), rest[2].as_str())?;
            let cpus = cpus.to_string();
            let memory = format!("{memory}m");
            call(
                "update",
                &["update", "--cpus", cpus.as_str(), "--memory", memory.as_str(), id],
            )?
        }
        "commit" => {
            ensure!(
                rest.len() == 2,
                "Expected a container name and an image reference"
            );
            let id = arg(0)?;
            let reference = image_reference(rest[1].as_str())?;
            if !d {
                require_apple_subcommand(
                    apple_help,
                    "commit",
                    "Committing a container to an image",
                    "1.6.0",
                )?;
            }
            let output = call("commit", &["commit", id, reference])?;
            let output = output.trim();
            if output.is_empty() {
                format!("Created image {reference} from {id}")
            } else {
                format!("Created image {reference} from {id}: {output}")
            }
        }
        // Registry credentials are read from stdin, never argv or output.
        // Docker keeps them in the guest; Apple Container keeps them in its
        // own credential store.
        "registry-login" => {
            ensure!(
                rest.len() == 2,
                "Expected a registry server and a username"
            );
            let server = registry_server(rest[0].as_str())?;
            let username = registry_username(rest[1].as_str())?;
            let password = read_password()?;
            let mut input = password.into_bytes();
            input.push(b'\n');
            let (label, args) = registry_login_args(d, server, username);
            let mut cmd = command(d, &args)?;
            checked_with_input(&mut cmd, &input)
                .with_context(|| format!("{runtime} {label}"))?
        }
        "registry-logout" => {
            ensure!(rest.len() == 1, "Expected a registry server");
            let server = registry_server(rest[0].as_str())?;
            if d {
                call("logout", &["logout", server])?
            } else {
                call("registry logout", &["registry", "logout", server])?
            }
        }
        "network-connect" | "network-disconnect" => {
            if !d {
                let (feature, subcommand) = if action == "network-connect" {
                    ("Connecting a container to a network", "network connect")
                } else {
                    (
                        "Disconnecting a container from a network",
                        "network disconnect",
                    )
                };
                return Err(apple_missing_command(feature, subcommand));
            }
            ensure!(
                rest.len() == 2,
                "Expected a network name and a container name"
            );
            let network = arg(0)?;
            let container = arg(1)?;
            let (label, subcommand) = if action == "network-connect" {
                ("network connect", "connect")
            } else {
                ("network disconnect", "disconnect")
            };
            call(label, &["network", subcommand, network, container])?
        }
        "checkpoint-list" => {
            if !d {
                return Err(apple_missing_command("Managing container checkpoints", "checkpoint"));
            }
            ensure!(rest.len() == 1, "Expected a container name");
            call("checkpoint ls", &["checkpoint", "ls", arg(0)?])?
        }
        "checkpoint-enable" if d => {
            ensure!(rest.is_empty(), "Checkpoint setup takes no arguments");
            checkpoint::enable()?
        }
        "checkpoint-enable" => {
            return Err(apple_missing_command("Managing container checkpoints", "checkpoint"));
        }
        "checkpoint-create" => {
            if !d {
                return Err(apple_missing_command("Managing container checkpoints", "checkpoint"));
            }
            ensure!(rest.len() == 2, "Expected a container and checkpoint name");
            let container = arg(0)?;
            let checkpoint = checkpoint_name(rest[1].as_str())?;
            let output = call(
                "checkpoint create",
                &["checkpoint", "create", container, checkpoint],
            )?;
            forward::deactivate(container)?;
            output
        }
        "checkpoint-restore" => {
            if !d {
                return Err(apple_missing_command("Managing container checkpoints", "checkpoint"));
            }
            ensure!(rest.len() == 2, "Expected a container and checkpoint name");
            let container = arg(0)?;
            let checkpoint = checkpoint_name(rest[1].as_str())?;
            forward::deactivate(container)?;
            let output = call(
                "checkpoint restore",
                &["start", "--checkpoint", checkpoint, container],
            )?;
            forward::activate(container)?;
            output
        }
        "logs" => {
            let cmd = log_command(d, rest)?;
            call("logs", &cmd.iter().map(String::as_str).collect::<Vec<_>>())?
        }
        // Long-lived follow: frames go straight to stdout and the action never
        // produces a one-shot reply, so it returns before the match's tail.
        "logs-follow" => {
            crate::engine::stream::logs(d, rest)?;
            return Ok(Outcome::Streamed);
        }
        "stats" if !d => {
            let id = arg(0)?;
            match call("stats", &["stats", "--no-stream", "--format", "json", id]) {
                Ok(raw) => stats_line(&raw)?,
                Err(error) if rejects_json_format(&format!("{error:#}")) => {
                    call("stats", &["stats", "--no-stream", id])?
                }
                Err(error) => return Err(error),
            }
        }
        "stats" => call("stats", &["stats", "--no-stream", arg(0)?])?,
        "dashboard" if !d => {
            let id = arg(0)?;
            let output = match call("stats", &["stats", "--no-stream", "--format", "json", id]) {
                Ok(raw) => serde_json::to_string(&dashboard_stats(false, &raw)?)?,
                Err(error) if rejects_json_format(&format!("{error:#}")) => {
                    let raw = call("stats", &["stats", "--no-stream", id])?;
                    serde_json::to_string(&json!({"summary": stats_line(&raw)?}))?
                }
                Err(error) => return Err(error),
            };
            output
        }
        "dashboard" => {
            let id = arg(0)?;
            let raw = call(
                "stats",
                &["stats", "--no-stream", "--format", "{{json .}}", id],
            )?;
            let inspect = call("inspect", &["inspect", id])?;
            let mut stats = dashboard_stats(true, &raw)?;
            let details = dashboard_runtime_details(&inspect)?;
            stats["health"] = details["health"].clone();
            stats["restartCount"] = details["restartCount"].clone();
            serde_json::to_string(&stats)?
        }
        "exec" => {
            // `exec -it <id> [command]` is the interactive form; every other
            // shape keeps the one-shot JSON contract below.
            if rest.first().map(String::as_str) == Some("-it") {
                let id = target(rest.get(1).context("Missing argument")?)?;
                let command = rest.get(2).map(String::as_str);
                ensure!(rest.len() <= 3, "Expected at most one command string");
                return Ok(Outcome::Session(crate::engine::pty::run(d, id, command)?));
            }
            ensure!(rest.len() == 2, "Expected exactly one command string");
            ensure!(!rest[1].trim().is_empty(), "Missing command");
            call("exec", &["exec", arg(0)?, "sh", "-c", rest[1].as_str()])?
        }
        // A shell into the Linux guest itself, for debugging Docker or the VM.
        "guest-shell" => {
            ensure!(
                d,
                "The guest shell is only available with the Kiln Docker VM"
            );
            let mut cmd = vm::ssh_tty()?;
            return Ok(Outcome::Session(crate::engine::pty::run_command(&mut cmd)?));
        }
        // Explicit alias for the interactive shell, so the UI does not have to
        // know that `exec` has a flag-shaped second form.
        "exec-shell" => {
            let id = arg(0)?;
            ensure!(rest.len() <= 2, "Expected at most one command string");
            let command = rest.get(1).map(String::as_str);
            return Ok(Outcome::Session(crate::engine::pty::run(d, id, command)?));
        }
        // Attach an ephemeral toolbox container sharing the target's network
        // and PID namespaces — useful for distroless or minimal containers.
        "debug-shell" => {
            let id = arg(0)?;
            ensure!(
                d,
                "Debug shell is currently available with the Kiln Docker VM only"
            );
            ensure!(
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.'),
                "Invalid container identifier"
            );
            let mut cmd = vm::ssh_tty()?;
            cmd.arg(format!(
                "{}run --rm -it --network container:{id} --pid container:{id} alpine:3.21 sh",
                vm::docker_prefix()
            ));
            return Ok(Outcome::Session(crate::engine::pty::run_command(&mut cmd)?));
        }
        "devcontainer-up" | "devcontainer-config" | "devcontainer-down" => {
            return devcontainer::run_for(d, action, rest).map(Outcome::Reply);
        }
        "compose" if d => {
            let file = rest.first().context("Select a Compose file")?;
            compose::run(file, arg(1)?, arg(2)?, rest.get(3..).unwrap_or_default())?
        }
        "compose" => {
            let file = rest.first().context("Select a Compose file")?;
            apple_compose::run(file, arg(1)?, arg(2)?, rest.get(3..).unwrap_or_default())?
        }
        _ => bail!("Unsupported action"),
    };
    Ok(Outcome::Reply(json!({"output":text})))
}

/// Write one JSON reply without first formatting it into a second buffer.
/// `Display` and `to_writer` produce identical bytes, but the writer path
/// avoids a full-size String copy of every reply.
fn print_json<T: serde::Serialize>(value: &T) {
    use std::io::{BufWriter, Write};
    let stdout = std::io::stdout();
    // One buffered writer per process keeps large listings from issuing a
    // write syscall for every field fragment.
    let mut out = BufWriter::with_capacity(64 * 1024, stdout.lock());
    if serde_json::to_writer(&mut out, value).is_ok() {
        let _ = out.write_all(b"\n");
    }
    let _ = out.flush();
}

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    match run(&args) {
        Ok(Outcome::Reply(v)) => print_json(&v),
        Ok(Outcome::Listing(v)) => print_json(&v),
        Ok(Outcome::Streamed) => {}
        Ok(Outcome::Session(code)) => std::process::exit(code),
        Err(e) => {
            let message = format!("{e:#}");
            let code = if args.first().map(String::as_str) == Some("machine") {
                crate::providers::machine::error_code(&message)
            } else {
                crate::providers::error_code(&message)
            };
            print_json(&json!({"error": message, "code": code}));
            std::process::exit(1)
        }
    }
}

#[cfg(test)]
mod cli_tests;
