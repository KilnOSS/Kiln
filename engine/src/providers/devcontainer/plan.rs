//! Execution plan construction and runtime argv/JSON formatting for both
//! Apple Container and Docker VM providers.

use super::{
    config::{container_name_for, Config, Discovered},
    fields::{FeatureId, FeatureSpec, MountSource, MountSpec},
    Provider, MAX_MOUNTS, SENSITIVE_RW_FOLDERS,
};
#[cfg(test)]
use crate::providers::apple;
use crate::providers::{forward, push_quoted, share};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedMount {
    pub(super) source: MountSource,
    pub(super) target: String,
    pub(super) read_only: bool,
}

/// A feature with its local folder resolved. Remote features keep their
/// OCI reference; the folder is fetched only when the container is
/// brought up, never for a pure `config` preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedFeature {
    pub(super) id: FeatureId,
    pub(super) options: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BuildPlan {
    pub(super) tag: String,
    /// Canonical build context directory.
    pub(super) context: PathBuf,
    /// Canonical Dockerfile path; always inside the context.
    pub(super) dockerfile: PathBuf,
}

/// A validated devcontainer, ready to execute on one provider. Building the
/// plan performs no runtime calls; Docker bind mounts are only staged when
/// the container is actually run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Plan {
    pub(super) provider: Provider,
    pub(super) container: String,
    pub(super) display_name: Option<String>,
    pub(super) config_path: PathBuf,
    pub(super) workspace: PathBuf,
    pub(super) workspace_folder: String,
    pub(super) image: Option<String>,
    pub(super) build: Option<BuildPlan>,
    pub(super) mounts: Vec<ResolvedMount>,
    pub(super) ports: Vec<(u16, u16)>,
    pub(super) run_args: Vec<String>,
    pub(super) container_env: Vec<(String, String)>,
    pub(super) user: Option<String>,
    pub(super) features: Vec<ResolvedFeature>,
    pub(super) post_create: Vec<Vec<String>>,
    pub(super) append_sleep: bool,
    pub(super) warnings: Vec<String>,
}

fn ensure_not_sensitive_rw(canonical: &Path, home: &Path) -> Result<()> {
    for relative in SENSITIVE_RW_FOLDERS {
        ensure!(
            !canonical.starts_with(home.join(relative)),
            "Sensitive folders such as ~/{relative} cannot be mounted read-write"
        );
    }
    Ok(())
}

fn resolve_mount(spec: MountSpec, home: &Path) -> Result<ResolvedMount> {
    let source = match spec.source {
        MountSource::Volume(name) => MountSource::Volume(name),
        MountSource::Host(host) => {
            let host_text = host
                .to_str()
                .context("A devcontainer mount path is not valid UTF-8")?;
            ensure!(
                !host_text.contains([':', ',', '\n', '\r', '\0']),
                "Mount host paths containing ':', ',', or control characters are not supported: {host_text}"
            );
            let canonical = share::validate_source(host_text, home)?;
            if !spec.read_only {
                ensure_not_sensitive_rw(&canonical, home)?;
            }
            MountSource::Host(canonical)
        }
    };
    Ok(ResolvedMount {
        source,
        target: spec.target,
        read_only: spec.read_only,
    })
}

fn targets_overlap(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

pub(super) fn build_plan(
    config: Config,
    discovered: &Discovered,
    provider: Provider,
    home: &Path,
) -> Result<Plan> {
    let container = container_name_for(config.display_name.as_deref(), &discovered.workspace);

    // The workspace itself is always mounted read-write at workspaceFolder;
    // an identical explicit mount (a very common devcontainer spelling) is
    // deduplicated instead of doubling the mount.
    let mut mounts: Vec<ResolvedMount> = Vec::new();
    let workspace_mount = resolve_mount(
        MountSpec {
            source: MountSource::Host(discovered.workspace.clone()),
            target: config.workspace_folder.clone(),
            read_only: false,
        },
        home,
    )?;
    mounts.push(workspace_mount);
    for spec in config.mounts {
        let resolved = resolve_mount(spec, home)?;
        if mounts.contains(&resolved) {
            continue;
        }
        mounts.push(resolved);
    }
    for (index, mount) in mounts.iter().enumerate() {
        for other in &mounts[index + 1..] {
            ensure!(
                !targets_overlap(&mount.target, &other.target),
                "Devcontainer mount targets cannot overlap: {} and {}",
                mount.target,
                other.target
            );
        }
    }
    ensure!(
        mounts.len() <= MAX_MOUNTS + 1,
        "Too many devcontainer mounts (at most {MAX_MOUNTS} plus the workspace)"
    );

    if provider.docker() {
        for (host, guest) in &config.ports {
            forward::validate_ports(*host, *guest).with_context(|| {
                format!(
                    "forwardPorts entry {host}:{guest} cannot be forwarded by the Docker VM \
                     (Docker VM enforces the forward-ledger port policy; Apple Container publishes on 127.0.0.1 directly)"
                )
            })?;
        }
    }

    let build = match config.build {
        Some(build_config) => {
            let context_raw = build_config
                .context
                .unwrap_or_else(|| discovered.config_dir.display().to_string());
            let context_path = Path::new(&context_raw);
            let context_joined = if context_path.is_absolute() {
                context_path.to_path_buf()
            } else {
                discovered.config_dir.join(context_path)
            };
            let context = fs::canonicalize(&context_joined).with_context(|| {
                format!(
                    "Could not open the build context {}",
                    context_joined.display()
                )
            })?;
            ensure!(
                context.is_dir(),
                "Choose an existing build context directory"
            );

            let dockerfile = match build_config.dockerfile {
                Some(raw) => {
                    let raw_path = Path::new(&raw);
                    let joined = if raw_path.is_absolute() {
                        raw_path.to_path_buf()
                    } else {
                        let in_context = context.join(raw_path);
                        // Spec files place the Dockerfile relative to the
                        // context; when that file does not exist, a path
                        // relative to the config folder is the next reading.
                        if in_context.exists() {
                            in_context
                        } else {
                            discovered.config_dir.join(raw_path)
                        }
                    };
                    let canonical = fs::canonicalize(&joined).with_context(|| {
                        format!("Could not open the Dockerfile {}", joined.display())
                    })?;
                    ensure!(canonical.is_file(), "Choose an existing Dockerfile");
                    canonical
                }
                None => {
                    let default = context.join("Dockerfile");
                    let canonical = fs::canonicalize(&default).with_context(|| {
                        format!(
                            "The build context {} has no Dockerfile; set build.dockerfile or add one",
                            context.display()
                        )
                    })?;
                    ensure!(canonical.is_file(), "Choose an existing Dockerfile");
                    canonical
                }
            };
            ensure!(
                dockerfile.starts_with(&context),
                "The Dockerfile must be inside the build context {}",
                context.display()
            );
            Some(BuildPlan {
                tag: format!("{container}:latest"),
                context,
                dockerfile,
            })
        }
        None => None,
    };

    // Local feature folders are resolved and checked here (inside the
    // workspace or its `.devcontainer` folder, with an `install.sh`) so
    // a `config` preview surfaces a broken feature path immediately.
    // Remote OCI features are only validated as references here; fetching
    // them is a runtime call reserved for `up`.
    let mut features: Vec<ResolvedFeature> = Vec::with_capacity(config.features.len());
    for FeatureSpec { id, options } in config.features {
        let id = match id {
            FeatureId::Local(path) => {
                let canonical = fs::canonicalize(&path).with_context(|| {
                    format!("Could not open the local feature {}", path.display())
                })?;
                ensure!(
                    canonical.is_dir(),
                    "Choose a local feature folder, not {}",
                    path.display()
                );
                ensure!(
                    canonical.join("install.sh").is_file(),
                    "The local feature {} has no install.sh",
                    canonical.display()
                );
                FeatureId::Local(canonical)
            }
            oci @ FeatureId::Oci(_) => oci,
        };
        features.push(ResolvedFeature { id, options });
    }

    Ok(Plan {
        provider,
        container,
        display_name: config.display_name,
        config_path: discovered.config_path.clone(),
        workspace: discovered.workspace.clone(),
        workspace_folder: config.workspace_folder,
        image: config.image,
        build,
        mounts,
        ports: config.ports,
        run_args: config.run_args,
        container_env: config.container_env,
        user: config.user,
        features,
        post_create: config.post_create,
        append_sleep: config.append_sleep,
        warnings: config.warnings,
    })
}

const LABEL_CONTAINER: &str = "com.kiln.devcontainer";

impl Plan {
    pub(super) fn has_features(&self) -> bool {
        !self.features.is_empty()
    }

    /// Tag of the image produced by installing features on the base
    /// image. With a `build:` config this is also the base build's tag.
    pub(super) fn features_tag(&self) -> String {
        format!("{}:latest", self.container)
    }

    /// Intermediate tag for the un-featured base build when a config has
    /// both `build:` and `features:` (built first, then extended).
    pub(super) fn features_base_tag(&self) -> String {
        format!("{}-base:latest", self.container)
    }

    /// The image the container ultimately runs. Features always produce
    /// a locally built image, so their presence replaces a pulled or
    /// plainly built reference.
    pub(super) fn image_ref(&self) -> String {
        if self.has_features() {
            return self.features_tag();
        }
        match (&self.build, &self.image) {
            (Some(build), _) => build.tag.clone(),
            (None, Some(image)) => image.clone(),
            (None, None) => unreachable!("a plan always has an image or a build"),
        }
    }

    /// The declared base image for an `image:` config (before features).
    pub(super) fn base_image_ref(&self) -> Option<&str> {
        self.image.as_deref()
    }

    /// The generated Dockerfile that installs every feature, in plan
    /// order, on top of `base_ref`. Feature folders are staged by the
    /// caller at `features/<index>` in the build context; each option
    /// becomes an upper-cased environment variable for its `install.sh`,
    /// matching the reference CLI. `feature_env` carries `containerEnv`
    /// declared by remote feature metadata, emitted as `ENV` lines.
    pub(super) fn features_dockerfile(
        &self,
        base_ref: &str,
        feature_env: &[(String, String)],
    ) -> String {
        let mut out = format!(
            "# Generated by Kiln from devcontainer.json features. Do not edit.\nFROM {base_ref}\nUSER root\n"
        );
        let user = self.user.as_deref().unwrap_or("root");
        for (index, feature) in self.features.iter().enumerate() {
            let dest = format!("/tmp/kiln-devcontainer-features/{index}");
            out.push_str(&format!("COPY features/{index} {dest}\n"));
            let mut run =
                format!("RUN chmod -R 0755 {dest} && cd {dest} && chmod +x ./install.sh && ");
            for (name, value) in &feature.options {
                let mut quoted = String::new();
                push_quoted(&mut quoted, value);
                run.push_str(&format!("{}={quoted} ", name.to_ascii_uppercase()));
            }
            for key in ["_REMOTE_USER", "_CONTAINER_USER"] {
                let mut quoted = String::new();
                push_quoted(&mut quoted, user);
                run.push_str(&format!("{key}={quoted} "));
            }
            run.push_str(&format!("./install.sh && rm -rf {dest}\n"));
            out.push_str(&run);
        }
        for (key, value) in feature_env {
            let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
            out.push_str(&format!("ENV {key}=\"{escaped}\"\n"));
        }
        out
    }

    /// Apple build argv, through the existing Apple build machinery.
    #[cfg(test)]
    pub(super) fn apple_build_args(&self) -> Result<Vec<String>> {
        let build = self
            .build
            .as_ref()
            .context("This devcontainer has no build")?;
        apple::build_command(
            &build.tag,
            &build.context.display().to_string(),
            Some(&build.dockerfile.display().to_string()),
        )
    }

    fn apple_mount_args(&self) -> Vec<String> {
        let mut out = Vec::new();
        for mount in &self.mounts {
            let spec = match &mount.source {
                MountSource::Host(host) => format!(
                    "type=bind,source={},target={}{}",
                    host.display(),
                    mount.target,
                    if mount.read_only { ",readonly" } else { "" }
                ),
                MountSource::Volume(name) => format!(
                    "type=volume,source={name},target={}{}",
                    mount.target,
                    if mount.read_only { ",readonly" } else { "" }
                ),
            };
            out.extend(["--mount".to_owned(), spec]);
        }
        out
    }

    pub(super) fn apple_run_args(&self) -> Vec<String> {
        let mut args = vec![
            "run".to_owned(),
            "-d".to_owned(),
            "--name".to_owned(),
            self.container.clone(),
            "--label".to_owned(),
            format!("{LABEL_CONTAINER}=true"),
            "--label".to_owned(),
            format!("{LABEL_CONTAINER}.container={}", self.container),
            // `-w` is the spelling the Apple Compose planner already uses
            // for `container create/run`.
            "-w".to_owned(),
            self.workspace_folder.clone(),
        ];
        if let Some(user) = &self.user {
            args.extend(["--user".to_owned(), user.clone()]);
        }
        for (host, guest) in &self.ports {
            args.extend(["-p".to_owned(), format!("127.0.0.1:{host}:{guest}")]);
        }
        args.extend(self.apple_mount_args());
        args.extend(self.run_args.iter().cloned());
        for (key, value) in &self.container_env {
            args.extend(["--env".to_owned(), format!("{key}={value}")]);
        }
        args.push(self.image_ref());
        if self.append_sleep {
            args.extend(["sleep".to_owned(), "infinity".to_owned()]);
        }
        args
    }

    /// Pre-rewrite Docker mount argv. `share::rewrite_args` rewrites these
    /// host paths to staged guest paths (or a live read-write share) at run
    /// time; they are never valid guest paths as written here.
    pub(super) fn docker_mount_args(&self) -> Vec<String> {
        let mut out = Vec::new();
        for mount in &self.mounts {
            let spec = match &mount.source {
                MountSource::Host(host) => format!(
                    "{}:{}{}",
                    host.display(),
                    mount.target,
                    if mount.read_only { ":ro" } else { "" }
                ),
                MountSource::Volume(name) => format!(
                    "{name}:{}{}",
                    mount.target,
                    if mount.read_only { ":ro" } else { "" }
                ),
            };
            out.extend(["-v".to_owned(), spec]);
        }
        out
    }

    pub(super) fn docker_run_args(&self, mount_args: &[String]) -> Vec<String> {
        let mut args = vec![
            "run".to_owned(),
            "-d".to_owned(),
            "--name".to_owned(),
            self.container.clone(),
            "--label".to_owned(),
            format!("{LABEL_CONTAINER}=true"),
            "--label".to_owned(),
            format!("{LABEL_CONTAINER}.container={}", self.container),
            "--workdir".to_owned(),
            self.workspace_folder.clone(),
            // The guest daemon maps this to slirp's host address, like every
            // other Docker run in Kiln.
            "--add-host".to_owned(),
            "host.docker.internal:host-gateway".to_owned(),
        ];
        if let Some(user) = &self.user {
            args.extend(["--user".to_owned(), user.clone()]);
        }
        for (_, guest) in &self.ports {
            // Docker publishes on the VM interface; the loopback listener on
            // the Mac is the forward ledger entry for the host port.
            args.extend(["-p".to_owned(), format!("{guest}:{guest}")]);
        }
        args.extend(mount_args.iter().cloned());
        args.extend(self.run_args.iter().cloned());
        for (key, value) in &self.container_env {
            args.extend(["--env".to_owned(), format!("{key}={value}")]);
        }
        args.push(self.image_ref());
        if self.append_sleep {
            args.extend(["sleep".to_owned(), "infinity".to_owned()]);
        }
        args
    }

    pub(super) fn exec_args(&self, command: &[String]) -> Vec<String> {
        let mut args = vec!["exec".to_owned(), self.container.clone()];
        args.extend(command.iter().cloned());
        args
    }

    pub(super) fn has_bind_mounts(&self) -> bool {
        self.mounts
            .iter()
            .any(|mount| matches!(mount.source, MountSource::Host(_)))
    }

    pub(super) fn reply(&self, lines: &[String]) -> Value {
        let item = json!({
            "provider": self.provider.name(),
            "container": self.container,
            "name": self.display_name,
            "image": self.image_ref(),
            "built": self.build.is_some() || self.has_features(),
            "features": self.features.iter().map(|feature| json!({
                "id": feature.id.label(),
                "local": matches!(feature.id, FeatureId::Local(_)),
                "options": feature.options.iter().map(|(key, value)| (key.clone(), Value::String(value.clone()))).collect::<serde_json::Map<String, Value>>(),
            })).collect::<Vec<_>>(),
            "config": self.config_path.display().to_string(),
            "workspace": self.workspace.display().to_string(),
            "workspaceFolder": self.workspace_folder,
            "user": self.user,
            "ports": self.ports.iter().map(|(host, guest)| json!({
                "hostPort": host,
                "containerPort": guest,
                "url": format!("http://127.0.0.1:{host}"),
            })).collect::<Vec<_>>(),
            "mounts": self.mounts.iter().map(|mount| json!({
                "source": match &mount.source {
                    MountSource::Host(host) => host.display().to_string(),
                    MountSource::Volume(name) => name.clone(),
                },
                "kind": if matches!(mount.source, MountSource::Host(_)) { "bind" } else { "volume" },
                "target": mount.target,
                "readOnly": mount.read_only,
            })).collect::<Vec<_>>(),
            "postCreateCommands": self.post_create.len(),
            "warnings": self.warnings,
        });
        json!({
            "items": [item],
            "output": lines.join("\n"),
        })
    }

    pub(super) fn plan_lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!("provider: {}", self.provider.name()),
            format!("container: {}", self.container),
            format!("config: {}", self.config_path.display()),
            format!(
                "workspace: {} -> {}",
                self.workspace.display(),
                self.workspace_folder
            ),
        ];
        if let Some(build) = &self.build {
            lines.push(format!(
                "image: {} (build {} with {})",
                self.image_ref(),
                build.context.display(),
                build.dockerfile.display()
            ));
        } else if self.has_features() {
            lines.push(format!(
                "image: {} (installed on {})",
                self.image_ref(),
                self.image.as_deref().unwrap_or_default()
            ));
        } else {
            lines.push(format!("image: {}", self.image_ref()));
        }
        for feature in &self.features {
            let kind = if matches!(feature.id, FeatureId::Local(_)) {
                "local"
            } else {
                "oci"
            };
            if feature.options.is_empty() {
                lines.push(format!("feature: {} ({kind})", feature.id.label()));
            } else {
                let options = feature
                    .options
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(format!(
                    "feature: {} ({kind}, options: {options})",
                    feature.id.label()
                ));
            }
        }
        for (host, guest) in &self.ports {
            lines.push(format!("forward: 127.0.0.1:{host} -> container:{guest}"));
        }
        if !self.post_create.is_empty() {
            lines.push(format!(
                "postCreateCommand: {} step(s)",
                self.post_create.len()
            ));
        }
        for warning in &self.warnings {
            lines.push(format!("warning: {warning}"));
        }
        lines
    }
}
