//! Compose projects staged into the Docker guest.
//!
//! Streaming only the YAML over stdin leaves every relative path in the file
//! pointing at the guest's login directory, so `./volumes/api/kong.yml` and
//! `build: .` silently become empty directories. Instead the whole project
//! directory is archived on the host, sent over the existing SSH transport and
//! extracted under `/home/ubuntu/kiln-compose/<project>`, and Compose runs with
//! `--project-directory` there so relative bind mounts and build contexts
//! resolve against real files.

use super::{forward, push_quoted, share, vm};
use crate::{
    context,
    engine::output::{checked, checked_tail},
};
use anyhow::{bail, ensure, Context, Result};
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap},
    ffi::OsString,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::Command,
};

/// Guest root for staged projects. One directory per Compose project name.
pub(crate) const REMOTE_ROOT: &str = "/home/ubuntu/kiln-compose";
/// Refuse a project bigger than this before reading any of it into a tar.
pub(crate) const MAX_PROJECT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Longest accepted project name. Docker allows more, but this stays a safe
/// single path component with room to spare.
const MAX_PROJECT_NAME: usize = 63;
/// Verbs Kiln will run. Anything else could delete unrelated resources.
const VERBS: &[&str] = &[
    "up", "stop", "ps", "config", "pull", "down", "logs", "build", "top", "images", "port",
];
/// Lines `logs` returns, so a chatty service cannot fill the reply.
const LOG_TAIL: u16 = 200;
/// The only `up` flags Kiln forwards. `-d`/`--detach` is accepted but `up` is
/// always detached, so it is never repeated.
const UP_FLAGS: &[&str] = &[
    "-d",
    "--detach",
    "--build",
    "--force-recreate",
    "--remove-orphans",
];
/// The only `down` flags Kiln forwards. `-v` is normalized to `--volumes`.
const DOWN_FLAGS: &[&str] = &["-v", "--volumes", "--remove-orphans"];

/// A Compose project name is also a guest directory name, so only the shape
/// Compose itself accepts (and no path separators or leading dash) is allowed.
pub(crate) fn validate_project(name: &str) -> Result<&str> {
    ensure!(!name.is_empty(), "Enter a Compose project name");
    ensure!(
        name.len() <= MAX_PROJECT_NAME,
        "The Compose project name is too long"
    );
    let mut chars = name.chars();
    let first = chars.next().unwrap_or_default();
    ensure!(
        first.is_ascii_lowercase() || first.is_ascii_digit(),
        "A Compose project name must start with a lowercase letter or digit"
    );
    ensure!(
        chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'),
        "A Compose project name may only contain lowercase letters, digits, '-' and '_'"
    );
    Ok(name)
}

fn validate_verb(verb: &str) -> Result<&str> {
    ensure!(VERBS.contains(&verb), "Unsupported Compose action");
    Ok(verb)
}

fn flag_allowlist(verb: &str) -> &'static [&'static str] {
    match verb {
        "up" => UP_FLAGS,
        "down" => DOWN_FLAGS,
        _ => &[],
    }
}

/// A service name reaches the Compose argv as one word, so only the shape
/// Compose itself accepts is allowed and a leading dash can never be read as a
/// flag.
fn validate_service(name: &str) -> Result<&str> {
    ensure!(!name.is_empty(), "Enter a Compose service name");
    let mut chars = name.chars();
    let first = chars.next().unwrap_or_default();
    ensure!(
        first.is_ascii_alphanumeric() || first == '_',
        "A Compose service name must start with a letter, digit or '_'"
    );
    ensure!(
        chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')),
        "A Compose service name may only contain letters, digits, '-', '_' and '.'"
    );
    Ok(name)
}

/// Validate the arguments after a verb and normalize them into exactly the
/// argv appended to it. Only a verb's allowlisted flags, and for `logs`/`build`
/// one service name, are accepted; everything else is a clear error instead of
/// being silently dropped.
fn verb_args(verb: &str, args: &[String]) -> Result<Vec<String>> {
    let allowed = flag_allowlist(verb);
    let mut out = Vec::new();
    let mut service: Option<&str> = None;
    let mut positionals: Vec<String> = Vec::new();
    for arg in args {
        if arg.starts_with('-') {
            ensure!(
                allowed.contains(&arg.as_str()),
                "Unsupported option for compose {verb}: {arg}"
            );
            match (verb, arg.as_str()) {
                // `up` is always detached; accept the flag without repeating it.
                ("up", "-d" | "--detach") => {}
                ("down", "-v") => out.push("--volumes".to_owned()),
                (_, flag) => out.push(flag.to_owned()),
            }
        } else if matches!(verb, "logs" | "build") {
            ensure!(
                service.is_none(),
                "Expected at most one service for compose {verb}"
            );
            service = Some(validate_service(arg)?);
        } else if verb == "port" {
            ensure!(positionals.len() < 2, "Expected a service and a port");
            positionals.push(arg.clone());
        } else {
            bail!("Unsupported argument for compose {verb}: {arg}");
        }
    }
    if verb == "logs" {
        out.push("--tail".to_owned());
        out.push(LOG_TAIL.to_string());
    }
    if verb == "port" {
        ensure!(
            positionals.len() == 2,
            "compose port needs a service and a port"
        );
        out.push(validate_service(&positionals[0])?.to_owned());
        let port: u16 = positionals[1]
            .parse()
            .context("The port must be a number")?;
        ensure!(port > 0, "The port must be between 1 and 65535");
        out.push(port.to_string());
    }
    if let Some(service) = service {
        out.push(service.to_owned());
    }
    Ok(out)
}

/// Resolve the Compose file, its project directory and its file name. The
/// canonical file is the authority: the directory that is staged is exactly
/// the one the file lives in, with symlinks resolved.
fn project_paths(file: &Path) -> Result<(PathBuf, PathBuf, String)> {
    let file =
        fs::canonicalize(file).with_context(|| format!("Could not open {}", file.display()))?;
    ensure!(file.is_file(), "Select a Compose file");
    let dir = file
        .parent()
        .context("Select a Compose file")?
        .to_path_buf();
    let name = file
        .file_name()
        .and_then(|name| name.to_str())
        .context("The Compose file name is not valid UTF-8")?
        .to_owned();
    Ok((file, dir, name))
}

/// The first line that names a path only the Mac has. Compose would create an
/// empty directory for it in the guest, so the caller refuses instead.
fn host_path_reference(yaml: &str) -> Option<String> {
    const PREFIXES: [&str; 2] = ["/Users/", "/Volumes/"];
    yaml.lines().find_map(|line| {
        PREFIXES
            .iter()
            .any(|prefix| line.contains(prefix))
            .then(|| {
                let trimmed = line.trim();
                trimmed.chars().take(160).collect()
            })
    })
}

fn check_host_paths(yaml: &str) -> Result<()> {
    if let Some(line) = host_path_reference(yaml) {
        bail!(
            "Unsupported host path in the Compose file: {line}. \
             Only bind mount sources can be staged from the Mac"
        );
    }
    Ok(())
}

/// Strip one matching pair of surrounding quotes, returning the inner text and
/// the quote character so a rewrite can preserve it.
fn unquote(value: &str) -> (&str, Option<char>) {
    let value = value.trim();
    for quote in ['"', '\''] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            return (&value[1..value.len() - 1], Some(quote));
        }
    }
    (value, None)
}

/// Drop a trailing `# comment` from an unquoted scalar.
fn without_comment(value: &str) -> &str {
    match value.find(" #") {
        Some(index) => value[..index].trim_end(),
        None => value,
    }
}

/// Stage one absolute host path and return the guest path Docker sees.
/// `staged` caches by source string: a project that mounts one host tree at
/// several targets copies and hashes it once, not once per mount.
fn stage_source(source: &str, home: &Path, staged: &mut HashMap<String, String>) -> Result<String> {
    if let Some(guest) = staged.get(source) {
        return Ok(guest.clone());
    }
    let staged_path = share::stage_in(source, home)?;
    let guest = share::guest_path(&staged_path, home)?;
    staged.insert(source.to_owned(), guest.clone());
    Ok(guest)
}

/// Rewrite one short- or long-syntax mount entry (the text after `- `).
fn rewrite_item(
    rest: &str,
    home: &Path,
    shared: &mut bool,
    staged: &mut HashMap<String, String>,
) -> Result<Option<String>> {
    let (inner, quote) = unquote(rest);
    let quote = quote.map(String::from).unwrap_or_default();
    // Short syntax: `source:target[:options]`.
    if inner.starts_with('/') {
        if let Some((source, tail)) = inner.split_once(':') {
            let guest = stage_source(source, home, staged)?;
            *shared = true;
            return Ok(Some(format!("{quote}{guest}:{tail}{quote}")));
        }
        return Ok(None);
    }
    // Long syntax on the dash line: `- source: /host/path`.
    if let Some((key, value)) = inner.split_once(':') {
        if matches!(key.trim(), "source" | "src") {
            let (value, quote) = unquote(value);
            let value = if quote.is_some() {
                value
            } else {
                without_comment(value)
            };
            if value.starts_with('/') {
                let guest = stage_source(value, home, staged)?;
                *shared = true;
                let quote = quote.map(String::from).unwrap_or_default();
                return Ok(Some(format!("{}: {quote}{guest}{quote}", key.trim())));
            }
        }
    }
    Ok(None)
}

/// Rewrite absolute host bind mount sources in a Compose file to their staged
/// guest paths. Only lines inside a `volumes:` block are touched, so an
/// `env_file` or `build.context` host path is still refused afterwards by
/// [`check_host_paths`]. The input string is never modified: the caller sends
/// the result to the guest copy only.
fn rewrite_mounts(yaml: &str, home: &Path) -> Result<(String, bool)> {
    let mut out = String::with_capacity(yaml.len());
    let mut shared = false;
    let mut volumes: Option<usize> = None;
    let mut staged: HashMap<String, String> = HashMap::new();
    // Streamed with a peekable split instead of collecting every line: the
    // peek only answers "is there another line", for the separator.
    let mut lines = yaml.split('\n').peekable();
    while let Some(line) = lines.next() {
        out.push_str(&rewrite_line(
            line,
            home,
            &mut volumes,
            &mut shared,
            &mut staged,
        )?);
        if lines.peek().is_some() {
            out.push('\n');
        }
    }
    Ok((out, shared))
}

fn rewrite_line<'a>(
    line: &'a str,
    home: &Path,
    volumes: &mut Option<usize>,
    shared: &mut bool,
    staged: &mut HashMap<String, String>,
) -> Result<Cow<'a, str>> {
    let (text, ending) = match line.strip_suffix('\r') {
        Some(text) => (text, "\r"),
        None => (line, ""),
    };
    let trimmed = text.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(Cow::Borrowed(line));
    }
    let indent = text.len() - trimmed.len();
    let item = trimmed.starts_with("- ");
    // Leaving the block: a key at the same or a shallower indent. A sequence
    // item may legally sit at the same indent as its `volumes:` key, so it
    // keeps the block open.
    if volumes.is_some_and(|level| indent < level || (indent == level && !item)) {
        *volumes = None;
    }
    let entry = trimmed.trim_end();
    if entry == "volumes:" || entry.starts_with("volumes: #") {
        *volumes = Some(indent);
        return Ok(Cow::Borrowed(line));
    }
    if !volumes.is_some_and(|level| indent > level || (indent == level && item)) {
        return Ok(Cow::Borrowed(line));
    }
    let prefix = &text[..indent];
    if let Some(rest) = trimmed.strip_prefix("- ") {
        if let Some(rewritten) = rewrite_item(rest, home, shared, staged)? {
            return Ok(Cow::Owned(format!("{prefix}- {rewritten}{ending}")));
        }
        return Ok(Cow::Borrowed(line));
    }
    // Long syntax on its own line: `source: /host/path`.
    if let Some((key, value)) = trimmed.split_once(':') {
        if matches!(key.trim(), "source" | "src") {
            let (value, quote) = unquote(value);
            let value = if quote.is_some() {
                value
            } else {
                without_comment(value)
            };
            if value.starts_with('/') {
                let guest = stage_source(value, home, staged)?;
                *shared = true;
                let quote = quote.map(String::from).unwrap_or_default();
                return Ok(Cow::Owned(format!(
                    "{prefix}{}: {quote}{guest}{quote}{ending}",
                    key.trim()
                )));
            }
        }
    }
    Ok(Cow::Borrowed(line))
}

/// Removes a staged file on every exit path, including errors and panics.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// A unique owner-only tar under `~/.kiln/tmp`.
fn temp_tar(home: &Path) -> Result<PathBuf> {
    Ok(vm::temp_file(home, "compose")?.0)
}

/// Write the selected entries as a NUL-separated list for `tar -T`, streamed
/// through the caller's writer instead of building one whole `Vec<u8>` (and
/// its copy through reallocations) for a large project.
fn write_selection<W: Write>(out: &mut W, entries: &[PathBuf]) -> Result<()> {
    for entry in entries {
        out.write_all(entry.as_os_str().as_encoded_bytes())
            .context("Could not write the Compose project list")?;
        out.write_all(&[0])
            .context("Could not write the Compose project list")?;
    }
    Ok(())
}

/// Archive arguments for the project. The file list is the selection made by
/// [`context::select_project`], already without `.git`, and `--no-recursion`
/// keeps every listed entry exactly once: tar neither walks the tree a
/// second time nor pattern-matches `--exclude` against every path.
fn tar_args(dir: &Path, dest: &Path, list: &Path) -> Vec<OsString> {
    vec![
        "--null".into(),
        "--no-recursion".into(),
        "-czf".into(),
        dest.as_os_str().to_owned(),
        "--no-xattrs".into(),
        "-C".into(),
        dir.as_os_str().to_owned(),
        "-T".into(),
        list.as_os_str().to_owned(),
    ]
}

/// Archive `dir` into `dest` from the pre-selected `list`. The archive is
/// created by the caller with `0600`, and tar only truncates it in place.
fn tar_project(dir: &Path, dest: &Path, list: &Path) -> Result<()> {
    let mut cmd = Command::new("/usr/bin/tar");
    cmd.args(tar_args(dir, dest, list));
    checked(&mut cmd).with_context(|| "Could not archive the Compose project")?;
    Ok(())
}

/// Send the archive over SSH and extract it over the guest project directory.
///
/// The directory is never removed here: a running container's bind mount keeps
/// the inode it was created with, and unlinking the tree under it would leave
/// the container looking at empty directories. Extracting in place updates the
/// files the mounts already see. The tree is removed by [`clean`] on `down`,
/// once the containers are gone.
fn stage(tar: &Path, remote: &str) -> Result<()> {
    let mut script = String::from("mkdir -p ");
    push_quoted(&mut script, remote);
    script.push_str(" && tar -xzf - -C ");
    push_quoted(&mut script, remote);
    let mut ssh = vm::ssh()?;
    ssh.arg(script);
    let archive = File::open(tar).with_context(|| format!("Could not open {}", tar.display()))?;
    checked(ssh.stdin(archive)).with_context(|| "Could not stage the Compose project")?;
    Ok(())
}

/// Copy just the Compose file into the guest directory. `down` only needs the
/// YAML, so a large project is never re-uploaded to tear it down.
fn stage_file(file: &Path, remote: &str, name: &str) -> Result<()> {
    let remote_file = format!("{remote}/{name}");
    let mut script = String::from("mkdir -p ");
    push_quoted(&mut script, remote);
    script.push_str(" && cat > ");
    push_quoted(&mut script, &remote_file);
    let mut ssh = vm::ssh()?;
    ssh.arg(script);
    let yaml = File::open(file).with_context(|| format!("Could not open {}", file.display()))?;
    checked(ssh.stdin(yaml)).with_context(|| "Could not stage the Compose file")?;
    Ok(())
}

/// Remove the guest project directory. Only a validated project name reaches
/// this path, and it is always quoted again at the shell boundary.
fn clean(remote: &str) -> Result<()> {
    let mut script = String::from("rm -rf ");
    push_quoted(&mut script, remote);
    let mut ssh = vm::ssh()?;
    ssh.arg(script);
    checked(&mut ssh).with_context(|| "Could not clean the Compose project")?;
    Ok(())
}

fn compose(remote: &str, name: &str, verb: &str, extra: &[String]) -> Result<String> {
    let remote_file = format!("{remote}/{name}");
    let mut args = vec![
        "compose".to_owned(),
        "--project-directory".to_owned(),
        remote.to_owned(),
        "-f".to_owned(),
        remote_file,
        verb.to_owned(),
    ];
    if verb == "up" {
        args.push("-d".to_owned());
    }
    args.extend(extra.iter().cloned());
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    checked(&mut super::command(true, &argv)?).with_context(|| "docker compose")
}

/// The guest ports Compose published as TCP. `--format json` is an array on
/// current Compose and one object per line on older versions, so both shapes
/// are accepted, and `Ports` is a fallback when `Publishers` is absent.
fn parse_published(raw: &str) -> Vec<u16> {
    let mut ports = BTreeSet::new();
    let values: Vec<serde_json::Value> = match serde_json::from_str(raw) {
        Ok(serde_json::Value::Array(items)) => items,
        Ok(value) => vec![value],
        Err(_) => raw
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect(),
    };
    for value in values {
        if let Some(publishers) = value.get("Publishers").and_then(|v| v.as_array()) {
            for publisher in publishers {
                let protocol = publisher
                    .get("Protocol")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tcp");
                let Some(port) = publisher.get("PublishedPort").and_then(|v| v.as_u64()) else {
                    continue;
                };
                if protocol.eq_ignore_ascii_case("tcp") {
                    if let Ok(port) = u16::try_from(port) {
                        if port > 0 {
                            ports.insert(port);
                        }
                    }
                }
            }
        }
        // Older Compose only prints a human string such as
        // "0.0.0.0:18080->80/tcp, :::18080->80/tcp".
        if let Some(text) = value.get("Ports").and_then(|v| v.as_str()) {
            for part in text.split(',') {
                let Some((left, right)) = part.split_once("->") else {
                    continue;
                };
                if !right.trim().ends_with("/tcp") {
                    continue;
                }
                let Some((_, port)) = left.trim().rsplit_once(':') else {
                    continue;
                };
                if let Ok(port) = port.parse::<u16>() {
                    if port > 0 {
                        ports.insert(port);
                    }
                }
            }
        }
    }
    ports.into_iter().collect()
}

/// Ask the guest which TCP ports the project publishes right now.
fn published_ports(remote: &str, name: &str) -> Result<Vec<u16>> {
    let remote_file = format!("{remote}/{name}");
    let args = [
        "compose",
        "--project-directory",
        remote,
        "-f",
        remote_file.as_str(),
        "ps",
        "--format",
        "json",
    ];
    let raw = checked(&mut super::command(true, &args)?).with_context(|| "docker compose ps")?;
    Ok(parse_published(&raw))
}

/// Register the project's published ports with the forward ledger and return a
/// short summary for the reply.
fn forward_ports(project: &str, remote: &str, name: &str) -> Result<String> {
    let published = published_ports(remote, name)?;
    if published.is_empty() {
        return Ok(String::new());
    }
    let home = vm::root()?;
    let entries = forward::sync_project(&home, project, &published)?;
    Ok(entries
        .iter()
        .map(|entry| {
            format!(
                "forwarded 127.0.0.1:{} -> guest:{}\n",
                entry.host_port, entry.guest_port
            )
        })
        .collect())
}

/// Write rewritten YAML over the guest copy of the Compose file. The user's
/// file is never touched: the text is spooled through a private temp file.
fn stage_text(text: &str, remote: &str, name: &str, home: &Path) -> Result<()> {
    let (path, mut file) = vm::temp_file(home, "compose-yaml")?;
    let written = (|| -> std::io::Result<()> {
        file.write_all(text.as_bytes())?;
        file.flush()
    })();
    drop(file);
    let result = match written {
        Ok(()) => stage_file(&path, remote, name),
        Err(error) => Err(error).with_context(|| format!("Could not write {}", path.display())),
    };
    let _ = fs::remove_file(&path);
    result
}

/// Pull the images an `up` needs before Compose starts anything, so a registry
/// failure is reported as itself instead of buried in a half-started project.
/// Missing-only means local and freshly built images are not re-fetched, and
/// buildable services are skipped. An old Compose without these flags must not
/// block `up`: the flag error is recognized and the preflight is skipped.
fn pull(remote: &str, name: &str) -> Result<()> {
    let remote_file = format!("{remote}/{name}");
    let args = [
        "compose",
        "--project-directory",
        remote,
        "-f",
        remote_file.as_str(),
        "pull",
        "--ignore-buildable",
        "--policy",
        "missing",
    ];
    match checked_tail(&mut super::command(true, &args)?).with_context(|| "docker compose pull") {
        Ok(_) => Ok(()),
        Err(error) if unsupported_flag(&format!("{error:#}")) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Compose rejected one of the preflight flags, not the pull itself.
fn unsupported_flag(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("unknown flag") || message.contains("unknown shorthand flag")
}

/// Stage the project and run one Compose verb in the guest.
pub(crate) fn run(file: &str, project: &str, verb: &str, args: &[String]) -> Result<String> {
    let project = validate_project(project)?;
    let verb = validate_verb(verb)?;
    let extra = verb_args(verb, args)?;
    let (file, dir, name) = project_paths(Path::new(file))?;
    let home = vm::home()?;
    ensure!(
        !home.starts_with(&dir),
        "Select the Compose file inside its project directory, not your home directory"
    );
    ensure!(vm::is_running(), "Start the Docker VM first");
    let remote = format!("{REMOTE_ROOT}/{project}");

    if verb == "down" {
        // The YAML alone is enough for teardown; the project may be large.
        // Host paths are irrelevant here, so they are not validated.
        stage_file(&file, &remote, &name)?;
        let result = compose(&remote, &name, verb, &extra);
        let cleaned = clean(&remote);
        return match result {
            Ok(text) => {
                cleaned?;
                // Only this project's rows and listeners are removed.
                forward::forget(project)?;
                Ok(text)
            }
            Err(error) => {
                // Keep the Compose error; cleanup is best effort.
                let _ = cleaned;
                Err(error)
            }
        };
    }

    if matches!(
        verb,
        "ps" | "logs" | "stop" | "top" | "images" | "port" | "pull"
    ) {
        // Control and read-only verbs only need the Compose YAML, not a full
        // project walk, tar, and SSH upload.
        stage_file(&file, &remote, &name)?;
        let text = compose(&remote, &name, verb, &extra)?;
        if verb == "stop" {
            forward::forget(project)?;
        }
        return Ok(text);
    }

    // Only `up` creates the mounts, so only it stages host paths. Every other
    // verb gets the project exactly as written.
    let rewritten = if verb == "up" {
        let original = fs::read_to_string(&file)
            .with_context(|| format!("Could not read {}", file.display()))?;
        let (yaml, shared) = rewrite_mounts(&original, &home)?;
        check_host_paths(&yaml)?;
        if shared {
            share::ensure_mounted(share::Mounts {
                read_only: true,
                read_write: false,
            })?;
        }
        (yaml != original).then_some(yaml)
    } else {
        None
    };

    // One walk both enforces the size cap and collects the entries the tar
    // will carry, so neither the walk nor tar's own recursion runs twice.
    let selection = context::select_project(&dir, MAX_PROJECT_BYTES)?;
    let tar = temp_tar(&home)?;
    let _tar_cleanup = TempFile(tar.clone());
    let (list, mut handle) = vm::temp_file(&home, "compose-list")?;
    let _list_cleanup = TempFile(list.clone());
    {
        let mut writer = BufWriter::new(&mut handle);
        write_selection(&mut writer, &selection.entries)?;
        writer
            .flush()
            .context("Could not write the Compose project list")?;
    }
    drop(handle);
    drop(selection);
    let result = tar_project(&dir, &tar, &list).and_then(|()| {
        stage(&tar, &remote)?;
        if let Some(yaml) = &rewritten {
            stage_text(yaml, &remote, &name, &home)?;
        }
        if verb == "up" {
            pull(&remote, &name)?;
        }
        compose(&remote, &name, verb, &extra)
    });
    let text = result?;
    match verb {
        // After a successful up, make the project's published ports reachable
        // from the Mac and report what was forwarded.
        "up" => {
            let summary = forward_ports(project, &remote, &name)?;
            Ok(format!("{text}{summary}"))
        }
        // A stopped project's containers no longer listen, so its forwards go.
        "stop" => {
            forward::forget(project)?;
            Ok(text)
        }
        _ => Ok(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        env,
        os::unix::fs::PermissionsExt,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "kiln-compose-{}-{label}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn project_names_are_safe_path_components() {
        for good in ["a", "9", "kiln-check-compose-1223", "my_project", "a-b_c9"] {
            assert_eq!(validate_project(good).unwrap(), good);
        }
        for bad in [
            "",
            "-leading",
            "Upper",
            "with space",
            "a/b",
            "../escape",
            "a.b",
            "a\nb",
            &"x".repeat(MAX_PROJECT_NAME + 1),
        ] {
            assert!(validate_project(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn verbs_are_allowlisted() {
        for verb in ["up", "stop", "ps", "config", "pull", "down"] {
            assert_eq!(validate_verb(verb).unwrap(), verb);
        }
        for verb in ["", "rm", "down -v", "exec", "run"] {
            assert!(validate_verb(verb).is_err(), "{verb:?}");
        }
    }

    #[test]
    fn compose_paths_resolve_against_the_file_directory() {
        let dir = temp_dir("paths");
        let file = dir.join("compose.yaml");
        fs::write(&file, "services: {}\n").unwrap();
        let (canonical, project, name) = project_paths(&file).unwrap();
        assert_eq!(canonical, fs::canonicalize(&file).unwrap());
        assert_eq!(project, dir);
        assert_eq!(name, "compose.yaml");

        // A relative path is resolved from the current directory, exactly like
        // the old File::open, and a missing file or a directory is refused.
        assert!(project_paths(&dir.join("missing.yaml")).is_err());
        assert!(project_paths(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_tar_arguments_use_the_selected_list() {
        let args = tar_args(
            Path::new("/tmp/proj"),
            Path::new("/tmp/out.tar.gz"),
            Path::new("/tmp/list"),
        );
        let text = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(&text[..3], ["--null", "--no-recursion", "-czf"]);
        assert!(text.contains(&"/tmp/out.tar.gz".to_owned()));
        // The pre-selected list is the input: no recursive ".", and no
        // per-path --exclude matching left for tar to do.
        assert_eq!(text[text.len() - 2..], ["-T", "/tmp/list"]);
        assert!(!text.contains(&".".to_owned()));
        assert!(!text.iter().any(|arg| arg.starts_with("--exclude")));
    }

    #[test]
    fn project_tar_contains_exactly_the_selected_entries() {
        let dir = temp_dir("tar");
        let home = temp_dir("tar-home");
        fs::write(dir.join("small.txt"), vec![b'x'; 10]).unwrap();
        fs::create_dir_all(dir.join("nested")).unwrap();
        fs::write(dir.join("nested/inner.txt"), vec![b'y'; 20]).unwrap();
        fs::create_dir_all(dir.join(".git/objects")).unwrap();
        fs::write(dir.join(".git/objects/pack"), vec![b'z'; 1000]).unwrap();
        fs::create_dir_all(dir.join(".kiln")).unwrap();
        fs::write(dir.join(".kiln/data"), vec![b'k'; 20]).unwrap();
        std::os::unix::fs::symlink("small.txt", dir.join("link")).unwrap();

        // The cap counts the same raw total as the former size walk (50:
        // `.git` never counts, an explicit `.kiln` entry still does), and
        // crossing it fails before anything is archived.
        assert!(crate::context::select_project(&dir, 50).is_ok());
        let error = crate::context::select_project(&dir, 49).unwrap_err();
        assert!(
            format!("{error:#}").contains("Compose project is larger than"),
            "{error:#}"
        );

        let selection = crate::context::select_project(&dir, MAX_PROJECT_BYTES).unwrap();
        let (list, mut handle) = vm::temp_file(&home, "compose-list").unwrap();
        write_selection(&mut handle, &selection.entries).unwrap();
        drop(handle);
        let _list_cleanup = TempFile(list.clone());
        let tar = temp_tar(&home).unwrap();
        let _tar_cleanup = TempFile(tar.clone());
        tar_project(&dir, &tar, &list).unwrap();

        let listing = Command::new("/usr/bin/tar")
            .args(["-tzf", tar.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(listing.status.success());
        let text = String::from_utf8(listing.stdout).unwrap();
        let entries: Vec<&str> = text
            .lines()
            .map(|line| line.trim_end_matches('/'))
            .collect();
        for expected in [
            "small.txt",
            "nested",
            "nested/inner.txt",
            ".kiln/data",
            "link",
        ] {
            assert!(
                entries.contains(&expected),
                "{expected} missing from {text}"
            );
        }
        // Exactly the selected entries, once each: no `.git` payload, and
        // `--no-recursion` means directory contents are not repeated.
        assert!(!text.contains(".git"), "{text}");
        assert_eq!(entries.iter().filter(|e| **e == "small.txt").count(), 1);
        assert_eq!(
            entries.iter().filter(|e| **e == "nested/inner.txt").count(),
            1
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn host_only_paths_are_reported() {
        assert_eq!(
            host_path_reference("services:\n  web:\n    volumes:\n      - /Users/me/site:/site\n"),
            Some("- /Users/me/site:/site".to_owned())
        );
        assert_eq!(
            host_path_reference("volumes:\n  - /Volumes/Data/db:/db"),
            Some("- /Volumes/Data/db:/db".to_owned())
        );
        assert_eq!(
            host_path_reference("services:\n  web:\n    volumes:\n      - ./site:/site\n"),
            None
        );
    }

    #[test]
    fn temporary_archives_are_owner_only() {
        let home = temp_dir("tmp");
        let tar = temp_tar(&home).unwrap();
        assert!(tar.starts_with(home.join(".kiln/tmp")));
        assert_eq!(
            fs::metadata(&tar).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Each call gets a distinct file.
        assert_ne!(temp_tar(&home).unwrap(), tar);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn absolute_bind_mounts_are_staged_and_rewritten() {
        let home = temp_dir("rewrite-home");
        let project = home.join("project");
        fs::create_dir_all(project.join("site")).unwrap();
        fs::write(project.join("site/index.html"), "hi").unwrap();
        let source = project.join("site");
        let source = source.to_str().unwrap();
        let yaml = format!(
            "services:\n  web:\n    image: nginx\n    volumes:\n      \
             - {source}:/site:ro\n      - type: bind\n        source: {source}\n        \
             target: /more\n      - ./local:/local\n  db:\n    image: postgres\n"
        );
        let (rewritten, shared) = rewrite_mounts(&yaml, &home).unwrap();
        assert!(shared);
        assert!(!rewritten.contains(source), "{rewritten}");
        assert_eq!(rewritten.matches("/mnt/kiln/").count(), 2);
        // Relative mounts, other keys and services outside the block stay put.
        assert!(rewritten.contains("- ./local:/local"));
        assert!(rewritten.contains("- type: bind"));
        assert!(rewritten.contains("  db:\n    image: postgres"));

        // A quoted source keeps its quote style.
        let quoted = format!("services:\n  web:\n    volumes:\n      - \"{source}:/q\"\n");
        let (quoted_out, _) = rewrite_mounts(&quoted, &home).unwrap();
        assert!(!quoted_out.contains(source), "{quoted_out}");
        assert!(quoted_out.contains("\"/mnt/kiln/"));

        // Compose also accepts a sequence at the same indent as its key.
        let flush =
            format!("services:\n  web:\n    volumes:\n    - {source}:/f\n    image: nginx\n");
        let (flush_out, _) = rewrite_mounts(&flush, &home).unwrap();
        assert!(!flush_out.contains(source), "{flush_out}");
        assert!(flush_out.contains("    - /mnt/kiln/"));

        // Rewriting returns a new string; the user's file is never written.
        let file = home.join("compose.yaml");
        fs::write(&file, &yaml).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        let _ = rewrite_mounts(&text, &home).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), yaml);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn mount_rewrites_use_the_share_rules() {
        let home = temp_dir("rewrite-reject");
        let project = home.join("project");
        let outside = home.join("outside");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret"), "secret").unwrap();
        fs::create_dir_all(home.join(".kiln")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), project.join("escape")).unwrap();

        let rejected = [
            // The home directory and its ancestors.
            home.to_str().unwrap().to_owned(),
            home.parent().unwrap().to_str().unwrap().to_owned(),
            // Kiln's own state.
            home.join(".kiln").to_str().unwrap().to_owned(),
            // A tree containing a link that escapes it.
            project.to_str().unwrap().to_owned(),
            // Nothing to copy.
            home.join("missing").to_str().unwrap().to_owned(),
        ];
        for source in rejected {
            let yaml = format!("services:\n  web:\n    volumes:\n      - {source}:/data\n");
            assert!(rewrite_mounts(&yaml, &home).is_err(), "{source}");
        }
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_missing_preflight_flag_is_recognized() {
        assert!(unsupported_flag(
            "docker compose pull\nunknown flag: --ignore-buildable"
        ));
        assert!(unsupported_flag("unknown shorthand flag: 'p' in -p"));
        // A real registry error must never be mistaken for a flag problem.
        assert!(!unsupported_flag("manifest unknown"));
        assert!(!unsupported_flag("pull access denied for app"));
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn verb_flags_are_allowlisted_and_normalized() {
        assert_eq!(
            verb_args(
                "up",
                &args(&["-d", "--build", "--force-recreate", "--remove-orphans"])
            )
            .unwrap(),
            ["--build", "--force-recreate", "--remove-orphans"]
        );
        // Detached is the only mode, so the flag is accepted without repeating.
        assert!(verb_args("up", &args(&["--detach"])).unwrap().is_empty());
        assert_eq!(verb_args("down", &args(&["-v"])).unwrap(), ["--volumes"]);
        assert_eq!(
            verb_args("down", &args(&["--volumes", "--remove-orphans"])).unwrap(),
            ["--volumes", "--remove-orphans"]
        );
        // Logs always get a bounded tail; build takes one optional service.
        assert_eq!(verb_args("logs", &args(&[])).unwrap(), ["--tail", "200"]);
        assert_eq!(
            verb_args("logs", &args(&["web"])).unwrap(),
            ["--tail", "200", "web"]
        );
        assert_eq!(verb_args("build", &args(&["web"])).unwrap(), ["web"]);

        // Everything outside the allowlist fails instead of being dropped.
        for (verb, bad) in [
            ("up", "--remove-volumes"),
            ("down", "--build"),
            ("ps", "-a"),
            ("stop", "web"),
            ("logs", "-f"),
            ("logs", "--tail"),
            ("build", "--no-cache"),
        ] {
            let error = verb_args(verb, &args(&[bad])).unwrap_err();
            assert!(
                format!("{error:#}").contains("Unsupported"),
                "{verb} {bad}: {error:#}"
            );
        }
        // At most one service, and only a safe name.
        assert!(verb_args("logs", &args(&["web", "db"])).is_err());
        assert!(verb_args("logs", &args(&["../escape"])).is_err());
        assert!(verb_args("build", &args(&["-x"])).is_err());

        // Read-only inspection verbs take no arguments...
        assert!(verb_args("top", &args(&[])).unwrap().is_empty());
        assert!(verb_args("images", &args(&[])).unwrap().is_empty());
        // ...except port, which needs a safe service and a real port.
        assert_eq!(
            verb_args("port", &args(&["web", "8080"])).unwrap(),
            ["web", "8080"]
        );
        assert!(verb_args("port", &args(&["web"])).is_err());
        assert!(verb_args("port", &args(&["web", "0"])).is_err());
        assert!(verb_args("port", &args(&["web", "notaport"])).is_err());
        assert!(verb_args("port", &args(&["../escape", "80"])).is_err());
    }

    #[test]
    fn published_ports_are_discovered_from_compose_ps() {
        // Current Compose prints a JSON array of services with Publishers.
        let array = r#"[
            {"Service":"web","Publishers":[
                {"URL":"0.0.0.0","TargetPort":80,"PublishedPort":18080,"Protocol":"tcp"},
                {"URL":"::","TargetPort":80,"PublishedPort":18080,"Protocol":"tcp"},
                {"URL":"0.0.0.0","TargetPort":53,"PublishedPort":15353,"Protocol":"udp"},
                {"URL":"","TargetPort":9000,"PublishedPort":0,"Protocol":"tcp"}
            ]},
            {"Service":"db","Publishers":null}
        ]"#;
        assert_eq!(parse_published(array), [18080]);

        // Older Compose prints one object per line and only a Ports string.
        let lines = concat!(
            r#"{"Service":"web","Ports":"0.0.0.0:18081->80/tcp, :::18081->80/tcp"}"#,
            "\n",
            r#"{"Service":"db","Ports":"0.0.0.0:15432->5432/tcp"}"#,
            "\n",
        );
        assert_eq!(parse_published(lines), [15432, 18081]);

        // Empty, malformed and non-TCP rows never become forwards.
        assert!(parse_published("").is_empty());
        assert!(parse_published("not json").is_empty());
        assert!(
            parse_published(r#"[{"Publishers":[{"PublishedPort":18082,"Protocol":"udp"}]}]"#)
                .is_empty()
        );
    }
}
