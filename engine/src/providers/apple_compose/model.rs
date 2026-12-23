//! The typed Compose subset Kiln supports on Apple Container.
//!
//! `yaml` only knows about syntax. This layer gives every key a meaning,
//! rejects anything Kiln cannot honor, and validates names, ports and mount
//! strings before a planner ever builds an argv. Unsupported keys are errors,
//! never silent no-ops.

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
pub struct Service {
    pub image: String,
    pub container_name: Option<String>,
    pub command: Vec<String>,
    pub entrypoint: Option<String>,
    pub environment: Vec<(String, String)>,
    pub env_file: Vec<String>,
    pub ports: Vec<Port>,
    pub volumes: Vec<VolumeRef>,
    pub networks: Vec<String>,
    pub depends_on: Vec<String>,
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
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        match chars.get(i + 1) {
            Some('$') => {
                out.push('$');
                i += 2;
            }
            Some('{') => {
                let close = chars[i + 2..]
                    .iter()
                    .position(|c| *c == '}')
                    .map(|offset| i + 2 + offset)
                    .context("Unterminated ${...} interpolation")?;
                let expr: String = chars[i + 2..close].iter().collect();
                out.push_str(&resolve(&expr, env)?);
                i = close + 1;
            }
            _ => bail!(
                "Unsupported interpolation in {text:?}; write ${{NAME}} or escape a literal dollar as $$"
            ),
        }
    }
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
        container_name: None,
        command: Vec::new(),
        entrypoint: None,
        environment: Vec::new(),
        env_file: Vec::new(),
        ports: Vec::new(),
        volumes: Vec::new(),
        networks: Vec::new(),
        depends_on: Vec::new(),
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
            other => bail!("Unsupported service key: services.{name}.{other}"),
        }
    }
    ensure!(image_seen, "services.{name} has no image");
    ensure!(!service.image.is_empty(), "services.{name}.image is empty");
    ensure!(
        !service.image.starts_with('-'),
        "services.{name}.image must not start with '-'"
    );
    Ok(service)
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

fn ports(node: &Node, path: &str) -> Result<Vec<Port>> {
    let mut out = Vec::new();
    for raw in string_list(node, path)? {
        out.push(parse_port(&raw).with_context(|| format!("{path}: {raw}"))?);
    }
    Ok(out)
}

pub fn parse_port(raw: &str) -> Result<Port> {
    let (spec, proto) = match raw.rsplit_once('/') {
        Some((spec, proto)) => (spec, Some(proto)),
        None => (raw, None),
    };
    if let Some(proto) = proto {
        ensure!(proto == "tcp", "Only TCP ports are supported");
    }
    let parts: Vec<&str> = spec.split(':').collect();
    let (host, container) = match parts.as_slice() {
        [container] => bail!(
            "Map a host port explicitly as HOST:CONTAINER (a lone container port {container} would pick a random host port)"
        ),
        [host, container] => (*host, *container),
        [ip, host, container] => {
            ensure!(*ip == "127.0.0.1", "Published ports must bind 127.0.0.1");
            (*host, *container)
        }
        _ => bail!("Unsupported port syntax"),
    };
    let parse = |value: &str, side: &str| -> Result<u16> {
        ensure!(
            !value.contains('-'),
            "Port ranges are not supported ({side})"
        );
        let port: u16 = value
            .parse()
            .with_context(|| format!("Invalid {side} port {value:?}"))?;
        ensure!(port > 0, "Ports must be between 1 and 65535");
        Ok(port)
    };
    Ok(Port {
        host: parse(host, "host")?,
        container: parse(container, "container")?,
    })
}

fn volume_refs(node: &Node, path: &str) -> Result<Vec<VolumeRef>> {
    match node {
        Node::Null => Ok(Vec::new()),
        Node::Seq(items) => {
            let mut out = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let raw = scalar(item, &format!("{path}[{index}]"))?;
                out.push(parse_volume(raw).with_context(|| format!("{path}[{index}]"))?);
            }
            Ok(out)
        }
        other => bail!("{path} must be a sequence, found {}", other.kind()),
    }
}

pub fn parse_volume(raw: &str) -> Result<VolumeRef> {
    ensure!(!raw.contains('\n') && !raw.contains('\r'), "Invalid mount");
    let parts: Vec<&str> = raw.split(':').collect();
    let (source, target, mode) = match parts.as_slice() {
        [target] => (None, *target, None),
        [source, target] => (Some(*source), *target, None),
        [source, target, mode] => (Some(*source), *target, Some(*mode)),
        _ => bail!("Unsupported mount syntax"),
    };
    ensure!(
        target.starts_with('/') && !target.contains(',') && target.len() > 1,
        "The container mount target must be an absolute path without commas"
    );
    let mut readonly = false;
    if let Some(mode) = mode {
        for option in mode.split(',') {
            match option {
                "" => {}
                "ro" => readonly = true,
                "rw" => readonly = false,
                other => bail!("Unsupported mount option {other:?}; use ro or rw"),
            }
        }
    }
    let Some(source) = source else {
        bail!("Anonymous volumes are not supported; name the volume or use a path");
    };
    ensure!(
        !source.is_empty() && !source.contains(',') && !source.contains('\n'),
        "Anonymous volumes are not supported; name the volume or use a path"
    );
    let bind = source.starts_with('/')
        || source.starts_with('.')
        || source.starts_with('~')
        || source.contains('/');
    if bind {
        ensure!(
            !source.starts_with('~'),
            "Bind mounts must be absolute or relative to the Compose file, not ~"
        );
        // Kiln's share policy is read-only unless the file explicitly opts in.
        if mode.is_none() {
            readonly = true;
        }
        Ok(VolumeRef::Bind {
            source: source.to_owned(),
            target: target.to_owned(),
            readonly,
        })
    } else {
        validate_key(source, "volume")?;
        Ok(VolumeRef::Named {
            source: source.to_owned(),
            target: target.to_owned(),
            readonly,
        })
    }
}

fn depends_on(node: &Node, path: &str) -> Result<Vec<String>> {
    match node {
        Node::Null => Ok(Vec::new()),
        Node::Seq(items) => {
            let mut out = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let name = scalar(item, &format!("{path}[{index}]"))?;
                validate_key(name, "service")?;
                out.push(name.to_owned());
            }
            Ok(out)
        }
        Node::Map(entries) => {
            let mut out = Vec::new();
            for (name, value) in entries {
                validate_key(name, "service")?;
                let condition = match value {
                    Node::Null => "service_started".to_owned(),
                    Node::Scalar(text) => text.clone(),
                    Node::Map(fields) => {
                        let mut condition = None;
                        for (key, value) in fields {
                            match key.as_str() {
                                "condition" => {
                                    condition = Some(
                                        scalar(value, &format!("{path}.{name}.condition"))?
                                            .to_owned(),
                                    )
                                }
                                other => bail!("{path}.{name}.{other} is not supported"),
                            }
                        }
                        condition.with_context(|| format!("{path}.{name} needs a condition"))?
                    }
                    other => bail!(
                        "{path}.{name} must be a condition string or mapping, found {}",
                        other.kind()
                    ),
                };
                ensure!(
                    condition == "service_started" || condition.is_empty(),
                    "{path}.{name}: only service_started is supported (there is no health gate)"
                );
                out.push(name.clone());
            }
            Ok(out)
        }
        other => bail!(
            "{path} must be a sequence or mapping, found {}",
            other.kind()
        ),
    }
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
            !DENIED.contains(&cap.to_ascii_uppercase().as_str()),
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
    let raw = scalar(node, path)?;
    if raw.chars().all(|c| c.is_ascii_digit()) {
        let seconds: u32 = raw.parse().with_context(|| format!("{path}: {raw}"))?;
        ensure!(seconds <= 300, "{path} must be at most 300 seconds");
        return Ok(seconds);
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
    ensure!(total <= 300, "{path} must be at most 300 seconds");
    Ok(total as u32)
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

fn string_list(node: &Node, path: &str) -> Result<Vec<String>> {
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

fn mapping<'a>(node: &'a Node, path: &str) -> Result<&'a [(String, Node)]> {
    match node {
        Node::Map(entries) => Ok(entries),
        Node::Null => Ok(&[]),
        other => bail!("{path} must be a mapping, found {}", other.kind()),
    }
}

fn scalar<'a>(node: &'a Node, path: &str) -> Result<&'a str> {
    match node {
        Node::Scalar(text) => Ok(text),
        other => bail!("{path} must be a string, found {}", other.kind()),
    }
}

fn boolean(node: &Node, path: &str) -> Result<bool> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::apple_compose::yaml;

    fn parse_text(text: &str) -> Result<ComposeFile> {
        let mut node = yaml::parse(text)?;
        interpolate(&mut node, &BTreeMap::new())?;
        parse(&node)
    }

    fn service<'a>(file: &'a ComposeFile, name: &str) -> &'a Service {
        file.services
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, service)| service)
            .unwrap()
    }

    #[test]
    fn parses_a_full_service() {
        let file = parse_text(
            "\
services:
  web:
    image: nginx:1.25
    container_name: my-web
    command: [\"sh\", \"-c\", \"echo hi\"]
    entrypoint: /entry.sh
    environment:
      MODE: production
      EMPTY: ''
    ports:
      - 8080:80
      - 127.0.0.1:8443:443
    volumes:
      - ./site:/site:ro
      - data:/data
    networks: [front]
    depends_on: [db]
    working_dir: /app
    user: '1000:1000'
    labels:
      - com.example.role=web
    read_only: true
    init: true
    tmpfs: [/tmp]
    dns: [1.1.1.1]
    stop_grace_period: 10s
    platform: linux/arm64
  db:
    image: postgres
networks:
  front:
    internal: true
volumes:
  data:
",
        )
        .unwrap();
        let web = service(&file, "web");
        assert_eq!(web.image, "nginx:1.25");
        assert_eq!(web.container_name.as_deref(), Some("my-web"));
        assert_eq!(web.command, ["sh", "-c", "echo hi"]);
        assert_eq!(web.entrypoint.as_deref(), Some("/entry.sh"));
        assert_eq!(
            web.environment,
            [
                ("MODE".to_owned(), "production".to_owned()),
                ("EMPTY".to_owned(), String::new())
            ]
        );
        assert_eq!(
            web.ports[0],
            Port {
                host: 8080,
                container: 80
            }
        );
        assert_eq!(
            web.ports[1],
            Port {
                host: 8443,
                container: 443
            }
        );
        assert!(matches!(
            web.volumes[0],
            VolumeRef::Bind { readonly: true, .. }
        ));
        assert!(matches!(web.volumes[1], VolumeRef::Named { .. }));
        assert_eq!(web.networks, ["front"]);
        assert_eq!(web.depends_on, ["db"]);
        assert_eq!(web.stop_grace, Some(10));
        assert!(web.read_only && web.init);
        assert!(file.networks[0].1.internal);
        assert_eq!(file.volumes[0].0, "data");
    }

    #[test]
    fn rejects_unsupported_and_dangerous_keys() {
        for (text, needle) in [
            (
                "services:\n  web:\n    image: alpine\n    privileged: true\n",
                "privileged",
            ),
            ("services:\n  web:\n    build: .\n", "build"),
            (
                "services:\n  web:\n    image: alpine\n    network_mode: host\n",
                "network_mode",
            ),
            (
                "services:\n  web:\n    image: alpine\n    restart: always\n",
                "supervisor",
            ),
            (
                "services:\n  web:\n    image: alpine\n    platform: linux/amd64\n",
                "arm64",
            ),
            (
                "services:\n  web:\n    image: alpine\n    cap_add: [SYS_ADMIN]\n",
                "security boundary",
            ),
            (
                "services:\n  web:\n    image: alpine\nextra: 1\n",
                "Unsupported top-level",
            ),
            (
                "services:\n  web:\n    image: alpine\n    mystery: 1\n",
                "Unsupported service key",
            ),
        ] {
            let error = parse_text(text).unwrap_err();
            assert!(
                format!("{error:#}").contains(needle),
                "{text:?} => {error:#}"
            );
        }
    }

    #[test]
    fn rejects_missing_or_ambiguous_values() {
        for (text, needle) in [
            ("services:\n  web:\n    container_name: x\n", "no image"),
            ("services: {}\n", "no services"),
            ("services:\n  web:\n    image: alpine\n    environment:\n      KEY:\n", "has no value"),
            ("services:\n  web:\n    image: alpine\n    ports: [80]\n", "HOST:CONTAINER"),
            ("services:\n  web:\n    image: alpine\n    ports: [\"0.0.0.0:80:80\"]\n", "127.0.0.1"),
            ("services:\n  web:\n    image: alpine\n    ports: [\"80:80/udp\"]\n", "TCP"),
            ("services:\n  web:\n    image: alpine\n    volumes: [\":/data\"]\n", "Anonymous"),
            ("services:\n  web:\n    image: alpine\n    depends_on:\n      db:\n        condition: service_healthy\n", "service_started"),
        ] {
            let error = parse_text(text).unwrap_err();
            assert!(
                format!("{error:#}").contains(needle),
                "{text:?} => {error:#}"
            );
        }
    }

    #[test]
    fn interpolation_is_explicit() {
        let mut env = BTreeMap::new();
        env.insert("TAG".to_owned(), "1.25".to_owned());
        env.insert("EMPTY".to_owned(), String::new());
        let mut node = yaml::parse(
            "image: nginx:${TAG}\ndefault: ${MISSING:-latest}\nempty: ${EMPTY:-fallback}\nmoney: $$5\n",
        )
        .unwrap();
        interpolate(&mut node, &env).unwrap();
        let Node::Map(entries) = node else { panic!() };
        assert_eq!(entries[0].1, Node::Scalar("nginx:1.25".into()));
        assert_eq!(entries[1].1, Node::Scalar("latest".into()));
        assert_eq!(entries[2].1, Node::Scalar("fallback".into()));
        assert_eq!(entries[3].1, Node::Scalar("$5".into()));

        for (text, needle) in [
            ("a: ${UNSET}\n", "not set"),
            ("a: $UNSET\n", "Unsupported interpolation"),
            ("a: ${X:?boom}\n", "not supported"),
            ("a: ${X-default}\n", "Unsupported interpolation"),
        ] {
            let mut node = yaml::parse(text).unwrap();
            let error = interpolate(&mut node, &env).unwrap_err();
            assert!(format!("{error:#}").contains(needle), "{text} => {error:#}");
        }
    }

    #[test]
    fn command_strings_split_without_a_shell() {
        assert_eq!(
            split_command("sh -c 'echo $HOME' \"a b\" c\\ d").unwrap(),
            ["sh", "-c", "echo $HOME", "a b", "c d"]
        );
        assert!(split_command("'unterminated").is_err());
        assert!(split_command("\"unterminated").is_err());
        assert!(split_command("trailing\\").is_err());
    }

    #[test]
    fn names_keep_paths_and_argv_safe() {
        for good in ["web", "db-1", "my_service", "a.b"] {
            assert!(validate_key(good, "service").is_ok(), "{good}");
        }
        for bad in ["", ".", "..", "-web", "a/b", "a b", "a:b", &"x".repeat(64)] {
            assert!(validate_key(bad, "service").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn duration_units() {
        let parse = |text: &str| duration(&Node::Scalar(text.into()), "t");
        assert_eq!(parse("30").unwrap(), 30);
        assert_eq!(parse("1m30s").unwrap(), 90);
        assert_eq!(parse("2m").unwrap(), 120);
        for bad in ["301", "6m", "10x", "1m30", ""] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
