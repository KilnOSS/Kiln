use super::{
    boolean, bounded_count, bounded_duration, duration_seconds, mapping, scalar, string_list,
    validate_key, Condition, Dependency, HealthTest, Healthcheck, Port, VolumeRef,
};
use crate::providers::apple_compose::yaml::Node;
use anyhow::{bail, ensure, Context, Result};

pub(super) fn ports(node: &Node, path: &str) -> Result<Vec<Port>> {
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
    let mut parts = spec.split(':');
    let (host, container) = match (
        parts.next().unwrap_or(""),
        parts.next(),
        parts.next(),
        parts.next(),
    ) {
        (container, None, None, None) => bail!(
            "Map a host port explicitly as HOST:CONTAINER (a lone container port {container} would pick a random host port)"
        ),
        (host, Some(container), None, None) => (host, container),
        (ip, Some(host), Some(container), None) => {
            ensure!(ip == "127.0.0.1", "Published ports must bind 127.0.0.1");
            (host, container)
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

pub(super) fn volume_refs(node: &Node, path: &str) -> Result<Vec<VolumeRef>> {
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
    let mut parts = raw.split(':');
    let (source, target, mode) = match (
        parts.next().unwrap_or(""),
        parts.next(),
        parts.next(),
        parts.next(),
    ) {
        (target, None, None, None) => (None, target, None),
        (source, Some(target), None, None) => (Some(source), target, None),
        (source, Some(target), Some(mode), None) => (Some(source), target, Some(mode)),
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

pub(super) fn depends_on(node: &Node, path: &str) -> Result<Vec<Dependency>> {
    let mut out = Vec::new();
    match node {
        Node::Null => {}
        Node::Seq(items) => {
            for (index, item) in items.iter().enumerate() {
                let name = scalar(item, &format!("{path}[{index}]"))?;
                validate_key(name, "service")?;
                out.push(Dependency {
                    service: name.to_owned(),
                    condition: Condition::Started,
                });
            }
        }
        Node::Map(entries) => {
            for (name, value) in entries {
                validate_key(name, "service")?;
                let condition = match value {
                    Node::Null => Condition::Started,
                    Node::Scalar(text) => parse_condition(text, &format!("{path}.{name}"))?,
                    Node::Map(fields) => {
                        let mut condition = None;
                        for (key, value) in fields {
                            match key.as_str() {
                                "condition" => {
                                    condition = Some(parse_condition(
                                        scalar(value, &format!("{path}.{name}.condition"))?,
                                        &format!("{path}.{name}"),
                                    )?)
                                }
                                "restart" => bail!(
                                    "{path}.{name}.restart is not supported; Kiln does not restart dependents"
                                ),
                                "required" => bail!(
                                    "{path}.{name}.required is not supported; a failed dependency always fails up"
                                ),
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
                out.push(Dependency {
                    service: name.clone(),
                    condition,
                });
            }
        }
        other => bail!(
            "{path} must be a sequence or mapping, found {}",
            other.kind()
        ),
    }
    Ok(out)
}

fn parse_condition(text: &str, path: &str) -> Result<Condition> {
    match text {
        "service_started" => Ok(Condition::Started),
        "service_healthy" => Ok(Condition::Healthy),
        other => {
            bail!("{path}: only service_started and service_healthy are supported, found {other:?}")
        }
    }
}

pub(super) fn healthcheck(node: &Node, path: &str) -> Result<Healthcheck> {
    let mut test = None;
    let mut disable = None;
    let mut interval = 30;
    let mut timeout = 30;
    let mut retries = 3;
    let mut start_period = 0;
    for (key, value) in mapping(node, path)? {
        match key.as_str() {
            "test" => test = Some(health_test(value, &format!("{path}.test"))?),
            "interval" => interval = bounded_duration(value, &format!("{path}.interval"), 1, 300)?,
            "timeout" => timeout = bounded_duration(value, &format!("{path}.timeout"), 1, 300)?,
            "retries" => retries = bounded_count(value, &format!("{path}.retries"), 1, 100)?,
            "start_period" => {
                let seconds = duration_seconds(value, &format!("{path}.start_period"))?;
                ensure!(
                    seconds <= 300,
                    "{path}.start_period must be at most 300 seconds"
                );
                start_period = seconds as u32;
            }
            "disable" => disable = Some(boolean(value, &format!("{path}.disable"))?),
            "start_interval" => bail!("{path}.start_interval is not supported"),
            other => bail!("Unsupported healthcheck key: {path}.{other}"),
        }
    }
    let disabled = disable == Some(true);
    let test = match (test, disabled) {
        (_, true) => None,
        (Some(test), false) => test,
        (None, false) => bail!("{path} needs a test or disable: true"),
    };
    let check = Healthcheck {
        test,
        interval,
        timeout,
        retries,
        start_period,
    };
    let budget = check.budget();
    ensure!(
        !check.enabled() || budget <= 600,
        "{path}: the wait budget is {budget}s; the limit is 600s (start_period + retries * (interval + timeout))"
    );
    Ok(check)
}

/// Returns `None` for `NONE`, a parsed check otherwise.
fn health_test(node: &Node, path: &str) -> Result<Option<HealthTest>> {
    let test = match node {
        Node::Scalar(text) => {
            ensure!(!text.is_empty(), "{path} must not be empty");
            HealthTest::CmdShell(text.clone())
        }
        Node::Seq(items) => {
            ensure!(!items.is_empty(), "{path} must not be empty");
            ensure!(
                items.len() <= 64,
                "{path}: the healthcheck test has too many arguments"
            );
            let head = scalar(&items[0], &format!("{path}[0]"))?;
            match head {
                "NONE" => {
                    ensure!(items.len() == 1, "{path}: NONE must be the only element");
                    return Ok(None);
                }
                "CMD" => {
                    ensure!(items.len() >= 2, "{path}: CMD needs at least one argument");
                    let mut argv = Vec::new();
                    for (index, item) in items.iter().enumerate().skip(1) {
                        argv.push(scalar(item, &format!("{path}[{index}]"))?.to_owned());
                    }
                    HealthTest::Cmd(argv)
                }
                "CMD-SHELL" => {
                    ensure!(
                        items.len() == 2,
                        "{path}: CMD-SHELL takes exactly one command string"
                    );
                    let text = scalar(&items[1], &format!("{path}[1]"))?.to_owned();
                    ensure!(!text.is_empty(), "{path} must not be empty");
                    HealthTest::CmdShell(text)
                }
                other => bail!(
                    "{path}: the first element must be CMD, CMD-SHELL or NONE, found {other:?}"
                ),
            }
        }
        other => bail!(
            "{path} must be a string or sequence, found {}",
            other.kind()
        ),
    };
    let mut total = 0usize;
    match &test {
        HealthTest::Cmd(argv) => {
            for part in argv {
                ensure!(
                    part.len() <= 4096,
                    "{path}: a healthcheck argument is too long"
                );
                total += part.len();
            }
        }
        HealthTest::CmdShell(text) => {
            ensure!(
                text.len() <= 4096,
                "{path}: a healthcheck argument is too long"
            );
            total = text.len();
        }
    }
    ensure!(total <= 16384, "{path}: the healthcheck test is too long");
    Ok(Some(test))
}
