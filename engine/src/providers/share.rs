//! Read-only host folder sharing into the Docker guest over virtio-9p.
//!
//! QEMU exports one fixed root (`~/.kiln/shares`) and the guest mounts it at
//! `/mnt/kiln`. A validated host path is copied under that root and Docker is
//! only ever given the guest path, so no user path reaches QEMU's fsdev string
//! and the export never spans more than the directories Kiln staged.

use super::vm;
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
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

/// FNV-1a is the id hash. This is a cache key, not a security boundary, so a
/// dependency-free hash is enough. The id folds in both the source path and a
/// digest of the bytes actually staged, so it names exactly one content.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

struct Digest(u64);

impl Digest {
    fn new() -> Self {
        Self(FNV_OFFSET)
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

/// Tag one tree entry, so a rename, a kind change or a different file name can
/// never produce the same byte stream as another layout.
fn tag(digest: &mut Digest, kind: u8, relative: &Path) {
    digest.write(&[kind]);
    digest.write(relative.as_os_str().as_bytes());
    digest.write(&[0]);
}

fn path_tag(canonical: &Path) -> u64 {
    let mut digest = Digest::new();
    digest.write(canonical.as_os_str().as_bytes());
    digest.finish()
}

/// The staged name: source path plus staged content. Any change to either
/// yields a different name, so an old guest path is never reused for new data.
fn stage_id(canonical: &Path, content: u64) -> String {
    format!("{:016x}{:016x}", path_tag(canonical), content)
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("Could not restrict {}", path.display()))
}

/// Copy one file into the staging tree with owner-only permissions, feeding
/// the bytes that were actually written into `digest`.
///
/// Hashing the copy, not the source metadata, means a source edited in place
/// (even with the size and mtime restored) still gets a new id: the id always
/// describes the staged bytes.
fn copy_file(from: &Path, to: &Path, digest: &mut Digest, buffer: &mut Vec<u8>) -> Result<()> {
    let mut reader =
        File::open(from).with_context(|| format!("Could not open {}", from.display()))?;
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)
        .with_context(|| format!("Could not create {}", to.display()))?;
    // One buffer per staged tree, not per file: a many-file tree would
    // otherwise allocate and zero a fresh MiB for every entry.
    if buffer.is_empty() {
        buffer.resize(1024 * 1024, 0);
    }
    loop {
        let read = reader
            .read(buffer)
            .with_context(|| format!("Could not read {}", from.display()))?;
        if read == 0 {
            break;
        }
        digest.write(&buffer[..read]);
        writer
            .write_all(&buffer[..read])
            .with_context(|| format!("Could not write {}", to.display()))?;
    }
    writer.flush()?;
    drop(writer);
    // `create_new` already applied 0o600; umask can only clear bits.
    Ok(())
}

/// Feed one file's bytes into `digest` without writing them anywhere. This is
/// the read half of [`copy_file`], for when only the digest is needed.
fn digest_file(from: &Path, digest: &mut Digest, buffer: &mut Vec<u8>) -> Result<()> {
    let mut reader =
        File::open(from).with_context(|| format!("Could not open {}", from.display()))?;
    if buffer.is_empty() {
        buffer.resize(1024 * 1024, 0);
    }
    loop {
        let read = reader
            .read(buffer)
            .with_context(|| format!("Could not read {}", from.display()))?;
        if read == 0 {
            break;
        }
        digest.write(&buffer[..read]);
    }
    Ok(())
}

/// Recursively stage `from` into `to`, never following a link out of `root`.
///
/// `fs::symlink_metadata` means a link is inspected as a link, not as its
/// target. Its target is canonicalized and must stay under the chosen source
/// tree; otherwise the guest could read an unrelated host file through the
/// read-only 9p export.
fn copy_tree(
    from: &Path,
    to: &Path,
    root: &Path,
    relative: &Path,
    digest: &mut Digest,
) -> Result<()> {
    let mut entries = fs::read_dir(from)
        .with_context(|| format!("Could not read {}", from.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("Could not read {}", from.display()))?;
    // read_dir order is arbitrary; a stable id needs a stable order.
    entries.sort_by_key(|entry| entry.file_name());
    // Shared across every file in this tree; filled on the first one.
    let mut buffer: Vec<u8> = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        let dest = to.join(&name);
        let rel = relative.join(&name);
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
            tag(digest, b'l', &rel);
            digest.write(target.as_os_str().as_bytes());
            digest.write(&[0]);
            std::os::unix::fs::symlink(&target, &dest)
                .with_context(|| format!("Could not copy {}", path.display()))?;
        } else if kind.is_dir() {
            tag(digest, b'd', &rel);
            fs::create_dir(&dest)?;
            set_mode(&dest, 0o700)?;
            copy_tree(&path, &dest, root, &rel, digest)?;
        } else if kind.is_file() {
            tag(digest, b'f', &rel);
            digest.write(&metadata.len().to_le_bytes());
            copy_file(&path, &dest, digest, &mut buffer)?;
        } else {
            bail!("Unsupported file type in shared folder: {}", path.display());
        }
    }
    Ok(())
}

/// Hash a source tree without copying it, tagging entries exactly as
/// [`copy_tree`] does, and applying the same link-escape refusals. This must
/// stay in lockstep with `copy_tree`: if the two walks ever disagree, the
/// probe in [`already_staged`] only misses (and the copy below still runs),
/// but the layout-change tests pin the cases that must not false-hit.
fn digest_tree(
    from: &Path,
    root: &Path,
    relative: &Path,
    digest: &mut Digest,
    buffer: &mut Vec<u8>,
) -> Result<()> {
    let mut entries = fs::read_dir(from)
        .with_context(|| format!("Could not read {}", from.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("Could not read {}", from.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        let rel = relative.join(&name);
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
            tag(digest, b'l', &rel);
            digest.write(target.as_os_str().as_bytes());
            digest.write(&[0]);
        } else if kind.is_dir() {
            tag(digest, b'd', &rel);
            digest_tree(&path, root, &rel, digest, buffer)?;
        } else if kind.is_file() {
            tag(digest, b'f', &rel);
            digest.write(&metadata.len().to_le_bytes());
            digest_file(&path, digest, buffer)?;
        } else {
            bail!("Unsupported file type in shared folder: {}", path.display());
        }
    }
    Ok(())
}

/// The digest prefix both staging passes start from: the canonical source
/// path, then whether it is a tree or a single file.
fn root_digest(canonical: &Path, is_dir: bool) -> Digest {
    let mut digest = Digest::new();
    digest.write(canonical.as_os_str().as_bytes());
    digest.write(&[0]);
    digest.write(if is_dir { b"dir" } else { b"file" });
    digest
}

/// Digest the source bytes themselves, with no writes. Hashing the bytes —
/// rather than trusting size or mtime metadata — keeps the guarantee
/// [`copy_file`] documents: a same-size edit with its mtime restored still
/// produces a new id.
fn source_digest(canonical: &Path) -> Result<u64> {
    let is_dir = canonical.is_dir();
    let mut digest = root_digest(canonical, is_dir);
    if is_dir {
        let mut buffer = Vec::new();
        digest_tree(
            canonical,
            canonical,
            Path::new(""),
            &mut digest,
            &mut buffer,
        )?;
    } else {
        let mut buffer = Vec::new();
        digest_file(canonical, &mut digest, &mut buffer)?;
    }
    Ok(digest.finish())
}

/// The already-published staged path holding exactly the current source
/// bytes, if one exists. Re-staging an unchanged tree is the common case —
/// every `docker run` with the same bind mount — and used to copy the whole
/// tree into a temp directory only to discard it on noticing the dedup hit.
/// Probing by digest first turns that into a read-only hash pass: the copy
/// (and its writes) only happen when this returns `None`, at the cost of one
/// extra read pass on a genuinely new or changed tree. A hit is safe for the
/// same reason a reused published tree always was: the id names the exact
/// bytes just hashed, and published trees are never rewritten.
fn already_staged(canonical: &Path, root: &Path) -> Result<Option<PathBuf>> {
    let dest = root.join(stage_id(canonical, source_digest(canonical)?));
    Ok(fs::symlink_metadata(&dest).is_ok().then_some(dest))
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A private scratch directory beside the final path. It lives on the same
/// filesystem as the export, so publishing is a single atomic rename.
fn temp_dir(root: &Path) -> Result<PathBuf> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    loop {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = root.join(format!(".tmp-{}-{nanos}-{counter}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => {
                set_mode(&dir, 0o700)?;
                return Ok(dir);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("Could not create {}", dir.display()))
            }
        }
    }
}

/// Stage `source` under `home/.kiln/shares/<path><content>` with `0700`
/// directories and `0600` files. Returns the staged path, the only thing
/// Docker sees.
///
/// The copy is built in a temporary directory and published only when it is
/// complete. A published path is never rewritten: if an identical content is
/// staged again the existing tree is reused untouched — detected by hashing
/// the source first, so an unchanged tree is not copied at all. That
/// immutability is what makes guest-side caching safe.
pub(crate) fn stage_in(source: &str, home: &Path) -> Result<PathBuf> {
    let canonical = validate_source(source, home)?;
    let root = shares_root(home);
    fs::create_dir_all(&root)?;
    set_mode(&root, 0o700)?;
    let temp = temp_dir(&root)?;
    let staged = stage_into(&canonical, &root, &temp);
    // A successful directory publish renamed `temp`, so this is a no-op.
    let _ = fs::remove_dir_all(&temp);
    staged
}

fn stage_into(canonical: &Path, root: &Path, temp: &Path) -> Result<PathBuf> {
    // Unchanged since it was last staged: the published tree already holds
    // exactly these bytes, so reuse it instead of copying the whole tree
    // into `temp` only to discard it. On a probe miss the copy below runs
    // as before and publishes under the digest of the bytes it actually
    // wrote, so a source changed between probe and copy is still staged
    // correctly rather than under the probed id.
    if let Some(dest) = already_staged(canonical, root)? {
        return Ok(dest);
    }
    let is_dir = canonical.is_dir();
    let mut digest = root_digest(canonical, is_dir);
    if is_dir {
        copy_tree(canonical, temp, canonical, Path::new(""), &mut digest)?;
    } else {
        copy_file(canonical, &temp.join("file"), &mut digest, &mut Vec::new())?;
    }
    let dest = root.join(stage_id(canonical, digest.finish()));
    if fs::symlink_metadata(&dest).is_ok() {
        // The same path and content were staged before: leave the published
        // tree exactly as it is, so a guest cache for it stays valid.
        return Ok(dest);
    }
    if is_dir {
        match fs::rename(temp, &dest) {
            Ok(()) => {}
            // Another process published the same id first; identical content.
            Err(_) if fs::symlink_metadata(&dest).is_ok() => {}
            Err(error) => {
                return Err(error).with_context(|| format!("Could not publish {}", dest.display()))
            }
        }
    } else {
        let file = temp.join("file");
        match fs::hard_link(&file, &dest) {
            Ok(()) => {
                fs::remove_file(&file)?;
            }
            Err(_) if fs::symlink_metadata(&dest).is_ok() => {}
            Err(error) => {
                return Err(error).with_context(|| format!("Could not publish {}", dest.display()))
            }
        }
    }
    Ok(dest)
}

/// Remove staged share caches. They are immutable copies recreated on demand,
/// so deleting them only costs a re-stage on the next bind mount.
pub(crate) fn clean(home: &Path) -> Result<(u64, u64)> {
    let root = shares_root(home);
    if !root.exists() {
        return Ok((0, 0));
    }
    let mut bytes = 0u64;
    let mut entries = 0u64;
    for entry in
        fs::read_dir(&root).with_context(|| format!("Could not read {}", root.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Only Kiln-managed entries: content-addressed dirs or in-flight temps.
        if !(name.len() == 32 && name.chars().all(|c| c.is_ascii_hexdigit())
            || name.starts_with(".tmp-"))
        {
            continue;
        }
        bytes += dir_size(&path);
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
        entries += 1;
    }
    Ok((entries, bytes))
}

fn dir_size(path: &Path) -> u64 {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => return 0,
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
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

/// Map a host path to the live read-write guest path when it lives under the
/// configured read-write root. The path is canonicalized first, so a link that
/// resolves into the root is treated as inside it, and one that resolves out
/// is not.
fn live_guest_path(source: &str, home: &Path) -> Option<String> {
    let canonical = fs::canonicalize(source).ok()?;
    let roots = vm::configured_rw_shares(home).ok()?;
    for share in &roots {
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
fn rewrite_volume(value: &str, home: &Path, mounts: &mut Mounts) -> Result<String> {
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
            live_guest_path(source, home)
        };
        let guest = match live {
            Some(guest) => {
                mounts.read_write = true;
                guest
            }
            None => {
                let staged = stage_in(source, home)?;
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
fn rewrite_mount(value: &str, home: &Path, mounts: &mut Mounts) -> Result<String> {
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
                live_guest_path(source, home)
            };
            let guest = match live {
                Some(guest) => {
                    mounts.read_write = true;
                    guest
                }
                None => {
                    let staged = stage_in(source, home)?;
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
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "-v" | "--volume" => {
                let value = args.get(index + 1).context("Missing volume value")?;
                let rewritten = rewrite_volume(value, home, &mut mounts)?;
                out.push(arg.clone());
                out.push(rewritten);
                index += 2;
            }
            "--mount" => {
                let value = args.get(index + 1).context("Missing mount value")?;
                let rewritten = rewrite_mount(value, home, &mut mounts)?;
                out.push(arg.clone());
                out.push(rewritten);
                index += 2;
            }
            other => {
                if let Some(value) = other.strip_prefix("--volume=") {
                    let rewritten = rewrite_volume(value, home, &mut mounts)?;
                    out.push(format!("--volume={rewritten}"));
                } else if let Some(value) = other.strip_prefix("--mount=") {
                    let rewritten = rewrite_mount(value, home, &mut mounts)?;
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
        // Network options stay options, in both spellings, so they precede
        // the image instead of becoming its command.
        let network = ["--net", "host", "sleep", "30"].map(String::from);
        assert_eq!(split_docker_args(&network).0, ["--net", "host"]);
        let attached = ["--net=host", "sleep", "30"].map(String::from);
        assert_eq!(split_docker_args(&attached).0, ["--net=host"]);
        let labelled = ["--label=a=b", "true"].map(String::from);
        assert_eq!(split_docker_args(&labelled).0, ["--label=a=b"]);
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
        // Identical content reuses the exact path and is not rewritten.
        assert_eq!(staged, stage_in(source.to_str().unwrap(), &home).unwrap());
        assert_eq!(staged.parent(), Some(shares_root(&home).as_path()));
        assert_eq!(mode(&shares_root(&home)), 0o700);
        assert_eq!(mode(&staged), 0o700);
        assert_eq!(mode(&staged.join("sub")), 0o700);
        assert_eq!(mode(&staged.join("hello.txt")), 0o600);
        assert_eq!(mode(&staged.join("sub/run.sh")), 0o600);
        assert_eq!(
            fs::read_to_string(staged.join("hello.txt")).unwrap(),
            "hello\n"
        );

        // Any content change publishes a new path and leaves the old tree
        // intact, so a guest that cached the old path can never see new data
        // through it (and never misses it either).
        fs::write(source.join("hello.txt"), "world\n").unwrap();
        let restaged = stage_in(source.to_str().unwrap(), &home).unwrap();
        assert_ne!(restaged, staged);
        assert_eq!(
            fs::read_to_string(staged.join("hello.txt")).unwrap(),
            "hello\n"
        );
        assert_eq!(
            fs::read_to_string(restaged.join("hello.txt")).unwrap(),
            "world\n"
        );
        // Going back to the old content returns the old, still valid path.
        fs::write(source.join("hello.txt"), "hello\n").unwrap();
        assert_eq!(stage_in(source.to_str().unwrap(), &home).unwrap(), staged);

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
    fn clean_removes_only_kiln_owned_staged_entries() {
        let home = temp_home("clean");
        let source = home.join("project");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("a.txt"), "hello world").unwrap();
        let staged = stage_in(source.to_str().unwrap(), &home).unwrap();
        assert!(staged.exists());
        let root = shares_root(&home);
        fs::write(root.join(".tmp-999-1"), "scratch").unwrap();
        fs::write(root.join("not-kiln.txt"), "keep me").unwrap();

        let (entries, bytes) = clean(&home).unwrap();
        assert_eq!(entries, 2);
        assert!(bytes >= 11);
        assert!(!staged.exists());
        assert!(!root.join(".tmp-999-1").exists());
        assert_eq!(
            fs::read_to_string(root.join("not-kiln.txt")).unwrap(),
            "keep me"
        );
        // Re-staging recreates the exact immutable path on demand.
        assert_eq!(stage_in(source.to_str().unwrap(), &home).unwrap(), staged);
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
        let guest = guest_path(&stage_in(source, &home).unwrap(), &home).unwrap();

        let mut mounts = Mounts::default();
        assert_eq!(
            rewrite_volume(&format!("{source}:/workspace:ro"), &home, &mut mounts).unwrap(),
            format!("{guest}:/workspace:ro")
        );
        assert_eq!(
            rewrite_volume("cache:/data", &home, &mut mounts).unwrap(),
            "cache:/data"
        );
        assert_eq!(
            rewrite_volume("/anonymous", &home, &mut mounts).unwrap(),
            "/anonymous"
        );
        for bad in ["./project:/w", "../project:/w", "~/project:/w"] {
            assert!(rewrite_volume(bad, &home, &mut mounts).is_err(), "{bad}");
        }
        assert!(rewrite_volume("relative/path:/w", &home, &mut mounts).is_err());
        assert_eq!(
            mounts,
            Mounts {
                read_only: true,
                read_write: false
            }
        );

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
        let (rewritten, mounts) = rewrite_args(&args, &home).unwrap();
        assert!(mounts.read_only);
        assert_eq!(&rewritten[..2], ["-e", "A=B"]);
        assert_eq!(rewritten[3], format!("{guest}:/workspace:ro"));
        assert_eq!(
            rewritten[5],
            format!("type=bind,source={guest},target=/data,readonly")
        );

        let (volume_mount, mounts) = rewrite_args(
            &[
                "--mount".to_owned(),
                "type=volume,source=cache,target=/data".to_owned(),
            ],
            &home,
        )
        .unwrap();
        assert!(!mounts.any());
        assert_eq!(volume_mount[1], "type=volume,source=cache,target=/data");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn rw_share_maps_live_but_ro_stays_staged() {
        let home = temp_home("rw-live");
        let root = home.join("live");
        fs::create_dir_all(root.join("app")).unwrap();
        fs::create_dir_all(home.join(".kiln")).unwrap();
        fs::write(
            home.join(".kiln/vm.json"),
            format!(r#"{{"shareRw":"{}"}}"#, root.display()),
        )
        .unwrap();
        let source = root.join("app");
        let source = source.to_str().unwrap();

        let mut mounts = Mounts::default();
        assert_eq!(
            rewrite_volume(&format!("{source}:/w"), &home, &mut mounts).unwrap(),
            format!("{RW_GUEST_ROOT}/app:/w")
        );
        assert_eq!(
            mounts,
            Mounts {
                read_only: false,
                read_write: true
            }
        );

        // An explicit read-only request never gets the live export.
        let mut mounts = Mounts::default();
        let ro = rewrite_volume(&format!("{source}:/w:ro"), &home, &mut mounts).unwrap();
        assert!(!ro.starts_with(RW_GUEST_ROOT), "{ro}");
        assert_eq!(
            mounts,
            Mounts {
                read_only: true,
                read_write: false
            }
        );

        let mut mounts = Mounts::default();
        let mount = rewrite_mount(
            &format!("type=bind,source={source},target=/data,readonly"),
            &home,
            &mut mounts,
        )
        .unwrap();
        assert!(!mount.contains(RW_GUEST_ROOT), "{mount}");
        assert_eq!(
            mounts,
            Mounts {
                read_only: true,
                read_write: false
            }
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn multiple_live_roots_get_distinct_guest_mounts() {
        let home = temp_home("rw-multiple");
        let first = home.join("projects");
        let second = home.join("datasets");
        fs::create_dir_all(first.join("app")).unwrap();
        fs::create_dir_all(second.join("shared")).unwrap();
        fs::create_dir_all(home.join(".kiln")).unwrap();
        fs::write(
            home.join(".kiln/vm.json"),
            format!(
                r#"{{"shareRw":"{}","shareRws":["{}"]}}"#,
                first.display(),
                second.display()
            ),
        )
        .unwrap();

        let source = second.join("shared").to_str().unwrap().to_owned();
        let roots = vm::configured_rw_shares(&home).unwrap();
        let mut mounts = Mounts::default();
        assert_eq!(
            rewrite_volume(&format!("{source}:/data"), &home, &mut mounts).unwrap(),
            format!("{}/shared:/data", roots[1].guest_root)
        );
        assert!(mounts.read_write);
        let script = mount_preamble(mounts, &roots);
        assert!(script.contains("kiln-rw /mnt/kiln-rw"));
        assert!(script.contains(&format!("{} {}", roots[1].tag, roots[1].guest_root)));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn mount_options_are_read_only_and_shell_safe() {
        let script = MOUNT_SCRIPT;
        for option in [
            "trans=virtio",
            "version=9p2000.L",
            "ro",
            "cache=fscache",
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
        assert_eq!(path_tag(a), path_tag(a));
        assert_ne!(path_tag(a), path_tag(b));
        assert_eq!(stage_id(a, 1), stage_id(a, 1));
        assert_ne!(stage_id(a, 1), stage_id(a, 2));
        assert_ne!(stage_id(a, 1), stage_id(b, 1));
        assert_eq!(stage_id(a, 1).len(), 32);
    }

    #[test]
    fn same_size_content_changes_get_a_new_path() {
        let home = temp_home("content");
        let source = home.join("project");
        fs::create_dir_all(&source).unwrap();
        let file = source.join("data.bin");
        fs::write(&file, b"AAAA").unwrap();
        let first = stage_in(source.to_str().unwrap(), &home).unwrap();

        // Rewriting identical bytes changes the mtime but not the content.
        fs::write(&file, b"AAAA").unwrap();
        assert_eq!(stage_in(source.to_str().unwrap(), &home).unwrap(), first);

        // Same length, different bytes: metadata alone could not tell these
        // apart, the content digest does.
        fs::write(&file, b"BBBB").unwrap();
        let second = stage_in(source.to_str().unwrap(), &home).unwrap();
        assert_ne!(second, first);
        assert_eq!(fs::read(second.join("data.bin")).unwrap(), b"BBBB");
        assert_eq!(fs::read(first.join("data.bin")).unwrap(), b"AAAA");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn unchanged_restage_hits_probe_and_leaves_tree_untouched() {
        let home = temp_home("probe-hit");
        let source = home.join("project");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::write(source.join("hello.txt"), "hello\n").unwrap();
        fs::write(source.join("sub/run.sh"), "#!/bin/sh\n").unwrap();
        let canonical = fs::canonicalize(&source).unwrap();
        let root = shares_root(&home);

        // Nothing published yet: the probe misses and the copy runs.
        assert_eq!(already_staged(&canonical, &root).unwrap(), None);
        let staged = stage_in(source.to_str().unwrap(), &home).unwrap();
        let dir_meta = fs::metadata(&staged).unwrap();
        let file_meta = fs::metadata(staged.join("hello.txt")).unwrap();

        // The probe now names the published tree, so re-staging returns it
        // without rewriting a byte of it (same inode and mtime).
        assert_eq!(
            already_staged(&canonical, &root).unwrap(),
            Some(staged.clone())
        );
        assert_eq!(stage_in(source.to_str().unwrap(), &home).unwrap(), staged);
        assert_eq!(fs::metadata(&staged).unwrap().ino(), dir_meta.ino());
        let restaged_file = fs::metadata(staged.join("hello.txt")).unwrap();
        assert_eq!(restaged_file.ino(), file_meta.ino());
        assert_eq!(
            (restaged_file.mtime(), restaged_file.mtime_nsec()),
            (file_meta.mtime(), file_meta.mtime_nsec())
        );

        // A single file probes the same way.
        let file = home.join("one.txt");
        fs::write(&file, "one").unwrap();
        let staged_file = stage_in(file.to_str().unwrap(), &home).unwrap();
        let file_canonical = fs::canonicalize(&file).unwrap();
        assert_eq!(
            already_staged(&file_canonical, &root).unwrap(),
            Some(staged_file)
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn restaging_detects_layout_changes() {
        let home = temp_home("probe-layout");
        let source = home.join("project");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("a.txt"), "a").unwrap();
        let canonical = fs::canonicalize(&source).unwrap();
        let root = shares_root(&home);
        let first = stage_in(source.to_str().unwrap(), &home).unwrap();
        assert_eq!(
            already_staged(&canonical, &root).unwrap(),
            Some(first.clone())
        );

        // Added entry.
        fs::write(source.join("b.txt"), "b").unwrap();
        assert_eq!(already_staged(&canonical, &root).unwrap(), None);
        let second = stage_in(source.to_str().unwrap(), &home).unwrap();
        assert_ne!(second, first);
        assert_eq!(fs::read_to_string(second.join("b.txt")).unwrap(), "b");

        // Renamed entry, same bytes.
        fs::rename(source.join("b.txt"), source.join("c.txt")).unwrap();
        let third = stage_in(source.to_str().unwrap(), &home).unwrap();
        assert_ne!(third, second);
        assert!(third.join("c.txt").exists());
        assert!(!third.join("b.txt").exists());

        // A file replaced by a directory of the same name.
        fs::remove_file(source.join("c.txt")).unwrap();
        fs::create_dir(source.join("c.txt")).unwrap();
        fs::write(source.join("c.txt/inner"), "inner").unwrap();
        let fourth = stage_in(source.to_str().unwrap(), &home).unwrap();
        assert_ne!(fourth, third);
        assert!(fourth.join("c.txt").is_dir());

        // A retargeted internal link.
        std::os::unix::fs::symlink("a.txt", source.join("link")).unwrap();
        let fifth = stage_in(source.to_str().unwrap(), &home).unwrap();
        fs::remove_file(source.join("link")).unwrap();
        std::os::unix::fs::symlink("c.txt/inner", source.join("link")).unwrap();
        let sixth = stage_in(source.to_str().unwrap(), &home).unwrap();
        assert_ne!(sixth, fifth);
        assert_eq!(already_staged(&canonical, &root).unwrap(), Some(sixth));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn restaging_still_rejects_escaping_links() {
        let home = temp_home("probe-escape");
        let source = home.join("project");
        let outside = home.join("outside");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("marker"), "secret").unwrap();
        fs::write(source.join("inside.txt"), "inside").unwrap();
        assert!(stage_in(source.to_str().unwrap(), &home).is_ok());

        // The fast path must not hand back the cached tree once the source
        // grows a link out of it.
        std::os::unix::fs::symlink(outside.join("marker"), source.join("escape")).unwrap();
        assert!(stage_in(source.to_str().unwrap(), &home).is_err());
        let _ = fs::remove_dir_all(&home);
    }
}
