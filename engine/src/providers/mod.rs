use anyhow::{bail, Result};
use std::process::Command;

pub(crate) mod apple;
pub(crate) mod apple_compose;
pub(crate) mod build;
pub(crate) mod compose;
pub(crate) mod forward;
pub(crate) mod share;
pub(crate) mod socket;
pub(crate) mod vm;

/// Append `s` to `out` as one POSIX shell word. Each embedded single quote
/// closes the word, splices an escaped quote, and reopens it.
pub(crate) fn push_quoted(out: &mut String, s: &str) {
    out.push('\'');
    for (i, part) in s.split('\'').enumerate() {
        if i > 0 {
            out.push_str("'\"'\"'");
        }
        out.push_str(part);
    }
    out.push('\'');
}

pub(crate) fn command(docker: bool, args: &[&str]) -> Result<Command> {
    if docker {
        let mut c = vm::ssh()?;
        // Quote straight into the remote command so each argument does not
        // allocate its own String only to be joined and dropped.
        let prefix = vm::docker_prefix();
        let mut remote =
            String::with_capacity(prefix.len() + args.iter().map(|a| a.len() + 3).sum::<usize>());
        remote.push_str(prefix);
        for arg in args {
            remote.push(' ');
            push_quoted(&mut remote, arg);
        }
        c.arg(remote);
        Ok(c)
    } else {
        let mut c = Command::new("/usr/local/bin/container");
        c.args(args);
        Ok(c)
    }
}

/// Map runtime stderr to a stable code so the UI can choose copy without
/// parsing provider text. Pure: the result depends only on the message.
pub(crate) fn error_code(message: &str) -> &'static str {
    let m = message.to_ascii_lowercase();
    let any = |needles: &[&str]| needles.iter().any(|n| m.contains(n));
    if m.contains("timed out") {
        return "timeout";
    }
    // A registry failure is reported by its own code: the useful sentence is
    // at the end of a long pull log, and "not-found" would blame the wrong
    // thing when the image simply could not be fetched.
    if any(&[
        "pull access denied",
        "manifest unknown",
        "failed to resolve reference",
        "docker compose pull",
        "error pulling image",
    ]) {
        return "pull-failed";
    }
    if any(&[
        "no such container",
        "no such image",
        "no such network",
        "no such volume",
        "no such object",
        "not found",
        "does not exist",
        "unable to find",
        "unknown container",
        "no container with",
    ]) {
        return "not-found";
    }
    if any(&[
        "is in use",
        "in use by",
        "already in use",
        "being used",
        "is using",
        "active endpoints",
        "has dependent",
        "dependent container",
        "referenced by",
    ]) {
        return "in-use";
    }
    if any(&[
        "running container",
        "container is running",
        "is running",
        "stop the container before",
        "must be stopped",
    ]) {
        return "running";
    }
    if any(&[
        "expected",
        "missing",
        "must be",
        "must not",
        "enter a",
        "choose a",
        "only available",
        "invalid",
        "unknown",
        "unsupported",
        "unrecognized",
    ]) {
        return "invalid";
    }
    "runtime"
}

/// Provider-specific words for removing one resource, plus a stable label
/// used in error messages. Never forces removal: a running container fails.
pub(crate) fn remove_command<'a>(
    d: bool,
    kind: &str,
    id: &'a str,
) -> Result<(&'static str, Vec<&'a str>)> {
    let (label, mut args) = match (d, kind) {
        (false, "container") => ("container delete", vec!["delete"]),
        (false, "image") => ("image delete", vec!["image", "delete"]),
        (false, "network") => ("network delete", vec!["network", "delete"]),
        (false, "volume") => ("volume delete", vec!["volume", "delete"]),
        (true, "container") => ("container rm", vec!["container", "rm"]),
        (true, "image") => ("image rm", vec!["image", "rm"]),
        (true, "network") => ("network rm", vec!["network", "rm"]),
        (true, "volume") => ("volume rm", vec!["volume", "rm"]),
        _ => bail!("Unsupported resource type"),
    };
    args.push(id);
    Ok((label, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removal_commands() {
        assert_eq!(
            remove_command(false, "container", "web").unwrap(),
            ("container delete", vec!["delete", "web"])
        );
        assert_eq!(
            remove_command(false, "image", "nginx").unwrap(),
            ("image delete", vec!["image", "delete", "nginx"])
        );
        assert_eq!(
            remove_command(false, "network", "dev").unwrap(),
            ("network delete", vec!["network", "delete", "dev"])
        );
        assert_eq!(
            remove_command(true, "volume", "data").unwrap(),
            ("volume rm", vec!["volume", "rm", "data"])
        );
        assert_eq!(
            remove_command(true, "container", "db").unwrap(),
            ("container rm", vec!["container", "rm", "db"])
        );
        for kind in ["runtime", "", "--force"] {
            assert!(remove_command(false, kind, "x").is_err());
        }
    }

    #[test]
    fn error_codes() {
        for (message, code) in [
            (
                "Error response from daemon: No such container: web",
                "not-found",
            ),
            ("Error: no such image: nginx", "not-found"),
            (
                "You cannot remove a running container abc. Stop the container before attempting removal or force remove",
                "running",
            ),
            ("Container 'web' is running", "running"),
            (
                "conflict: unable to delete abc (must force) - image is being used by running container def",
                "in-use",
            ),
            ("remove data: volume is in use - [abc]", "in-use"),
            ("network dev has active endpoints", "in-use"),
            ("Runtime command timed out after 600 seconds", "timeout"),
            (
                "docker compose pull\nError response from daemon: pull access denied for private/app",
                "pull-failed",
            ),
            ("manifest unknown: manifest tagged by \"latest\" is not found", "pull-failed"),
            ("invalid reference format", "invalid"),
            ("something odd happened", "runtime"),
        ] {
            assert_eq!(error_code(message), code, "{message}");
        }
    }

    #[test]
    fn apple_command_arguments() {
        let cmd = command(false, &["ls", "-a"]).unwrap();
        assert_eq!(cmd.get_program(), "/usr/local/bin/container");
        assert_eq!(
            cmd.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["ls", "-a"]
        );
    }
}
