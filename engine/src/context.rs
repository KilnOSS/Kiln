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
            patterns.push(Pattern {
                negated,
                dir_only,
                segments,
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
        let path: Vec<&str> = relative.split('/').collect();
        let mut ignored = false;
        for pattern in &self.patterns {
            let hit = if pattern.dir_only {
                let last = if is_dir { path.len() } else { path.len() - 1 };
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

/// Match one path segment: `*` and `?` only, never `/`.
fn match_segment(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    // Classic wildcard backtracking, iterative to keep a long name cheap.
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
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
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// Match path segments, with `**` spanning zero or more of them.
fn match_path(pattern: &[String], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((head, rest)) if head == "**" => {
            (0..=path.len()).any(|skip| match_path(rest, &path[skip..]))
        }
        Some((head, rest)) => match path.split_first() {
            Some((first, tail)) => match_segment(head, first) && match_path(rest, tail),
            None => false,
        },
    }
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
    pub(crate) fn nul_list(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for entry in &self.entries {
            out.extend_from_slice(entry.as_os_str().as_encoded_bytes());
            out.push(0);
        }
        out
    }
}

/// Walk the context once, sorted, applying the ignore rules. Symlinks are kept
/// as links (never followed here); sockets, FIFOs and devices are skipped.
pub(crate) fn select(
    context: &Path,
    dockerfile: Option<&Path>,
    ignore: &Ignore,
) -> Result<Selection> {
    let mut entries = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(dir) = stack.pop() {
        let absolute = context.join(&dir);
        let mut children = fs::read_dir(&absolute)
            .with_context(|| format!("Could not read {}", absolute.display()))?
            .collect::<std::io::Result<Vec<_>>>()
            .with_context(|| format!("Could not read {}", absolute.display()))?;
        children.sort_by_key(|child| child.file_name());
        for child in children {
            let name = child.file_name();
            if name == ".git" || name == ".kiln" {
                continue;
            }
            let relative = dir.join(&name);
            let metadata = fs::symlink_metadata(child.path())
                .with_context(|| format!("Could not read {}", relative.display()))?;
            let kind = metadata.file_type();
            let is_dir = kind.is_dir();
            if !is_dir && !kind.is_file() && !kind.is_symlink() {
                continue;
            }
            if is_dir {
                stack.push(relative.clone());
            }
            // The Dockerfile is always sent, even if a rule excludes it: the
            // daemon resolves `-f` against the context.
            let is_dockerfile = dockerfile == Some(relative.as_path());
            let text = relative.to_string_lossy();
            if is_dockerfile || !ignore.ignored(&text, is_dir) {
                entries.push(relative);
            }
            if entries.len() > MAX_ENTRIES {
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
}
