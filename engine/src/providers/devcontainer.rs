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
//! `remoteUser`, and `postCreateCommand`. Features, `customizations`, other
//! lifecycle hooks and `initializeCommand` (which would run on the host) are
//! rejected or reported as ignored instead of being silently dropped. Image
//! builds reuse the existing Apple/Docker build machinery; Docker bind
//! mounts reuse the existing staged-share machinery, so inside the Docker VM
//! a workspace is a staged snapshot unless it lives under a configured live
//! read-write share.

use super::{apple, build, command, command_mounted, forward, share, vm};
use crate::engine::{
    model::target,
    output::{capture, checked, checked_tail},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

/// Hard cap for one `devcontainer.json`. Real files are a few KiB.
const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_MOUNTS: usize = 16;
const MAX_RUN_ARGS: usize = 32;
const MAX_RUN_ARG_BYTES: usize = 512;
const MAX_FORWARD_PORTS: usize = 16;
const MAX_ENV_ENTRIES: usize = 64;
const MAX_ENV_VALUE_BYTES: usize = 4096;
const MAX_POST_CREATE_COMMANDS: usize = 16;
const MAX_POST_CREATE_TOKENS: usize = 32;
const MAX_POST_CREATE_TOKEN_BYTES: usize = 1024;
const MAX_POST_CREATE_SHELL_BYTES: usize = 8 * 1024;
const MAX_NAME_BYTES: usize = 128;
/// Reserved container-path prefixes a mount or workspace must never cover.
const RESERVED_CONTAINER_PATHS: &[&str] = &["/proc", "/sys", "/dev", "/mnt/kiln", "/mnt/kiln-rw"];
/// Host folders that may be shared read-only but never read-write, matching
/// the Apple launch rules.
const SENSITIVE_RW_FOLDERS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".config/gcloud",
    "Library/Keychains",
];

/// The provider a devcontainer brings up on. It is always explicit in the
/// reply and never changes implicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provider {
    Apple,
    Docker,
}

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Self::Apple => "apple",
            Self::Docker => "docker",
        }
    }

    fn docker(self) -> bool {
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
fn validate_cli_path(value: &str) -> Result<&str> {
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

/// The config file, its directory, and the workspace it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Discovered {
    config_path: PathBuf,
    config_dir: PathBuf,
    workspace: PathBuf,
}

/// Resolve the input (workspace folder, `.devcontainer` folder, or the config
/// file itself) to exactly one config.
///
/// Both locations present at once is an error rather than a guess: silently
/// picking one could build the wrong image for the wrong workspace.
fn discover_config(input: &str) -> Result<Discovered> {
    let input = validate_cli_path(input)?;
    let canonical = fs::canonicalize(input).with_context(|| format!("Could not open {input}"))?;
    let (workspace_hint, candidates): (PathBuf, Vec<PathBuf>) = if canonical.is_file() {
        let name = canonical.file_name().and_then(|n| n.to_str()).unwrap_or("");
        ensure!(
            name == "devcontainer.json" || name == ".devcontainer.json",
            "Select a workspace folder or a devcontainer.json file, not {input}"
        );
        let dir = canonical
            .parent()
            .context("Select a workspace folder")?
            .to_path_buf();
        let workspace = if dir.file_name().and_then(|n| n.to_str()) == Some(".devcontainer") {
            dir.parent()
                .context("Select a workspace folder")?
                .to_path_buf()
        } else {
            dir.clone()
        };
        (workspace, vec![canonical.clone()])
    } else if canonical.is_dir() {
        if canonical.file_name().and_then(|n| n.to_str()) == Some(".devcontainer") {
            let workspace = canonical
                .parent()
                .context("Select a workspace folder")?
                .to_path_buf();
            (workspace, vec![canonical.join("devcontainer.json")])
        } else {
            (
                canonical.clone(),
                vec![
                    canonical.join(".devcontainer/devcontainer.json"),
                    canonical.join(".devcontainer.json"),
                ],
            )
        }
    } else {
        bail!("Select a workspace folder or a devcontainer.json file, not {input}")
    };

    let workspace = fs::canonicalize(&workspace_hint).with_context(|| {
        format!(
            "Could not open the workspace folder {}",
            workspace_hint.display()
        )
    })?;
    ensure!(workspace.is_dir(), "Select a workspace folder");

    let mut found = Vec::new();
    for candidate in candidates {
        if candidate.is_file() {
            found.push(candidate);
        }
    }
    ensure!(
        !found.is_empty(),
        "No .devcontainer/devcontainer.json or .devcontainer.json found under {}",
        workspace.display()
    );
    ensure!(
        found.len() == 1,
        "Both {} and {} exist; remove or rename one so Kiln does not guess which devcontainer to use",
        found[0].display(),
        found[1].display()
    );
    let raw_config = found.into_iter().next().unwrap();
    // The canonical config must stay inside the workspace (or its
    // `.devcontainer` folder), so a linked folder cannot point Kiln at a
    // config belonging to a different project.
    let config_path = fs::canonicalize(&raw_config)
        .with_context(|| format!("Could not open {}", raw_config.display()))?;
    let allowed_dirs = [workspace.clone(), workspace.join(".devcontainer")];
    ensure!(
        allowed_dirs
            .iter()
            .any(|dir| config_path.parent() == Some(dir.as_path())),
        "The devcontainer config must live in the workspace or its .devcontainer folder"
    );
    let config_dir = config_path
        .parent()
        .context("Select a devcontainer.json file")?
        .to_path_buf();
    Ok(Discovered {
        config_path,
        config_dir,
        workspace,
    })
}

/// Read the config with the size cap checked before any of it is loaded.
fn load_config_text(discovered: &Discovered) -> Result<String> {
    let metadata = fs::metadata(&discovered.config_path)
        .with_context(|| format!("Could not open {}", discovered.config_path.display()))?;
    ensure!(
        metadata.len() <= MAX_CONFIG_BYTES as u64,
        "The devcontainer config is larger than {} KiB",
        MAX_CONFIG_BYTES / 1024
    );
    fs::read_to_string(&discovered.config_path)
        .with_context(|| format!("Could not read {}", discovered.config_path.display()))
}

/// Strip JSONC comments (outside strings) and trailing commas. The
/// devcontainer spec allows both; `serde_json` allows neither.
fn strip_jsonc(text: &str) -> Result<String> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                chars.next();
                for comment in chars.by_ref() {
                    if comment == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut closed = false;
                let mut previous = '\0';
                for comment in chars.by_ref() {
                    if previous == '*' && comment == '/' {
                        closed = true;
                        break;
                    }
                    previous = comment;
                }
                ensure!(
                    closed,
                    "Unterminated block comment in the devcontainer config"
                );
                // One space so `a/*x*/b` cannot merge into a single token.
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    Ok(drop_trailing_commas(&out))
}

fn drop_trailing_commas(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for (index, c) in chars.iter().enumerate() {
        let c = *c;
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            continue;
        }
        if c == ',' {
            let next = chars[index + 1..].iter().find(|next| !next.is_whitespace());
            if matches!(next, Some(']') | Some('}')) {
                continue;
            }
        }
        out.push(c);
    }
    out
}

/// Expand the two variable families a host path may safely use. Any other
/// `${...}` (for example `${localEnv:...}`, which would leak host
/// environment values into a container) is refused instead of passed through.
fn substitute(
    value: &str,
    workspace: &Path,
    container_folder: Option<&str>,
    field: &str,
) -> Result<String> {
    let local = workspace
        .to_str()
        .context("The workspace path is not valid UTF-8")?;
    let basename = workspace
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("project");
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];
        let Some(end) = tail.find('}') else {
            bail!("Unterminated variable in {field}: {value:?}");
        };
        let token = &tail[..end];
        match token {
            "localWorkspaceFolder" => out.push_str(local),
            "localWorkspaceFolderBasename" => out.push_str(basename),
            "containerWorkspaceFolder" => out.push_str(container_folder.with_context(|| {
                format!("${{containerWorkspaceFolder}} cannot be used in {field}")
            })?),
            other => bail!(
                "unsupported: variable ${{{other}}} in {field} is not supported; \
                 only ${{localWorkspaceFolder}}, ${{localWorkspaceFolderBasename}} and \
                 (where a workspaceFolder is known) ${{containerWorkspaceFolder}} are expanded"
            ),
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// An absolute, normalized container-side path: the same rules the Apple
/// launch path applies to share targets, so a config cannot mount over the
/// runtime's own files or escape with `.`/`..` components.
fn validate_container_path(value: &str, label: &str) -> Result<String> {
    let hint = format!(
        "{label} must be an absolute container path without commas, colons, '.' or '..' components"
    );
    ensure!(
        value.starts_with('/') && !value.contains([',', ':', '\n', '\r', '\0']),
        "{hint}"
    );
    ensure!(value != "/", "Choose {label} inside the container, not /");
    let mut parts = value.split('/');
    ensure!(parts.next() == Some(""), "{hint}");
    for part in parts {
        ensure!(!part.is_empty() && part != "." && part != "..", "{hint}");
    }
    for reserved in RESERVED_CONTAINER_PATHS {
        ensure!(
            value != *reserved && !value.starts_with(&format!("{reserved}/")),
            "Cannot use {reserved} or its contents as {label}"
        );
    }
    Ok(value.to_owned())
}

/// Validate an image reference from the config. Lists/`$` variables are
/// refused so an unexpanded variable can never reach the runtime.
fn validate_image_ref(value: &str) -> Result<String> {
    let value = target(value).context("The devcontainer image is invalid")?;
    ensure!(
        value.len() <= 256,
        "The devcontainer image reference is too long"
    );
    ensure!(
        !value.contains(['\0', '\n', '\r', '$', '{', '}']),
        "The devcontainer image reference contains an invalid character"
    );
    Ok(value.to_owned())
}

fn validate_volume_name(value: &str) -> Result<String> {
    ensure!(
        !value.is_empty()
            && value.len() <= 255
            && value
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-')),
        "Invalid volume name {value:?} in a devcontainer mount"
    );
    Ok(value.to_owned())
}

fn validate_env_key(key: &str, field: &str) -> Result<()> {
    ensure!(
        !key.is_empty()
            && key.len() <= 128
            && key.bytes().enumerate().all(|(index, byte)| {
                byte == b'_' || byte.is_ascii_alphabetic() || (index > 0 && byte.is_ascii_digit())
            }),
        "Invalid environment name {key:?} in {field}"
    );
    Ok(())
}

/// A container user: `name`, `uid`, `name:group` or `uid:gid`. No leading
/// dash, so the value can never be read as a flag.
fn validate_user(value: &str, field: &str) -> Result<String> {
    let part = |part: &str| {
        !part.is_empty()
            && part.len() <= 64
            && !part.starts_with('-')
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    };
    let valid = !value.contains(char::is_control)
        && match value.split_once(':') {
            Some((user, group)) => part(user) && part(group) && !group.contains(':'),
            None => part(value),
        };
    ensure!(valid, "Invalid user {value:?} in {field}");
    Ok(value.to_owned())
}

fn slugify(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_end_matches('-');
    trimmed
        .chars()
        .take(40)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

fn short_hash(text: &str) -> String {
    let mut digest: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        digest ^= u64::from(*byte);
        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{digest:016x}")[..8].to_owned()
}

/// Deterministic container name: the display name (or workspace folder)
/// slugified, plus a short hash of the canonical workspace path so two
/// projects sharing a folder name never collide.
fn container_name_for(display_name: Option<&str>, workspace: &Path) -> String {
    let from_display = display_name.map(slugify).unwrap_or_default();
    let slug = if !from_display.is_empty() {
        from_display
    } else {
        let base = workspace
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("project");
        let slug = slugify(base);
        if slug.is_empty() {
            "project".to_owned()
        } else {
            slug
        }
    };
    let hash = short_hash(&workspace.display().to_string());
    format!("kiln-dev-{slug}-{hash}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MountSource {
    Host(PathBuf),
    Volume(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MountSpec {
    source: MountSource,
    target: String,
    read_only: bool,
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

fn parse_mounts(value: &Value, workspace: &Path, container_folder: &str) -> Result<Vec<MountSpec>> {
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
fn parse_forward_ports(value: &Value) -> Result<Vec<(u16, u16)>> {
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

fn parse_env_map(value: &Value, field: &str, workspace: &Path) -> Result<Vec<(String, String)>> {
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
fn validate_run_args(raw: &[String]) -> Result<Vec<String>> {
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
fn parse_lifecycle(value: &Value, field: &str) -> Result<Vec<Vec<String>>> {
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct BuildConfig {
    context: Option<String>,
    dockerfile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Config {
    display_name: Option<String>,
    image: Option<String>,
    build: Option<BuildConfig>,
    workspace_folder: String,
    mounts: Vec<MountSpec>,
    ports: Vec<(u16, u16)>,
    run_args: Vec<String>,
    container_env: Vec<(String, String)>,
    user: Option<String>,
    post_create: Vec<Vec<String>>,
    /// Append `sleep infinity` as the container command (the
    /// `overrideCommand` default). `false` keeps the image's own command.
    append_sleep: bool,
    warnings: Vec<String>,
}

fn opt_string<'a>(
    object: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<Option<&'a str>> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => bail!("devcontainer \"{field}\" must be a string"),
    }
}

fn parse_config_text(text: &str, discovered: &Discovered) -> Result<Config> {
    ensure!(
        text.len() <= MAX_CONFIG_BYTES,
        "The devcontainer config is larger than {} KiB",
        MAX_CONFIG_BYTES / 1024
    );
    let stripped = strip_jsonc(text)?;
    let value: Value = serde_json::from_str(&stripped)
        .context("Could not parse the devcontainer config as JSON")?;
    let object = value
        .as_object()
        .context("The devcontainer config must be a JSON object")?;
    let workspace = &discovered.workspace;

    let mut warnings: Vec<String> = Vec::new();
    if object
        .get("initializeCommand")
        .is_some_and(|v| !v.is_null())
    {
        bail!(
            "unsupported: initializeCommand runs a command on the Mac host and is not supported by Kiln's devcontainer MVP"
        );
    }
    for hook in [
        "onCreateCommand",
        "updateContentCommand",
        "postStartCommand",
        "postAttachCommand",
    ] {
        if object.get(hook).is_some_and(|v| !v.is_null()) {
            warnings.push(format!(
                "{hook} was ignored; only postCreateCommand runs in this MVP"
            ));
        }
    }
    for field in ["features", "customizations"] {
        if object.get(field).is_some_and(|v| !v.is_null()) {
            warnings.push(format!("{field} were ignored by Kiln's devcontainer MVP"));
        }
    }
    for field in [
        "shutdownAction",
        "hostRequirements",
        "overrides",
        "portsAttributes",
        "appPort",
    ] {
        if object.get(field).is_some_and(|v| !v.is_null()) {
            warnings.push(format!("devcontainer \"{field}\" was ignored"));
        }
    }
    if let Some(wait_for) = opt_string(object, "waitFor")? {
        if wait_for != "postCreateCommand" {
            warnings.push(format!(
                "waitFor={wait_for:?} was ignored; Kiln waits for postCreateCommand"
            ));
        }
    }
    if object.get("workspaceMount").is_some_and(|v| !v.is_null()) {
        bail!(
            "unsupported: workspaceMount is not supported; the workspace is mounted at workspaceFolder"
        );
    }
    if object.get("remoteEnv").is_some_and(|v| !v.is_null()) {
        // Validate (and discard): a malformed remoteEnv is a config error
        // even though this MVP does not apply it.
        let _ = parse_env_map(object.get("remoteEnv").unwrap(), "remoteEnv", workspace)?;
        warnings.push(
            "remoteEnv was ignored; use containerEnv for variables set at container create"
                .to_owned(),
        );
    }

    let display_name = match opt_string(object, "name")? {
        Some(name) => {
            ensure!(
                name.len() <= MAX_NAME_BYTES && !name.contains(char::is_control),
                "Invalid devcontainer name"
            );
            Some(name.to_owned())
        }
        None => None,
    };

    let image = match opt_string(object, "image")? {
        Some(raw) => Some(validate_image_ref(raw)?),
        None => None,
    };
    let build = match object.get("build") {
        None | Some(Value::Null) => None,
        Some(build_value) => {
            let build_object = build_value
                .as_object()
                .context("devcontainer \"build\" must be an object")?;
            for unsupported in ["args", "target", "cacheFrom", "options"] {
                let present = match build_object.get(unsupported) {
                    None | Some(Value::Null) => false,
                    Some(Value::Object(map)) => !map.is_empty(),
                    Some(Value::Array(list)) => !list.is_empty(),
                    Some(Value::String(text)) => !text.is_empty(),
                    Some(_) => true,
                };
                ensure!(
                    !present,
                    "unsupported: build.{unsupported} is not supported by Kiln's devcontainer MVP yet; build.context and build.dockerfile are supported"
                );
            }
            let context = match opt_string(build_object, "context")? {
                Some(raw) => Some(substitute(raw, workspace, None, "build.context")?),
                None => None,
            };
            let dockerfile = match opt_string(build_object, "dockerfile")? {
                Some(raw) => Some(substitute(raw, workspace, None, "build.dockerfile")?),
                None => None,
            };
            Some(BuildConfig {
                context,
                dockerfile,
            })
        }
    };
    ensure!(
        image.is_none() || build.is_none(),
        "devcontainer config sets both image and build; choose one"
    );
    ensure!(
        image.is_some() || build.is_some(),
        "devcontainer config must declare an image or a build"
    );

    let workspace_folder = match opt_string(object, "workspaceFolder")? {
        Some(raw) => {
            let expanded = substitute(raw, workspace, None, "workspaceFolder")?;
            validate_container_path(&expanded, "workspaceFolder")?
        }
        None => {
            let base = workspace
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("project");
            validate_container_path(&format!("/workspaces/{base}"), "workspaceFolder")?
        }
    };

    let mounts = match object.get("mounts") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => parse_mounts(value, workspace, &workspace_folder)?,
    };
    let ports = match object.get("forwardPorts") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => parse_forward_ports(value)?,
    };
    let run_args = match object.get("runArgs") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let tokens: Vec<String> = items
                .iter()
                .map(|item| {
                    item.as_str()
                        .context("devcontainer \"runArgs\" must be an array of strings")
                        .map(str::to_owned)
                })
                .collect::<Result<Vec<_>>>()?;
            validate_run_args(&tokens)?
        }
        Some(_) => bail!("devcontainer \"runArgs\" must be an array of strings"),
    };
    let container_env = match object.get("containerEnv") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => parse_env_map(value, "containerEnv", workspace)?,
    };
    let user = match opt_string(object, "remoteUser")? {
        Some(raw) => Some(validate_user(raw, "remoteUser")?),
        None => match opt_string(object, "containerUser")? {
            Some(raw) => Some(validate_user(raw, "containerUser")?),
            None => None,
        },
    };
    let post_create = match object.get("postCreateCommand") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => parse_lifecycle(value, "postCreateCommand")?,
    };
    let append_sleep = match object.get("overrideCommand") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => bail!("devcontainer \"overrideCommand\" must be a boolean"),
    };

    Ok(Config {
        display_name,
        image,
        build,
        workspace_folder,
        mounts,
        ports,
        run_args,
        container_env,
        user,
        post_create,
        append_sleep,
        warnings,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedMount {
    source: MountSource,
    target: String,
    read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BuildPlan {
    tag: String,
    /// Canonical build context directory.
    context: PathBuf,
    /// Canonical Dockerfile path; always inside the context.
    dockerfile: PathBuf,
}

/// A validated devcontainer, ready to execute on one provider. Building the
/// plan performs no runtime calls; Docker bind mounts are only staged when
/// the container is actually run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    provider: Provider,
    container: String,
    display_name: Option<String>,
    config_path: PathBuf,
    workspace: PathBuf,
    workspace_folder: String,
    image: Option<String>,
    build: Option<BuildPlan>,
    mounts: Vec<ResolvedMount>,
    ports: Vec<(u16, u16)>,
    run_args: Vec<String>,
    container_env: Vec<(String, String)>,
    user: Option<String>,
    post_create: Vec<Vec<String>>,
    append_sleep: bool,
    warnings: Vec<String>,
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
                !host_text.contains(':'),
                "Mount host paths containing ':' are not supported: {host_text}"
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

fn build_plan(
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
                format!("forwardPorts entry {host}:{guest} cannot be forwarded by the Docker VM")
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
        post_create: config.post_create,
        append_sleep: config.append_sleep,
        warnings: config.warnings,
    })
}

const LABEL_CONTAINER: &str = "com.kiln.devcontainer";

impl Plan {
    fn image_ref(&self) -> &str {
        match (&self.build, &self.image) {
            (Some(build), _) => &build.tag,
            (None, Some(image)) => image,
            (None, None) => unreachable!("a plan always has an image or a build"),
        }
    }

    /// Apple build argv, through the existing Apple build machinery.
    fn apple_build_args(&self) -> Result<Vec<String>> {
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

    fn apple_run_args(&self) -> Vec<String> {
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
        args.push(self.image_ref().to_owned());
        if self.append_sleep {
            args.extend(["sleep".to_owned(), "infinity".to_owned()]);
        }
        args
    }

    /// Pre-rewrite Docker mount argv. `share::rewrite_args` rewrites these
    /// host paths to staged guest paths (or a live read-write share) at run
    /// time; they are never valid guest paths as written here.
    fn docker_mount_args(&self) -> Vec<String> {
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

    fn docker_run_args(&self, mount_args: &[String]) -> Vec<String> {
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
        args.push(self.image_ref().to_owned());
        if self.append_sleep {
            args.extend(["sleep".to_owned(), "infinity".to_owned()]);
        }
        args
    }

    fn exec_args(&self, command: &[String]) -> Vec<String> {
        let mut args = vec!["exec".to_owned(), self.container.clone()];
        args.extend(command.iter().cloned());
        args
    }

    fn has_bind_mounts(&self) -> bool {
        self.mounts
            .iter()
            .any(|mount| matches!(mount.source, MountSource::Host(_)))
    }

    fn reply(&self, lines: &[String]) -> Value {
        let item = json!({
            "provider": self.provider.name(),
            "container": self.container,
            "name": self.display_name,
            "image": self.image_ref(),
            "built": self.build.is_some(),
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

    fn plan_lines(&self) -> Vec<String> {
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
                build.tag,
                build.context.display(),
                build.dockerfile.display()
            ));
        } else {
            lines.push(format!("image: {}", self.image_ref()));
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
fn register_docker_ports(plan: &Plan, root: &Path) -> Result<()> {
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

fn rollback_docker_ports(plan: &Plan, root: &Path) {
    for (host, _) in &plan.ports {
        let _ = forward::remove_forward(*host);
    }
    let mut ledger = forward::load(root);
    ledger.retain(|entry| entry.container != plan.container);
    let _ = forward::save(root, &ledger);
}

fn record_docker_container_id(plan: &Plan, root: &Path, output: &str) -> Result<()> {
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

fn run_config(provider: Provider, input: &str) -> Result<Value> {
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

fn run_up(provider: Provider, input: &str) -> Result<Value> {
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
            .context("docker build")?;
            lines.push(format!("built image {}", build_plan.tag));
        } else {
            let argv = plan.apple_build_args()?;
            runtime_checked(false, "build", &argv)?;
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

/// `kiln-engine devcontainer up <path> [apple|docker]`
/// `kiln-engine devcontainer config <path> [apple|docker]`
///
/// The provider token defaults to Apple and is always reported back; it
/// never silently switches to the other runtime.
pub(crate) fn run(action: &str, rest: &[String]) -> Result<Value> {
    match action {
        "up" | "config" => {
            ensure!(
                (1..=2).contains(&rest.len()),
                "Expected a workspace path and an optional provider (apple or docker)"
            );
            let provider = parse_provider_token(rest.get(1).map(String::as_str))?;
            let path = validate_cli_path(&rest[0])?;
            match action {
                "up" => run_up(provider, path),
                _ => run_config(provider, path),
            }
        }
        other => bail!("Unsupported devcontainer action {other:?}; expected up or config"),
    }
}

/// The apple/docker-provider spellings: `kiln-engine <provider>
/// devcontainer-up <path>` and `... devcontainer-config <path>`, where the
/// already-selected provider is honored exactly.
pub(crate) fn run_for(docker: bool, action: &str, rest: &[String]) -> Result<Value> {
    let is_up = match action {
        "up" | "devcontainer-up" => true,
        "config" | "devcontainer-config" => false,
        other => bail!("Unsupported devcontainer action {other:?}; expected up or config"),
    };
    ensure!(rest.len() == 1, "Expected exactly one workspace path");
    let provider = if docker {
        Provider::Docker
    } else {
        Provider::Apple
    };
    let path = validate_cli_path(&rest[0])?;
    if is_up {
        run_up(provider, path)
    } else {
        run_config(provider, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        env,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_home(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "kiln-devcontainer-{}-{label}-{counter}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    /// A home with a project `proj` inside it, with `config` written to
    /// `.devcontainer/devcontainer.json`.
    fn project_with_config(label: &str, config: &str) -> (PathBuf, PathBuf, Discovered) {
        let home = temp_home(label);
        let project = home.join("proj");
        fs::create_dir_all(project.join(".devcontainer")).unwrap();
        fs::create_dir_all(project.join("extra")).unwrap();
        fs::write(project.join(".devcontainer/devcontainer.json"), config).unwrap();
        let discovered = discover_config(project.to_str().unwrap()).unwrap();
        (home, project, discovered)
    }

    fn plan_for(
        config_text: &str,
        provider: Provider,
        home: &Path,
        discovered: &Discovered,
    ) -> Result<Plan> {
        let config = parse_config_text(config_text, discovered)?;
        build_plan(config, discovered, provider, home)
    }

    fn fixture(home: &Path) -> (PathBuf, PathBuf, Discovered) {
        let project = home.join("proj");
        fs::create_dir_all(project.join(".devcontainer")).unwrap();
        fs::write(project.join(".devcontainer/devcontainer.json"), "{}\n").unwrap();
        let discovered = discover_config(project.to_str().unwrap()).unwrap();
        (home.to_path_buf(), project, discovered)
    }

    const IMAGE_FIXTURE: &str = r#"{
        // a JSONC comment
        "name": "My App!",
        "image": "mcr.example.com/dev/node:20",
        "workspaceFolder": "/workspaces/app",
        "mounts": [
            "cache-data:/cache",
            "type=bind,source=${localWorkspaceFolder}/extra,target=/extra,readonly",
            "${localWorkspaceFolder}:/workspaces/app",
        ],
        "forwardPorts": [3000, "18080:8080", "127.0.0.1:15432:5432"],
        "containerEnv": {"EDITOR": "vim", "RETRIES": 3},
        "runArgs": ["--env", "EXTRA=1", "--label", "team=app", "--init"],
        "remoteUser": "node",
        "customizations": {"vscode": {"extensions": ["x"]}},
        "features": {"ghcr.io/devcontainers/features/node:1": {}},
        "postStartCommand": "echo ignored",
        "postCreateCommand": "npm install && npm run build",
    }"#;

    #[test]
    fn discovery_finds_both_locations_and_rejects_ambiguity() {
        let home = temp_home("discover");
        let project = fixture(&home).1;
        let discovered = discover_config(project.to_str().unwrap()).unwrap();
        assert_eq!(discovered.workspace, fs::canonicalize(&project).unwrap());
        assert!(discovered
            .config_path
            .ends_with(".devcontainer/devcontainer.json"));

        // The config file itself, and the `.devcontainer` folder, both work.
        let by_file = discover_config(discovered.config_path.to_str().unwrap()).unwrap();
        assert_eq!(by_file.workspace, discovered.workspace);
        let by_dir = discover_config(project.join(".devcontainer").to_str().unwrap()).unwrap();
        assert_eq!(by_dir.config_path, discovered.config_path);

        // `.devcontainer.json` at the workspace root.
        let flat = home.join("flat");
        fs::create_dir_all(&flat).unwrap();
        fs::write(flat.join(".devcontainer.json"), "{}\n").unwrap();
        let flat_found = discover_config(flat.to_str().unwrap()).unwrap();
        assert_eq!(flat_found.workspace, fs::canonicalize(&flat).unwrap());
        assert!(flat_found.config_path.ends_with(".devcontainer.json"));

        // Both present is refused rather than guessed.
        fs::write(flat.join(".devcontainer.json"), "{}").unwrap();
        fs::create_dir_all(flat.join(".devcontainer")).unwrap();
        fs::write(flat.join(".devcontainer/devcontainer.json"), "{}").unwrap();
        let error = discover_config(flat.to_str().unwrap()).unwrap_err();
        assert!(format!("{error:#}").contains("Both"), "{error:#}");

        // Missing config, relative paths, and unrelated files are refused.
        let empty = home.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(discover_config(empty.to_str().unwrap()).is_err());
        assert!(discover_config("relative/proj").is_err());
        assert!(discover_config("/definitely/missing/proj").is_err());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn jsonc_comments_and_trailing_commas_are_tolerated() {
        let text = r#"{
            // line comment with "quotes" and /* nested-looking text
            "image": "alpine/*not a comment*/:latest", /* block
            comment */ "mounts": ["a:/a",],
        }"#;
        let stripped = strip_jsonc(text).unwrap();
        let value: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(value["image"], "alpine/*not a comment*/:latest");
        assert_eq!(value["mounts"][0], "a:/a");
        assert!(strip_jsonc("/* unterminated").is_err());
    }

    #[test]
    fn image_fixture_parses_the_supported_subset() {
        let home = temp_home("parse");
        let (_, _, discovered) = fixture(&home);
        let config = parse_config_text(IMAGE_FIXTURE, &discovered).unwrap();
        assert_eq!(config.display_name.as_deref(), Some("My App!"));
        assert_eq!(config.image.as_deref(), Some("mcr.example.com/dev/node:20"));
        assert_eq!(config.workspace_folder, "/workspaces/app");
        assert_eq!(config.ports, [(3000, 3000), (18080, 8080), (15432, 5432)]);
        assert_eq!(
            config.container_env,
            [
                ("EDITOR".to_owned(), "vim".to_owned()),
                ("RETRIES".to_owned(), "3".to_owned())
            ]
        );
        assert_eq!(config.user.as_deref(), Some("node"));
        assert_eq!(
            config.post_create,
            [vec![
                "sh".to_owned(),
                "-lc".to_owned(),
                "npm install && npm run build".to_owned()
            ]]
        );
        // Ignored-but-reported fields surface as warnings, never silently.
        let joined = config.warnings.join("\n");
        assert!(joined.contains("customizations"), "{joined}");
        assert!(joined.contains("features"), "{joined}");
        assert!(joined.contains("postStartCommand"), "{joined}");
        // The exact duplicate of the workspace mount is kept at parse time
        // and deduplicated in the plan (checked below).
        assert_eq!(config.mounts.len(), 3);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn build_fixture_resolves_context_and_dockerfile() {
        let home = temp_home("build-parse");
        let (home, project, discovered) = fixture(&home);
        fs::write(project.join(".devcontainer/Dockerfile"), "FROM alpine\n").unwrap();
        let text = r#"{"build": {"context": "..", "dockerfile": ".devcontainer/Dockerfile"}, "postCreateCommand": ["make", "setup"]}"#;
        let plan = plan_for(text, Provider::Apple, &home, &discovered).unwrap();
        let build = plan.build.as_ref().expect("build plan");
        assert_eq!(build.context, fs::canonicalize(&project).unwrap());
        assert!(build.dockerfile.ends_with(".devcontainer/Dockerfile"));
        assert_eq!(build.tag, format!("{}:latest", plan.container));
        assert_eq!(
            plan.post_create,
            [vec!["make".to_owned(), "setup".to_owned()]]
        );
        // Apple argv comes from the existing build machinery, arm64-pinned.
        let argv = plan.apple_build_args().unwrap();
        assert_eq!(&argv[..3], ["build", "--platform", "linux/arm64"]);
        assert!(argv.contains(&"-t".to_owned()));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn config_shape_errors_are_clear() {
        let home = temp_home("shape");
        let (_, _, discovered) = fixture(&home);
        for (text, needle) in [
            (
                r#"{"image": "alpine", "build": {"context": "."}}"#,
                "both image and build",
            ),
            (r#"{"name": "x"}"#, "must declare an image or a build"),
            (r#"{"image": 3}"#, "must be a string"),
            (r#"{"image": "-bad"}"#, "invalid"),
            (r#"{"image": "has space"}"#, "invalid"),
            (r#"{"image": "${localEnv:IMAGE}"}"#, "invalid character"),
            (
                r#"{"image": "alpine", "initializeCommand": "make"}"#,
                "initializeCommand",
            ),
            (
                r#"{"image": "alpine", "workspaceMount": "type=bind,source=x,target=/y"}"#,
                "workspaceMount",
            ),
            (
                r#"{"image": "alpine", "build": {"args": {"A": "1"}}}"#,
                "build.args",
            ),
            (
                r#"{"build": {"context": ".", "target": "base"}}"#,
                "build.target",
            ),
            (
                r#"{"build": {"context": ".", "cacheFrom": ["x"]}}"#,
                "build.cacheFrom",
            ),
            (
                r#"{"image": "alpine", "overrideCommand": "yes"}"#,
                "boolean",
            ),
            ("not json", "parse"),
            ("[1, 2]", "object"),
            (
                r#"{"image": "alpine", "workspaceFolder": "relative"}"#,
                "workspaceFolder",
            ),
            (
                r#"{"image": "alpine", "workspaceFolder": "/proc/self"}"#,
                "workspaceFolder",
            ),
            (
                r#"{"image": "alpine", "workspaceFolder": "/a/../b"}"#,
                "workspaceFolder",
            ),
            (
                r#"{"image": "alpine", "workspaceFolder": "${containerWorkspaceFolder}/x"}"#,
                "containerWorkspaceFolder",
            ),
            (
                r#"{"image": "alpine", "workspaceFolder": "${localEnv:HOME}/x"}"#,
                "unsupported",
            ),
            (
                r#"{"image": "alpine", "mounts": "${localWorkspaceFolder}:/x"}"#,
                "mounts",
            ),
            (
                r#"{"image": "alpine", "containerEnv": {"1BAD": "x"}}"#,
                "environment name",
            ),
            (
                r#"{"image": "alpine", "containerEnv": {"OK": {"nested": 1}}}"#,
                "must be a string, number or boolean",
            ),
            (
                r#"{"image": "alpine", "remoteUser": "-root"}"#,
                "remoteUser",
            ),
        ] {
            let error = parse_config_text(text, &discovered).unwrap_err();
            assert!(
                format!("{error:#}").contains(needle),
                "{text}: expected {needle:?} in {error:#}"
            );
        }
        // An oversized config is refused before parsing.
        let big = format!("{{\"image\": \"{}\"}}", "a".repeat(MAX_CONFIG_BYTES));
        assert!(parse_config_text(&big, &discovered).is_err());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn container_paths_reject_unsafe_targets() {
        for good in ["/workspaces/app", "/home/vscode/project", "/a b/c-d_e"] {
            assert!(
                validate_container_path(good, "workspaceFolder").is_ok(),
                "{good}"
            );
        }
        for bad in [
            "",
            "relative",
            "/",
            "/proc",
            "/proc/self",
            "/sys/kernel",
            "/dev/null",
            "/mnt/kiln",
            "/mnt/kiln-rw/x",
            "/a//b",
            "/a/./b",
            "/a/../b",
            "/a/",
            "/a,b",
            "/a:b",
        ] {
            assert!(
                validate_container_path(bad, "workspaceFolder").is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn variable_substitution_is_allowlisted() {
        let workspace = Path::new("/Users/me/proj");
        assert_eq!(
            substitute("${localWorkspaceFolder}/x", workspace, None, "mounts").unwrap(),
            "/Users/me/proj/x"
        );
        assert_eq!(
            substitute("${localWorkspaceFolderBasename}", workspace, None, "mounts").unwrap(),
            "proj"
        );
        assert_eq!(
            substitute(
                "${containerWorkspaceFolder}/sub",
                workspace,
                Some("/workspaces/proj"),
                "mounts"
            )
            .unwrap(),
            "/workspaces/proj/sub"
        );
        for bad in [
            "${localEnv:HOME}",
            "${evil}",
            "${localWorkspaceFolder",
            "${}",
        ] {
            assert!(
                substitute(bad, workspace, Some("/w"), "mounts").is_err(),
                "{bad}"
            );
        }
        assert!(substitute(
            "${containerWorkspaceFolder}",
            workspace,
            None,
            "workspaceFolder"
        )
        .is_err());
    }

    #[test]
    fn mount_forms_are_validated() {
        let home = temp_home("mounts");
        let (_, project, discovered) = fixture(&home);
        fs::create_dir_all(project.join("extra")).unwrap();
        let plan = plan_for(
            r#"{"image": "alpine", "mounts": [
                "cache:/cache:ro",
                "./extra:/extra",
                "type=volume,source=data,target=/data,readonly",
                "${localWorkspaceFolder}:/workspaces/proj"
            ]}"#,
            Provider::Apple,
            &home,
            &discovered,
        )
        .unwrap();
        // Workspace mount + 3 (the explicit workspace mount deduplicates).
        assert_eq!(plan.mounts.len(), 4);
        assert_eq!(plan.mounts[0].target, "/workspaces/proj");
        assert!(matches!(&plan.mounts[0].source, MountSource::Host(_)));
        assert_eq!(
            plan.mounts[1].source,
            MountSource::Volume("cache".to_owned())
        );
        assert!(plan.mounts[1].read_only);
        match &plan.mounts[2].source {
            MountSource::Host(host) => {
                assert!(host.ends_with("extra"), "{}", host.display());
            }
            other => panic!("expected a resolved host path, got {other:?}"),
        }
        assert_eq!(
            plan.mounts[3].source,
            MountSource::Volume("data".to_owned())
        );
        assert!(plan.mounts[3].read_only);

        for (mounts, needle) in [
            (r#"["cache:/cache:z"]"#, "mount option"),
            (r#"["type=tmpfs,target=/tmp"]"#, "mount type"),
            (r#"["~/secret:/secret"]"#, "'~'"),
            (r#"["onlysource"]"#, "Mounts must use"),
            (r#"["a:/a", "b:/a/b"]"#, "overlap"),
            (r#"["a:relative"]"#, "mount target"),
            (r#"["${localEnv:HOME}:/x"]"#, "unsupported"),
        ] {
            let text = format!(r#"{{"image": "alpine", "mounts": {mounts}}}"#);
            let error = plan_for(&text, Provider::Apple, &home, &discovered).unwrap_err();
            assert!(
                format!("{error:#}").contains(needle),
                "{mounts}: expected {needle:?} in {error:#}"
            );
        }
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn forward_ports_accept_loopback_forms_only() {
        let value = serde_json::json!([3000, "5173", "18080:80", "127.0.0.1:15432:5432"]);
        assert_eq!(
            parse_forward_ports(&value).unwrap(),
            [(3000, 3000), (5173, 5173), (18080, 80), (15432, 5432)]
        );
        for bad in [
            serde_json::json!(["0.0.0.0:8080:80"]),
            serde_json::json!([0]),
            serde_json::json!(["99999"]),
            serde_json::json!(["8080:80:extra:more"]),
            serde_json::json!([8080, "8080:81"]),
            serde_json::json!([8080.5]),
            serde_json::json!([{"port": 8080}]),
            serde_json::json!("8080"),
        ] {
            assert!(parse_forward_ports(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn docker_plans_enforce_the_forward_ledger_port_policy() {
        let home = temp_home("docker-ports");
        let (_, _, discovered) = fixture(&home);
        let text = r#"{"image": "alpine", "forwardPorts": [80]}"#;
        assert!(plan_for(text, Provider::Docker, &home, &discovered).is_err());
        // Apple publishing has no such floor (loopback -p only).
        assert!(plan_for(text, Provider::Apple, &home, &discovered).is_ok());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn run_args_are_allowlisted_and_normalized() {
        let raw: Vec<String> = [
            "--init",
            "--env=EXTRA=1",
            "-e",
            "PLAIN=2",
            "--label",
            "team=app",
            "-lowner=me",
            "--user",
            "node",
            "-w",
            "/workspaces/app",
            "--dns",
            "1.1.1.1",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            validate_run_args(&raw).unwrap(),
            [
                "--init",
                "--env",
                "EXTRA=1",
                "--env",
                "PLAIN=2",
                "--label",
                "team=app",
                "--label",
                "owner=me",
                "--user",
                "node",
                "--workdir",
                "/workspaces/app",
                "--dns",
                "1.1.1.1",
            ]
        );

        for bad in [
            vec!["--privileged"],
            vec!["--privileged=true"],
            vec!["-v", "/:/host"],
            vec!["--volume=/:/host"],
            vec!["-p", "8080:80"],
            vec!["--network", "host"],
            vec!["--network=host"],
            vec!["--cap-add", "SYS_ADMIN"],
            vec!["--device", "/dev/fuse"],
            vec!["--entrypoint", "sh"],
            vec!["--name", "evil"],
            vec!["--env", "HOST_ONLY"],
            vec!["--env", "1BAD=1"],
            vec!["--label", "com.kiln.devcontainer=true"],
            vec!["--label", "noequals"],
            vec!["--workdir", "relative"],
            vec!["--user", "-root"],
            vec!["--dns", "not-an-ip"],
            vec!["--unknown-flag"],
            vec!["sleep"],
            vec!["--env"],
            vec!["--env", "A=one\ntwo"],
        ] {
            let raw: Vec<String> = bad.iter().map(|s| s.to_string()).collect();
            assert!(validate_run_args(&raw).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn lifecycle_forms_normalize_to_argv() {
        let shell =
            parse_lifecycle(&serde_json::json!("echo hi && make"), "postCreateCommand").unwrap();
        assert_eq!(
            shell,
            [vec![
                "sh".to_owned(),
                "-lc".to_owned(),
                "echo hi && make".to_owned()
            ]]
        );
        let argv =
            parse_lifecycle(&serde_json::json!(["npm", "install"]), "postCreateCommand").unwrap();
        assert_eq!(argv, [vec!["npm".to_owned(), "install".to_owned()]]);
        let sequence = parse_lifecycle(
            &serde_json::json!([["make", "setup"], ["echo", "a b"]]),
            "postCreateCommand",
        )
        .unwrap();
        assert_eq!(sequence.len(), 2);
        assert_eq!(sequence[1], ["echo".to_owned(), "a b".to_owned()]);
        assert!(parse_lifecycle(&serde_json::json!([]), "postCreateCommand")
            .unwrap()
            .is_empty());

        for bad in [
            serde_json::json!(""),
            serde_json::json!("   "),
            serde_json::json!([[]]),
            serde_json::json!(["make", ["nested"]]),
            serde_json::json!([1, 2]),
            serde_json::json!([["ok"], [3]]),
            serde_json::json!(true),
        ] {
            assert!(
                parse_lifecycle(&bad, "postCreateCommand").is_err(),
                "accepted {bad}"
            );
        }
    }

    #[test]
    fn container_names_are_slugified_and_unique_per_workspace() {
        let one = Path::new("/Users/me/My App!");
        let two = Path::new("/Users/me/other/my-app");
        let a = container_name_for(Some("My App! v2"), one);
        let b = container_name_for(Some("My App! v2"), one);
        let c = container_name_for(Some("My App! v2"), two);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("kiln-dev-my-app-v2-"), "{a}");
        assert!(a.len() <= 63, "{a}");
        let unnamed = container_name_for(None, one);
        assert!(unnamed.starts_with("kiln-dev-my-app-"), "{unnamed}");
        let fallback = container_name_for(Some("!!!"), Path::new("/tmp/@@@"));
        assert!(fallback.starts_with("kiln-dev-project-"), "{fallback}");
    }

    #[test]
    fn apple_run_argv_publishes_loopback_and_mounts_the_workspace() {
        let home = temp_home("apple-argv");
        let (_, project, discovered) = fixture(&home);
        fs::create_dir_all(project.join("extra")).unwrap();
        let plan = plan_for(IMAGE_FIXTURE, Provider::Apple, &home, &discovered).unwrap();
        let argv = plan.apple_run_args();
        let text = argv.join(" ");
        assert!(text.contains("-p 127.0.0.1:18080:8080"), "{text}");
        assert!(text.contains("-p 127.0.0.1:3000:3000"), "{text}");
        assert!(!text.contains("0.0.0.0"), "{text}");
        assert!(text.contains("-w /workspaces/app"), "{text}");
        assert!(text.contains("--user node"), "{text}");
        assert!(text.contains("com.kiln.devcontainer=true"), "{text}");
        assert!(text.contains("type=volume,source=cache-data"), "{text}");
        // The workspace bind is read-write; the staged extra mount is ro.
        let workspace = fs::canonicalize(&project).unwrap();
        assert!(
            text.contains(&format!(
                "type=bind,source={},target=/workspaces/app",
                workspace.display()
            )),
            "{text}"
        );
        assert!(text.contains(",target=/extra,readonly"), "{text}");
        assert!(text.contains("--env EDITOR=vim"), "{text}");
        assert!(text.contains("--label team=app"), "{text}");
        // Image, then the keep-alive command, are the tail.
        assert_eq!(
            &argv[argv.len() - 3..],
            ["mcr.example.com/dev/node:20", "sleep", "infinity"]
        );
        // postCreate runs through exec with the container id as one element.
        assert_eq!(
            plan.exec_args(&plan.post_create[0]),
            [
                "exec",
                plan.container.as_str(),
                "sh",
                "-lc",
                "npm install && npm run build"
            ]
        );
        assert_eq!(plan.provider.name(), "apple");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn override_command_false_keeps_the_image_command() {
        let home = temp_home("override");
        let (_, _, discovered) = fixture(&home);
        let text = r#"{"image": "alpine", "overrideCommand": false}"#;
        let plan = plan_for(text, Provider::Apple, &home, &discovered).unwrap();
        let argv = plan.apple_run_args();
        assert_eq!(argv.last().unwrap(), "alpine");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn docker_run_argv_rewrites_binds_through_the_share_machinery() {
        let home = temp_home("docker-argv");
        let (_, project, discovered) = fixture(&home);
        fs::create_dir_all(project.join("extra")).unwrap();
        let plan = plan_for(IMAGE_FIXTURE, Provider::Docker, &home, &discovered).unwrap();
        // Only the mount argv goes through the rewrite, exactly like a
        // `run-published` launch.
        let (rewritten, mounts) = share::rewrite_args(&plan.docker_mount_args(), &home).unwrap();
        assert!(mounts.read_only, "{mounts:?}");
        let argv = plan.docker_run_args(&rewritten);
        let text = argv.join(" ");
        // Guest-side publication; the Mac loopback listener is the ledger.
        assert!(text.contains("-p 8080:8080"), "{text}");
        assert!(text.contains("-p 3000:3000"), "{text}");
        assert!(text.contains("host.docker.internal:host-gateway"), "{text}");
        assert!(text.contains("/mnt/kiln/"), "{text}");
        assert!(!text.contains("/workspaces/app:/workspaces/app"), "{text}");
        assert_eq!(plan.provider.name(), "docker");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn config_action_is_pure_and_names_the_provider() {
        let (home, project, _) = project_with_config("config-action", IMAGE_FIXTURE);
        let path = project.to_str().unwrap();
        for (rest, expected) in [
            (vec![path.to_owned()], "apple"),
            (vec![path.to_owned(), "docker".to_owned()], "docker"),
        ] {
            let reply = run("config", &rest).unwrap();
            assert_eq!(reply["items"][0]["provider"], expected);
            assert_eq!(reply["items"][0]["containerPort"], Value::Null);
            assert_eq!(reply["items"][0]["ports"][1]["hostPort"], 18080);
            assert_eq!(reply["items"][0]["postCreateCommands"], 1);
            let output = reply["output"].as_str().unwrap();
            assert!(
                output.contains(&format!("provider: {expected}")),
                "{output}"
            );
        }
        // The explicit-provider spelling honors the selected provider.
        let reply = run_for(true, "devcontainer-config", &[path.to_owned()]).unwrap();
        assert_eq!(reply["items"][0]["provider"], "docker");
        let reply = run_for(false, "config", &[path.to_owned()]).unwrap();
        assert_eq!(reply["items"][0]["provider"], "apple");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn dispatch_validates_before_any_runtime_call() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(run("bogus", &args(&["/tmp"])).is_err());
        assert!(run("up", &args(&[])).is_err());
        assert!(run("up", &args(&["/tmp", "podman"])).is_err());
        assert!(run("up", &args(&["relative/path"])).is_err());
        assert!(run("up", &args(&["/definitely/missing/proj"])).is_err());
        assert!(run("config", &args(&["/definitely/missing/proj", "docker"])).is_err());
        assert!(run_for(false, "devcontainer-up", &args(&[])).is_err());
        assert!(run_for(false, "devcontainer-up", &args(&["/tmp", "extra"])).is_err());
        assert!(run_for(true, "bogus", &args(&["/tmp"])).is_err());
    }

    #[test]
    fn forward_ledger_helpers_roll_back_without_a_vm() {
        // Registration needs QMP, so only the pure ledger rollback shape is
        // exercised here: parsing an empty plan rollout is a no-op.
        let home = temp_home("ledger");
        let root = home.join(".kiln");
        fs::create_dir_all(&root).unwrap();
        let (_, _, discovered) = fixture(&home);
        let plan = plan_for(
            r#"{"image": "alpine"}"#,
            Provider::Docker,
            &home,
            &discovered,
        )
        .unwrap();
        register_docker_ports(&plan, &root).unwrap();
        rollback_docker_ports(&plan, &root);
        record_docker_container_id(&plan, &root, "abc123\n").unwrap();
        assert!(forward::load(&root).is_empty());
        let _ = fs::remove_dir_all(&home);
    }
}
