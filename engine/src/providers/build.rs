//! Docker image builds.
//!
//! The Mac context is archived into an owner-only tar under `~/.kiln/tmp` and
//! streamed as the SSH stdin of `docker build ... -`, so no context bytes ever
//! land in the guest filesystem and nothing is copied twice. The platform is
//! pinned to `linux/arm64`: Kiln never asks for amd64 and never uses Rosetta.

use super::{command, vm};
use crate::{
    context,
    engine::{
        model::target,
        output::{checked, checked_tail},
    },
};
use anyhow::{bail, ensure, Context, Result};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    process::Command,
};

/// Hard cap for one build context. The tar is checked again after writing it,
/// because headers and padding make the archive bigger than the file total.
pub(crate) const MAX_CONTEXT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Validate an image tag. `target` already rejects empty values, a leading
/// dash and whitespace; a digest is pull-only here and control characters
/// would corrupt the log line.
pub(crate) fn validate_tag(tag: &str) -> Result<&str> {
    let tag = target(tag)?;
    ensure!(tag.len() <= 255, "The image tag is too long");
    ensure!(!tag.contains('@'), "A build tag cannot be an image digest");
    ensure!(
        !tag.chars().any(char::is_control),
        "The image tag contains an invalid character"
    );
    Ok(tag)
}

/// Resolve the context directory and refuse places that are never a project:
/// the filesystem root, the home directory and Kiln's own state.
pub(crate) fn validate_context(context: &Path, home: &Path) -> Result<PathBuf> {
    let context = fs::canonicalize(context)
        .with_context(|| format!("Could not open {}", context.display()))?;
    ensure!(
        context.is_dir(),
        "Choose an existing build context directory"
    );
    ensure!(
        context != Path::new("/"),
        "Choose a project folder, not the filesystem root"
    );
    let home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    ensure!(
        context != home,
        "Choose a project folder, not your home directory"
    );
    ensure!(
        !context.starts_with(home.join(".kiln")),
        "Choose a project folder, not Kiln's own state"
    );
    Ok(context)
}

/// The Dockerfile path relative to the context root, with `/` separators. The
/// daemon resolves `-f` inside the context tar, so a file outside it would
/// silently build the wrong thing.
pub(crate) fn dockerfile_in_context(
    context: &Path,
    dockerfile: Option<&Path>,
) -> Result<Option<String>> {
    let Some(dockerfile) = dockerfile else {
        return Ok(None);
    };
    let file = fs::canonicalize(dockerfile)
        .with_context(|| format!("Could not open {}", dockerfile.display()))?;
    ensure!(file.is_file(), "Choose an existing Dockerfile");
    let Ok(relative) = file.strip_prefix(context) else {
        bail!("The Dockerfile must be inside the selected folder");
    };
    let relative = relative
        .to_str()
        .context("The Dockerfile path is not valid UTF-8")?;
    ensure!(!relative.is_empty(), "Choose an existing Dockerfile");
    Ok(Some(relative.to_owned()))
}

/// Reject a Dockerfile that asks for another platform. A variable is allowed:
/// it is resolved by the builder, which Kiln already pins to arm64.
#[cfg(test)]
pub(crate) fn check_platform(text: &str) -> Result<()> {
    for line in text.lines() {
        check_platform_line(line)?;
    }
    Ok(())
}

fn check_platform_line(line: &str) -> Result<()> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(());
    }
    let mut words = line.split_whitespace();
    if !words
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("from"))
    {
        return Ok(());
    }
    for word in words {
        let Some(value) = word.strip_prefix("--platform=") else {
            continue;
        };
        let value = value.trim_matches(|c| c == '"' || c == '\'');
        ensure!(
            value.starts_with('$')
                || matches!(
                    value,
                    "linux/arm64" | "linux/arm64/v8" | "arm64" | "arm64/v8"
                ),
            "Unsupported platform {value}: Kiln builds only linux/arm64 and never uses Rosetta"
        );
    }
    Ok(())
}

/// Stream a Dockerfile through [`check_platform_line`] line by line, so a
/// pathological multi-gigabyte Dockerfile is never loaded whole just to look
/// for `FROM`. A file that cannot be opened (including a missing default
/// Dockerfile) is left to the daemon to report, as before; scanning stops at
/// the first unreadable line.
fn check_platform_file(path: &Path) -> Result<()> {
    let Ok(file) = File::open(path) else {
        return Ok(());
    };
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            break;
        };
        check_platform_line(&line)?;
    }
    Ok(())
}

/// Archive arguments for the context. The file list is NUL-separated and
/// already filtered (`.dockerignore`, `.git`, `.kiln`), and `--no-recursion`
/// keeps every listed entry exactly once instead of repeating the contents of
/// each directory.
fn tar_args(context: &Path, dest: &Path, list: &Path) -> Vec<OsString> {
    vec![
        "--null".into(),
        "--no-recursion".into(),
        "-cf".into(),
        dest.as_os_str().to_owned(),
        "--no-xattrs".into(),
        "-C".into(),
        context.as_os_str().to_owned(),
        "-T".into(),
        list.as_os_str().to_owned(),
    ]
}

pub(crate) fn tar_command(context: &Path, dest: &Path, list: &Path) -> Command {
    let mut cmd = Command::new("/usr/bin/tar");
    cmd.args(tar_args(context, dest, list));
    cmd
}

/// Guest argv for `docker build`. There is deliberately no slot for a
/// platform, secret, output or progress option: the caller only supplies a
/// validated tag and a context-relative Dockerfile path.
pub(crate) fn build_args<'a>(tag: &'a str, dockerfile: Option<&'a str>) -> Vec<&'a str> {
    let mut args = vec!["build", "--platform", "linux/arm64", "-t", tag];
    if let Some(file) = dockerfile {
        args.extend(["-f", file]);
    }
    // The context is the tar on stdin.
    args.push("-");
    args
}

/// Removes the staged tar on every exit path, including errors and panics.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Build one image from a Mac context directory in the Docker guest.
pub(crate) fn run(tag: &str, context: &str, dockerfile: Option<&str>) -> Result<String> {
    let tag = validate_tag(tag)?;
    let home = vm::home()?;
    let context = validate_context(Path::new(context), &home)?;
    let dockerfile = dockerfile_in_context(&context, dockerfile.map(Path::new))?;
    // Only the Dockerfile that will actually be used is scanned. A missing
    // default Dockerfile is left to the daemon to report.
    let file = dockerfile.as_deref().unwrap_or("Dockerfile");
    // Streamed line by line, so a huge Dockerfile is not loaded whole.
    check_platform_file(&context.join(file))?;
    ensure!(vm::is_running(), "Start the Docker VM first");

    // Apply .dockerignore here: the daemon does not apply it to a tar on stdin.
    // The selection walk also counts the raw context size and fails at the
    // cap, so the tree is walked only once.
    let ignore = context::Ignore::load(&context)?;
    let selection = context::select_capped(
        &context,
        dockerfile.as_deref().map(Path::new),
        &ignore,
        Some(MAX_CONTEXT_BYTES),
    )?;
    let (list, mut handle) = vm::temp_file(&home, "build-list")?;
    let _list_cleanup = TempFile(list.clone());
    {
        let mut writer = BufWriter::new(&mut handle);
        for entry in &selection.entries {
            writer
                .write_all(entry.as_os_str().as_encoded_bytes())
                .with_context(|| "Could not write the build context list")?;
            writer
                .write_all(&[0])
                .with_context(|| "Could not write the build context list")?;
        }
        writer
            .flush()
            .with_context(|| "Could not write the build context list")?;
    }
    drop(handle);
    drop(selection);
    let (tar, handle) = vm::temp_file(&home, "build-context")?;
    // tar truncates the file in place, so the handle is not needed.
    drop(handle);
    let _cleanup = TempFile(tar.clone());
    checked(&mut tar_command(&context, &tar, &list))
        .with_context(|| "Could not archive the build context")?;
    let size = fs::metadata(&tar)
        .with_context(|| format!("Could not read {}", tar.display()))?
        .len();
    ensure!(
        size <= MAX_CONTEXT_BYTES,
        "The build context archive is larger than {} GiB; remove files or add ignore rules",
        MAX_CONTEXT_BYTES / (1024 * 1024 * 1024)
    );

    let args = build_args(tag, dockerfile.as_deref());
    let archive = File::open(&tar).with_context(|| format!("Could not open {}", tar.display()))?;
    let mut ssh = command(true, &args)?;
    checked_tail(ssh.stdin(archive)).with_context(|| "docker build")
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
        let dir =
            env::temp_dir().join(format!("kiln-build-{}-{label}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn tags_are_validated() {
        for good in [
            "alpine",
            "kiln-check-build-1223:1",
            "registry.example:5000/team/app:v1.2",
        ] {
            assert_eq!(validate_tag(good).unwrap(), good);
        }
        for bad in [
            "",
            "-leading",
            "has space",
            "line\nbreak",
            "nul\0byte",
            "digest@sha256:abc",
            &"x".repeat(256),
        ] {
            assert!(validate_tag(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn contexts_must_be_real_project_directories() {
        let home = temp_dir("home");
        let project = home.join("project");
        fs::create_dir_all(&project).unwrap();

        assert_eq!(
            validate_context(&project, &home).unwrap(),
            fs::canonicalize(&project).unwrap()
        );
        // A file, a missing path, the home directory, Kiln's state and the
        // filesystem root are all refused.
        let file = project.join("file.txt");
        fs::write(&file, "x").unwrap();
        fs::create_dir_all(home.join(".kiln")).unwrap();
        for bad in [
            file.clone(),
            project.join("missing"),
            home.clone(),
            home.join(".kiln"),
            PathBuf::from("/"),
        ] {
            assert!(
                validate_context(&bad, &home).is_err(),
                "{} should be rejected",
                bad.display()
            );
        }
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn dockerfile_must_be_inside_the_context() {
        let root = temp_dir("dockerfile");
        let context = root.join("context");
        fs::create_dir_all(context.join("sub")).unwrap();
        fs::write(context.join("Dockerfile"), "FROM alpine\n").unwrap();
        fs::write(context.join("sub/Dockerfile.dev"), "FROM alpine\n").unwrap();
        fs::write(root.join("outside"), "FROM alpine\n").unwrap();
        let context = fs::canonicalize(&context).unwrap();

        assert_eq!(dockerfile_in_context(&context, None).unwrap(), None);
        assert_eq!(
            dockerfile_in_context(&context, Some(&context.join("Dockerfile"))).unwrap(),
            Some("Dockerfile".to_owned())
        );
        assert_eq!(
            dockerfile_in_context(&context, Some(&context.join("sub/Dockerfile.dev"))).unwrap(),
            Some("sub/Dockerfile.dev".to_owned())
        );
        assert!(dockerfile_in_context(&context, Some(&root.join("outside"))).is_err());
        assert!(dockerfile_in_context(&context, Some(&context.join("missing"))).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tar_arguments_are_bounded_to_the_context() {
        let args = tar_args(
            Path::new("/tmp/ctx"),
            Path::new("/tmp/out.tar"),
            Path::new("/tmp/list"),
        );
        let text = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(&text[..3], ["--null", "--no-recursion", "-cf"]);
        assert!(text.contains(&"/tmp/out.tar".to_owned()));
        assert!(text.contains(&"-C".to_owned()));
        assert!(text.contains(&"/tmp/ctx".to_owned()));
        // The pre-filtered list is the input, never a recursive ".".
        assert_eq!(text[text.len() - 2..], ["-T", "/tmp/list"]);
        assert!(!text.contains(&".".to_owned()));
    }

    #[test]
    fn build_arguments_pin_arm64_and_stream_the_context() {
        assert_eq!(
            build_args("kiln-check:1", None),
            [
                "build",
                "--platform",
                "linux/arm64",
                "-t",
                "kiln-check:1",
                "-"
            ]
        );
        assert_eq!(
            build_args("app:dev", Some("sub/Dockerfile")),
            [
                "build",
                "--platform",
                "linux/arm64",
                "-t",
                "app:dev",
                "-f",
                "sub/Dockerfile",
                "-"
            ]
        );
        // No argv slot ever carries a user platform or a Rosetta flag.
        for args in [build_args("x", None), build_args("x", Some("Dockerfile"))] {
            assert!(!args.contains(&"--arch"));
            assert!(!args.contains(&"--os"));
            assert_eq!(args.iter().filter(|arg| **arg == "--platform").count(), 1);
        }
    }

    #[test]
    fn dockerfile_platform_is_enforced() {
        for ok in [
            "FROM alpine:3.22\n",
            "FROM --platform=linux/arm64 alpine\n",
            "FROM --platform=$BUILDPLATFORM golang AS build\n",
            "# FROM --platform=linux/amd64 ignored\n",
        ] {
            assert!(check_platform(ok).is_ok(), "{ok:?}");
        }
        for bad in [
            "FROM --platform=linux/amd64 alpine\n",
            "from --platform=\"linux/386\" alpine\n",
            "FROM --platform=linux/amd64 alpine AS build\n",
        ] {
            let error = check_platform(bad).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("linux/arm64"), "{message}");
            assert!(check_platform(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn dockerfile_platform_is_checked_by_streaming_the_file() {
        let dir = temp_dir("platform-file");
        // A missing default Dockerfile is left to the daemon to report.
        assert!(check_platform_file(&dir.join("Dockerfile")).is_ok());

        fs::write(
            dir.join("Dockerfile"),
            "FROM --platform=linux/arm64 alpine\n",
        )
        .unwrap();
        assert!(check_platform_file(&dir.join("Dockerfile")).is_ok());

        fs::write(
            dir.join("Dockerfile"),
            "FROM alpine\nFROM --platform=linux/amd64 x\n",
        )
        .unwrap();
        let error = check_platform_file(&dir.join("Dockerfile")).unwrap_err();
        assert!(format!("{error:#}").contains("linux/arm64"), "{error:#}");

        // Scanning stops at the first unreadable line, matching the former
        // whole-file read that simply skipped an undecodable file.
        fs::write(
            dir.join("Dockerfile"),
            b"\xff\xfe\nFROM --platform=linux/amd64 x\n",
        )
        .unwrap();
        assert!(check_platform_file(&dir.join("Dockerfile")).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_staged_tar_is_owner_only_and_removed() {
        let home = temp_dir("tmp");
        let (path, _file) = vm::temp_file(&home, "build-context").unwrap();
        assert!(path.starts_with(home.join(".kiln/tmp")));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        {
            let _cleanup = TempFile(path.clone());
        }
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&home);
    }
}
