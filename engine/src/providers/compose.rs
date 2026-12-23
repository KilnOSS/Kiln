//! Compose projects staged into the Docker guest.
//!
//! Streaming only the YAML over stdin leaves every relative path in the file
//! pointing at the guest's login directory, so `./volumes/api/kong.yml` and
//! `build: .` silently become empty directories. Instead the whole project
//! directory is archived on the host, sent over the existing SSH transport and
//! extracted under `/home/ubuntu/kiln-compose/<project>`, and Compose runs with
//! `--project-directory` there so relative bind mounts and build contexts
//! resolve against real files.

use super::{push_quoted, vm};
use crate::engine::output::checked;
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

/// Guest root for staged projects. One directory per Compose project name.
pub(crate) const REMOTE_ROOT: &str = "/home/ubuntu/kiln-compose";
/// Refuse a project bigger than this before reading any of it into a tar.
pub(crate) const MAX_PROJECT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Longest accepted project name. Docker allows more, but this stays a safe
/// single path component with room to spare.
const MAX_PROJECT_NAME: usize = 63;
/// Verbs Kiln will run. Anything else could delete unrelated resources.
const VERBS: &[&str] = &["up", "stop", "ps", "config", "pull", "down"];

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

fn check_host_paths(file: &Path) -> Result<()> {
    let yaml =
        fs::read_to_string(file).with_context(|| format!("Could not read {}", file.display()))?;
    if let Some(line) = host_path_reference(&yaml) {
        bail!(
            "Unsupported host path in the Compose file: {line}. \
             Only paths inside the project directory exist in the Docker VM"
        );
    }
    Ok(())
}

/// Sum regular files under `root`, skipping `.git`, and stop as soon as the
/// limit is exceeded so a huge tree is never walked in full.
fn directory_size(root: &Path, limit: u64) -> Result<u64> {
    let mut total = 0u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries =
            fs::read_dir(&dir).with_context(|| format!("Could not read {}", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            if entry.file_name() == ".git" {
                continue;
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                // The link itself carries no payload; tar stores its target.
                continue;
            }
            if metadata.is_dir() {
                pending.push(path);
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
                if total > limit {
                    bail!(
                        "The Compose project is larger than {} GiB; \
                         remove large files before staging it",
                        limit / (1024 * 1024 * 1024)
                    );
                }
            }
        }
    }
    Ok(total)
}

/// A unique owner-only tar under `~/.kiln/tmp`.
fn temp_tar(home: &Path) -> Result<PathBuf> {
    let dir = home.join(".kiln").join("tmp");
    fs::create_dir_all(&dir)?;
    vm::restrict(&dir, 0o700)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for attempt in 0..100 {
        let path = dir.join(format!(
            "compose-{}-{nanos}-{attempt}.tar.gz",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("Could not create {}", path.display()))
            }
        }
    }
    bail!("Could not create a temporary archive")
}

/// Archive `dir` into `dest`, excluding every `.git` directory. The archive is
/// created by the caller with `0600`, and tar only truncates it in place.
fn tar_project(dir: &Path, dest: &Path) -> Result<()> {
    let mut cmd = Command::new("/usr/bin/tar");
    cmd.arg("-czf")
        .arg(dest)
        .args([
            "--no-xattrs",
            "--exclude=.git",
            "--exclude=./.git",
            "--exclude=*/.git",
            "--exclude=./*/.git",
        ])
        .arg("-C")
        .arg(dir)
        .arg(".");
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

fn compose(remote: &str, name: &str, verb: &str) -> Result<String> {
    let remote_file = format!("{remote}/{name}");
    let mut args = vec![
        "compose",
        "--project-directory",
        remote,
        "-f",
        remote_file.as_str(),
        verb,
    ];
    if verb == "up" {
        args.push("-d");
    }
    checked(&mut super::command(true, &args)?).with_context(|| "docker compose")
}

/// Stage the project and run one Compose verb in the guest.
pub(crate) fn run(file: &str, project: &str, verb: &str) -> Result<String> {
    let project = validate_project(project)?;
    let verb = validate_verb(verb)?;
    let (file, dir, name) = project_paths(Path::new(file))?;
    let home = vm::home()?;
    ensure!(
        !home.starts_with(&dir),
        "Select the Compose file inside its project directory, not your home directory"
    );
    check_host_paths(&file)?;
    ensure!(vm::is_running(), "Start the Docker VM first");
    let remote = format!("{REMOTE_ROOT}/{project}");

    if verb == "down" {
        // The YAML alone is enough for teardown; the project may be large.
        stage_file(&file, &remote, &name)?;
        let result = compose(&remote, &name, verb);
        let cleaned = clean(&remote);
        return match result {
            Ok(text) => {
                cleaned?;
                Ok(text)
            }
            Err(error) => {
                // Keep the Compose error; cleanup is best effort.
                let _ = cleaned;
                Err(error)
            }
        };
    }

    directory_size(&dir, MAX_PROJECT_BYTES)?;
    let tar = temp_tar(&home)?;
    let result = tar_project(&dir, &tar).and_then(|()| {
        stage(&tar, &remote)?;
        compose(&remote, &name, verb)
    });
    let _ = fs::remove_file(&tar);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, os::unix::fs::PermissionsExt};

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
    fn project_size_is_bounded_and_git_is_excluded() {
        let dir = temp_dir("size");
        fs::write(dir.join("small.txt"), vec![b'x'; 10]).unwrap();
        assert_eq!(directory_size(&dir, 100).unwrap(), 10);

        fs::create_dir_all(dir.join("nested")).unwrap();
        fs::write(dir.join("nested/inner.txt"), vec![b'y'; 20]).unwrap();
        assert_eq!(directory_size(&dir, 100).unwrap(), 30);

        // A .git directory never counts, even when it would exceed the limit.
        fs::create_dir_all(dir.join(".git/objects")).unwrap();
        fs::write(dir.join(".git/objects/pack"), vec![b'z'; 1000]).unwrap();
        assert_eq!(directory_size(&dir, 100).unwrap(), 30);

        // Crossing the limit fails instead of returning a partial total.
        fs::write(dir.join("big.bin"), vec![b'b'; 101]).unwrap();
        let error = directory_size(&dir, 100).unwrap_err();
        assert!(format!("{error:#}").contains("larger than"));
        let _ = fs::remove_dir_all(&dir);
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
}
