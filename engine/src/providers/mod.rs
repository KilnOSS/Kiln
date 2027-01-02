use anyhow::{bail, ensure, Result};
use std::{borrow::Cow, path::Path, process::Command};

use crate::engine::output::checked;

pub(crate) mod apple;
pub(crate) mod apple_compose;
pub(crate) mod build;
pub(crate) mod checkpoint;
pub(crate) mod compose;
pub(crate) mod devcontainer;
pub(crate) mod forward;
pub(crate) mod k8s;
pub(crate) mod machine;
pub(crate) mod share;
pub(crate) mod socket;
pub(crate) mod vm;

/// Docker endpoint for Kiln's own API socket.
pub(crate) fn context_endpoint(home: &Path) -> String {
    format!("unix://{}", home.join("docker.sock").display())
}

/// Create the opt-in `kiln` Docker context when it is missing. The active
/// context is never changed and no config file is edited directly.
pub(crate) fn ensure_context(home: &Path) -> Result<String> {
    let endpoint = context_endpoint(home);
    let inspect = Command::new("docker")
        .args([
            "context",
            "inspect",
            "kiln",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ])
        .output();
    if let Ok(output) = inspect {
        if output.status.success() {
            let actual = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            ensure!(
                actual == endpoint,
                "A Docker context named 'kiln' already exists with endpoint {actual:?}, not {endpoint:?}. It was left unchanged."
            );
            return Ok(context_instructions("Docker context 'kiln' is ready."));
        }
    }
    let docker_host = format!("host={endpoint}");
    checked(Command::new("docker").args([
        "context",
        "create",
        "kiln",
        "--description",
        "Kiln Docker VM",
        "--docker",
        &docker_host,
    ]))?;
    Ok(context_instructions("Created Docker context 'kiln'."))
}

fn context_instructions(status: &str) -> String {
    format!(
        "{status} The active Docker context was not changed. Try:\n\
         docker --context kiln ps\n\
         docker --context kiln compose up -d\n\
         docker --context kiln buildx ls"
    )
}

/// Append `s` to `out` as one POSIX shell word. Each embedded single quote
/// closes the word, splices an escaped quote, and reopens it.
pub(crate) fn push_quoted(out: &mut String, s: &str) {
    // One reserve covers the common no-quote case exactly; embedded quotes
    // still grow amortized from there.
    out.reserve(s.len() + 2);
    out.push('\'');
    if s.contains('\'') {
        for (i, part) in s.split('\'').enumerate() {
            if i > 0 {
                out.push_str("'\"'\"'");
            }
            out.push_str(part);
        }
    } else {
        out.push_str(s);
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

/// Like [`command`] for Docker, but first ensures the 9p share is mounted in
/// the same SSH session, so a run with a bind mount pays one round trip
/// instead of two. The mount script is fixed text with no single quotes, so
/// wrapping it in `sh -c '...'` is exact.
pub(crate) fn command_mounted(args: &[&str], mounts: share::Mounts) -> Result<Command> {
    ensure!(vm::is_running(), "Start the Docker VM first");
    let mut c = vm::ssh()?;
    let prefix = vm::docker_prefix();
    let rw_shares = if mounts.read_write {
        vm::configured_rw_shares(&vm::home()?)?
    } else {
        Vec::new()
    };
    let script = share::mount_preamble(mounts, &rw_shares);
    let mut remote = String::with_capacity(
        script.len() + prefix.len() + args.iter().map(|a| a.len() + 3).sum::<usize>() + 16,
    );
    remote.push_str("sudo -n sh -c '");
    remote.push_str(&script);
    remote.push_str("' && ");
    remote.push_str(prefix);
    for arg in args {
        remote.push(' ');
        push_quoted(&mut remote, arg);
    }
    c.arg(remote);
    Ok(c)
}

/// The remote command for an interactive Docker shell, with the guest Docker
/// prefix already resolved by the caller.
///
/// This is the honest non-PTY fallback: stacking the local PTY, ssh's remote
/// TTY and `docker exec`'s container TTY is unverified, so neither hop asks
/// for a TTY (`ssh` without `-t`, `docker exec -i`). The container shell still
/// reads commands and returns output and an exit status through the same
/// frames; it just has no prompt, echo or job control of its own.
fn interactive_remote(prefix: &str, id: &str, command: Option<&str>) -> String {
    let capacity = prefix.len()
        + id.len()
        + 48
        + command.map_or(0, |command| command.len() + 3);
    let mut remote = String::with_capacity(capacity);
    remote.push_str(prefix);
    // A real TTY on both hops: the local side is already a PTY, `ssh -t`
    // allocates the remote one and `docker exec -it` allocates the container's.
    remote.push_str(" exec -it ");
    push_quoted(&mut remote, id);
    match command {
        Some(command) => {
            remote.push_str(" sh -lc ");
            push_quoted(&mut remote, command);
        }
        None => remote.push_str(" sh"),
    }
    remote
}

/// The runtime child for an interactive shell. The id and optional command are
/// validated here, before any PTY exists. Apple runs `container exec -it` on a
/// real TTY; Docker goes through the guest SSH fallback above.
pub(crate) fn interactive_command(
    docker: bool,
    id: &str,
    command: Option<&str>,
) -> Result<Command> {
    let id = crate::engine::model::target(id)?;
    if let Some(command) = command {
        ensure!(!command.trim().is_empty(), "Missing command");
        ensure!(
            !command.contains('\0'),
            "The command contains an invalid character"
        );
        ensure!(command.len() <= 8 * 1024, "The command is too long");
    }
    if docker {
        let mut c = vm::ssh_tty()?;
        c.arg(interactive_remote(vm::docker_prefix(), id, command));
        Ok(c)
    } else {
        let mut c = Command::new("/usr/local/bin/container");
        c.args(["exec", "-it", id, "sh"]);
        if let Some(command) = command {
            c.args(["-lc", command]);
        }
        Ok(c)
    }
}

/// Map runtime stderr to a stable code so the UI can choose copy without
/// parsing provider text. Pure: the result depends only on the message.
pub(crate) fn error_code(message: &str) -> &'static str {
    // Kubernetes errors carry a stable prefix that is also their code. These
    // four win over the generic word matching below; `conflict:` is checked at
    // the end so an existing Docker "conflict: ... is in use" stays in-use.
    // The prefix check needs no lowercased copy of the whole message.
    for prefix in ["not-running", "unsupported", "unauthorized", "timeout"] {
        if message
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            && message.as_bytes().get(prefix.len()) == Some(&b':')
        {
            return prefix;
        }
    }
    // An already-lowercase message (the coded k8s/machine errors) is searched
    // in place instead of allocating a copy that differs in no byte.
    let lowered: Cow<'_, str> = if message.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(message.to_ascii_lowercase())
    } else {
        Cow::Borrowed(message)
    };
    let m: &str = &lowered;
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
    if m.starts_with("conflict:") {
        return "conflict";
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

/// Build the inspect command for a specific resource type. Naming the type
/// keeps an image, volume or network id from being mistaken for a container
/// on providers whose top-level `inspect` only accepts containers.
pub(crate) fn inspect_command(
    docker: bool,
    kind: &str,
    id: &str,
) -> Result<(&'static str, Vec<String>)> {
    let (label, prefix): (&'static str, &[&str]) = match (docker, kind) {
        (true, "container") => ("container inspect", &["container", "inspect"]),
        (false, "container") => ("container inspect", &["inspect"]),
        (_, "image") => ("image inspect", &["image", "inspect"]),
        (_, "network") => ("network inspect", &["network", "inspect"]),
        (_, "volume") => ("volume inspect", &["volume", "inspect"]),
        _ => bail!("Unsupported resource type"),
    };
    let mut args = prefix
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect::<Vec<_>>();
    args.push(id.to_owned());
    Ok((label, args))
}

pub(crate) const KILL_SIGNALS: [&str; 9] = [
    "HUP", "INT", "QUIT", "KILL", "TERM", "USR1", "USR2", "STOP", "CONT",
];

/// Normalize a signal name to the bare form both runtimes accept. The `SIG`
/// prefix is optional, matching `docker kill`, while the allowlist keeps
/// arbitrary text from reaching argv.
pub(crate) fn kill_signal(value: &str) -> Result<&'static str> {
    let name = match value.get(..3) {
        Some(prefix) if prefix.eq_ignore_ascii_case("SIG") => &value[3..],
        _ => value,
    };
    match KILL_SIGNALS
        .iter()
        .find(|signal| signal.eq_ignore_ascii_case(name))
    {
        Some(signal) => Ok(signal),
        None => bail!("Signal must be one of {}", KILL_SIGNALS.join(", ")),
    }
}

pub(crate) fn kill_command(id: &str, signal: Option<&str>) -> Result<Vec<String>> {
    let mut args = Vec::with_capacity(if signal.is_some() { 4 } else { 2 });
    args.push("kill".to_owned());
    if let Some(value) = signal {
        args.push("--signal".to_owned());
        args.push(kill_signal(value)?.to_owned());
    }
    args.push(id.to_owned());
    Ok(args)
}

/// Prune unused resources of one kind. Docker needs `-f` because the engine
/// never has an interactive TTY; Apple's prune subcommands are non-interactive.
/// Images and volumes use the broad form on both providers so "unused" means
/// the same thing rather than Docker silently limiting itself to dangling
/// images or anonymous volumes.
pub(crate) fn prune_command(docker: bool, kind: &str) -> Result<(&'static str, Vec<&'static str>)> {
    match (docker, kind) {
        (false, "container") => Ok(("container prune", vec!["prune"])),
        (false, "image") => Ok(("image prune", vec!["image", "prune", "--all"])),
        (false, "network") => Ok(("network prune", vec!["network", "prune"])),
        (false, "volume") => Ok(("volume prune", vec!["volume", "prune"])),
        (true, "container") => Ok(("container prune", vec!["container", "prune", "-f"])),
        (true, "image") => Ok(("image prune", vec!["image", "prune", "-af"])),
        (true, "network") => Ok(("network prune", vec!["network", "prune", "-f"])),
        (true, "volume") => Ok(("volume prune", vec!["volume", "prune", "-af"])),
        _ => bail!("Unsupported resource type"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_endpoint_is_a_unix_socket() {
        assert_eq!(
            context_endpoint(std::path::Path::new("/Users/x/.kiln")),
            "unix:///Users/x/.kiln/docker.sock"
        );
    }

    #[test]
    fn context_instructions_cover_compose_and_buildx_without_switching_context() {
        let instructions = context_instructions("Created Docker context 'kiln'.");
        assert!(instructions.contains("active Docker context was not changed"));
        assert!(instructions.contains("docker --context kiln compose up -d"));
        assert!(instructions.contains("docker --context kiln buildx ls"));
    }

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
    fn interactive_commands() {
        let apple = interactive_command(false, "web", None).unwrap();
        assert_eq!(apple.get_program(), "/usr/local/bin/container");
        assert_eq!(
            apple
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["exec", "-it", "web", "sh"]
        );
        let apple = interactive_command(false, "web", Some("echo hi")).unwrap();
        assert_eq!(
            apple
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["exec", "-it", "web", "sh", "-lc", "echo hi"]
        );
        // The Docker fallback asks for no TTY on either hop and quotes every
        // word into the single remote command string.
        assert_eq!(
            interactive_remote("docker", "web", None),
            "docker exec -it 'web' sh"
        );
        assert_eq!(
            interactive_remote("sudo -n docker", "web", Some("echo 'hi'")),
            "sudo -n docker exec -it 'web' sh -lc 'echo '\"'\"'hi'\"'\"''"
        );
        for (id, command) in [
            ("", None),
            ("--bad", None),
            ("web", Some("  ")),
            ("web", Some("a\0b")),
        ] {
            assert!(
                interactive_command(false, id, command).is_err(),
                "{id:?} {command:?} should be rejected"
            );
        }
    }

    #[test]
    fn inspect_commands_cover_every_resource_type() {
        let inspect = |docker, kind| inspect_command(docker, kind, "item").unwrap();
        assert_eq!(
            inspect(false, "container"),
            (
                "container inspect",
                vec!["inspect".to_owned(), "item".to_owned()]
            )
        );
        assert_eq!(
            inspect(true, "container"),
            (
                "container inspect",
                vec![
                    "container".to_owned(),
                    "inspect".to_owned(),
                    "item".to_owned()
                ]
            )
        );
        for kind in ["image", "network", "volume"] {
            let (label, args) = inspect(false, kind);
            assert_eq!(label, format!("{kind} inspect"));
            assert_eq!(
                args,
                vec![kind.to_owned(), "inspect".to_owned(), "item".to_owned()]
            );
            let (label, args) = inspect(true, kind);
            assert_eq!(label, format!("{kind} inspect"));
            assert_eq!(
                args,
                vec![kind.to_owned(), "inspect".to_owned(), "item".to_owned()]
            );
        }
        for kind in ["", "container ", "--force", "pod"] {
            assert!(inspect_command(false, kind, "item").is_err());
            assert!(inspect_command(true, kind, "item").is_err());
        }
    }

    #[test]
    fn kill_signals_are_allowlisted_and_normalized() {
        assert_eq!(kill_signal("TERM").unwrap(), "TERM");
        assert_eq!(kill_signal("sigkill").unwrap(), "KILL");
        assert_eq!(kill_signal("SigUsr1").unwrap(), "USR1");
        for value in ["", "SIG", "--kill", "9", "SIGBOGUS", "TERM\n"] {
            assert!(kill_signal(value).is_err(), "accepted {value:?}");
        }
        assert_eq!(kill_command("web", None).unwrap(), vec!["kill", "web"]);
        assert_eq!(
            kill_command("web", Some("sigterm")).unwrap(),
            vec!["kill", "--signal", "TERM", "web"]
        );
        assert!(kill_command("web", Some("KILL;id")).is_err());
    }

    #[test]
    fn prune_commands_match_each_provider() {
        let expected_apple = [
            ("container", vec!["prune"]),
            ("image", vec!["image", "prune", "--all"]),
            ("network", vec!["network", "prune"]),
            ("volume", vec!["volume", "prune"]),
        ];
        let expected_docker = [
            ("container", vec!["container", "prune", "-f"]),
            ("image", vec!["image", "prune", "-af"]),
            ("network", vec!["network", "prune", "-f"]),
            ("volume", vec!["volume", "prune", "-af"]),
        ];
        for (kind, args) in expected_apple {
            assert_eq!(prune_command(false, kind).unwrap().1, args);
        }
        for (kind, args) in expected_docker {
            assert_eq!(prune_command(true, kind).unwrap().1, args);
        }
        for kind in ["", "container ", "--all", "all"] {
            assert!(prune_command(false, kind).is_err());
            assert!(prune_command(true, kind).is_err());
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
            ("not-running: Start the Docker VM first", "not-running"),
            (
                "unsupported: Kubernetes is not available with Apple Container yet.",
                "unsupported"
            ),
            ("conflict: the datastore is busy", "conflict"),
            ("timeout: node did not become Ready within 180s", "timeout"),
            ("unauthorized: kubeconfig was rejected", "unauthorized"),
            // Only a prefix followed by a colon counts.
            ("not-running without a colon", "runtime"),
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

    #[test]
    fn quoted_words_are_single_posix_shell_words() {
        fn quoted(s: &str) -> String {
            let mut out = String::new();
            push_quoted(&mut out, s);
            out
        }
        assert_eq!(quoted(""), "''");
        assert_eq!(quoted("plain"), "'plain'");
        assert_eq!(quoted("a'b"), "'a'\"'\"'b'");
        assert_eq!(quoted("a'''b"), "'a'\"'\"''\"'\"''\"'\"'b'");
        // Special characters stay literal inside single quotes.
        let tricky = "a b $HOME `id` \\ \n é";
        assert_eq!(quoted(tricky), format!("'{tricky}'"));

        // Round-trip through a real shell: one word survives intact and none
        // of the embedded syntax can execute or split it.
        for value in ["", "plain", "it's", "a b", "$HOME", "`id`", "x\ny", "é'"] {
            let word = quoted(value);
            let program = format!("set -- {word}; printf '%s\\n%s' \"$#\" \"$1\"");
            let output = Command::new("/bin/sh")
                .args(["-c", &program])
                .output()
                .unwrap();
            assert!(output.status.success(), "{value:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let (count, roundtrip) = stdout.split_once('\n').unwrap();
            assert_eq!(count, "1", "{value:?}");
            assert_eq!(roundtrip, value, "{value:?}");
        }
    }

    #[test]
    fn interactive_command_length_boundary_and_validation() {
        let longest = "a".repeat(8 * 1024);
        let ok = interactive_command(false, "web", Some(&longest)).unwrap();
        let args = ok
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(args.len(), 6);
        assert_eq!(args[5].len(), 8 * 1024);
        assert!(interactive_command(false, "web", Some(&format!("{longest}a"))).is_err());
        assert!(interactive_command(false, "web", Some("\t\n")).is_err());
        assert!(interactive_command(false, "web", Some("ok\0")).is_err());
    }

    #[test]
    fn error_codes_prioritize_prefixes_and_specific_causes() {
        for (message, code) in [
            ("NOT-RUNNING: Start the Docker VM first", "not-running"),
            ("TIMEOUT: node did not become Ready", "timeout"),
            ("Unauthorized: bad kubeconfig", "unauthorized"),
            ("unsupported: feature missing", "unsupported"),
            ("not-running:", "not-running"),
            ("not-running : no space before colon", "runtime"),
            ("conflicting: not a prefix", "runtime"),
            (
                "Job timed out while waiting for an invalid image to pull",
                "timeout",
            ),
            ("Error pulling image: connection reset", "pull-failed"),
            ("failed to resolve reference \"x\"", "pull-failed"),
            ("no such volume: data", "not-found"),
            ("unknown container: ignored", "not-found"),
            ("volume has dependent container", "in-use"),
            ("container is running; invalid state", "running"),
            ("unsupported feature without a prefix", "invalid"),
            ("mystery failure", "runtime"),
        ] {
            assert_eq!(error_code(message), code, "{message}");
        }
    }
}
