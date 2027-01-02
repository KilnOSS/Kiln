use crate::{
    engine::model::{publish, target},
    providers::share,
};
use anyhow::{bail, ensure, Context, Result};
use std::path::Path;

/// Maximum number of host folders one Apple container can bind-mount.
pub(crate) const MAX_SHARES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShareAccess {
    ReadOnly,
    ReadWrite,
}

impl ShareAccess {
    /// Apple's mount option is `readonly` for read-only binds and absent for
    /// read-write binds, matching the Compose planner.
    fn mount_flag(self) -> &'static str {
        match self {
            Self::ReadOnly => ",readonly",
            Self::ReadWrite => "",
        }
    }
}

struct Share {
    host: String,
    target: String,
    access: ShareAccess,
}

/// Validate one `KEY=value` environment pair. Names are limited to the
/// portable uppercase form; values cannot contain line breaks.
fn env_assignment(assignment: &str) -> Result<&str> {
    let (key, value) = assignment
        .split_once('=')
        .context("Environment values must use KEY=value format")?;
    ensure!(
        !key.is_empty()
            && key.bytes().enumerate().all(|(index, byte)| {
                byte == b'_' || byte.is_ascii_uppercase() || (index > 0 && byte.is_ascii_digit())
            }),
        "Environment variable names must use uppercase letters, digits and underscores"
    );
    ensure!(
        !value.contains(['\n', '\r']),
        "Environment values cannot contain line breaks"
    );
    Ok(assignment)
}

/// Container-side mount point rules, matching the Docker share contract:
/// absolute, normalized, not `/`, and never over the runtime's own mounts.
fn validate_share_target(target: &str) -> Result<()> {
    let hint = "Share targets must be absolute container paths without commas, colons, '.' or '..' components";
    ensure!(
        target.starts_with('/') && !target.contains([',', ':', '\n', '\r', '\0']),
        "{hint}"
    );
    ensure!(target != "/", "Choose a target inside the container, not /");
    let mut parts = target.split('/');
    ensure!(parts.next() == Some(""), "{hint}");
    for part in parts {
        ensure!(!part.is_empty() && part != "." && part != "..", "{hint}");
    }
    for reserved in ["/proc", "/sys", "/dev", "/mnt/kiln", "/mnt/kiln-rw"] {
        ensure!(
            target != reserved && !has_parent_prefix(target, reserved),
            "Cannot mount a share over {reserved} or its contents"
        );
    }
    Ok(())
}

/// True when `path` sits strictly below `parent` (`parent/...`), checked
/// without allocating a `"{parent}/"` string.
fn has_parent_prefix(path: &str, parent: &str) -> bool {
    path.starts_with(parent) && path[parent.len()..].starts_with('/')
}

/// Parse `--share <host>:<target>:<ro|rw>`. Split from the right so a colon
/// inside a macOS host path stays part of the host.
fn share_spec(spec: &str) -> Result<(&str, &str, ShareAccess)> {
    let hint = "Use --share <host>:<target>:<ro|rw>";
    let mut parts = spec.rsplitn(3, ':');
    let access = match parts.next().context(hint)? {
        "ro" => ShareAccess::ReadOnly,
        "rw" => ShareAccess::ReadWrite,
        other => bail!("Share access must be ro or rw, not {other:?}"),
    };
    let target = parts.next().context(hint)?;
    let host = parts.next().context(hint)?;
    ensure!(!host.is_empty(), "Choose a folder to share");
    validate_share_target(target)?;
    Ok((host, target, access))
}

/// Resolve a host folder through the same validation as Docker shares, so
/// `$HOME`, its ancestors, volume roots and `~/.kiln` are never mounted.
fn resolve_share(host: &str, target: &str, access: ShareAccess, home: &Path) -> Result<Share> {
    let canonical = share::validate_source(host, home)?;
    ensure!(canonical.is_dir(), "Choose a folder to share, not a file");
    if access == ShareAccess::ReadWrite {
        for relative in [
            ".ssh",
            ".gnupg",
            ".aws",
            ".config/gcloud",
            "Library/Keychains",
        ] {
            ensure!(
                !canonical.starts_with(home.join(relative)),
                "Sensitive folders such as ~/{relative} cannot be shared read-write"
            );
        }
    }
    let host = canonical
        .to_str()
        .context("The shared folder path is not valid UTF-8")?
        .to_owned();
    ensure!(
        !host.contains([',', '\n', '\r', '\0']),
        "Shared folder paths containing ',' or control characters are not supported"
    );
    Ok(Share {
        host,
        target: target.to_owned(),
        access,
    })
}

pub(crate) fn launch<S: AsRef<str>>(args: &[S], home: &Path) -> Result<Vec<String>> {
    let [name, image, profile, port, network, volume, rest @ ..] = args else {
        bail!("Missing launch settings")
    };
    ensure!(!rest.is_empty(), "Missing launch settings");
    let name = target(name.as_ref())?;
    let image = target(image.as_ref())?;
    let mut environment = Vec::new();
    let mut shares: Vec<Share> = Vec::new();
    let command: &[S];

    if rest[0].as_ref().starts_with('-') {
        // Option form: `--share` and `--env` pairs ending at a mandatory `--`.
        let mut index = 0;
        loop {
            let value = rest
                .get(index)
                .context("Launch options must end with --")?
                .as_ref();
            if value == "--" {
                index += 1;
                break;
            }
            let argument = rest
                .get(index + 1)
                .with_context(|| format!("{value} needs an argument"))?
                .as_ref();
            match value {
                "--share" => {
                    ensure!(
                        shares.len() < MAX_SHARES,
                        "At most {MAX_SHARES} shared folders are supported"
                    );
                    let (host, target_path, access) = share_spec(argument)?;
                    for share in &shares {
                        let overlaps = share.target == target_path
                            || has_parent_prefix(target_path, &share.target)
                            || has_parent_prefix(&share.target, target_path);
                        ensure!(
                            !overlaps,
                            "Share targets cannot overlap: {} and {target_path}",
                            share.target
                        );
                    }
                    shares.push(resolve_share(host, target_path, access, home)?);
                }
                "--env" => environment.push(env_assignment(argument)?.to_owned()),
                other => bail!("Unsupported launch option {other}"),
            }
            index += 2;
        }
        command = &rest[index..];
    } else {
        // Legacy seventh positional: the folder (or empty string) mounted
        // read-only at /workspace. A following --env block keeps its old form.
        let folder = rest[0].as_ref();
        if !folder.is_empty() {
            shares.push(resolve_share(
                folder,
                "/workspace",
                ShareAccess::ReadOnly,
                home,
            )?);
        }
        let tail = &rest[1..];
        if tail.first().is_some_and(|arg| arg.as_ref() == "--env") {
            let separator = tail
                .iter()
                .position(|arg| arg.as_ref() == "--")
                .context("Environment options must end with --")?;
            let options = &tail[..separator];
            ensure!(
                options.len() % 2 == 0,
                "Each --env option needs a KEY=value argument"
            );
            for pair in options.as_chunks::<2>().0 {
                ensure!(pair[0].as_ref() == "--env", "Unsupported launch option");
                environment.push(env_assignment(pair[1].as_ref())?.to_owned());
            }
            command = &tail[separator + 1..];
        } else {
            command = tail;
        }
    }

    let mut cmd = vec!["run".into(), "-d".into(), "--name".into(), name.into()];
    let limits = match profile.as_ref() {
        "small" => Some(("1", "256M")),
        "balanced" => Some(("2", "512M")),
        "default" => None,
        _ => bail!("Unknown resource preset"),
    };
    if let Some((cpu, memory)) = limits {
        cmd.extend(["--cpus", cpu, "--memory", memory].map(String::from));
    }
    let port = port.as_ref();
    if !port.is_empty() {
        cmd.extend(["-p".into(), publish(port)?]);
    }
    let network = network.as_ref();
    if !network.is_empty() {
        ensure!(!network.contains(','), "Enter a single network name");
        cmd.extend(["--network".into(), target(network)?.into()]);
    }
    let volume = volume.as_ref();
    if !volume.is_empty() {
        let (source, target_path) = volume
            .split_once(':')
            .map_or((volume, "/data"), |(source, target)| (source, target));
        ensure!(!source.contains([',', '/', ':']), "Enter a named volume");
        let source = target(source)?;
        ensure!(
            target_path.starts_with('/') && !target_path.contains([',', '\n', '\r', ':']),
            "Enter an absolute volume mount path"
        );
        cmd.extend([
            "--mount".into(),
            format!("type=volume,source={source},target={target_path}"),
        ]);
    }
    for share in &shares {
        cmd.extend([
            "--mount".into(),
            format!(
                "type=bind,source={},target={}{}",
                share.host,
                share.target,
                share.access.mount_flag()
            ),
        ]);
    }
    for value in &environment {
        cmd.extend(["--env".into(), value.clone()]);
    }
    cmd.push(image.into());
    cmd.extend(command.iter().map(|s| s.as_ref().to_owned()));
    Ok(cmd)
}
