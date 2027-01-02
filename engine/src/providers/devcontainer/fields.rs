//! Parsers and validators for individual `devcontainer.json` fields:
//! `mounts`, `forwardPorts`, env maps, `runArgs`, and lifecycle commands.

use super::{
    config::{
        substitute, validate_container_path, validate_env_key, validate_image_ref, validate_user,
        validate_volume_name,
    },
    MAX_ENV_ENTRIES, MAX_ENV_VALUE_BYTES, MAX_FEATURE_OPTION_BYTES, MAX_FEATURE_OPTIONS,
    MAX_FEATURE_REF_BYTES, MAX_FEATURES, MAX_FORWARD_PORTS, MAX_MOUNTS,
    MAX_POST_CREATE_COMMANDS, MAX_POST_CREATE_SHELL_BYTES, MAX_POST_CREATE_TOKENS,
    MAX_POST_CREATE_TOKEN_BYTES, MAX_RUN_ARGS, MAX_RUN_ARG_BYTES,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MountSource {
    Host(PathBuf),
    Volume(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MountSpec {
    pub(super) source: MountSource,
    pub(super) target: String,
    pub(super) read_only: bool,
}

/// Where a feature's files come from: a folder on this Mac, or a remote
/// OCI feature artifact (`registry/name:tag`, e.g.
/// `ghcr.io/devcontainers/features/node:1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FeatureId {
    Local(PathBuf),
    Oci(String),
}

impl FeatureId {
    /// The id as written in `devcontainer.json` (local paths are shown as
    /// the resolved workspace-relative form when possible by the caller;
    /// plans keep the canonical path for execution and this label only
    /// for display).
    pub(super) fn label(&self) -> String {
        match self {
            Self::Local(path) => path.display().to_string(),
            Self::Oci(reference) => reference.clone(),
        }
    }
}

/// One validated `features` entry: its id plus options as `(name, value)`
/// pairs with scalars stringified (the install script receives each
/// option as an upper-cased environment variable, like the reference
/// CLI). `false` in the config disables a feature and never reaches here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FeatureSpec {
    pub(super) id: FeatureId,
    pub(super) options: Vec<(String, String)>,
}

fn feature_option_value(value: &Value, feature: &str, name: &str) -> Result<String> {
    let raw = match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => bail!(
            "devcontainer feature {feature:?} option {name:?} must be a string, number or boolean"
        ),
    };
    ensure!(
        raw.len() <= MAX_FEATURE_OPTION_BYTES && !raw.contains(['\n', '\r', '\0']),
        "Invalid value for option {name:?} in feature {feature:?}"
    );
    Ok(raw)
}

fn validate_feature_option_name(name: &str, feature: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
        "Invalid option name {name:?} in feature {feature:?}"
    );
    Ok(())
}

/// Parse the `features` object. Keys are feature ids: a local path
/// (absolute, `./...`, `../...`, optionally via `${localWorkspaceFolder}`)
/// or a remote OCI reference. Values are `true` (defaults), `false`
/// (disabled — the entry is dropped), a string (shorthand for the
/// `version` option), or an options object. Anything else is refused
/// instead of being silently skipped.
pub(super) fn parse_features(
    value: Option<&Value>,
    workspace: &Path,
    config_dir: &Path,
) -> Result<Vec<FeatureSpec>> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let object = value
        .as_object()
        .context("devcontainer \"features\" must be an object of feature id to options")?;
    ensure!(
        object.len() <= MAX_FEATURES,
        "Too many devcontainer features (at most {MAX_FEATURES})"
    );
    let mut out = Vec::with_capacity(object.len());
    for (raw_id, raw_options) in object {
        let expanded = substitute(raw_id, workspace, None, "features")?;
        ensure!(
            !expanded.is_empty()
                && expanded.len() <= MAX_FEATURE_REF_BYTES
                && !expanded.contains(['\n', '\r', '\0']),
            "Invalid feature id {raw_id:?}"
        );
        let is_local = expanded.starts_with('/')
            || expanded == "."
            || expanded == ".."
            || expanded.starts_with("./")
            || expanded.starts_with("../");
        let id = if is_local {
            let path = Path::new(&expanded);
            let joined = if path.is_absolute() {
                path.to_path_buf()
            } else {
                config_dir.join(path)
            };
            FeatureId::Local(joined)
        } else {
            ensure!(
                expanded.contains('/')
                    && !expanded.starts_with('-'),
                "Invalid feature id {raw_id:?}; use an OCI reference such as \
                 ghcr.io/devcontainers/features/node:1 or a local path such as ./my-feature"
            );
            FeatureId::Oci(validate_image_ref(&expanded)?)
        };
        let mut options = Vec::new();
        match raw_options {
            Value::Bool(true) | Value::Null => {}
            Value::Bool(false) => continue,
            Value::String(version) => {
                let version = feature_option_value(&Value::String(version.clone()), raw_id, "version")?;
                options.push(("version".to_owned(), version));
            }
            Value::Object(map) => {
                ensure!(
                    map.len() <= MAX_FEATURE_OPTIONS,
                    "Too many options in feature {raw_id:?} (at most {MAX_FEATURE_OPTIONS})"
                );
                for (name, item) in map {
                    validate_feature_option_name(name, raw_id)?;
                    let raw = feature_option_value(item, raw_id, name)?;
                    // Option strings may use the two host workspace
                    // variables, exactly like containerEnv values.
                    let expanded_value =
                        substitute(&raw, workspace, None, "features")?;
                    ensure!(
                        expanded_value.len() <= MAX_FEATURE_OPTION_BYTES,
                        "Invalid value for option {name:?} in feature {raw_id:?}"
                    );
                    options.push((name.clone(), expanded_value));
                }
            }
            other => bail!(
                "devcontainer feature {raw_id:?} options must be an object, string or boolean, not {}",
                other
            ),
        }
        out.push(FeatureSpec { id, options });
    }
    Ok(out)
}

/// Classify a mount source after substitution. Absolute and relative host
/// paths resolve against the workspace; a single bare word is a volume.
fn classify_source(source: &str, workspace: &Path) -> Result<MountSource> {
    ensure!(!source.is_empty(), "A devcontainer mount source is empty");
    ensure!(
        !source.contains(['\n', '\r', '\0']),
        "A devcontainer mount source contains an invalid character"
    );
    ensure!(
        !source.starts_with('~'),
        "Mount sources must be absolute paths, paths relative to the workspace, or volume names; '~' is not expanded"
    );
    if source.starts_with('/') {
        Ok(MountSource::Host(PathBuf::from(source)))
    } else if source == "."
        || source.starts_with("./")
        || source.starts_with("../")
        || source.contains('/')
    {
        Ok(MountSource::Host(workspace.join(source)))
    } else {
        Ok(MountSource::Volume(validate_volume_name(source)?))
    }
}

/// One validated mount entry. Short syntax is `source:target[:options]`;
/// long syntax is the `--mount` comma form (`type=bind|volume,...`). Only
/// `ro`/`readonly`/`rw` options survive; consistency hints are accepted and
/// dropped because neither runtime has a use for them.
fn parse_mount(raw: &str, workspace: &Path, container_folder: &str) -> Result<MountSpec> {
    let expanded = substitute(raw, workspace, Some(container_folder), "mounts")?;
    ensure!(
        !expanded.contains('\0'),
        "A devcontainer mount contains an invalid character"
    );
    let (source, target, read_only) = if expanded.starts_with("type=") {
        let mut kind: Option<&str> = None;
        let mut source: Option<&str> = None;
        let mut target: Option<&str> = None;
        let mut read_only = false;
        for field in expanded.split(',') {
            match field {
                "readonly" | "ro" => read_only = true,
                "rw" => {}
                _ => {
                    let Some((key, value)) = field.split_once('=') else {
                        bail!("Unsupported mount field {field:?} in {raw:?}");
                    };
                    match key {
                        "type" => kind = Some(value),
                        "source" | "src" => source = Some(value),
                        "target" | "dst" | "destination" => target = Some(value),
                        "consistency" => {}
                        other => bail!("Unsupported mount key {other:?} in {raw:?}"),
                    }
                }
            }
        }
        match kind {
            Some("bind") | Some("volume") => {}
            Some(other) => {
                bail!("unsupported: mount type {other:?} in {raw:?}; only bind and volume are supported")
            }
            None => bail!("A long-syntax mount needs a type: {raw:?}"),
        }
        let source = source.context("A long-syntax mount needs a source")?;
        let target = target.context("A long-syntax mount needs a target")?;
        let source = classify_source(source, workspace)?;
        // Long syntax names its type explicitly, so a volume stays a volume
        // even when the name would classify as something else.
        let source = match (kind, source) {
            (Some("volume"), MountSource::Host(path)) => {
                let name = path
                    .to_str()
                    .context("A volume mount source is not valid UTF-8")?;
                MountSource::Volume(validate_volume_name(name)?)
            }
            (_, source) => source,
        };
        (source, target.to_owned(), read_only)
    } else {
        let parts: Vec<&str> = expanded.split(':').collect();
        ensure!(
            parts.len() == 2 || parts.len() == 3,
            "Mounts must use source:target[:options] or type=...,source=...,target=... syntax: {raw:?}"
        );
        let mut read_only = false;
        if let Some(options) = parts.get(2) {
            for option in options.split(',') {
                match option {
                    "ro" | "readonly" => read_only = true,
                    "rw" => {}
                    "cached" | "delegated" => {}
                    other => {
                        bail!("unsupported: mount option {other:?} in {raw:?}; only ro, rw, readonly, cached and delegated are accepted")
                    }
                }
            }
        }
        (
            classify_source(parts[0], workspace)?,
            parts[1].to_owned(),
            read_only,
        )
    };
    Ok(MountSpec {
        source,
        target: validate_container_path(&target, "a mount target")?,
        read_only,
    })
}

pub(super) fn parse_mounts(
    value: &Value,
    workspace: &Path,
    container_folder: &str,
) -> Result<Vec<MountSpec>> {
    let items = value
        .as_array()
        .context("devcontainer \"mounts\" must be an array of strings")?;
    ensure!(
        items.len() <= MAX_MOUNTS,
        "Too many devcontainer mounts (at most {MAX_MOUNTS})"
    );
    let mut mounts = Vec::with_capacity(items.len());
    for item in items {
        let raw = item
            .as_str()
            .context("devcontainer \"mounts\" must be an array of strings")?;
        mounts.push(parse_mount(raw, workspace, container_folder)?);
    }
    Ok(mounts)
}

/// Normalize `forwardPorts` to `(host, container)` pairs. Entries are port
/// numbers, `"port"`, `"host:port"`, or the loopback form
/// `"127.0.0.1:host:port"`. Any other bind address is refused: Kiln only
/// ever publishes on loopback.
pub(super) fn parse_forward_ports(value: &Value) -> Result<Vec<(u16, u16)>> {
    let items = value
        .as_array()
        .context("devcontainer \"forwardPorts\" must be an array")?;
    ensure!(
        items.len() <= MAX_FORWARD_PORTS,
        "Too many forwarded ports (at most {MAX_FORWARD_PORTS})"
    );
    let parse_port = |text: &str| -> Result<u16> {
        let port: u16 = text
            .trim()
            .parse()
            .with_context(|| format!("Invalid forwarded port {text:?}"))?;
        ensure!(port > 0, "Forwarded ports must be between 1 and 65535");
        Ok(port)
    };
    let mut out: Vec<(u16, u16)> = Vec::new();
    let mut hosts = BTreeSet::new();
    for item in items {
        let (host, guest) = match item {
            Value::Number(number) => {
                let port = u16::try_from(
                    number
                        .as_u64()
                        .context("Forwarded ports must be whole numbers")?,
                )
                .ok()
                .context("Forwarded ports must be between 1 and 65535")?;
                ensure!(port > 0, "Forwarded ports must be between 1 and 65535");
                (port, port)
            }
            Value::String(text) => {
                let text = text.trim();
                let loopback = text.strip_prefix("127.0.0.1:");
                match (loopback, text.split(':').count()) {
                    (Some(rest), 3) => {
                        let (host, guest) = rest
                            .split_once(':')
                            .context("Forwarded ports must use host:port syntax")?;
                        (parse_port(host)?, parse_port(guest)?)
                    }
                    (_, 1) => {
                        let port = parse_port(text)?;
                        (port, port)
                    }
                    (_, 2) => {
                        let (host, guest) = text
                            .split_once(':')
                            .context("Forwarded ports must use host:port syntax")?;
                        (parse_port(host)?, parse_port(guest)?)
                    }
                    _ => bail!(
                        "Unsupported forwarded port {text:?}; use a port, host:port, or 127.0.0.1:host:port"
                    ),
                }
            }
            _ => bail!("Unsupported forwarded port; entries must be numbers or strings"),
        };
        ensure!(hosts.insert(host), "Host port {host} is forwarded twice");
        out.push((host, guest));
    }
    Ok(out)
}

pub(super) fn parse_env_map(
    value: &Value,
    field: &str,
    workspace: &Path,
) -> Result<Vec<(String, String)>> {
    let object = value.as_object().with_context(|| {
        format!("devcontainer \"{field}\" must be an object of KEY=value pairs")
    })?;
    ensure!(
        object.len() <= MAX_ENV_ENTRIES,
        "Too many entries in devcontainer \"{field}\" (at most {MAX_ENV_ENTRIES})"
    );
    let mut out = Vec::with_capacity(object.len());
    for (key, item) in object {
        validate_env_key(key, field)?;
        let raw = match item {
            Value::String(text) => substitute(text, workspace, None, field)?,
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            _ => bail!(
                "devcontainer \"{field}\" value for {key} must be a string, number or boolean"
            ),
        };
        ensure!(
            raw.len() <= MAX_ENV_VALUE_BYTES && !raw.contains(['\n', '\r', '\0']),
            "Invalid value for {key} in devcontainer \"{field}\""
        );
        out.push((key.clone(), raw));
    }
    Ok(out)
}

fn validate_label_assignment(value: &str) -> Result<()> {
    let (key, _) = value
        .split_once('=')
        .context("runArgs labels must use KEY=value format")?;
    ensure!(
        !key.is_empty()
            && key.len() <= 128
            && key
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'/')),
        "Invalid label name {key:?} in runArgs"
    );
    ensure!(
        !key.starts_with("com.kiln.devcontainer"),
        "runArgs cannot override Kiln's {key} devcontainer label"
    );
    Ok(())
}

fn validate_env_assignment(value: &str) -> Result<()> {
    let (key, _) = value.split_once('=').context(
        "runArgs --env must use KEY=value format; a bare KEY would inherit the host environment",
    )?;
    validate_env_key(key, "runArgs")
}

/// `runArgs` reach the runtime as separate argv elements. Only an allowlist
/// of benign options is accepted: anything that could widen a container's
/// host access (`--privileged`, extra mounts, `--network host`, devices,
/// capabilities, entrypoint/name overrides, ...) is refused with a pointer
/// to the supported devcontainer field instead of being passed through.
pub(super) fn validate_run_args(raw: &[String]) -> Result<Vec<String>> {
    ensure!(
        raw.len() <= MAX_RUN_ARGS,
        "Too many runArgs (at most {MAX_RUN_ARGS})"
    );
    for token in raw {
        ensure!(
            token.len() <= MAX_RUN_ARG_BYTES && !token.contains(['\n', '\r', '\0']),
            "A runArg is too long or contains an invalid character"
        );
    }
    const DENIED: &[&str] = &[
        "--privileged",
        "--network",
        "--net",
        "-v",
        "--volume",
        "--mount",
        "-p",
        "--publish",
        "--device",
        "--cap-add",
        "--cap-drop",
        "--security-opt",
        "--entrypoint",
        "--name",
        "--platform",
        "--add-host",
        "--env-file",
        "--sysctl",
        "--runtime",
        "--rm",
        "--pull",
        "--device-cgroup-rule",
        "--gpus",
    ];
    let denied = |token: &str| -> bool {
        let base = token.split('=').next().unwrap_or(token);
        DENIED.contains(&base)
    };

    let mut out: Vec<String> = Vec::new();
    let mut index = 0;
    while index < raw.len() {
        let token = raw[index].as_str();
        ensure!(
            !denied(token),
            "runArg {token:?} is not supported in a Kiln devcontainer; use mounts, forwardPorts, containerEnv, or the documented runArgs allowlist (--init, --env/-e, --label/-l, --user/-u, --workdir/-w, --hostname, --dns)"
        );
        // Attached long forms (`--env=K=V`) normalize to separate argv pairs.
        let mut attached: Option<(&'static str, &str)> = None;
        for (flag, canonical) in [
            ("--env=", "--env"),
            ("--label=", "--label"),
            ("--workdir=", "--workdir"),
            ("--user=", "--user"),
            ("--hostname=", "--hostname"),
            ("--dns=", "--dns"),
        ] {
            if let Some(value) = token.strip_prefix(flag) {
                attached = Some((canonical, value));
                break;
            }
        }
        let (flag, value_owned): (&str, String) = if let Some((canonical, value)) = attached {
            (canonical, value.to_owned())
        } else if token.starts_with("-e") && token.len() > 2 && !token.starts_with("--") {
            (
                "--env",
                token[2..]
                    .strip_prefix('=')
                    .unwrap_or(&token[2..])
                    .to_owned(),
            )
        } else if token.starts_with("-l") && token.len() > 2 && !token.starts_with("--") {
            (
                "--label",
                token[2..]
                    .strip_prefix('=')
                    .unwrap_or(&token[2..])
                    .to_owned(),
            )
        } else if token.starts_with("-w") && token.len() > 2 && !token.starts_with("--") {
            (
                "--workdir",
                token[2..]
                    .strip_prefix('=')
                    .unwrap_or(&token[2..])
                    .to_owned(),
            )
        } else if token.starts_with("-u") && token.len() > 2 && !token.starts_with("--") {
            (
                "--user",
                token[2..]
                    .strip_prefix('=')
                    .unwrap_or(&token[2..])
                    .to_owned(),
            )
        } else {
            match token {
                "--init" => {
                    out.push(token.to_owned());
                    index += 1;
                    continue;
                }
                "--env" | "-e" | "--label" | "-l" | "--workdir" | "-w" | "--user" | "-u"
                | "--hostname" | "--dns" => {
                    let value = raw
                        .get(index + 1)
                        .with_context(|| format!("runArg {token} needs a value"))?;
                    index += 1;
                    (token, value.clone())
                }
                other => {
                    bail!("unsupported: runArg {other:?} is not in Kiln's devcontainer allowlist (--init, --env/-e, --label/-l, --user/-u, --workdir/-w, --hostname, --dns)")
                }
            }
        };
        match flag {
            "--env" | "-e" => validate_env_assignment(&value_owned)?,
            "--label" | "-l" => validate_label_assignment(&value_owned)?,
            "--workdir" | "-w" => {
                validate_container_path(&value_owned, "the runArgs workdir")?;
            }
            "--user" | "-u" => {
                validate_user(&value_owned, "runArgs")?;
            }
            "--hostname" => {
                ensure!(
                    !value_owned.is_empty()
                        && value_owned.len() <= 253
                        && !value_owned.starts_with('-')
                        && !value_owned.contains(char::is_whitespace)
                        && value_owned
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')),
                    "Invalid hostname {:?} in runArgs",
                    value_owned
                );
            }
            "--dns" => {
                value_owned
                    .parse::<std::net::IpAddr>()
                    .with_context(|| format!("Invalid DNS address {value_owned:?} in runArgs"))?;
            }
            _ => unreachable!("flag was normalized above"),
        }
        out.push(
            match flag {
                "-e" => "--env",
                "-l" => "--label",
                "-w" => "--workdir",
                "-u" => "--user",
                other => other,
            }
            .to_owned(),
        );
        out.push(value_owned);
        index += 1;
    }
    Ok(out)
}

/// Normalize a lifecycle command to explicit argv sequences. A string runs
/// through the container's shell by design (that is the devcontainer spec);
/// it still crosses the host boundary as one quoted argv element, never as
/// host shell text. Array forms execute directly.
pub(super) fn parse_lifecycle(value: &Value, field: &str) -> Result<Vec<Vec<String>>> {
    fn argv_token(token: &str, field: &str) -> Result<String> {
        ensure!(
            !token.contains(['\n', '\r', '\0']) && token.len() <= MAX_POST_CREATE_TOKEN_BYTES,
            "Invalid command token in devcontainer \"{field}\""
        );
        Ok(token.to_owned())
    }
    fn argv_command(tokens: &[Value], field: &str) -> Result<Vec<String>> {
        ensure!(
            !tokens.is_empty() && tokens.len() <= MAX_POST_CREATE_TOKENS,
            "A devcontainer \"{field}\" command must have between 1 and {MAX_POST_CREATE_TOKENS} tokens"
        );
        let mut command = Vec::with_capacity(tokens.len());
        for token in tokens {
            let text = token
                .as_str()
                .with_context(|| format!("devcontainer \"{field}\" commands must be strings"))?;
            command.push(argv_token(text, field)?);
        }
        ensure!(
            !command[0].trim().is_empty(),
            "A devcontainer \"{field}\" command starts with an empty token"
        );
        Ok(command)
    }
    match value {
        Value::String(text) => {
            ensure!(
                !text.trim().is_empty()
                    && text.len() <= MAX_POST_CREATE_SHELL_BYTES
                    && !text.contains('\0'),
                "devcontainer \"{field}\" is empty or too long"
            );
            Ok(vec![vec!["sh".to_owned(), "-lc".to_owned(), text.clone()]])
        }
        Value::Array(items) => {
            ensure!(
                items.len() <= MAX_POST_CREATE_COMMANDS,
                "Too many devcontainer \"{field}\" commands (at most {MAX_POST_CREATE_COMMANDS})"
            );
            if items.is_empty() {
                return Ok(Vec::new());
            }
            if items.iter().all(|item| item.is_string()) {
                return Ok(vec![argv_command(items, field)?]);
            }
            if items.iter().all(|item| item.is_array()) {
                let mut commands = Vec::with_capacity(items.len());
                for item in items {
                    commands.push(argv_command(item.as_array().unwrap(), field)?);
                }
                return Ok(commands);
            }
            bail!("devcontainer \"{field}\" must be a string, an array of strings, or an array of string arrays")
        }
        _ => bail!("devcontainer \"{field}\" must be a string or an array"),
    }
}
