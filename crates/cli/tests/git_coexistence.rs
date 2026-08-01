//! Git coexistence: syncing a folder that contains a real git repository must
//! never corrupt it. These tests drive the actual `git` binary, so they verify
//! behaviour against real repository state rather than a model of it.
//!
//! The invariants under test:
//!   * machine-local git state (index, locks, logs, config) never syncs;
//!   * objects and refs do sync, so history reaches other replicas;
//!   * `git fsck` / `git status` still work on both sides after syncing;
//!   * fsync quiesces while a git operation is in progress.

mod harness;

use harness::{have_git, Replica, TestServer};

/// Skip a test (with a notice) when git is unavailable in the environment.
macro_rules! require_git {
    () => {
        if !have_git() {
            eprintln!("skipping: git binary not available");
            return;
        }
    };
}

#[test]
fn local_git_state_is_never_synced() {
    require_git!();
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "repo");
    a.git_init();
    a.write("README.md", "# project\n");
    a.git(&["add", "."]);
    a.git(&["commit", "-q", "-m", "initial"]);
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    // The working tree came across.
    assert_eq!(b.read("README.md"), "# project\n");

    // Machine-local git state did not.
    for local in [".git/index", ".git/config", ".git/logs/HEAD", ".git/COMMIT_EDITMSG"] {
        assert!(!b.exists(local), "{local} must never sync (it is machine-local state)");
    }
}

#[test]
fn git_objects_and_refs_sync_to_the_other_replica() {
    require_git!();
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "repo");
    a.git_init();
    a.write("file.txt", "v1\n");
    a.git(&["add", "."]);
    a.git(&["commit", "-q", "-m", "first"]);
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    // Objects and refs are part of the synced set.
    let synced = b.files();
    assert!(
        synced.iter().any(|f| f.starts_with(".git/objects/")),
        "git objects should sync: {synced:?}"
    );
    assert!(
        synced.iter().any(|f| f == ".git/HEAD" || f.starts_with(".git/refs/")),
        "refs/HEAD should sync: {synced:?}"
    );
}

#[test]
fn repository_remains_valid_after_syncing() {
    require_git!();
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "repo");
    a.git_init();
    a.write("src/lib.rs", "pub fn f() {}\n");
    a.write("Cargo.toml", "[package]\nname = \"x\"\n");
    a.git(&["add", "."]);
    a.git(&["commit", "-q", "-m", "initial"]);
    a.sync();

    // The source repo must still be healthy after fsync has read it.
    a.git(&["fsck", "--no-progress"]);
    let status = a.git(&["status", "--porcelain"]);
    assert!(status.trim().is_empty(), "syncing must not dirty the repo: {status}");
}

#[test]
fn uncommitted_working_tree_changes_sync() {
    // The headline feature: work-in-progress moves between machines without a
    // commit, while git itself stays intact.
    require_git!();
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "repo");
    a.git_init();
    a.write("tracked.txt", "committed\n");
    a.git(&["add", "."]);
    a.git(&["commit", "-q", "-m", "base"]);
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    // Uncommitted edit plus a brand-new untracked file.
    a.write("tracked.txt", "work in progress\n");
    a.write("scratch.txt", "not committed\n");
    a.sync();
    b.sync();

    assert_eq!(b.read("tracked.txt"), "work in progress\n");
    assert_eq!(b.read("scratch.txt"), "not committed\n");
}

#[test]
fn sync_quiesces_while_a_git_operation_is_in_progress() {
    require_git!();
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "repo");
    a.git_init();
    a.write("f.txt", "v1\n");
    a.git(&["add", "."]);
    a.git(&["commit", "-q", "-m", "c1"]);
    a.sync();

    // Simulate a command holding the index lock (as git does mid-operation).
    std::fs::write(a.path().join(".git/index.lock"), b"").unwrap();
    a.write("f.txt", "changed during operation\n");

    let summary = a.sync();
    assert!(summary.quiesced, "sync must stand down during a git operation");
    assert!(!summary.changed, "no snapshot should be produced while quiesced");

    // Once the operation finishes, syncing resumes normally.
    std::fs::remove_file(a.path().join(".git/index.lock")).unwrap();
    let summary = a.sync();
    assert!(!summary.quiesced);
    assert!(summary.changed, "the pending edit should sync once git is done");
}

#[test]
fn merge_in_progress_also_quiesces() {
    require_git!();
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "repo");
    a.git_init();
    a.write("f.txt", "v1\n");
    a.git(&["add", "."]);
    a.git(&["commit", "-q", "-m", "c1"]);
    a.sync();

    std::fs::write(a.path().join(".git/MERGE_HEAD"), b"deadbeef\n").unwrap();
    assert!(a.sync().quiesced, "an in-flight merge must pause syncing");
    std::fs::remove_file(a.path().join(".git/MERGE_HEAD")).unwrap();
    assert!(!a.sync().quiesced);
}

#[test]
fn commits_made_after_sync_still_leave_a_valid_repo() {
    require_git!();
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "repo");
    a.git_init();
    a.write("a.txt", "1\n");
    a.git(&["add", "."]);
    a.git(&["commit", "-q", "-m", "c1"]);
    a.sync();

    // More history after the first sync.
    a.write("b.txt", "2\n");
    a.git(&["add", "."]);
    a.git(&["commit", "-q", "-m", "c2"]);
    a.sync();

    a.git(&["fsck", "--no-progress"]);
    let log = a.git(&["log", "--oneline"]);
    assert_eq!(log.lines().count(), 2, "both commits should be present: {log}");
}

#[test]
fn gitignored_build_output_is_also_excluded_from_sync() {
    require_git!();
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "repo");
    a.git_init();
    a.write(".gitignore", "target/\n");
    a.write("src/main.rs", "fn main() {}\n");
    a.write("target/debug/app", "binary");
    a.git(&["add", "."]);
    a.git(&["commit", "-q", "-m", "init"]);
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    assert!(b.exists("src/main.rs"));
    assert!(!b.exists("target/debug/app"), "build output must not sync");
}

#[test]
fn a_folder_without_git_syncs_normally() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "plain");
    a.write("doc.txt", "no git here");
    let summary = a.sync();
    assert!(!summary.quiesced, "non-repos are never quiesced");
    assert!(summary.changed);
}
