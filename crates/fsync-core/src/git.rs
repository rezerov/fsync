//! Git coexistence.
//!
//! Byte-syncing a `.git/` directory corrupts repositories — this is the default
//! outcome, not an edge case (design `01-prior-art.md`, `02` §1). A generic
//! syncer races `git gc`, interleaves half-written refs, and clobbers
//! `.git/index` while git is mid-operation.
//!
//! fsync therefore classifies every path inside `.git/` and treats each class by
//! its nature ([`GitPathClass`]):
//!
//! | Class | Examples | Rule |
//! |---|---|---|
//! | [`Immutable`](GitPathClass::Immutable) | `objects/ab/cdef…`, `objects/pack/*.pack` | **Union-sync by hash.** Content-addressed and write-once, so two machines that create the same object create the same bytes. Never conflicts. |
//! | [`Ref`](GitPathClass::Ref) | `HEAD`, `refs/heads/main`, `packed-refs` | **Compare-and-swap.** A mutable pointer; last-writer-wins would silently drop commits, so ref advances must be atomic and divergence must surface. |
//! | [`Local`](GitPathClass::Local) | `index`, `*.lock`, `logs/`, `config`, `FETCH_HEAD` | **Never synced.** Machine-specific state; syncing it is precisely what corrupts repos. |
//!
//! In addition, [`operation_in_progress`] detects when git is mid-operation
//! (merge, rebase, bisect, cherry-pick, or holding a lock). While an operation is
//! in progress the daemon **quiesces**: it does not sync the repo, because the
//! working tree and `.git` are transiently inconsistent.
//!
//! This module is pure path/state classification with no I/O beyond simple
//! existence checks, which keeps it exhaustively testable.

use std::path::Path;

/// How a path inside `.git/` must be synchronized.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GitPathClass {
    /// Content-addressed, write-once objects: safe to union-sync by hash.
    Immutable,
    /// Mutable pointers (refs, HEAD, packed-refs): require compare-and-swap.
    Ref,
    /// Machine-local state (index, locks, logs, config): never synced.
    Local,
}

/// The name of a git control directory.
pub const GIT_DIR: &str = ".git";

/// Whether `path` (repo-relative, `/`-separated) is inside a `.git` directory.
pub fn is_git_path(path: &str) -> bool {
    path == GIT_DIR
        || path.starts_with(".git/")
        || path.contains("/.git/")
        || path.ends_with("/.git")
}

/// The portion of `path` after the `.git/` component, if any.
fn git_relative(path: &str) -> Option<&str> {
    if let Some(rest) = path.strip_prefix(".git/") {
        return Some(rest);
    }
    if let Some(idx) = path.find("/.git/") {
        return Some(&path[idx + "/.git/".len()..]);
    }
    None
}

/// Classify a path inside `.git/`.
///
/// Returns `None` if the path is not inside a git directory. The `.git`
/// directory entry itself classifies as [`GitPathClass::Local`].
pub fn classify(path: &str) -> Option<GitPathClass> {
    if !is_git_path(path) {
        return None;
    }
    let rest = match git_relative(path) {
        Some(r) => r,
        // The `.git` directory entry itself.
        None => return Some(GitPathClass::Local),
    };

    // Anything that is a lock is always local, wherever it appears.
    if rest.ends_with(".lock") {
        return Some(GitPathClass::Local);
    }

    // Objects are immutable and content-addressed. Packfiles and their indexes
    // are also write-once (repacking creates new files rather than mutating).
    if rest.starts_with("objects/") {
        // `objects/info/*` is regenerable local bookkeeping.
        if rest.starts_with("objects/info/") {
            return Some(GitPathClass::Local);
        }
        return Some(GitPathClass::Immutable);
    }

    // Mutable pointers.
    if rest == "HEAD" || rest == "packed-refs" || rest.starts_with("refs/") {
        return Some(GitPathClass::Ref);
    }

    // Everything else in .git is machine-local: index, config, logs/ (reflog),
    // FETCH_HEAD, ORIG_HEAD, MERGE_HEAD, hooks, worktrees, shallow, etc.
    Some(GitPathClass::Local)
}

/// Whether a `.git/` path should be synced at all (objects and refs are; local
/// state is not).
///
/// This answers the question for **files**. Directory traversal must use
/// [`should_descend`] instead: `.git` itself is classified [`GitPathClass::Local`]
/// (we never sync the directory entry), yet a walker must still descend into it
/// to reach the objects and refs that *do* sync.
pub fn should_sync(path: &str) -> bool {
    match classify(path) {
        Some(GitPathClass::Immutable) | Some(GitPathClass::Ref) => true,
        Some(GitPathClass::Local) => false,
        // Not a git path: normal working-tree file, synced by the usual rules.
        None => true,
    }
}

/// Whether a directory inside (or equal to) `.git` is worth walking into.
///
/// Only the subtrees that contain syncable state are traversed — `objects/` and
/// `refs/` — plus `.git` itself as their parent. Everything else (`logs/`,
/// `hooks/`, `worktrees/`, …) is pruned wholesale, which is both correct and
/// much cheaper than visiting every file only to reject it.
pub fn should_descend(path: &str) -> bool {
    if !is_git_path(path) {
        return true;
    }
    let rest = match git_relative(path) {
        // The `.git` directory itself: descend to reach objects/refs.
        None => return true,
        Some(r) => r,
    };
    let head = rest.split('/').next().unwrap_or("");
    matches!(head, "objects" | "refs")
        // `objects/info` holds regenerable local bookkeeping.
        && !rest.starts_with("objects/info")
}

/// Whether `root` contains a git repository (a `.git` directory or file — the
/// latter appears in worktrees and submodules).
pub fn is_repo(root: &Path) -> bool {
    root.join(GIT_DIR).exists()
}

/// Sentinel files that indicate an in-flight git operation. While any of these
/// exist the repository is transiently inconsistent and fsync must stand down.
const OPERATION_SENTINELS: &[&str] = &[
    "MERGE_HEAD",        // merge in progress
    "RESOLVE_UNDO",      // conflict resolution
    "CHERRY_PICK_HEAD",  // cherry-pick
    "REVERT_HEAD",       // revert
    "BISECT_LOG",        // bisect
    "rebase-merge",      // interactive rebase (directory)
    "rebase-apply",      // am / rebase (directory)
    "index.lock",        // any command holding the index
    "HEAD.lock",         // ref update in flight
];

/// Whether a git operation is currently in progress in the repo at `root`.
///
/// When true, the caller should **quiesce**: skip syncing this repo until the
/// operation completes, so we never capture a half-applied checkout, rebase, or
/// merge (design `02` §1.3).
pub fn operation_in_progress(root: &Path) -> bool {
    let git_dir = root.join(GIT_DIR);
    if !git_dir.is_dir() {
        return false;
    }
    OPERATION_SENTINELS.iter().any(|name| git_dir.join(name).exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_git_paths() {
        assert!(is_git_path(".git"));
        assert!(is_git_path(".git/HEAD"));
        assert!(is_git_path("sub/project/.git/HEAD"));
        assert!(is_git_path("sub/project/.git"));
        assert!(!is_git_path("src/main.rs"));
        assert!(!is_git_path(".gitignore"), "similar prefix must not match");
        assert!(!is_git_path(".github/workflows/ci.yml"));
    }

    #[test]
    fn objects_are_immutable() {
        assert_eq!(classify(".git/objects/ab/cdef123456"), Some(GitPathClass::Immutable));
        assert_eq!(classify(".git/objects/pack/pack-abc.pack"), Some(GitPathClass::Immutable));
        assert_eq!(classify(".git/objects/pack/pack-abc.idx"), Some(GitPathClass::Immutable));
        assert_eq!(classify("nested/.git/objects/00/ff"), Some(GitPathClass::Immutable));
    }

    #[test]
    fn refs_and_head_are_cas() {
        assert_eq!(classify(".git/HEAD"), Some(GitPathClass::Ref));
        assert_eq!(classify(".git/refs/heads/main"), Some(GitPathClass::Ref));
        assert_eq!(classify(".git/refs/tags/v1.0"), Some(GitPathClass::Ref));
        assert_eq!(classify(".git/packed-refs"), Some(GitPathClass::Ref));
    }

    #[test]
    fn local_state_is_never_synced() {
        for p in [
            ".git/index",
            ".git/config",
            ".git/logs/HEAD",
            ".git/logs/refs/heads/main",
            ".git/FETCH_HEAD",
            ".git/ORIG_HEAD",
            ".git/COMMIT_EDITMSG",
            ".git/hooks/pre-commit",
            ".git/objects/info/packs",
            ".git/shallow",
        ] {
            assert_eq!(classify(p), Some(GitPathClass::Local), "{p} must be local-only");
            assert!(!should_sync(p), "{p} must not sync");
        }
    }

    #[test]
    fn locks_are_always_local_even_over_refs() {
        // A ref lock lives under refs/ but must never sync.
        assert_eq!(classify(".git/refs/heads/main.lock"), Some(GitPathClass::Local));
        assert_eq!(classify(".git/index.lock"), Some(GitPathClass::Local));
        assert_eq!(classify(".git/HEAD.lock"), Some(GitPathClass::Local));
        assert!(!should_sync(".git/refs/heads/main.lock"));
    }

    #[test]
    fn the_git_dir_itself_is_local() {
        assert_eq!(classify(".git"), Some(GitPathClass::Local));
        assert_eq!(classify("sub/.git"), Some(GitPathClass::Local));
    }

    #[test]
    fn non_git_paths_are_unclassified_and_sync() {
        assert_eq!(classify("src/main.rs"), None);
        assert!(should_sync("src/main.rs"));
        assert!(should_sync(".gitignore"));
    }

    #[test]
    fn objects_and_refs_sync() {
        assert!(should_sync(".git/objects/ab/cdef"));
        assert!(should_sync(".git/refs/heads/main"));
        assert!(should_sync(".git/HEAD"));
    }

    #[test]
    fn descent_reaches_objects_and_refs_but_prunes_local_dirs() {
        // A walker must descend into `.git` even though the directory entry
        // itself is never synced — otherwise objects and refs are unreachable.
        assert!(should_descend(".git"));
        assert!(should_descend("nested/.git"));
        assert!(should_descend(".git/objects"));
        assert!(should_descend(".git/objects/ab"));
        assert!(should_descend(".git/objects/pack"));
        assert!(should_descend(".git/refs"));
        assert!(should_descend(".git/refs/heads"));

        // Local-only subtrees are pruned wholesale.
        assert!(!should_descend(".git/logs"));
        assert!(!should_descend(".git/hooks"));
        assert!(!should_descend(".git/worktrees"));
        assert!(!should_descend(".git/objects/info"));

        // Non-git directories are unaffected.
        assert!(should_descend("src"));
        assert!(should_descend("any/other/dir"));
    }

    #[test]
    fn operation_detection_reads_sentinels() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();

        // A quiescent repo.
        assert!(is_repo(root));
        assert!(!operation_in_progress(root));

        // A merge in progress.
        std::fs::write(git.join("MERGE_HEAD"), b"abc").unwrap();
        assert!(operation_in_progress(root));
        std::fs::remove_file(git.join("MERGE_HEAD")).unwrap();
        assert!(!operation_in_progress(root));

        // A command holding the index lock.
        std::fs::write(git.join("index.lock"), b"").unwrap();
        assert!(operation_in_progress(root));
        std::fs::remove_file(git.join("index.lock")).unwrap();

        // An interactive rebase (directory sentinel).
        std::fs::create_dir_all(git.join("rebase-merge")).unwrap();
        assert!(operation_in_progress(root));
    }

    #[test]
    fn non_repo_has_no_operation() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_repo(dir.path()));
        assert!(!operation_in_progress(dir.path()));
    }
}
