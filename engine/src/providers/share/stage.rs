use super::{shares_root, validate_source};
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::HashMap,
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

pub(super) fn path_tag(canonical: &Path) -> u64 {
    let mut digest = Digest::new();
    digest.write(canonical.as_os_str().as_bytes());
    digest.finish()
}

/// The staged name: source path plus staged content. Any change to either
/// yields a different name, so an old guest path is never reused for new data.
pub(super) fn stage_id(canonical: &Path, content: u64) -> String {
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
/// Prove one link stays inside `root`, canonicalizing its target. Many
/// links in a tree (a `node_modules` full of them) can name the same
/// target, and `canonicalize` re-walks every path component, so results
/// — including failures — are memoized per walk by the unresolved target
/// path. The escape and dangling refusals are exactly as before.
fn check_link(
    path: &Path,
    from: &Path,
    target: &Path,
    root: &Path,
    links: &mut HashMap<PathBuf, Option<PathBuf>>,
) -> Result<()> {
    let resolved = if target.is_absolute() {
        target.to_path_buf()
    } else {
        path.parent().unwrap_or(from).join(target)
    };
    // A cached hit is checked in place so a tree full of links to one
    // target does not clone (and allocate) the path per link.
    if let Some(cached) = links.get(&resolved) {
        return match cached {
            Some(canonical) => {
                ensure!(
                    canonical.starts_with(root),
                    "Shared folder contains a link that escapes it: {}",
                    path.display()
                );
                Ok(())
            }
            None => bail!("Shared folder contains a dangling link: {}", path.display()),
        };
    }
    // Checked before inserting (no clone): a refusal aborts the whole walk
    // and drops this per-walk cache, so whether the entry was stored first
    // is unobservable.
    let canonical = fs::canonicalize(&resolved).ok();
    match &canonical {
        Some(canonical) => {
            ensure!(
                canonical.starts_with(root),
                "Shared folder contains a link that escapes it: {}",
                path.display()
            );
        }
        None => bail!("Shared folder contains a dangling link: {}", path.display()),
    }
    links.insert(resolved, canonical);
    Ok(())
}

fn copy_tree(
    from: &Path,
    to: &Path,
    root: &Path,
    relative: &Path,
    digest: &mut Digest,
    buffer: &mut Vec<u8>,
    links: &mut HashMap<PathBuf, Option<PathBuf>>,
) -> Result<()> {
    let mut entries = fs::read_dir(from)
        .with_context(|| format!("Could not read {}", from.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("Could not read {}", from.display()))?;
    // read_dir order is arbitrary; a stable id needs a stable order.
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        let dest = to.join(&name);
        let rel = relative.join(&name);
        // The dirent already names the kind on Unix; only files need a
        // stat (for the length below), not every directory and link.
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            let target = fs::read_link(&path)?;
            check_link(&path, from, &target, root, links)?;
            tag(digest, b'l', &rel);
            digest.write(target.as_os_str().as_bytes());
            digest.write(&[0]);
            std::os::unix::fs::symlink(&target, &dest)
                .with_context(|| format!("Could not copy {}", path.display()))?;
        } else if kind.is_dir() {
            tag(digest, b'd', &rel);
            fs::create_dir(&dest)?;
            set_mode(&dest, 0o700)?;
            copy_tree(&path, &dest, root, &rel, digest, buffer, links)?;
        } else if kind.is_file() {
            tag(digest, b'f', &rel);
            digest.write(&entry.metadata()?.len().to_le_bytes());
            copy_file(&path, &dest, digest, buffer)?;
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
    links: &mut HashMap<PathBuf, Option<PathBuf>>,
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
        // As in `copy_tree`: the dirent kind is free, stat only files.
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            let target = fs::read_link(&path)?;
            check_link(&path, from, &target, root, links)?;
            tag(digest, b'l', &rel);
            digest.write(target.as_os_str().as_bytes());
            digest.write(&[0]);
        } else if kind.is_dir() {
            tag(digest, b'd', &rel);
            digest_tree(&path, root, &rel, digest, buffer, links)?;
        } else if kind.is_file() {
            tag(digest, b'f', &rel);
            digest.write(&entry.metadata()?.len().to_le_bytes());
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
            &mut HashMap::new(),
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
pub(super) fn already_staged(canonical: &Path, root: &Path) -> Result<Option<PathBuf>> {
    let dest = root.join(stage_id(canonical, source_digest(canonical)?));
    Ok(fs::symlink_metadata(&dest).is_ok().then_some(dest))
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A private scratch directory beside the final path. It lives on the same
/// filesystem as the export, so publishing is a single atomic rename.
pub(super) fn temp_dir(root: &Path) -> Result<PathBuf> {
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

pub(super) fn stage_into(canonical: &Path, root: &Path, temp: &Path) -> Result<PathBuf> {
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
        copy_tree(
            canonical,
            temp,
            canonical,
            Path::new(""),
            &mut digest,
            &mut Vec::new(),
            &mut HashMap::new(),
        )?;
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

pub(super) fn dir_size(path: &Path) -> u64 {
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
