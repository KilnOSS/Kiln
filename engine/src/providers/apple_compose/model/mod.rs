//! The typed Compose subset Kiln supports on Apple Container.
//!
//! `yaml` only knows about syntax. This layer gives every key a meaning,
//! rejects anything Kiln cannot honor, and validates names, ports and mount
//! strings before a planner ever builds an argv. Keys outside the supported
//! subset are errors rather than silent no-ops; a few Compose compatibility
//! keys are validated and intentionally ignored where noted below.

mod fields;
#[cfg(test)]
mod tests;

use self::fields::{depends_on, healthcheck, ports, volume_refs};
use super::yaml::Node;
use anyhow::{bail, ensure, Context, Result};
use std::collections::BTreeMap;

pub const LABEL_PROJECT: &str = "com.docker.compose.project";
pub const LABEL_SERVICE: &str = "com.docker.compose.service";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeFile {
    pub services: Vec<(String, Service)>,
    pub networks: Vec<(String, NetworkSpec)>,
    pub volumes: Vec<(String, VolumeSpec)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildConfig {
    pub context: String,
    pub dockerfile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub image: String,
    pub build: Option<BuildConfig>,
    pub container_name: Option<String>,
    pub command: Vec<String>,
    pub entrypoint: Option<String>,
    pub environment: Vec<(String, String)>,
    pub env_file: Vec<String>,
    pub ports: Vec<Port>,
    pub volumes: Vec<VolumeRef>,
    pub networks: Vec<String>,
    pub depends_on: Vec<Dependency>,
    pub healthcheck: Option<Healthcheck>,
    pub working_dir: Option<String>,
    pub user: Option<String>,
    pub labels: Vec<(String, String)>,
    pub cap_add: Vec<String>,
    pub cap_drop: Vec<String>,
    pub read_only: bool,
    pub init: bool,
    pub tmpfs: Vec<String>,
    pub dns: Vec<String>,
    pub stop_grace: Option<u32>,
    pub platform: Option<String>,
}

/// One `depends_on` edge, keeping the condition that was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub service: String,
    pub condition: Condition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Condition {
    Started,
    Healthy,
}

impl Condition {
    pub fn as_str(self) -> &'static str {
        match self {
            Condition::Started => "service_started",
            Condition::Healthy => "service_healthy",
        }
    }
}

/// A parsed healthcheck. `test` is `None` when the check is disabled by
/// `disable: true` or `test: NONE`; the service then never waits on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Healthcheck {
    pub test: Option<HealthTest>,
    pub interval: u32,
    pub timeout: u32,
    pub retries: u32,
    pub start_period: u32,
}

impl Healthcheck {
    pub fn enabled(&self) -> bool {
        self.test.is_some()
    }

    /// The worst-case wait, matching the parse-time bound.
    pub fn budget(&self) -> u64 {
        u64::from(self.start_period)
            + u64::from(self.retries) * (u64::from(self.interval) + u64::from(self.timeout))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthTest {
    /// Executed as separate argv entries, never through a shell.
    Cmd(Vec<String>),
    /// One string, run as `sh -c` inside the container.
    CmdShell(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Port {
    pub host: u16,
    pub container: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeRef {
    Bind {
        source: String,
        target: String,
        readonly: bool,
    },
    Named {
        source: String,
        target: String,
        readonly: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkSpec {
    pub external: bool,
    pub name: Option<String>,
    pub internal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeSpec {
    pub external: bool,
    pub name: Option<String>,
}

/// Expand Compose interpolation in every scalar value. Bare `$NAME` is
/// rejected, matching Compose's own rule that `$` must be followed by `{`.
pub fn interpolate(node: &mut Node, env: &BTreeMap<String, String>) -> Result<()> {
    match node {
        Node::Null => {}
        Node::Scalar(text) => *text = expand(text, env)?,
        Node::Seq(items) => {
            for item in items {
                interpolate(item, env)?;
            }
        }
        Node::Map(entries) => {
            for (_, value) in entries {
                interpolate(value, env)?;
            }
        }
    }
    Ok(())
}

fn expand(text: &str, env: &BTreeMap<String, String>) -> Result<String> {
    // Most scalars contain no interpolation at all; return them with a
    // single allocation and no char-by-char rebuild.
    if !text.contains('$') {
        return Ok(text.to_owned());
    }
    // `$`, `{` and `}` are ASCII, so byte scanning never splits a UTF-8
    // sequence and the untouched spans can be copied as slices.
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        out.push_str(&text[start..i]);
        match bytes.get(i + 1) {
            Some(b'$') => {
                out.push('$');
                i += 2;
            }
            Some(b'{') => {
                let close = text[i + 2..]
                    .find('}')
                    .map(|offset| i + 2 + offset)
                    .context("Unterminated ${...} interpolation")?;
                out.push_str(&resolve(&text[i + 2..close], env)?);
                i = close + 1;
            }
            _ => bail!(
                "Unsupported interpolation in {text:?}; write ${{NAME}} or escape a literal dollar as $$"
            ),
        }
        start = i;
    }
    out.push_str(&text[start..]);
    Ok(out)
}

fn resolve(expr: &str, env: &BTreeMap<String, String>) -> Result<String> {
    ensure!(
        !expr.contains(":?") && !expr.contains('?'),
        "The ${{NAME:?message}} interpolation form is not supported"
    );
    let (name, default) = match expr.split_once(":-") {
        Some((name, default)) => (name, Some(default)),
        None => (expr, None),
    };
    ensure!(
        !name.contains([':', '-']) && !name.is_empty(),
        "Unsupported interpolation form ${{{expr}}}"
    );
    ensure!(
        name.chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "Invalid environment variable name in ${{{expr}}}"
    );
    match (env.get(name), default) {
        (Some(value), _) if !value.is_empty() => Ok(value.clone()),
        (_, Some(default)) => expand(default, env),
        (Some(_), None) => Ok(String::new()),
        (None, None) => bail!("Environment variable {name} is not set"),
    }
}

pub fn parse(node: &Node) -> Result<ComposeFile> {
    let entries = mapping(node, "the Compose file")?;
    let mut services = None;
    let mut networks = Vec::new();
    let mut volumes = Vec::new();
    for (key, value) in entries {
        match key.as_str() {
            // The UI project name wins over `name`, and `version` is inert
            // metadata in modern Compose files.
            "name" | "version" => {
                scalar(value, key)?;
            }
            "services" => services = Some(parse_services(value)?),
            "networks" => networks = parse_networks(value)?,
            "volumes" => volumes = parse_volumes(value)?,
            "secrets" | "configs" => {
                // Accepted for Compose file compatibility on Apple Container.
                let _ = mapping(value, key)?;
            }
            other => bail!("Unsupported top-level Compose key: {other}"),
        }
    }
    let services = services.context("The Compose file has no services")?;
    ensure!(!services.is_empty(), "The Compose file has no services");
    Ok(ComposeFile {
        services,
        networks,
        volumes,
    })
}

fn parse_services(node: &Node) -> Result<Vec<(String, Service)>> {
    let mut out = Vec::new();
    for (name, value) in mapping(node, "services")? {
        validate_key(name, "service")?;
        out.push((name.clone(), parse_service(name, value)?));
    }
    Ok(out)
}

fn parse_service(name: &str, node: &Node) -> Result<Service> {
    let path = |key: &str| format!("services.{name}.{key}");
    let mut service = Service {
        image: String::new(),
        build: None,
        container_name: None,
        command: Vec::new(),
        entrypoint: None,
        environment: Vec::new(),
        env_file: Vec::new(),
        ports: Vec::new(),
        volumes: Vec::new(),
        networks: Vec::new(),
        depends_on: Vec::new(),
        healthcheck: None,
        working_dir: None,
        user: None,
        labels: Vec::new(),
        cap_add: Vec::new(),
        cap_drop: Vec::new(),
        read_only: false,
        init: false,
        tmpfs: Vec::new(),
        dns: Vec::new(),
        stop_grace: None,
        platform: None,
    };
    let mut image_seen = false;
    for (key, value) in mapping(node, &format!("services.{name}"))? {
        match key.as_str() {
            "image" => {
                service.image = scalar(value, &path("image"))?.to_owned();
                image_seen = true;
            }
            "build" => {
                service.build = Some(parse_build(value, &path("build"))?);
            }
            "container_name" => {
                service.container_name = Some(scalar(value, &path("container_name"))?.to_owned())
            }
            "command" => service.command = words(value, &path("command"))?,
            "entrypoint" => {
                service.entrypoint = Some(scalar(value, &path("entrypoint"))?.to_owned())
            }
            "environment" => service.environment = environment(value, &path("environment"))?,
            "env_file" => service.env_file = string_list(value, &path("env_file"))?,
            "ports" => service.ports = ports(value, &path("ports"))?,
            "expose" => {
                // Metadata only: Apple's runtime publishes exactly the ports
                // listed under `ports`, so `expose` is validated and dropped.
                for item in string_list(value, &path("expose"))? {
                    ensure!(
                        item.chars().all(|c| c.is_ascii_digit() || c == '/'),
                        "services.{name}.expose must list port numbers"
                    );
                }
            }
            "volumes" => service.volumes = volume_refs(value, &path("volumes"))?,
            "networks" => service.networks = string_list(value, &path("networks"))?,
            "depends_on" => service.depends_on = depends_on(value, &path("depends_on"))?,
            "healthcheck" => service.healthcheck = Some(healthcheck(value, &path("healthcheck"))?),
            "working_dir" => {
                service.working_dir = Some(scalar(value, &path("working_dir"))?.to_owned())
            }
            "user" => service.user = Some(scalar(value, &path("user"))?.to_owned()),
            "labels" => service.labels = pairs(value, &path("labels"))?,
            "restart" => {
                let policy = scalar(value, &path("restart"))?;
                ensure!(
                    policy == "no" || policy.is_empty(),
                    "services.{name}.restart: {policy} needs a supervisor; only 'no' is supported"
                );
            }
            "cap_add" => service.cap_add = capabilities(value, &path("cap_add"))?,
            "cap_drop" => service.cap_drop = capabilities(value, &path("cap_drop"))?,
            "read_only" => service.read_only = boolean(value, &path("read_only"))?,
            "init" => service.init = boolean(value, &path("init"))?,
            "tmpfs" => service.tmpfs = string_list(value, &path("tmpfs"))?,
            "dns" => service.dns = string_list(value, &path("dns"))?,
            "stop_grace_period" => {
                service.stop_grace = Some(duration(value, &path("stop_grace_period"))?)
            }
            "platform" => {
                let platform = scalar(value, &path("platform"))?;
                ensure!(
                    platform == "linux/arm64" || platform == "linux/arm64/v8",
                    "services.{name}.platform: only linux/arm64 is supported (Rosetta is never used)"
                );
                service.platform = Some(platform.to_owned());
            }
            "profiles" => {
                let _ = string_list(value, &path("profiles"))?;
            }
            "deploy" | "logging" | "secrets" | "configs" | "develop" | "watch" => {
                // Accepted for Compose file compatibility; Apple Container runs
                // a single instance per service with its own runtime defaults.
            }
            other => bail!("Unsupported service key: services.{name}.{other}"),
        }
    }
    ensure!(
        image_seen || service.build.is_some(),
        "services.{name} must specify either image or build"
    );
    if image_seen {
        ensure!(!service.image.is_empty(), "services.{name}.image is empty");
        ensure!(
            !service.image.starts_with('-'),
            "services.{name}.image must not start with '-'"
        );
    }
    Ok(service)
}

fn parse_build(node: &Node, path: &str) -> Result<BuildConfig> {
    match node {
        Node::Scalar(raw) => {
            let context = raw.trim();
            ensure!(!context.is_empty(), "{path} must not be empty");
            Ok(BuildConfig {
                context: context.to_owned(),
                dockerfile: None,
            })
        }
        Node::Map(_) => {
            let mut context: Option<String> = None;
            let mut dockerfile: Option<String> = None;
            for (key, value) in mapping(node, path)? {
                match key.as_str() {
                    "context" => {
                        context = Some(scalar(value, &format!("{path}.context"))?.to_owned())
                    }
                    "dockerfile" => {
                        dockerfile = Some(scalar(value, &format!("{path}.dockerfile"))?.to_owned())
                    }
                    other => bail!("Unsupported build key: {path}.{other}"),
                }
            }
            let context = context.unwrap_or_else(|| ".".to_owned());
            ensure!(!context.is_empty(), "{path}.context must not be empty");
            Ok(BuildConfig {
                context,
                dockerfile,
            })
        }
        _ => bail!("{path} must be a path string or a mapping"),
    }
}

fn parse_networks(node: &Node) -> Result<Vec<(String, NetworkSpec)>> {
    let mut out = Vec::new();
    for (name, value) in mapping(node, "networks")? {
        validate_key(name, "network")?;
        let mut spec = NetworkSpec {
            external: false,
            name: None,
            internal: false,
        };
        for (key, value) in mapping(value, &format!("networks.{name}"))? {
            match key.as_str() {
                "external" => spec.external = boolean(value, &format!("networks.{name}.external"))?,
                "name" => {
                    spec.name = Some(scalar(value, &format!("networks.{name}.name"))?.to_owned())
                }
                "internal" => spec.internal = boolean(value, &format!("networks.{name}.internal"))?,
                other => bail!("Unsupported network key: networks.{name}.{other}"),
            }
        }
        out.push((name.clone(), spec));
    }
    Ok(out)
}

fn parse_volumes(node: &Node) -> Result<Vec<(String, VolumeSpec)>> {
    let mut out = Vec::new();
    for (name, value) in mapping(node, "volumes")? {
        validate_key(name, "volume")?;
        let mut spec = VolumeSpec {
            external: false,
            name: None,
        };
        for (key, value) in mapping(value, &format!("volumes.{name}"))? {
            match key.as_str() {
                "external" => spec.external = boolean(value, &format!("volumes.{name}.external"))?,
                "name" => {
                    spec.name = Some(scalar(value, &format!("volumes.{name}.name"))?.to_owned())
                }
                other => bail!("Unsupported volume key: volumes.{name}.{other}"),
            }
        }
        out.push((name.clone(), spec));
    }
    Ok(out)
}

fn environment(node: &Node, path: &str) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    match node {
        Node::Null => {}
        Node::Map(entries) => {
            for (key, value) in entries {
                validate_env_name(key, path)?;
                let value = scalar(value, &format!("{path}.{key}"))
                    .with_context(|| format!("{path}.{key} has no value; write {key}=VALUE"))?;
                out.push((key.clone(), value.to_owned()));
            }
        }
        Node::Seq(items) => {
            for (index, item) in items.iter().enumerate() {
                let raw = scalar(item, &format!("{path}[{index}]"))?;
                let (key, value) = raw
                    .split_once('=')
                    .with_context(|| format!("{path}[{index}]: write KEY=VALUE"))?;
                validate_env_name(key, path)?;
                out.push((key.to_owned(), value.to_owned()));
            }
        }
        other => bail!(
            "{path} must be a mapping or sequence, found {}",
            other.kind()
        ),
    }
    Ok(out)
}

fn validate_env_name(name: &str, path: &str) -> Result<()> {
    ensure!(!name.is_empty(), "{path}: an environment name is empty");
    ensure!(
        !name.contains(['=', '\n', '\r', '\0']),
        "{path}: invalid environment name {name:?}"
    );
    Ok(())
}

fn pairs(node: &Node, path: &str) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    match node {
        Node::Null => {}
        Node::Map(entries) => {
            for (key, value) in entries {
                let value = match value {
                    Node::Null => String::new(),
                    other => scalar(other, &format!("{path}.{key}"))?.to_owned(),
                };
                out.push((key.clone(), value));
            }
        }
        Node::Seq(items) => {
            for (index, item) in items.iter().enumerate() {
                let raw = scalar(item, &format!("{path}[{index}]"))?;
                let (key, value) = raw
                    .split_once('=')
                    .with_context(|| format!("{path}[{index}]: write KEY=VALUE"))?;
                out.push((key.to_owned(), value.to_owned()));
            }
        }
        other => bail!(
            "{path} must be a mapping or sequence, found {}",
            other.kind()
        ),
    }
    for (key, value) in &out {
        ensure!(!key.is_empty(), "{path}: an empty label key");
        ensure!(
            !key.contains(['=', '\n', '\r', '\0']) && !value.contains(['\n', '\r', '\0']),
            "{path}: invalid label {key:?}"
        );
    }
    Ok(out)
}

fn capabilities(node: &Node, path: &str) -> Result<Vec<String>> {
    let list = string_list(node, path)?;
    const DENIED: &[&str] = &[
        "ALL",
        "SYS_ADMIN",
        "NET_ADMIN",
        "SYS_PTRACE",
        "SYS_MODULE",
        "DAC_OVERRIDE",
    ];
    for cap in &list {
        ensure!(
            !DENIED.iter().any(|denied| cap.eq_ignore_ascii_case(denied)),
            "{path}: capability {cap} crosses a security boundary and is not allowed"
        );
        ensure!(
            cap.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "{path}: invalid capability {cap:?}"
        );
    }
    Ok(list)
}

fn duration(node: &Node, path: &str) -> Result<u32> {
    let total = duration_seconds(node, path)?;
    ensure!(total <= 300, "{path} must be at most 300 seconds");
    Ok(total as u32)
}

pub(super) fn bounded_duration(node: &Node, path: &str, min: u64, max: u64) -> Result<u32> {
    let total = duration_seconds(node, path)?;
    ensure!(
        (min..=max).contains(&total),
        "{path} must be between {min} and {max} seconds"
    );
    Ok(total as u32)
}

/// Parse a duration into seconds without applying a limit. Callers bound it.
pub(super) fn duration_seconds(node: &Node, path: &str) -> Result<u64> {
    let raw = scalar(node, path)?;
    if raw.chars().all(|c| c.is_ascii_digit()) {
        return raw
            .parse()
            .with_context(|| format!("{path}: {raw} is not a duration"));
    }
    let mut total = 0u64;
    let mut number = String::new();
    for c in raw.chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let value: u64 = number
            .parse()
            .with_context(|| format!("{path}: {raw} is not a duration"))?;
        number.clear();
        let factor = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            other => bail!("{path}: unsupported duration unit {other:?}"),
        };
        total = total.saturating_add(value.saturating_mul(factor));
    }
    ensure!(
        number.is_empty(),
        "{path}: a duration number needs a unit (h, m or s)"
    );
    Ok(total)
}

pub(super) fn bounded_count(node: &Node, path: &str, min: u32, max: u32) -> Result<u32> {
    let raw = scalar(node, path)?;
    ensure!(
        raw.chars().all(|c| c.is_ascii_digit()),
        "{path} must be a whole number, found {raw:?}"
    );
    let value: u32 = raw
        .parse()
        .with_context(|| format!("{path} is out of range"))?;
    ensure!(
        (min..=max).contains(&value),
        "{path} must be between {min} and {max}"
    );
    Ok(value)
}

fn words(node: &Node, path: &str) -> Result<Vec<String>> {
    match node {
        Node::Null => Ok(Vec::new()),
        Node::Scalar(text) => split_command(text),
        Node::Seq(items) => {
            let mut out = Vec::new();
            for (index, item) in items.iter().enumerate() {
                out.push(scalar(item, &format!("{path}[{index}]"))?.to_owned());
            }
            Ok(out)
        }
        other => bail!(
            "{path} must be a string or sequence, found {}",
            other.kind()
        ),
    }
}

/// Split a string command into argv the way a shell would split words, but
/// without running a shell: quotes group, and nothing is expanded.
pub fn split_command(text: &str) -> Result<Vec<String>> {
    // Without quotes or escapes a command is just whitespace-separated
    // words, the same split the loop below performs for those bytes.
    if !text.contains(['\'', '"', '\\']) {
        return Ok(text.split_whitespace().map(str::to_owned).collect());
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut word));
                    in_word = false;
                }
                i += 1;
            }
            '\'' => {
                in_word = true;
                i += 1;
                loop {
                    match chars.get(i) {
                        Some('\'') => {
                            i += 1;
                            break;
                        }
                        Some(c) => {
                            word.push(*c);
                            i += 1;
                        }
                        None => bail!("Unterminated single quote in a command"),
                    }
                }
            }
            '"' => {
                in_word = true;
                i += 1;
                loop {
                    match chars.get(i) {
                        Some('"') => {
                            i += 1;
                            break;
                        }
                        Some('\\') => {
                            let escaped = chars
                                .get(i + 1)
                                .copied()
                                .context("Unterminated escape in a command")?;
                            word.push(match escaped {
                                'n' => '\n',
                                't' => '\t',
                                other => other,
                            });
                            i += 2;
                        }
                        Some(c) => {
                            word.push(*c);
                            i += 1;
                        }
                        None => bail!("Unterminated double quote in a command"),
                    }
                }
            }
            '\\' => {
                in_word = true;
                let escaped = chars
                    .get(i + 1)
                    .copied()
                    .context("Unterminated escape in a command")?;
                word.push(escaped);
                i += 2;
            }
            c => {
                in_word = true;
                word.push(c);
                i += 1;
            }
        }
    }
    if in_word {
        out.push(word);
    }
    Ok(out)
}

pub(super) fn string_list(node: &Node, path: &str) -> Result<Vec<String>> {
    match node {
        Node::Null => Ok(Vec::new()),
        Node::Scalar(text) => Ok(vec![text.clone()]),
        Node::Seq(items) => {
            let mut out = Vec::new();
            for (index, item) in items.iter().enumerate() {
                out.push(scalar(item, &format!("{path}[{index}]"))?.to_owned());
            }
            Ok(out)
        }
        other => bail!(
            "{path} must be a string or sequence, found {}",
            other.kind()
        ),
    }
}

pub(super) fn mapping<'a>(node: &'a Node, path: &str) -> Result<&'a [(String, Node)]> {
    match node {
        Node::Map(entries) => Ok(entries),
        Node::Null => Ok(&[]),
        other => bail!("{path} must be a mapping, found {}", other.kind()),
    }
}

pub(super) fn scalar<'a>(node: &'a Node, path: &str) -> Result<&'a str> {
    match node {
        Node::Scalar(text) => Ok(text),
        other => bail!("{path} must be a string, found {}", other.kind()),
    }
}

pub(super) fn boolean(node: &Node, path: &str) -> Result<bool> {
    match scalar(node, path)? {
        "true" => Ok(true),
        "false" => Ok(false),
        other => bail!("{path} must be true or false, found {other:?}"),
    }
}

/// A service, network or volume key. The grammar keeps every name safe as a
/// path component and as an argv element.
pub fn validate_key(name: &str, what: &str) -> Result<()> {
    ensure!(!name.is_empty(), "A {what} name is empty");
    ensure!(name.len() <= 63, "The {what} name {name:?} is too long");
    ensure!(
        name != "." && name != "..",
        "The {what} name {name:?} is not allowed"
    );
    let mut chars = name.chars();
    let first = chars.next().unwrap_or_default();
    ensure!(
        first.is_ascii_alphanumeric(),
        "The {what} name {name:?} must start with a letter or digit"
    );
    ensure!(
        chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')),
        "The {what} name {name:?} may only contain letters, digits, '_', '-' and '.'"
    );
    Ok(())
}
