//! Build-context selection.
//!
//! Docker applies `.dockerignore` when it builds from a directory, but not to
//! a tar received on stdin, so the engine has to apply it itself. The matcher
//! follows moby's pattern matcher: `*`/`?` within one segment, `**` across
//! segments, a trailing `/` for directories only, `!` to re-include, and the
//! last matching pattern wins. Patterns without a slash match at any depth.
//!
//! `.git` and `.kiln` are always skipped: a repository is noise and Kiln's state
//! (SSH key, guest disk) must never enter an image.

use anyhow::{bail, Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Matches the app's row cap discipline: a context with more entries than this
/// is a mistake, not a build.
pub(crate) const MAX_ENTRIES: usize = 200_000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pattern {
    negated: bool,
    dir_only: bool,
    segments: Vec<String>,
    /// No `*`/`?` in any segment: the pattern matches a path exactly when it
    /// is a prefix of it, so no segment matching is needed at all.
    literal: bool,
    /// Exactly `["**", literal]`, the shape a slash-free pattern is rewritten
    /// to: it matches when the literal is any one path segment.
    any_depth_literal: bool,
}

/// The parsed `.dockerignore` rules, in file order.
#[derive(Debug, Default, Clone)]
pub(crate) struct Ignore {
    patterns: Vec<Pattern>,
}

impl Ignore {
    pub(crate) fn parse(raw: &str) -> Self {
        let mut patterns = Vec::new();
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, rest) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let dir_only = rest.ends_with('/');
            // A leading slash anchors the pattern to the context root.
            let anchored = rest.starts_with('/');
            let cleaned = rest.trim_end_matches('/').trim_start_matches('/');
            if cleaned.is_empty() {
                continue;
            }
            let mut segments: Vec<String> = cleaned.split('/').map(str::to_owned).collect();
            // No slash and no anchor: match at any depth, like moby's `**/`.
            if !anchored && !cleaned.contains('/') {
                segments.insert(0, "**".to_owned());
            }
            let literal = segments.iter().all(|segment| !segment.contains(['*', '?']));
            let any_depth_literal =
                segments.len() == 2 && segments[0] == "**" && !segments[1].contains(['*', '?']);
            patterns.push(Pattern {
                negated,
                dir_only,
                segments,
                literal,
                any_depth_literal,
            });
        }
        Self { patterns }
    }

    pub(crate) fn load(context: &Path) -> Result<Self> {
        match fs::read_to_string(context.join(".dockerignore")) {
            Ok(raw) => Ok(Self::parse(&raw)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| "Could not read the .dockerignore file"),
        }
    }

    /// Last matching pattern wins. A pattern also applies to a path through an
    /// ancestor directory, which is how an ignored directory excludes its
    /// contents while a later `!` can still bring one back.
    fn ignored(&self, relative: &str, is_dir: bool) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        // Segment the path into a stack buffer; most paths are far shallower
        // than 16 segments, and only deeper ones pay for a heap allocation.
        let mut small: [&str; 16] = [""; 16];
        let mut count = 0usize;
        let mut deep: Vec<&str> = Vec::new();
        for segment in relative.split('/') {
            if deep.is_empty() && count < small.len() {
                small[count] = segment;
                count += 1;
            } else {
                if deep.is_empty() {
                    deep.extend_from_slice(&small[..count]);
                }
                deep.push(segment);
            }
        }
        let path: &[&str] = if deep.is_empty() {
            &small[..count]
        } else {
            &deep
        };
        self.ignored_path(path, is_dir)
    }

    fn ignored_path(&self, path: &[&str], is_dir: bool) -> bool {
        let mut ignored = false;
        // A directory-only pattern may match the path itself or an ancestor;
        // for a file it may only match an ancestor directory.
        let last = if is_dir {
            path.len()
        } else {
            path.len().saturating_sub(1)
        };
        for pattern in &self.patterns {
            let max_end = if pattern.dir_only { last } else { path.len() };
            let hit = if pattern.literal {
                // Exact segment matching: a hit needs the pattern to be a
                // prefix of the path within the allowed end.
                pattern.segments.len() <= max_end
                    && pattern
                        .segments
                        .iter()
                        .zip(path.iter())
                        .all(|(want, got)| want == got)
            } else if pattern.any_depth_literal {
                // `**/literal`: any segment up to the allowed end may match.
                path[..max_end].contains(&pattern.segments[1].as_str())
            } else if pattern.dir_only {
                (0..=last).any(|end| match_path(&pattern.segments, &path[..end]))
            } else {
                (0..=path.len())
                    .rev()
                    .any(|end| match_path(&pattern.segments, &path[..end]))
            };
            if hit {
                ignored = !pattern.negated;
            }
        }
        ignored
    }
}

/// Length of a leading UTF-8 scalar from its first byte. Inputs are `&str`,
/// so the lead byte is always valid and never a continuation byte.
fn char_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >= 0xF0 {
        4
    } else if first >= 0xE0 {
        3
    } else {
        2
    }
}

/// Match one path segment: `*` and `?` only, never `/`.
///
/// Works on bytes with no allocation: `*`/`?` are ASCII and can never appear
/// inside a multi-byte UTF-8 sequence, literal bytes compare equal exactly
/// when the scalars do, and `?` steps over one whole scalar. The branch order
/// (literal/`?` before recording a star) preserves the previous matcher's
/// semantics exactly.
fn match_segment(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    // Classic wildcard backtracking, iterative to keep a long name cheap.
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'?' {
            p += 1;
            t += char_len(text[t]);
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            mark = t;
            p += 1;
        } else if let Some(position) = star {
            p = position + 1;
            // Retry from the next character, as the char-based matcher did:
            // `mark` is always on a boundary when a star is recorded.
            mark += char_len(text[mark]);
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

/// Match path segments, with `**` spanning zero or more of them. This is the
/// segment-level form of the same greedy wildcard backtracking as
/// [`match_segment`]: a non-`**` pattern segment consumes exactly one path
/// segment, so the last `**` is the only backtracking point and the match is
/// linear instead of branching over every `**` split.
fn match_path(pattern: &[String], path: &[&str]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while t < path.len() {
        if p < pattern.len() && pattern[p] != "**" && match_segment(&pattern[p], path[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == "**" {
            star = Some(p);
            mark = t;
            p += 1;
        } else if let Some(position) = star {
            p = position + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == "**" {
        p += 1;
    }
    p == pattern.len()
}

/// What one context walk selected.
#[derive(Debug)]
pub(crate) struct Selection {
    /// Context-relative entries in sorted order, directories included so
    /// empty directories and their modes survive.
    pub entries: Vec<PathBuf>,
}

impl Selection {
    /// NUL-separated list for `tar --null -T`, which is safe for any file name
    /// except one containing a NUL (impossible on Unix).
    #[cfg(test)]
    pub(crate) fn nul_list(&self) -> Vec<u8> {
        // Size the buffer exactly once instead of copying it through
        // geometric reallocations.
        let total = self
            .entries
            .iter()
            .map(|entry| entry.as_os_str().as_encoded_bytes().len() + 1)
            .sum();
        let mut out = Vec::with_capacity(total);
        for entry in &self.entries {
            out.extend_from_slice(entry.as_os_str().as_encoded_bytes());
            out.push(0);
        }
        out
    }
}

/// Walk the context once, sorted, applying the ignore rules. Symlinks are kept
/// as links (never followed here); sockets, FIFOs and devices are skipped.
#[cfg(test)]
pub(crate) fn select(
    context: &Path,
    dockerfile: Option<&Path>,
    ignore: &Ignore,
) -> Result<Selection> {
    select_capped(context, dockerfile, ignore, None)
}

/// [`select`] with a cap on the total size of every regular file in the
/// context (before ignore rules, exactly as the former standalone size walk
/// counted it, skipping `.git`/`.kiln`). Counting during this walk fails as
/// soon as the cap is crossed, so a huge tree is never walked in full and no
/// second walk is needed. Regular files are the only entries that need a
/// `stat` when a cap applies, for their length.
pub(crate) fn select_capped(
    context: &Path,
    dockerfile: Option<&Path>,
    ignore: &Ignore,
    raw_limit: Option<u64>,
) -> Result<Selection> {
    let oversize = raw_limit.map(|limit| {
        format!(
            "The build context is larger than {} GiB; remove files or add ignore rules",
            limit / (1024 * 1024 * 1024)
        )
    });
    walk(
        context,
        dockerfile,
        ignore,
        raw_limit,
        oversize.as_deref(),
        true,
        Some(MAX_ENTRIES),
    )
}

/// [`select_capped`] for a Compose project directory: the same single walk
/// counts regular files (skipping `.git` at any depth, stopping at the cap)
/// and collects every entry for the staging tar, so Compose never walks the
/// tree twice. Unlike a build context there are no ignore rules, no
/// Dockerfile exception, no entry cap, and a project's own `.kiln` entry is
/// staged like any other file — only `.git` is dropped, exactly as the
/// former recursive tar excluded it.
pub(crate) fn select_project(context: &Path, raw_limit: u64) -> Result<Selection> {
    let oversize = format!(
        "The Compose project is larger than {} GiB; remove large files before staging it",
        raw_limit / (1024 * 1024 * 1024)
    );
    let ignore = Ignore::default();
    walk(
        context,
        None,
        &ignore,
        Some(raw_limit),
        Some(&oversize),
        false,
        None,
    )
}

fn walk(
    context: &Path,
    dockerfile: Option<&Path>,
    ignore: &Ignore,
    raw_limit: Option<u64>,
    oversize_message: Option<&str>,
    skip_kiln: bool,
    entry_cap: Option<usize>,
) -> Result<Selection> {
    let mut entries = Vec::new();
    let mut raw_total = 0u64;
    let mut stack = vec![PathBuf::new()];
    while let Some(dir) = stack.pop() {
        let absolute = context.join(&dir);
        let children = fs::read_dir(&absolute)
            .with_context(|| format!("Could not read {}", absolute.display()))?;
        // No per-directory sort: the final sort below orders every entry, so
        // sorting each directory here (and collecting it into a Vec) was
        // pure repeated work.
        for child in children {
            let child = child.with_context(|| format!("Could not read {}", absolute.display()))?;
            let name = child.file_name();
            if name == ".git" || (skip_kiln && name == ".kiln") {
                continue;
            }
            let relative = dir.join(&name);
            // The directory entry already carries the type on Unix; falling
            // back to no stat at all for directories and symlinks.
            let kind = child
                .file_type()
                .with_context(|| format!("Could not read {}", relative.display()))?;
            let is_dir = kind.is_dir();
            if !is_dir && !kind.is_file() && !kind.is_symlink() {
                continue;
            }
            if is_dir {
                stack.push(relative.clone());
            }
            if kind.is_file() {
                if let Some(limit) = raw_limit {
                    // `metadata` does not follow symlinks, like the
                    // `symlink_metadata` the size walk used.
                    let len = child
                        .metadata()
                        .with_context(|| format!("Could not read {}", relative.display()))?
                        .len();
                    raw_total = raw_total.saturating_add(len);
                    if raw_total > limit {
                        bail!(
                            "{}",
                            oversize_message
                                .unwrap_or("The build context is larger than the size limit")
                        );
                    }
                }
            }
            // The Dockerfile is always sent, even if a rule excludes it: the
            // daemon resolves `-f` against the context.
            let is_dockerfile = dockerfile == Some(relative.as_path());
            if is_dockerfile
                || ignore.patterns.is_empty()
                || !ignore.ignored(&relative.to_string_lossy(), is_dir)
            {
                entries.push(relative);
            }
            if entry_cap.is_some_and(|cap| entries.len() > cap) {
                bail!("Too many files in the build context; add ignore rules");
            }
        }
    }
    entries.sort();
    Ok(Selection { entries })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ignored(raw: &str, path: &str, is_dir: bool) -> bool {
        Ignore::parse(raw).ignored(path, is_dir)
    }

    #[test]
    fn simple_names_match_at_any_depth() {
        assert!(ignored("node_modules\n", "node_modules", true));
        assert!(ignored("node_modules\n", "web/node_modules", true));
        assert!(ignored("*.log\n", "a/b/run.log", false));
        assert!(!ignored("*.log\n", "a/b/run.txt", false));
    }

    #[test]
    fn double_star_spans_segments_and_single_star_does_not() {
        assert!(ignored("target/**\n", "target/debug/x", false));
        assert!(ignored("**/tmp\n", "a/b/tmp", true));
        assert!(!ignored("a/*/c\n", "a/b/d/c", false));
        assert!(ignored("a/**/c\n", "a/b/d/c", false));
    }

    #[test]
    fn trailing_slash_is_directory_only() {
        assert!(ignored("cache/\n", "cache", true));
        assert!(ignored("cache/\n", "cache/blob", false));
        assert!(!ignored("cache/\n", "cache", false));
    }

    #[test]
    fn negation_and_last_match_wins() {
        let rules = "*.log\n!keep.log\n";
        assert!(ignored(rules, "drop.log", false));
        assert!(!ignored(rules, "keep.log", false));
        // A directory rule excludes contents; a later exception restores one.
        let rules = "build/\n!build/keep.txt\n";
        assert!(ignored(rules, "build/other.txt", false));
        assert!(!ignored(rules, "build/keep.txt", false));
    }

    #[test]
    fn comments_blanks_and_anchors() {
        let rules = "# comment\n\n  \n/root.txt\n";
        assert!(ignored(rules, "root.txt", false));
        assert!(!ignored(rules, "sub/root.txt", false));
    }

    #[test]
    fn question_mark_matches_one_character_not_one_byte() {
        assert!(ignored("caf?\n", "café", false));
        assert!(ignored("?.log\n", "é.log", false));
        assert!(!ignored("?\n", "éé", false));
        assert!(ignored("*é*\n", "xéy", false));
        assert!(!ignored("*é*\n", "xey", false));
    }

    #[test]
    fn capped_selection_counts_raw_files_and_stops_at_the_cap() {
        let dir = std::env::temp_dir().join(format!("kiln-context-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("nested")).unwrap();
        fs::create_dir_all(dir.join(".git/objects")).unwrap();
        fs::create_dir_all(dir.join(".kiln")).unwrap();
        fs::write(dir.join("a.txt"), vec![b'x'; 10]).unwrap();
        fs::write(dir.join("nested/b.txt"), vec![b'y'; 20]).unwrap();
        // The cap counts files before ignore rules: a.txt is ignored below
        // but its 10 bytes still count, for a raw total of exactly 30.
        let ignore = Ignore::parse("a.txt\n");
        assert!(select_capped(&dir, None, &ignore, Some(30)).is_ok());
        let error = select_capped(&dir, None, &ignore, Some(29)).unwrap_err();
        assert!(format!("{error:#}").contains("larger than"), "{error:#}");
        // Skipped state never counts, however large it grows.
        fs::write(dir.join(".git/objects/pack"), vec![b'z'; 1000]).unwrap();
        fs::write(dir.join(".kiln/disk"), vec![b'k'; 1000]).unwrap();
        assert!(select_capped(&dir, None, &ignore, Some(30)).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_selection_skips_only_git_and_counts_toward_the_cap() {
        let dir = std::env::temp_dir().join(format!("kiln-context-proj-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::create_dir_all(dir.join(".kiln")).unwrap();
        fs::write(dir.join("a.txt"), vec![b'x'; 10]).unwrap();
        fs::write(dir.join(".git/pack"), vec![b'z'; 1000]).unwrap();
        fs::write(dir.join(".kiln/data"), vec![b'k'; 20]).unwrap();
        // `.kiln` is staged for a Compose project (it is not build state
        // inside a project tree) but still counts toward the raw cap, while
        // `.git` is neither staged nor counted: raw total is 30.
        let selection = select_project(&dir, 30).unwrap();
        let names: Vec<String> = selection
            .entries
            .iter()
            .map(|entry| entry.to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&".kiln/data".to_owned()), "{names:?}");
        assert!(
            !names.iter().any(|name| name.starts_with(".git")),
            "{names:?}"
        );
        let error = select_project(&dir, 29).unwrap_err();
        assert!(
            format!("{error:#}").contains("Compose project is larger than"),
            "{error:#}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn selection_skips_state_and_applies_rules() {
        let dir = std::env::temp_dir().join(format!("kiln-context-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join(".kiln")).unwrap();
        fs::create_dir_all(dir.join("node_modules/x")).unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(dir.join("Dockerfile"), "FROM scratch").unwrap();
        fs::write(dir.join(".kiln/key"), "secret").unwrap();
        fs::write(dir.join("node_modules/x/index.js"), "x").unwrap();
        fs::write(dir.join(".dockerignore"), "node_modules\n").unwrap();
        let ignore = Ignore::load(&dir).unwrap();
        let selection = select(&dir, Some(Path::new("Dockerfile")), &ignore).unwrap();
        let names: Vec<String> = selection
            .entries
            .iter()
            .map(|entry| entry.to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"Dockerfile".to_owned()));
        assert!(names.contains(&"src/main.rs".to_owned()));
        assert!(!names.iter().any(|name| name.starts_with(".kiln")));
        assert!(!names.iter().any(|name| name.starts_with("node_modules")));
        assert_eq!(
            selection.nul_list().iter().filter(|b| **b == 0).count(),
            names.len()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "microbenchmark, run explicitly"]
    fn bench_selection_and_matching() {
        use std::time::Instant;
        let dir = std::env::temp_dir().join(format!("kiln-bench-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in 0..200 {
            let sub = dir.join(format!("pkg{d:03}/src/nested"));
            fs::create_dir_all(&sub).unwrap();
            for f in 0..50 {
                fs::write(sub.join(format!("file{f:02}.rs")), b"x").unwrap();
            }
            fs::write(dir.join(format!("pkg{d:03}/node_modules.log")), b"x").unwrap();
        }
        fs::create_dir_all(dir.join("node_modules/x")).unwrap();
        fs::write(dir.join("node_modules/x/index.js"), "x").unwrap();
        fs::write(
            dir.join(".dockerignore"),
            "*.log\nnode_modules\n**/*.tmp\ntarget/**\n!keep.log\n",
        )
        .unwrap();
        let ignore = Ignore::load(&dir).unwrap();
        // Matcher throughput over representative paths.
        let paths = [
            "pkg042/src/nested/file07.rs",
            "pkg199/node_modules.log",
            "node_modules/x/index.js",
            "a/b/c/d/e/f/g/h/file.rs",
            "target/debug/build/xyz/out.o",
        ];
        let start = Instant::now();
        let mut hits = 0usize;
        for _ in 0..20_000 {
            for p in paths {
                hits += usize::from(ignore.ignored(p, false));
            }
        }
        eprintln!("ignored x100k: {:?} hits={hits}", start.elapsed());
        // Full selection walk (10k files, 200 package dirs).
        for _ in 0..3 {
            let start = Instant::now();
            let sel = select(&dir, Some(Path::new("Dockerfile")), &ignore).unwrap();
            eprintln!(
                "select x1 ({} entries): {:?}",
                sel.entries.len(),
                start.elapsed()
            );
            let start = Instant::now();
            for _ in 0..100 {
                std::hint::black_box(sel.nul_list());
            }
            eprintln!("nul_list x100: {:?}", start.elapsed());
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
