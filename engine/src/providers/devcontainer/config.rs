//! `devcontainer.json` discovery, JSONC stripping, variable substitution,
//! basic field validators, deterministic container naming, and top-level
//! config parsing.

use super::{
    fields::{
        parse_env_map, parse_features, parse_forward_ports, parse_lifecycle, parse_mounts,
        validate_run_args, FeatureSpec, MountSpec,
    },
    validate_cli_path, MAX_CONFIG_BYTES, MAX_NAME_BYTES, RESERVED_CONTAINER_PATHS,
};
use crate::engine::model::target;
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// The config file, its directory, and the workspace it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Discovered {
    pub(super) config_path: PathBuf,
    pub(super) config_dir: PathBuf,
    pub(super) workspace: PathBuf,
}

/// Resolve the input (workspace folder, `.devcontainer` folder, or the config
/// file itself) to exactly one config.
///
/// Both locations present at once is an error rather than a guess: silently
/// picking one could build the wrong image for the wrong workspace.
pub(super) fn discover_config(input: &str) -> Result<Discovered> {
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
pub(super) fn load_config_text(discovered: &Discovered) -> Result<String> {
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
pub(super) fn strip_jsonc(text: &str) -> Result<String> {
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
pub(super) fn substitute(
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
pub(super) fn validate_container_path(value: &str, label: &str) -> Result<String> {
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
pub(super) fn validate_image_ref(value: &str) -> Result<String> {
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

pub(super) fn validate_volume_name(value: &str) -> Result<String> {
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

pub(super) fn validate_env_key(key: &str, field: &str) -> Result<()> {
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
pub(super) fn validate_user(value: &str, field: &str) -> Result<String> {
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
pub(super) fn container_name_for(display_name: Option<&str>, workspace: &Path) -> String {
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
pub(super) struct BuildConfig {
    pub(super) context: Option<String>,
    pub(super) dockerfile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Config {
    pub(super) display_name: Option<String>,
    pub(super) image: Option<String>,
    pub(super) build: Option<BuildConfig>,
    pub(super) workspace_folder: String,
    pub(super) mounts: Vec<MountSpec>,
    pub(super) ports: Vec<(u16, u16)>,
    pub(super) run_args: Vec<String>,
    pub(super) container_env: Vec<(String, String)>,
    pub(super) user: Option<String>,
    pub(super) features: Vec<FeatureSpec>,
    pub(super) post_create: Vec<Vec<String>>,
    /// Append `sleep infinity` as the container command (the
    /// `overrideCommand` default). `false` keeps the image's own command.
    pub(super) append_sleep: bool,
    pub(super) warnings: Vec<String>,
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

pub(super) fn parse_config_text(text: &str, discovered: &Discovered) -> Result<Config> {
    ensure!(
        text.len() <= MAX_CONFIG_BYTES,
        "The devcontainer config is larger than {} KiB",
        MAX_CONFIG_BYTES / 1024
    );
    let stripped = strip_jsonc(text)?;
    let value: Value = serde_json::from_str(&stripped).with_context(|| {
        format!(
            "Could not parse devcontainer config {} as JSON",
            discovered.config_path.display()
        )
    })?;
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
    for field in ["customizations"] {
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
    let features = parse_features(object.get("features"), workspace, &discovered.config_dir)?;
    if features.len() > 1 {
        warnings.push(
            "multiple features are installed in feature-id order; installsAfter/installsBefore hints in feature metadata are not honored yet"
                .to_owned(),
        );
    }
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
        features,
        post_create,
        append_sleep,
        warnings,
    })
}
