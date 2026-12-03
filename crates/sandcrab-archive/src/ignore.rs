//! Ignore rules of a synced mount: glob patterns matched against the path relative to the
//! mount root.
//!
//! - `*` and `?` do not cross a `/`; `**` does (`**/node_modules/` matches at any depth,
//!   `node_modules/` only at the root).
//! - A trailing `/` means "a directory, and everything in it". Without it the pattern matches
//!   an entry of any type; a matched directory is skipped with everything in it too.
//! - The default is the empty set: nothing is ignored.
//!
//! The same set is applied by the packer, by the unpacker and by the host's mirror apply, so
//! an ignored path travels in neither direction and is left alone where it already exists.
//!
//! Matching is by bytes. A filesystem that folds case or normalises Unicode sees fewer
//! distinct names than that, so the host's mirror apply also refuses a name that is another
//! spelling of an existing or ignored one (`sandcrab_core::sync`).

use std::path::Path;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::{Error, Result};

/// Most patterns one set may hold, and the longest pattern in bytes: the wire's caps.
pub use sandcrab_protocol::sync::{MAX_IGNORE_PATTERN_LEN, MAX_IGNORE_PATTERNS};

/// A compiled list of ignore patterns.
#[derive(Debug, Clone)]
pub struct IgnoreSet {
    /// Patterns without a trailing `/`: any entry type.
    any: GlobSet,
    /// Patterns with a trailing `/` (stripped): directories only.
    dirs: GlobSet,
    /// `any` and `dirs` again, matching without regard to case
    /// ([`Self::matches_ignoring_case`]).
    any_caseless: GlobSet,
    dirs_caseless: GlobSet,
    patterns: Vec<String>,
}

impl Default for IgnoreSet {
    fn default() -> Self {
        Self::empty()
    }
}

impl IgnoreSet {
    /// The set that ignores nothing.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            any: GlobSet::empty(),
            dirs: GlobSet::empty(),
            any_caseless: GlobSet::empty(),
            dirs_caseless: GlobSet::empty(),
            patterns: Vec::new(),
        }
    }

    /// Compile `patterns`. Refuses an empty pattern, one that starts with `/` (paths are
    /// relative, so it could never match), a NUL byte, and anything `globset` cannot parse.
    pub fn new<I, S>(patterns: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut any = GlobSetBuilder::new();
        let mut dirs = GlobSetBuilder::new();
        let mut any_caseless = GlobSetBuilder::new();
        let mut dirs_caseless = GlobSetBuilder::new();
        let mut kept = Vec::new();
        for p in patterns {
            let p = p.as_ref();
            if kept.len() == MAX_IGNORE_PATTERNS {
                return Err(Error::InvalidPattern(format!(
                    "more than {MAX_IGNORE_PATTERNS} patterns"
                )));
            }
            if p.len() > MAX_IGNORE_PATTERN_LEN {
                return Err(Error::InvalidPattern(format!(
                    "a pattern is longer than {MAX_IGNORE_PATTERN_LEN} bytes"
                )));
            }
            let (body, dir_only) = match p.strip_suffix('/') {
                Some(b) => (b, true),
                None => (p, false),
            };
            if body.is_empty() || body.ends_with('/') {
                return Err(Error::InvalidPattern(format!("`{p}` names no path")));
            }
            if body.starts_with('/') {
                return Err(Error::InvalidPattern(format!(
                    "`{p}` is absolute; patterns are relative to the mount root"
                )));
            }
            if body.contains('\0') {
                return Err(Error::InvalidPattern("a pattern contains NUL".into()));
            }
            let build = |caseless: bool| {
                GlobBuilder::new(body)
                    .literal_separator(true)
                    .backslash_escape(true)
                    .case_insensitive(caseless)
                    .build()
                    .map_err(|e| Error::InvalidPattern(e.to_string()))
            };
            if dir_only {
                dirs.add(build(false)?);
                dirs_caseless.add(build(true)?);
            } else {
                any.add(build(false)?);
                any_caseless.add(build(true)?);
            }
            kept.push(p.to_owned());
        }
        Ok(Self {
            any: any
                .build()
                .map_err(|e| Error::InvalidPattern(e.to_string()))?,
            dirs: dirs
                .build()
                .map_err(|e| Error::InvalidPattern(e.to_string()))?,
            any_caseless: any_caseless
                .build()
                .map_err(|e| Error::InvalidPattern(e.to_string()))?,
            dirs_caseless: dirs_caseless
                .build()
                .map_err(|e| Error::InvalidPattern(e.to_string()))?,
            patterns: kept,
        })
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// The patterns as given (to send to the other side).
    #[must_use]
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Does a pattern match `rel` itself? For a walk that prunes matched directories, so
    /// the ancestors of `rel` are known not to match.
    #[must_use]
    pub fn matches(&self, rel: &Path, is_dir: bool) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        self.any.is_match(rel) || (is_dir && self.dirs.is_match(rel))
    }

    /// [`Self::matches`] without regard to letter case. Matching is by bytes everywhere
    /// else; this is for a receiver whose filesystem treats `.GIT` and `.git` as one name, so
    /// that it can refuse a name that reaches an ignored path only there.
    #[must_use]
    pub fn matches_ignoring_case(&self, rel: &Path, is_dir: bool) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        self.any_caseless.is_match(rel) || (is_dir && self.dirs_caseless.is_match(rel))
    }

    /// Does a pattern match `rel` or one of its parent directories? For paths that do not
    /// come from a pruning walk (archive entries).
    #[must_use]
    pub fn matches_or_beneath(&self, rel: &Path, is_dir: bool) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        // `ancestors` yields `rel`, its parents, then the empty path.
        rel.ancestors()
            .skip(1)
            .filter(|a| !a.as_os_str().is_empty())
            .any(|a| self.matches(a, true))
            || self.matches(rel, is_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(p: &[&str]) -> IgnoreSet {
        IgnoreSet::new(p).unwrap()
    }

    #[test]
    fn matching_is_by_bytes_unless_asked_to_ignore_case() {
        let s = set(&[".git/", "**/node_modules/", "*.log"]);
        for (path, is_dir) in [
            (".GIT", true),
            ("web/Node_Modules", true),
            ("ERROR.LOG", false),
        ] {
            assert!(!s.matches(Path::new(path), is_dir), "{path}");
            assert!(s.matches_ignoring_case(Path::new(path), is_dir), "{path}");
        }
        assert!(s.matches_ignoring_case(Path::new(".git"), true));
        // Still a directory-only pattern, and still no match across a `/`.
        assert!(!s.matches_ignoring_case(Path::new(".GIT"), false));
        assert!(!s.matches_ignoring_case(Path::new("a/ERROR.TXT"), false));
        assert!(!IgnoreSet::empty().matches_ignoring_case(Path::new(".GIT"), true));
    }

    #[test]
    fn empty_set_ignores_nothing() {
        let s = IgnoreSet::default();
        assert!(s.is_empty());
        assert!(!s.matches(Path::new("node_modules"), true));
        assert!(!s.matches_or_beneath(Path::new("a/b"), false));
    }

    #[test]
    fn trailing_slash_is_directories_only() {
        let s = set(&["node_modules/", "target"]);
        assert!(s.matches(Path::new("node_modules"), true));
        assert!(!s.matches(Path::new("node_modules"), false), "a file");
        assert!(s.matches(Path::new("target"), true));
        assert!(s.matches(Path::new("target"), false));
        assert_eq!(s.patterns(), ["node_modules/", "target"]);
    }

    #[test]
    fn patterns_are_anchored_at_the_root() {
        let s = set(&["node_modules/", "*.log", "**/.venv/", "build/**/*.o"]);
        assert!(!s.matches(Path::new("web/node_modules"), true));
        assert!(s.matches(Path::new("a.log"), false));
        assert!(!s.matches(Path::new("logs/a.log"), false), "`*` stops at /");
        assert!(s.matches(Path::new(".venv"), true));
        assert!(s.matches(Path::new("svc/api/.venv"), true));
        assert!(s.matches(Path::new("build/x/y/z.o"), false));
        assert!(!s.matches(Path::new("build"), true));
    }

    #[test]
    fn beneath_an_ignored_directory() {
        let s = set(&["node_modules/", "**/cache"]);
        assert!(s.matches_or_beneath(Path::new("node_modules/a/b.js"), false));
        assert!(s.matches_or_beneath(Path::new("node_modules"), true));
        assert!(!s.matches_or_beneath(Path::new("node_modules"), false));
        assert!(s.matches_or_beneath(Path::new("x/cache/y"), false));
        assert!(!s.matches_or_beneath(Path::new("src/node_modules.rs"), false));
    }

    #[test]
    fn refuses_bad_patterns() {
        for bad in ["", "/", "/abs", "a//", "a\0b", "[", "{a"] {
            assert!(
                matches!(IgnoreSet::new([bad]), Err(Error::InvalidPattern(_))),
                "{bad:?}"
            );
        }
        let many = vec!["a"; MAX_IGNORE_PATTERNS + 1];
        assert!(IgnoreSet::new(&many).is_err());
        assert!(IgnoreSet::new(&many[1..]).is_ok());
        assert!(IgnoreSet::new(["a".repeat(MAX_IGNORE_PATTERN_LEN + 1)]).is_err());
    }
}
