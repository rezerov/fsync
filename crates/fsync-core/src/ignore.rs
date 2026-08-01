//! Sync scope: which paths are part of the shared state.
//!
//! This is deliberately **independent of `.gitignore`** (design `02` §8): the two
//! answer different questions. `.gitignore` decides what goes in git history;
//! fsync's scope decides what is part of the live shared state. They differ in
//! both directions — `.env` is usually gitignored but *should* sync, while
//! `node_modules/` and `target/` are regenerable and should *not*.
//!
//! Rules come from two places, later winning over earlier:
//!
//! 1. A built-in [`DEFAULT_DENY`] list of heavy, regenerable artifacts.
//! 2. An `.fsyncignore` file at the repo root, using gitignore-style syntax.
//!
//! Supported syntax (a practical subset of gitignore):
//!
//! - `#` comments and blank lines are skipped.
//! - `name` matches that basename at any depth.
//! - `dir/` matches only directories (and everything beneath them).
//! - `a/b` (contains a slash) anchors to the repo root.
//! - `*` and `?` wildcards; `*` does not cross `/`.
//! - `**` matches across directory separators.
//! - `!pattern` negates — re-including something a previous rule excluded.

use serde::{Deserialize, Serialize};

/// Built-in denylist: heavy, regenerable, or machine-local artifacts.
///
/// Overridable — a negation in `.fsyncignore` (e.g. `!dist/`) re-includes.
pub const DEFAULT_DENY: &[&str] = &[
    // Dependency and build output
    "node_modules/",
    "target/",
    "dist/",
    "build/",
    "out/",
    ".next/",
    ".nuxt/",
    ".turbo/",
    ".parcel-cache/",
    ".gradle/",
    // Python
    ".venv/",
    "venv/",
    "__pycache__/",
    "*.pyc",
    ".mypy_cache/",
    ".pytest_cache/",
    ".ruff_cache/",
    // Coverage / logs / temp
    "coverage/",
    "*.log",
    "*.tmp",
    "*.swp",
    "*.swo",
    "*~",
    // OS noise
    ".DS_Store",
    "Thumbs.db",
    // Editor/IDE local state
    ".idea/",
    ".vscode/",
    // fsync's own scratch
    "*.fsync-tmp",
];

/// The name of the per-repo ignore file.
pub const IGNORE_FILE: &str = ".fsyncignore";

/// One parsed rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Rule {
    /// The pattern with any `!` / trailing `/` markers stripped.
    pattern: String,
    /// Whether this rule re-includes rather than excludes.
    negated: bool,
    /// Whether this rule only matches directories.
    dir_only: bool,
    /// Whether the pattern is anchored to the repo root (contained a slash).
    anchored: bool,
}

/// A compiled set of ignore rules, evaluated in order (last match wins).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct IgnoreSet {
    rules: Vec<Rule>,
}

impl IgnoreSet {
    /// An empty set that ignores nothing.
    pub fn empty() -> Self {
        IgnoreSet::default()
    }

    /// The built-in defaults only.
    pub fn defaults() -> Self {
        let mut set = IgnoreSet::empty();
        set.add_lines(&DEFAULT_DENY.join("\n"));
        set
    }

    /// Defaults plus the contents of an `.fsyncignore` file (which may negate
    /// defaults, since later rules win).
    pub fn with_file_contents(contents: &str) -> Self {
        let mut set = IgnoreSet::defaults();
        set.add_lines(contents);
        set
    }

    /// Parse and append rules from newline-separated text.
    pub fn add_lines(&mut self, contents: &str) {
        for raw in contents.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, rest) = match line.strip_prefix('!') {
                Some(r) => (true, r.trim()),
                None => (false, line),
            };
            if rest.is_empty() {
                continue;
            }
            let (dir_only, rest) = match rest.strip_suffix('/') {
                Some(r) => (true, r),
                None => (false, rest),
            };
            // A slash anywhere except a trailing one anchors the pattern.
            let anchored = rest.contains('/');
            let pattern = rest.trim_start_matches('/').to_string();
            if pattern.is_empty() {
                continue;
            }
            self.rules.push(Rule { pattern, negated, dir_only, anchored });
        }
    }

    /// Whether `path` (a repo-relative, `/`-separated path) is ignored.
    ///
    /// `is_dir` lets `dir/`-style rules apply. Note that a file inside an ignored
    /// directory is also ignored — callers that walk trees should prune ignored
    /// directories, but [`is_ignored`](Self::is_ignored) also checks ancestors so
    /// it is correct even when called on a leaf directly.
    pub fn is_ignored(&self, path: &str, is_dir: bool) -> bool {
        // Check the path itself and each ancestor directory: if any ancestor is
        // ignored (and not re-included), the path is ignored.
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.is_empty() {
            return false;
        }

        let mut ignored = false;
        for depth in 0..segments.len() {
            let partial = segments[..=depth].join("/");
            // Every prefix except the last refers to a directory.
            let partial_is_dir = depth + 1 < segments.len() || is_dir;
            if let Some(decision) = self.decide(&partial, partial_is_dir) {
                ignored = decision;
            }
            // An ignored ancestor still allows a later negation to re-include a
            // deeper path, so we keep walking rather than returning early.
        }
        ignored
    }

    /// Apply all rules to exactly this path, returning the last match's verdict
    /// (`true` = ignore, `false` = re-include), or `None` if nothing matched.
    fn decide(&self, path: &str, is_dir: bool) -> Option<bool> {
        let mut verdict = None;
        for rule in &self.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            let hit = if rule.anchored {
                glob_match(&rule.pattern, path)
            } else {
                // Unanchored: match the basename, or any trailing path segment run.
                let base = path.rsplit('/').next().unwrap_or(path);
                glob_match(&rule.pattern, base) || glob_match(&rule.pattern, path)
            };
            if hit {
                verdict = Some(!rule.negated);
            }
        }
        verdict
    }
}

/// Glob matcher supporting `*`, `?`, and `**`.
///
/// `*` matches any run of characters except `/`; `**` matches across `/`.
/// Implemented as a straightforward backtracking matcher over byte slices, which
/// is more than fast enough for per-path checks and avoids a regex dependency.
fn glob_match(pattern: &str, text: &str) -> bool {
    match_here(pattern.as_bytes(), text.as_bytes())
}

fn match_here(p: &[u8], t: &[u8]) -> bool {
    if p.is_empty() {
        return t.is_empty();
    }
    // `**` — match across separators.
    if p.starts_with(b"**") {
        let rest = &p[2..];
        // `**/` may also match zero directories.
        let rest = if rest.starts_with(b"/") {
            if match_here(&rest[1..], t) {
                return true;
            }
            rest
        } else {
            rest
        };
        for i in 0..=t.len() {
            if match_here(rest, &t[i..]) {
                return true;
            }
        }
        return false;
    }
    match p[0] {
        b'*' => {
            // Match any run not crossing '/'.
            for i in 0..=t.len() {
                if match_here(&p[1..], &t[i..]) {
                    return true;
                }
                if i < t.len() && t[i] == b'/' {
                    break;
                }
            }
            false
        }
        b'?' => {
            if t.is_empty() || t[0] == b'/' {
                false
            } else {
                match_here(&p[1..], &t[1..])
            }
        }
        c => {
            if t.is_empty() || t[0] != c {
                false
            } else {
                match_here(&p[1..], &t[1..])
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_basics() {
        assert!(glob_match("foo", "foo"));
        assert!(!glob_match("foo", "foobar"));
        assert!(glob_match("*.log", "server.log"));
        assert!(!glob_match("*.log", "logs/server.log"), "* must not cross a slash");
        assert!(glob_match("**/*.log", "logs/deep/server.log"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "ac"));
    }

    #[test]
    fn defaults_ignore_heavy_artifacts() {
        let set = IgnoreSet::defaults();
        assert!(set.is_ignored("node_modules", true));
        assert!(set.is_ignored("node_modules/react/index.js", false));
        assert!(set.is_ignored("target", true));
        assert!(set.is_ignored("target/debug/binary", false));
        assert!(set.is_ignored("sub/project/dist", true));
        assert!(set.is_ignored(".DS_Store", false));
        assert!(set.is_ignored("logs/app.log", false));
        assert!(set.is_ignored("__pycache__/mod.pyc", false));
    }

    #[test]
    fn defaults_allow_normal_source_and_env() {
        let set = IgnoreSet::defaults();
        assert!(!set.is_ignored("src/main.rs", false));
        assert!(!set.is_ignored("README.md", false));
        // .env is deliberately synced: gitignored != fsync-ignored.
        assert!(!set.is_ignored(".env", false));
        assert!(!set.is_ignored("config/.env.local", false));
    }

    #[test]
    fn user_file_can_add_rules() {
        let set = IgnoreSet::with_file_contents("secrets.txt\n*.bak\n");
        assert!(set.is_ignored("secrets.txt", false));
        assert!(set.is_ignored("deep/dir/secrets.txt", false));
        assert!(set.is_ignored("notes.bak", false));
        assert!(!set.is_ignored("notes.txt", false));
    }

    #[test]
    fn negation_re_includes() {
        // Re-include a directory the defaults exclude.
        let set = IgnoreSet::with_file_contents("!dist/\n");
        assert!(!set.is_ignored("dist", true));
        assert!(!set.is_ignored("dist/app.js", false));
    }

    #[test]
    fn negation_of_a_file_inside_ignored_dir() {
        let mut set = IgnoreSet::empty();
        set.add_lines("build/\n!build/keep.txt\n");
        assert!(set.is_ignored("build", true));
        assert!(set.is_ignored("build/other.txt", false));
        assert!(!set.is_ignored("build/keep.txt", false), "explicit negation wins");
    }

    #[test]
    fn anchored_vs_unanchored() {
        let mut set = IgnoreSet::empty();
        set.add_lines("/root-only.txt\nanywhere.txt\n");
        assert!(set.is_ignored("root-only.txt", false));
        assert!(!set.is_ignored("sub/root-only.txt", false), "anchored rule is root-relative");
        assert!(set.is_ignored("anywhere.txt", false));
        assert!(set.is_ignored("sub/dir/anywhere.txt", false));
    }

    #[test]
    fn comments_and_blank_lines_ignored() {
        let mut set = IgnoreSet::empty();
        set.add_lines("# a comment\n\n   \nreal.txt\n");
        assert!(set.is_ignored("real.txt", false));
        assert!(!set.is_ignored("# a comment", false));
    }

    #[test]
    fn dir_only_rules_do_not_match_files() {
        let mut set = IgnoreSet::empty();
        set.add_lines("cache/\n");
        assert!(set.is_ignored("cache", true));
        assert!(!set.is_ignored("cache", false), "trailing slash means directories only");
        assert!(set.is_ignored("cache/data.bin", false), "contents of an ignored dir are ignored");
    }

    #[test]
    fn empty_set_ignores_nothing() {
        let set = IgnoreSet::empty();
        assert!(!set.is_ignored("node_modules/x", false));
        assert!(!set.is_ignored("anything", true));
    }
}
