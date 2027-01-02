//! Read-only host folder sharing into the Docker guest over virtio-9p.
//!
//! QEMU exports one fixed root (`~/.kiln/shares`) and the guest mounts it at
//! `/mnt/kiln`. A validated host path is copied under that root and Docker is
//! only ever given the guest path, so no user path reaches QEMU's fsdev string
//! and the export never spans more than the directories Kiln staged.

use super::vm;
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::HashMap,
    fs::{self},
    path::{Path, PathBuf},
};

/// Directory under `~/.kiln` that QEMU exports. Fixed, never user-controlled.
pub(crate) const SHARE_DIR: &str = "shares";
/// Where the guest mounts the 9p tag.
pub(crate) const GUEST_ROOT: &str = "/mnt/kiln";
/// Read-only 9p mount options.
///
/// Every staged path is content-addressed and immutable: a path is published
/// only after its complete content is on disk, it is never rewritten, and any
/// change in the source produces a different path. A cached path therefore
/// always names the same bytes, so aggressive caching cannot serve stale data.
/// `cache=fscache` lets the guest keep that data across reads; it measured far
/// faster than `cache=mmap` on repeated 100 MiB reads. `ro` keeps the guest from
/// writing even if the fsdev flag were ever wrong.
pub(crate) const MOUNT_SCRIPT: &str = "set -e; if ! grep -qs \" /mnt/kiln \" /proc/mounts; then \
install -d -m 0755 /mnt/kiln; \
mount -t 9p -o trans=virtio,version=9p2000.L,ro,cache=fscache,msize=1048576,access=any kiln /mnt/kiln; \
fi";

/// Where the guest mounts the read-write export.
pub(crate) const RW_GUEST_ROOT: &str = "/mnt/kiln-rw";
/// Read-write 9p mount. `cache=none` is required: a cached writable export can
/// serve stale data between guest and host, unlike the immutable read-only one.
pub(crate) const RW_MOUNT_SCRIPT: &str = "set -e; if ! grep -qs \" /mnt/kiln-rw \" /proc/mounts; then \
install -d -m 0755 /mnt/kiln-rw; \
mount -t 9p -o trans=virtio,version=9p2000.L,rw,cache=none,msize=1048576,access=any kiln-rw /mnt/kiln-rw; \
fi";

/// Which 9p tags one Docker invocation needs mounted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Mounts {
    pub read_only: bool,
    pub read_write: bool,
}

impl Mounts {
    pub(crate) fn any(self) -> bool {
        self.read_only || self.read_write
    }
}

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

mod stage;
pub(crate) use stage::{clean, stage_in};

/// Map a staged host path to its guest path. Rejects anything outside the
/// export root, so a bug upstream cannot smuggle an arbitrary host path in.
pub(crate) fn guest_path(staged: &Path, home: &Path) -> Result<String> {
    let relative = staged
        .strip_prefix(shares_root(home))
        .context("Staged folder is outside the share root")?;
    ensure!(!relative.as_os_str().is_empty(), "Invalid staged folder");
    Ok(format!("{GUEST_ROOT}/{}", relative.to_string_lossy()))
}

fn rw_mount_script(share: &vm::LiveShare) -> String {
    if share.tag == "kiln-rw" {
        return RW_MOUNT_SCRIPT.to_owned();
    }
    format!(
        "set -e; if ! grep -qs \" {} \" /proc/mounts; then \
install -d -m 0755 {}; \
mount -t 9p -o trans=virtio,version=9p2000.L,rw,cache=none,msize=1048576,access=any {} {}; \
fi",
        share.guest_root, share.guest_root, share.tag, share.guest_root
    )
}

/// The mount preamble for one SSH session, or an empty string when no share is
/// needed. All configured live roots are mounted together when one is used.
pub(crate) fn mount_preamble(mounts: Mounts, rw_shares: &[vm::LiveShare]) -> String {
    let mut script = String::new();
    if mounts.read_only {
        script.push_str(MOUNT_SCRIPT);
    }
    if mounts.read_write {
        for share in rw_shares {
            if !script.is_empty() {
                script.push_str("; ");
            }
            script.push_str(&rw_mount_script(share));
        }
    }
    script
}

/// Mount the 9p tags on demand. The devices are fixed at VM boot, so an older
/// running guest cannot gain them without a restart; that case must be a clear
/// message, never an automatic restart.
pub(crate) fn ensure_mounted(mounts: Mounts) -> Result<()> {
    if !mounts.any() {
        return Ok(());
    }
    ensure!(vm::is_running(), "Start the Docker VM first");
    let rw_shares = if mounts.read_write {
        vm::configured_rw_shares(&vm::home()?)?
    } else {
        Vec::new()
    };
    let script = mount_preamble(mounts, &rw_shares);
    ensure!(
        !script.is_empty(),
        "No configured live shared folders are available"
    );
    let mut command = vm::ssh()?;
    command.arg(format!("sudo -n sh -c '{script}'"));
    crate::engine::output::checked(&mut command)
        .map(|_| ())
        .with_context(|| "Restart the Kiln Docker VM to enable shared folders")
}

/// State shared by every mount rewritten in one Docker invocation. The live
/// roots were re-read from `vm.json` (and every root re-canonicalized) for
/// each bind mount, and a source mounted twice was re-hashed and re-staged
/// from scratch; both answers are pure functions of the invocation (the
/// config, and staging's own immutable content addressing), so resolving
/// each once and reusing the snapshot cannot change a rewrite. A failed
/// live-root load caches as empty, exactly the fall-through-to-staging the
/// per-mount `.ok()?` produced.
#[derive(Default)]
struct RewriteCache {
    live_roots: Option<Vec<vm::LiveShare>>,
    staged: HashMap<String, PathBuf>,
}

impl RewriteCache {
    fn live_roots(&mut self, home: &Path) -> &[vm::LiveShare] {
        self.live_roots
            .get_or_insert_with(|| vm::configured_rw_shares(home).unwrap_or_default())
    }

    fn stage(&mut self, source: &str, home: &Path) -> Result<PathBuf> {
        if let Some(staged) = self.staged.get(source) {
            return Ok(staged.clone());
        }
        let staged = stage_in(source, home)?;
        self.staged.insert(source.to_owned(), staged.clone());
        Ok(staged)
    }
}

/// Map a host path to the live read-write guest path when it lives under the
/// configured read-write root. The path is canonicalized first, so a link that
/// resolves into the root is treated as inside it, and one that resolves out
/// is not.
fn live_guest_path(source: &str, roots: &[vm::LiveShare]) -> Option<String> {
    let canonical = fs::canonicalize(source).ok()?;
    for share in roots {
        let Ok(relative) = canonical.strip_prefix(&share.root) else {
            continue;
        };
        return if relative.as_os_str().is_empty() {
            Some(share.guest_root.clone())
        } else {
            Some(format!(
                "{}/{}",
                share.guest_root,
                relative.to_string_lossy()
            ))
        };
    }
    None
}

/// Rewrite one `-v`/`--volume` value. Named volumes are untouched; an absolute
/// host path under the live read-write root maps to it, anything else is
/// staged read-only and replaced with its guest path.
#[cfg(test)]
fn rewrite_volume(value: &str, home: &Path, mounts: &mut Mounts) -> Result<String> {
    rewrite_volume_cached(value, home, mounts, &mut RewriteCache::default())
}

fn rewrite_volume_cached(
    value: &str,
    home: &Path,
    mounts: &mut Mounts,
    cache: &mut RewriteCache,
) -> Result<String> {
    let mut parts = value.splitn(3, ':');
    let source = parts.next().unwrap_or("");
    let Some(container) = parts.next() else {
        // Anonymous volume: Docker picks the host side.
        return Ok(value.to_owned());
    };
    let options = parts.next();
    // `:ro` means never touch the live read-write export: stage instead.
    let read_only = options.is_some_and(|options| {
        options
            .split(',')
            .any(|part| matches!(part, "ro" | "readonly"))
    });
    if source.starts_with('/') {
        let live = if read_only {
            None
        } else {
            live_guest_path(source, cache.live_roots(home))
        };
        let guest = match live {
            Some(guest) => {
                mounts.read_write = true;
                guest
            }
            None => {
                let staged = cache.stage(source, home)?;
                mounts.read_only = true;
                guest_path(&staged, home)?
            }
        };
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
#[cfg(test)]
fn rewrite_mount(value: &str, home: &Path, mounts: &mut Mounts) -> Result<String> {
    rewrite_mount_cached(value, home, mounts, &mut RewriteCache::default())
}

fn rewrite_mount_cached(
    value: &str,
    home: &Path,
    mounts: &mut Mounts,
    cache: &mut RewriteCache,
) -> Result<String> {
    let fields: Vec<&str> = value.split(',').collect();
    let kind = fields.iter().find_map(|field| field.strip_prefix("type="));
    if kind != Some("bind") {
        return Ok(value.to_owned());
    }
    let read_only = fields
        .iter()
        .any(|field| matches!(*field, "ro" | "readonly" | "ro=true"));
    let mut rewritten = Vec::with_capacity(fields.len());
    for field in fields {
        if let Some(source) = field
            .strip_prefix("source=")
            .or_else(|| field.strip_prefix("src="))
        {
            let live = if read_only {
                None
            } else {
                live_guest_path(source, cache.live_roots(home))
            };
            let guest = match live {
                Some(guest) => {
                    mounts.read_write = true;
                    guest
                }
                None => {
                    let staged = cache.stage(source, home)?;
                    mounts.read_only = true;
                    guest_path(&staged, home)?
                }
            };
            rewritten.push(format!("source={guest}"));
        } else {
            rewritten.push(field.to_owned());
        }
    }
    Ok(rewritten.join(","))
}

/// Rewrite every bind mount in a Docker argument list. Returns the new
/// arguments and which 9p tags they need (so the caller only pays for mounts
/// that are actually used).
pub(crate) fn rewrite_args(args: &[String], home: &Path) -> Result<(Vec<String>, Mounts)> {
    let mut out = Vec::with_capacity(args.len());
    let mut mounts = Mounts::default();
    let mut cache = RewriteCache::default();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "-v" | "--volume" => {
                let value = args.get(index + 1).context("Missing volume value")?;
                let rewritten = rewrite_volume_cached(value, home, &mut mounts, &mut cache)?;
                out.push(arg.clone());
                out.push(rewritten);
                index += 2;
            }
            "--mount" => {
                let value = args.get(index + 1).context("Missing mount value")?;
                let rewritten = rewrite_mount_cached(value, home, &mut mounts, &mut cache)?;
                out.push(arg.clone());
                out.push(rewritten);
                index += 2;
            }
            other => {
                if let Some(value) = other.strip_prefix("--volume=") {
                    let rewritten = rewrite_volume_cached(value, home, &mut mounts, &mut cache)?;
                    out.push(format!("--volume={rewritten}"));
                } else if let Some(value) = other.strip_prefix("--mount=") {
                    let rewritten = rewrite_mount_cached(value, home, &mut mounts, &mut cache)?;
                    out.push(format!("--mount={rewritten}"));
                } else {
                    out.push(other.to_owned());
                }
                index += 1;
            }
        }
    }
    Ok((out, mounts))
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
    // Network selection: without these, `--net host` was treated as the
    // container command and landed after the image.
    "--net",
    "--network",
    "--ip",
    "--ip6",
    "--network-alias",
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
        } else if let Some((name, _)) = arg.split_once('=') {
            // Attached form such as `--net=host` or `--label=a=b`.
            if DOCKER_VALUE_OPTIONS.contains(&name) || DOCKER_FLAGS.contains(&name) {
                options.push(arg.to_owned());
                index += 1;
            } else {
                break;
            }
        } else {
            break;
        }
    }
    (options, args[index..].to_vec())
}

#[cfg(test)]
mod tests;
