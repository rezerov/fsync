//! Conflict detection and resolution: concurrent edits must never lose data and
//! must converge deterministically to the same state on every replica.

mod harness;

use harness::{Replica, TestServer};

#[test]
fn concurrent_edit_keeps_both_versions() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("doc.txt", "base");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    // Diverge: both edit the same file from the same base.
    a.write("doc.txt", "A version");
    b.write("doc.txt", "B version");
    a.sync(); // A commits first and keeps the canonical name.

    let summary = b.sync();
    assert_eq!(summary.conflicts, 1);
    assert_eq!(b.read("doc.txt"), "A version", "committed side keeps the canonical path");
    let copy = b.conflict_copy().expect("conflicted copy must exist");
    assert_eq!(b.read(&copy), "B version", "losing content must be preserved, never dropped");
}

#[test]
fn conflicted_copy_propagates_to_all_replicas() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("doc.txt", "base");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    a.write("doc.txt", "A version");
    b.write("doc.txt", "B version");
    a.sync();
    b.sync();
    a.sync(); // A pulls down the conflicted copy B created.

    let copy = a.conflict_copy().expect("A should receive the conflicted copy");
    assert_eq!(a.read(&copy), "B version");
    assert_eq!(a.read("doc.txt"), "A version");
    assert_eq!(a.files(), b.files(), "both replicas converge on the same file set");
}

#[test]
fn replicas_are_quiescent_after_conflict_resolution() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("doc.txt", "base");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    a.write("doc.txt", "A");
    b.write("doc.txt", "B");
    a.sync();
    b.sync();
    a.sync();
    b.sync();

    assert!(!a.sync().changed, "A must settle");
    assert!(!b.sync().changed, "B must settle");
}

#[test]
fn identical_concurrent_edits_are_not_a_conflict() {
    // Both sides made the same change: content hashes match, so this is a false
    // conflict and must be reconciled silently.
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("doc.txt", "base");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    a.write("doc.txt", "same new text");
    b.write("doc.txt", "same new text");
    a.sync();
    let summary = b.sync();

    assert_eq!(summary.conflicts, 0, "identical edits must not conflict");
    assert!(b.conflict_copy().is_none());
    assert_eq!(b.read("doc.txt"), "same new text");
}

#[test]
fn edits_to_different_files_never_conflict() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("a.txt", "a0");
    a.write("b.txt", "b0");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    a.write("a.txt", "a1");
    b.write("b.txt", "b1");
    a.sync();
    let summary = b.sync();
    assert_eq!(summary.conflicts, 0, "disjoint edits must merge cleanly");

    a.sync();
    b.sync();
    assert_eq!(a.read("a.txt"), "a1");
    assert_eq!(a.read("b.txt"), "b1");
    assert_eq!(b.read("a.txt"), "a1");
    assert_eq!(b.read("b.txt"), "b1");
}

#[test]
fn local_delete_versus_remote_edit_keeps_the_edit() {
    // Deleting locally while someone else edits: the edit wins, because losing a
    // change is worse than resurrecting a file.
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("doc.txt", "base");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    a.write("doc.txt", "edited by A");
    a.sync();
    b.remove("doc.txt"); // B deletes concurrently
    b.sync();

    assert!(b.exists("doc.txt"), "the edit must survive a concurrent delete");
    assert_eq!(b.read("doc.txt"), "edited by A");
}

#[test]
fn concurrent_creates_at_the_same_path_keep_both() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("seed.txt", "seed");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    // Neither has `new.txt` in its base; both create it with different content.
    a.write("new.txt", "A's file");
    b.write("new.txt", "B's file");
    a.sync();
    let summary = b.sync();

    assert_eq!(summary.conflicts, 1);
    assert_eq!(b.read("new.txt"), "A's file");
    let copy = b.conflict_copy().expect("B's version must be kept");
    assert_eq!(b.read(&copy), "B's file");
}

#[test]
fn conflict_copy_naming_is_deterministic_per_replica() {
    // The conflicted-copy name is a pure function of the losing replica id, so
    // every replica computes the same name and the tree converges.
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("doc.txt", "base");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    a.write("doc.txt", "A");
    b.write("doc.txt", "B");
    a.sync();
    b.sync();

    let name = b.conflict_copy().expect("conflict copy");
    let cfg_b = cli::config::Config::load(b.path()).unwrap();
    assert!(
        name.contains(&cfg_b.replica_id[..8]),
        "conflict name {name} should embed the losing replica id"
    );
    assert!(name.ends_with(".txt"), "extension should be preserved: {name}");

    // A converges to exactly the same name.
    a.sync();
    assert_eq!(a.conflict_copy().as_deref(), Some(name.as_str()));
}

#[test]
fn multiple_concurrent_conflicts_all_preserved() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("one.txt", "base1");
    a.write("two.txt", "base2");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    a.write("one.txt", "A1");
    a.write("two.txt", "A2");
    b.write("one.txt", "B1");
    b.write("two.txt", "B2");
    a.sync();
    let summary = b.sync();

    assert_eq!(summary.conflicts, 2, "both files conflict");
    assert_eq!(b.read("one.txt"), "A1");
    assert_eq!(b.read("two.txt"), "A2");
    let copies: Vec<String> =
        b.files().into_iter().filter(|f| f.contains(".fsync-conflict-")).collect();
    assert_eq!(copies.len(), 2, "both losing versions kept");
}
