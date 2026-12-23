//! Read-only host folder sharing into the Docker guest over virtio-9p.
//!
//! QEMU exports one fixed root (`~/.kiln/shares`) and the guest mounts it at
//! `/mnt/kiln`. A validated host path is copied under that root and Docker is
//! only ever given the guest path, so no user path reaches QEMU's fsdev string
//! and the export never spans more than the directories Kiln staged.

use super::vm;
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

/// Directory under `~/.kiln` that QEMU exports. Fixed, never user-controlled.
pub(crate) const SHARE_DIR: &str = "shares";
/// Where the guest mounts the 9p tag.
pub(crate) const GUEST_ROOT: &str = "/mnt/kiln";
/// Read-only 9p mount options. `cache=none` avoids serving stale host data and
/// `ro` keeps the guest from writing even if the fsdev flag were ever wrong.
const MOUNT_SCRIPT: &str = "set -e; install -d -m 0755 /mnt/kiln; \
if ! grep -qs \" /mnt/kiln \" /proc/mounts; then \
mount -t 9p -o trans=virtio,version=9p2000.L,ro,cache=none,msize=1048576,access=any kiln /mnt/kiln; \
fi";

pub(crate) fn shares_root(home: &Path) -> PathBuf {
    home.join(".kiln").join(SHARE_DIR)
}

/// Validate a folder before it is staged or exported.
///
/// The canonical path is the authority: it resolves symlinks first, so a link
/// to `$HOME`, an ancestor of it, or `~/.kiln` is rejected exactly like the
/// real directory. `$HOME` itself is never shareable, and neither is anything
/// that contains it.
pub(crate) fn validate_source(source: &str, home: &Path) -> Result<PathBuf> {
    ensure!(!source.is_empty(), "Choose a folder to share");
    ensure!(
        !source.contains(['\0', '\n', '\r', ',']),
        "The folder path contains an invalid character"
    );
    let path = Path::new(source);
    ensure!(
        path.is_absolute(),
        "The shared folder must be an absolute path"
    );
    let canonical =
        fs::canonicalize(path).with_context(|| format!("Could not resolve {source}"))?;
    ensure!(
        canonical.is_dir() || canonical.is_file(),
        "The shared path must be a file or directory"
    );
    ensure!(
        home != canonical,
        "Select a folder inside your home directory, not the home directory itself"
    );
    ensure!(
        !home.starts_with(&canonical),
        "That folder contains your home directory"
    );
    ensure!(
        canonical != Path::new("/Volumes"),
        "Choose a folder inside a volume, not the volume root"
    );
    ensure!(
        !canonical.starts_with(home.join(".kiln")),
        "Kiln's own state cannot be shared"
    );
    Ok(canonical)
}

/// Stable name for one canonical source. A plain FNV-1a is enough: this is a
/// cache key, not a security boundary, and it avoids a hash dependency.
pub(crate) fn share_id(canonical: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in canonical.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("Could not restrict {}", path.display()))
}

/// Copy one file with owner-only permissions. Symlinks are handled by the
/// caller, so this only ever opens a regular file.
fn copy_file(from: &Path, to: &Path) -> Result<()> {
    fs::copy(from, to).with_context(|| format!("Could not copy {}", from.display()))?;
    set_mode(to, 0o600)
}

/// Recursively stage `from` into `to`, never following a link out of `root`.
///
/// `fs::symlink_metadata` means a link is inspected as a link, not as its
/// target. Its target is canonicalized and must stay under the chosen source
/// tree; otherwise the guest could read an unrelated host file through the
/// read-only 9p export.
fn copy_tree(from: &Path, to: &Path, root: &Path) -> Result<()> {
    for entry in fs::read_dir(from).with_context(|| format!("Could not read {}", from.display()))? {
        let entry = entry?;
        let path = entry.path();
        let dest = to.join(entry.file_name());
        let metadata = fs::symlink_metadata(&path)?;
        let kind = metadata.file_type();
        if kind.is_symlink() {
            let target = fs::read_link(&path)?;
            let resolved = if target.is_absolute() {
                target.clone()
            } else {
                path.parent().unwrap_or(from).join(&target)
            };
            let resolved = fs::canonicalize(&resolved).with_context(|| {
                format!("Shared folder contains a dangling link: {}", path.display())
            })?;
            ensure!(
                resolved.starts_with(root),
                "Shared folder contains a link that escapes it: {}",
                path.display()
            );
            std::os::unix::fs::symlink(&target, &dest)
                .with_context(|| format!("Could not copy {}", path.display()))?;
        } else if kind.is_dir() {
            fs::create_dir(&dest)?;
            set_mode(&dest, 0o700)?;
            copy_tree(&path, &dest, root)?;
        } else if kind.is_file() {
            copy_file(&path, &dest)?;
        } else {
            bail!("Unsupported file type in shared folder: {}", path.display());
        }
    }
    Ok(())
}

/// Remove a previous staged copy so a re-run reflects the host tree. The 9p
/// export is read-only, so no container can have changed the copy itself.
fn clear(dest: &Path) -> Result<()> {
    match fs::symlink_metadata(dest) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(dest)?,
        Ok(_) => fs::remove_file(dest)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Stage `source` under `home/.kiln/shares/<id>` with `0700` directories and
/// `0600` files. Returns the staged path, which is the only thing Docker sees.
pub(crate) fn stage_in(source: &str, home: &Path) -> Result<PathBuf> {
    let canonical = validate_source(source, home)?;
    let root = shares_root(home);
    fs::create_dir_all(&root)?;
    set_mode(&root, 0o700)?;
    let dest = root.join(share_id(&canonical));
    clear(&dest)?;
    if canonical.is_dir() {
        fs::create_dir(&dest)?;
        set_mode(&dest, 0o700)?;
        copy_tree(&canonical, &dest, &canonical)?;
    } else {
        copy_file(&canonical, &dest)?;
    }
    Ok(dest)
}

/// Map a staged host path to its guest path. Rejects anything outside the
/// export root, so a bug upstream cannot smuggle an arbitrary host path in.
pub(crate) fn guest_path(staged: &Path, home: &Path) -> Result<String> {
    let relative = staged
        .strip_prefix(shares_root(home))
        .context("Staged folder is outside the share root")?;
    ensure!(!relative.as_os_str().is_empty(), "Invalid staged folder");
    Ok(format!("{GUEST_ROOT}/{}", relative.to_string_lossy()))
}

/// Mount the 9p tag on demand. The device is fixed at VM boot, so an older
/// running guest cannot gain it without a restart; that case must be a clear
/// message, never an automatic restart.
pub(crate) fn ensure_mounted() -> Result<()> {
    ensure!(vm::is_running(), "Start the Docker VM first");
    let mut command = vm::ssh()?;
    command.arg(format!("sudo -n sh -c '{MOUNT_SCRIPT}'"));
    crate::engine::output::checked(&mut command)
        .map(|_| ())
        .with_context(|| "Restart the Kiln Docker VM to enable shared folders")
}

/// Rewrite one `-v`/`--volume` value. Named volumes are untouched; an absolute
/// host path is staged and replaced with its guest path.
fn rewrite_volume(value: &str, home: &Path) -> Result<String> {
    let mut parts = value.splitn(3, ':');
    let source = parts.next().unwrap_or("");
    let Some(container) = parts.next() else {
        // Anonymous volume: Docker picks the host side.
        return Ok(value.to_owned());
    };
    let options = parts.next();
    if source.starts_with('/') {
        let staged = stage_in(source, home)?;
        let guest = guest_path(&staged, home)?;
        let mut rewritten = format!("{guest}:{container}");
        if let Some(options) = options {
            rewritten.push(':');
            rewritten.push_str(options);
        }
        Ok(rewritten)
    } else if source.starts_with(['.', '~']) || source.contains('/') {
        bail!("Shared folder paths must be absolute");
    } else {
        // Named volume.
        Ok(value.to_owned())
    }
}

/// Rewrite one `--mount` value. Only `type=bind` carries a host path; volume
/// and tmpfs mounts are left exactly as given.
fn rewrite_mount(value: &str, home: &Path) -> Result<String> {
    let fields: Vec<&str> = value.split(',').collect();
    let kind = fields.iter().find_map(|field| field.strip_prefix("type="));
    if kind != Some("bind") {
        return Ok(value.to_owned());
    }
    let mut rewritten = Vec::with_capacity(fields.len());
    for field in fields {
        if let Some(source) = field
            .strip_prefix("source=")
            .or_else(|| field.strip_prefix("src="))
        {
            let staged = stage_in(source, home)?;
            rewritten.push(format!("source={}", guest_path(&staged, home)?));
        } else {
            rewritten.push(field.to_owned());
        }
    }
    Ok(rewritten.join(","))
}

/// Rewrite every bind mount in a Docker argument list. Returns the new
/// arguments and whether anything was staged (so the caller only pays for a
/// 9p mount when a share is actually present).
pub(crate) fn rewrite_args(args: &[String], home: &Path) -> Result<(Vec<String>, bool)> {
    let mut out = Vec::with_capacity(args.len());
    let mut shared = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "-v" | "--volume" => {
                let value = args.get(index + 1).context("Missing volume value")?;
                let rewritten = rewrite_volume(value, home)?;
                shared |= rewritten != *value;
                out.push(arg.clone());
                out.push(rewritten);
                index += 2;
            }
            "--mount" => {
                let value = args.get(index + 1).context("Missing mount value")?;
                let rewritten = rewrite_mount(value, home)?;
                shared |= rewritten != *value;
                out.push(arg.clone());
                out.push(rewritten);
                index += 2;
            }
            other => {
                if let Some(value) = other.strip_prefix("--volume=") {
                    let rewritten = rewrite_volume(value, home)?;
                    shared |= rewritten != value;
                    out.push(format!("--volume={rewritten}"));
                } else if let Some(value) = other.strip_prefix("--mount=") {
                    let rewritten = rewrite_mount(value, home)?;
                    shared |= rewritten != value;
                    out.push(format!("--mount={rewritten}"));
                } else {
                    out.push(other.to_owned());
                }
                index += 1;
            }
        }
    }
    Ok((out, shared))
}

/// Options that take a separate value and must precede the image.
const DOCKER_VALUE_OPTIONS: &[&str] = &[
    "-v",
    "--volume",
    "--mount",
    "-e",
    "--env",
    "--cap-add",
    "--cap-drop",
    "--tmpfs",
    "--ulimit",
    "--shm-size",
    "--dns",
    "--user",
    "-u",
    "--workdir",
    "-w",
    "--add-host",
    "--label",
    "-l",
];

/// Options without a value that must precede the image.
const DOCKER_FLAGS: &[&str] = &[
    "--init",
    "--read-only",
    "--interactive",
    "-i",
    "--tty",
    "-t",
];

/// Split extra arguments into Docker options (which must come before the
/// image) and the container command (which must come after it). Anything from
/// the first unrecognized word onward is the command, so `sh -c "..."` keeps
/// its own flags.
pub(crate) fn split_docker_args(args: &[String]) -> (Vec<String>, Vec<String>) {
    let mut options = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if DOCKER_VALUE_OPTIONS.contains(&arg) {
            options.push(arg.to_owned());
            if let Some(value) = args.get(index + 1) {
                options.push(value.clone());
                index += 2;
            } else {
                index += 1;
            }
        } else if DOCKER_FLAGS.contains(&arg) {
            options.push(arg.to_owned());
            index += 1;
        } else {
            break;
        }
    }
    (options, args[index..].to_vec())
}

#[cfg(test)]
mod tests {
    #[test]
    fn docker_options_precede_the_image() {
        let args = ["-v", "/tmp/x:/data", "--read-only", "sh", "-c", "echo hi"].map(String::from);
        let (options, command) = split_docker_args(&args);
        assert_eq!(options, ["-v", "/tmp/x:/data", "--read-only"]);
        assert_eq!(command, ["sh", "-c", "echo hi"]);
        let plain = ["sleep", "30"].map(String::from);
        assert_eq!(split_docker_args(&plain), (vec![], plain.to_vec()));
        let missing = ["--mount"].map(String::from);
        assert_eq!(split_docker_args(&missing).0, ["--mount"]);
    }

    use super::*;
    use std::{
        env,
        os::unix::fs::MetadataExt,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_home(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            env::temp_dir().join(format!("kiln-share-{}-{label}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn rejects_relative_home_and_ancestors() {
        let home = temp_home("validate");
        let project = home.join("project");
        fs::create_dir_all(&project).unwrap();
        assert!(validate_source(project.to_str().unwrap(), &home).is_ok());

        for bad in ["", "relative", "./project", "~/project"] {
            assert!(validate_source(bad, &home).is_err(), "{bad:?}");
        }
        assert!(validate_source(home.to_str().unwrap(), &home).is_err());
        assert!(validate_source(home.parent().unwrap().to_str().unwrap(), &home).is_err());
        assert!(validate_source("/", &home).is_err());
        assert!(validate_source("/Volumes", &home).is_err());
        assert!(validate_source(home.join("missing").to_str().unwrap(), &home).is_err());
        // A link to the home root is the home root after canonicalization.
        let link = home.join("link-home");
        std::os::unix::fs::symlink(&home, &link).unwrap();
        assert!(validate_source(link.to_str().unwrap(), &home).is_err());

        let kiln = home.join(".kiln");
        fs::create_dir_all(kiln.join("shares")).unwrap();
        assert!(validate_source(kiln.join("shares").to_str().unwrap(), &home).is_err());
        assert!(validate_source(format!("{}\n", project.display()).as_str(), &home).is_err());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn staging_copies_privately_and_reuses_one_id() {
        let home = temp_home("stage");
        let source = home.join("project");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::write(source.join("hello.txt"), "hello\n").unwrap();
        fs::write(source.join("sub/run.sh"), "#!/bin/sh\n").unwrap();

        let staged = stage_in(source.to_str().unwrap(), &home).unwrap();
        assert_eq!(staged, stage_in(source.to_str().unwrap(), &home).unwrap());
        assert_eq!(
            staged,
            shares_root(&home).join(share_id(&fs::canonicalize(&source).unwrap()))
        );
        assert_eq!(mode(&shares_root(&home)), 0o700);
        assert_eq!(mode(&staged), 0o700);
        assert_eq!(mode(&staged.join("sub")), 0o700);
        assert_eq!(mode(&staged.join("hello.txt")), 0o600);
        assert_eq!(mode(&staged.join("sub/run.sh")), 0o600);
        assert_eq!(
            fs::read_to_string(staged.join("hello.txt")).unwrap(),
            "hello\n"
        );

        // A single file is staged as a private file too.
        let file = home.join("one.txt");
        fs::write(&file, "one").unwrap();
        let staged_file = stage_in(file.to_str().unwrap(), &home).unwrap();
        assert!(staged_file.is_file());
        assert_eq!(mode(&staged_file), 0o600);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn staging_rejects_escaping_links_but_keeps_internal_ones() {
        let home = temp_home("links");
        let source = home.join("project");
        let outside = home.join("outside");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("marker"), "secret").unwrap();
        fs::write(source.join("inside.txt"), "inside").unwrap();
        std::os::unix::fs::symlink(source.join("inside.txt"), source.join("inner")).unwrap();
        assert!(stage_in(source.to_str().unwrap(), &home).is_ok());

        std::os::unix::fs::symlink(outside.join("marker"), source.join("escape")).unwrap();
        assert!(stage_in(source.to_str().unwrap(), &home).is_err());
        // A dangling link is rejected too: its target cannot be proven safe.
        fs::remove_file(source.join("escape")).unwrap();
        std::os::unix::fs::symlink("missing", source.join("dangling")).unwrap();
        assert!(stage_in(source.to_str().unwrap(), &home).is_err());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn guest_paths_stay_under_the_export_root() {
        let home = temp_home("guest");
        let staged = shares_root(&home).join("abc");
        assert_eq!(guest_path(&staged, &home).unwrap(), "/mnt/kiln/abc");
        assert!(guest_path(Path::new("/tmp/elsewhere"), &home).is_err());
        assert!(guest_path(&shares_root(&home), &home).is_err());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn volume_and_mount_rewrites() {
        let home = temp_home("rewrite");
        let project = home.join("project");
        fs::create_dir_all(&project).unwrap();
        let source = project.to_str().unwrap();
        let id = share_id(&fs::canonicalize(&project).unwrap());
        let guest = format!("/mnt/kiln/{id}");

        assert_eq!(
            rewrite_volume(&format!("{source}:/workspace:ro"), &home).unwrap(),
            format!("{guest}:/workspace:ro")
        );
        assert_eq!(rewrite_volume("cache:/data", &home).unwrap(), "cache:/data");
        assert_eq!(rewrite_volume("/anonymous", &home).unwrap(), "/anonymous");
        for bad in ["./project:/w", "../project:/w", "~/project:/w"] {
            assert!(rewrite_volume(bad, &home).is_err(), "{bad}");
        }
        assert!(rewrite_volume("relative/path:/w", &home).is_err());

        let args: Vec<String> = [
            "-e",
            "A=B",
            "-v",
            &format!("{source}:/workspace:ro"),
            "--mount",
            "type=bind,source=$SRC,target=/data,readonly",
        ]
        .iter()
        .map(|value| value.replace("$SRC", source))
        .collect();
        let (rewritten, shared) = rewrite_args(&args, &home).unwrap();
        assert!(shared);
        assert_eq!(&rewritten[..2], ["-e", "A=B"]);
        assert_eq!(rewritten[3], format!("{guest}:/workspace:ro"));
        assert_eq!(
            rewritten[5],
            format!("type=bind,source={guest},target=/data,readonly")
        );

        let (volume_mount, shared) = rewrite_args(
            &[
                "--mount".to_owned(),
                "type=volume,source=cache,target=/data".to_owned(),
            ],
            &home,
        )
        .unwrap();
        assert!(!shared);
        assert_eq!(volume_mount[1], "type=volume,source=cache,target=/data");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn mount_options_are_read_only_and_shell_safe() {
        let script = MOUNT_SCRIPT;
        for option in [
            "trans=virtio",
            "version=9p2000.L",
            "ro",
            "cache=none",
            "msize=1048576",
            "access=any",
            "kiln /mnt/kiln",
        ] {
            assert!(script.contains(option), "{option} missing");
        }
        // It is embedded in a single-quoted remote command.
        assert!(!script.contains('\''));
    }

    #[test]
    fn ids_are_stable_and_distinct() {
        let a = Path::new("/Users/me/a");
        let b = Path::new("/Users/me/b");
        assert_eq!(share_id(a), share_id(a));
        assert_ne!(share_id(a), share_id(b));
        assert_eq!(share_id(a).len(), 16);
    }
}
