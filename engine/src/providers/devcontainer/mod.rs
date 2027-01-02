//! Dev Containers: parse `devcontainer.json` and bring one workspace up as a
//! detached container on an explicitly selected provider.
//!
//! The Apple Container provider is the default. Docker is only used when the
//! caller names it (`kiln-engine devcontainer up <path> docker`, or the
//! `docker devcontainer-up <path>` action); there is never a silent fallback
//! between providers, and every reply names the provider that was used.
//!
//! Bounded MVP scope: `image` or `build.context`/`build.dockerfile`,
//! `workspaceFolder`, short- and long-syntax `mounts`, `forwardPorts`
//! (loopback only), an allowlist of `runArgs`, `containerEnv`, a
//! `remoteUser`, `postCreateCommand`, and Dev Container `features`
//! (local folders and remote OCI artifacts fetched with `curl` and
//! installed in a generated Dockerfile layer on top of the base image).
//! `customizations`, other lifecycle hooks and `initializeCommand` (which
//! would run on the host) are rejected or reported as ignored instead of
//! being silently dropped. `down` stops and removes only this workspace's
//! container (never its volumes or images). Image builds reuse the
//! existing Apple/Docker build machinery; Docker bind mounts reuse the
//! existing staged-share machinery, so inside the Docker VM a workspace
//! is a staged snapshot unless it lives under a configured live
//! read-write share.

mod config;
mod fields;
mod plan;
mod runtime;
#[cfg(test)]
mod tests;

use anyhow::{bail, ensure, Result};
use serde_json::Value;
use std::path::Path;

/// Hard cap for one `devcontainer.json`. Real files are a few KiB.
pub(super) const MAX_CONFIG_BYTES: usize = 256 * 1024;
pub(super) const MAX_MOUNTS: usize = 16;
pub(super) const MAX_RUN_ARGS: usize = 32;
pub(super) const MAX_RUN_ARG_BYTES: usize = 512;
pub(super) const MAX_FORWARD_PORTS: usize = 16;
pub(super) const MAX_ENV_ENTRIES: usize = 64;
pub(super) const MAX_ENV_VALUE_BYTES: usize = 4096;
pub(super) const MAX_POST_CREATE_COMMANDS: usize = 16;
pub(super) const MAX_POST_CREATE_TOKENS: usize = 32;
pub(super) const MAX_POST_CREATE_TOKEN_BYTES: usize = 1024;
pub(super) const MAX_POST_CREATE_SHELL_BYTES: usize = 8 * 1024;
pub(super) const MAX_NAME_BYTES: usize = 128;
pub(super) const MAX_FEATURES: usize = 16;
pub(super) const MAX_FEATURE_OPTIONS: usize = 32;
pub(super) const MAX_FEATURE_OPTION_BYTES: usize = 4096;
pub(super) const MAX_FEATURE_REF_BYTES: usize = 512;
/// Reserved container-path prefixes a mount or workspace must never cover.
pub(super) const RESERVED_CONTAINER_PATHS: &[&str] =
    &["/proc", "/sys", "/dev", "/mnt/kiln", "/mnt/kiln-rw"];
/// Host folders that may be shared read-only but never read-write, matching
/// the Apple launch rules.
pub(super) const SENSITIVE_RW_FOLDERS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".config/gcloud",
    "Library/Keychains",
];

/// The provider a devcontainer brings up on. It is always explicit in the
/// reply and never changes implicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Provider {
    Apple,
    Docker,
}

impl Provider {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Apple => "apple",
            Self::Docker => "docker",
        }
    }

    pub(super) fn docker(self) -> bool {
        matches!(self, Self::Docker)
    }
}

fn parse_provider_token(token: Option<&str>) -> Result<Provider> {
    match token {
        None | Some("apple") => Ok(Provider::Apple),
        Some("docker") => Ok(Provider::Docker),
        Some(other) => bail!("Unknown provider {other:?}; expected apple or docker"),
    }
}

/// A CLI host path. Absolute and free of control characters, but spaces are
/// allowed: real project folders have them and every value is passed as its
/// own argv element (the Docker path quotes each word for SSH).
pub(super) fn validate_cli_path(value: &str) -> Result<&str> {
    ensure!(!value.is_empty(), "Missing workspace path");
    ensure!(value.len() <= 4096, "The workspace path is too long");
    ensure!(
        !value.contains(char::is_control),
        "The workspace path contains an invalid character"
    );
    ensure!(
        Path::new(value).is_absolute(),
        "The workspace path must be absolute"
    );
    Ok(value)
}

/// `kiln-engine devcontainer up <path> [apple|docker]`
/// `kiln-engine devcontainer config <path> [apple|docker]`
/// `kiln-engine devcontainer down <path> [apple|docker]`
///
/// The provider token defaults to Apple and is always reported back; it
/// never silently switches to the other runtime.
pub(crate) fn run(action: &str, rest: &[String]) -> Result<Value> {
    match action {
        "up" | "config" | "down" => {
            ensure!(
                (1..=2).contains(&rest.len()),
                "Expected a workspace path and an optional provider (apple or docker)"
            );
            let provider = parse_provider_token(rest.get(1).map(String::as_str))?;
            let path = validate_cli_path(&rest[0])?;
            match action {
                "up" => runtime::run_up(provider, path),
                "down" => runtime::run_down(provider, path),
                _ => runtime::run_config(provider, path),
            }
        }
        other => bail!("Unsupported devcontainer action {other:?}; expected up, config or down"),
    }
}

/// The apple/docker-provider spellings: `kiln-engine <provider>
/// devcontainer-up <path>`, `... devcontainer-config <path>` and
/// `... devcontainer-down <path>`, where the already-selected provider is
/// honored exactly.
pub(crate) fn run_for(docker: bool, action: &str, rest: &[String]) -> Result<Value> {
    let which = match action {
        "up" | "devcontainer-up" => "up",
        "config" | "devcontainer-config" => "config",
        "down" | "devcontainer-down" => "down",
        other => bail!("Unsupported devcontainer action {other:?}; expected up, config or down"),
    };
    ensure!(rest.len() == 1, "Expected exactly one workspace path");
    let provider = if docker {
        Provider::Docker
    } else {
        Provider::Apple
    };
    let path = validate_cli_path(&rest[0])?;
    match which {
        "up" => runtime::run_up(provider, path),
        "down" => runtime::run_down(provider, path),
        _ => runtime::run_config(provider, path),
    }
}
