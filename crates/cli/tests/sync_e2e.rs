//! End-to-end sync behaviour: propagation, deletions, renames, nested trees,
//! binary and large files, symlinks, permissions, and multi-replica convergence.
//! Every test runs a real server and real folders on disk.

mod harness;

use harness::{pseudo_bytes, Replica, TestServer};

#[test]
fn single_file_propagates_between_two_replicas() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("notes.txt", "hello from A");
    assert!(a.sync().changed);

    let b = Replica::join(&s, &key, &a.repo);
    assert!(b.sync().changed);
    assert_eq!(b.read("notes.txt"), "hello from A");
}

#[test]
fn edits_propagate_in_both_directions() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("f.txt", "v1");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    a.write("f.txt", "v2 from A");
    a.sync();
    b.sync();
    assert_eq!(b.read("f.txt"), "v2 from A");

    b.write("f.txt", "v3 from B");
    b.sync();
    a.sync();
    assert_eq!(a.read("f.txt"), "v3 from B");
}

#[test]
fn sync_is_idempotent_when_converged() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("f.txt", "stable");
    a.sync();
    assert!(!a.sync().changed, "second sync with no changes must be a no-op");
    assert!(!a.sync().changed);
}

#[test]
fn nested_directory_structure_syncs() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("top.txt", "t");
    a.write("one/two/three/deep.txt", "deep");
    a.write("one/sibling.txt", "s");
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    assert_eq!(b.read("one/two/three/deep.txt"), "deep");
    assert_eq!(b.read("one/sibling.txt"), "s");
    assert_eq!(b.files(), vec!["one/sibling.txt", "one/two/three/deep.txt", "top.txt"]);
}

#[test]
fn deletion_propagates() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("keep.txt", "keep");
    a.write("gone.txt", "delete me");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    assert!(b.exists("gone.txt"));

    a.remove("gone.txt");
    a.sync();
    b.sync();
    assert!(!b.exists("gone.txt"), "deletion must propagate");
    assert!(b.exists("keep.txt"));
}

#[test]
fn rename_propagates_as_delete_plus_create() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("old.txt", "same content");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    std::fs::rename(a.path().join("old.txt"), a.path().join("new.txt")).unwrap();
    a.sync();
    b.sync();
    assert!(!b.exists("old.txt"));
    assert_eq!(b.read("new.txt"), "same content");
}

#[test]
fn empty_file_syncs() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("empty.txt", "");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    assert!(b.exists("empty.txt"));
    assert_eq!(b.read("empty.txt"), "");
}

#[test]
fn binary_file_syncs_byte_exactly() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    let data = pseudo_bytes(42, 300 * 1024);
    a.write_bytes("blob.bin", &data);
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    assert_eq!(b.read_bytes("blob.bin"), data, "binary content must round-trip exactly");
}

#[test]
fn multi_chunk_file_syncs_and_edits_transfer_incrementally() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    // Larger than the 1 MiB average chunk size, so it spans several chunks.
    let data = pseudo_bytes(7, 5 * 1024 * 1024);
    a.write_bytes("big.bin", &data);
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    assert_eq!(b.read_bytes("big.bin"), data);

    // Modify a small region near the end; only affected chunks should upload.
    let mut edited = data.clone();
    let tail = edited.len() - 1000;
    edited[tail..tail + 8].copy_from_slice(b"MODIFIED");
    a.write_bytes("big.bin", &edited);
    let summary = a.sync();
    assert!(summary.changed);
    // Manifest + snapshot + a small number of chunks — far fewer than a full
    // re-upload of a 5 MiB file at 1 MiB chunks.
    assert!(
        summary.uploaded_objects <= 5,
        "small edit uploaded {} objects; expected incremental transfer",
        summary.uploaded_objects
    );

    b.sync();
    assert_eq!(b.read_bytes("big.bin"), edited);
}

#[test]
fn many_files_sync() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    for i in 0..50 {
        a.write(&format!("dir{}/file{}.txt", i % 5, i), &format!("content {i}"));
    }
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    assert_eq!(b.files().len(), 50);
    assert_eq!(b.read("dir3/file13.txt"), "content 13");
}

#[cfg(unix)]
#[test]
fn executable_permission_is_preserved() {
    use std::os::unix::fs::PermissionsExt;
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("script.sh", "#!/bin/sh\necho hi\n");
    std::fs::set_permissions(a.path().join("script.sh"), std::fs::Permissions::from_mode(0o755))
        .unwrap();
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    let mode = std::fs::metadata(b.path().join("script.sh")).unwrap().permissions().mode();
    assert_eq!(mode & 0o111, 0o111, "executable bit must survive sync");
}

#[cfg(unix)]
#[test]
fn symlink_syncs_as_a_link() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("target.txt", "pointed to");
    std::os::unix::fs::symlink("target.txt", a.path().join("link.txt")).unwrap();
    a.sync();

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    let meta = std::fs::symlink_metadata(b.path().join("link.txt")).unwrap();
    assert!(meta.file_type().is_symlink(), "symlink must arrive as a symlink");
    assert_eq!(std::fs::read_link(b.path().join("link.txt")).unwrap().to_str(), Some("target.txt"));
}

#[test]
fn three_replicas_converge() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("shared.txt", "start");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    let c = Replica::join(&s, &key, &a.repo);
    b.sync();
    c.sync();

    // Each replica contributes a distinct file.
    a.write("from_a.txt", "a");
    b.write("from_b.txt", "b");
    c.write("from_c.txt", "c");
    a.sync();
    b.sync();
    c.sync();
    // Settle: everyone pulls everyone else's work.
    for _ in 0..3 {
        a.sync();
        b.sync();
        c.sync();
    }

    for r in [&a, &b, &c] {
        assert!(r.exists("from_a.txt"), "missing from_a on a replica");
        assert!(r.exists("from_b.txt"), "missing from_b on a replica");
        assert!(r.exists("from_c.txt"), "missing from_c on a replica");
    }
    assert_eq!(a.files(), b.files());
    assert_eq!(b.files(), c.files());
}

#[test]
fn two_replicas_of_the_same_project_on_one_device_are_independent() {
    // Two folders on one machine are distinct replicas (distinct ReplicaIds),
    // which is what makes same-machine sync correct.
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    let b = Replica::join(&s, &key, &a.repo);
    let cfg_a = cli::config::Config::load(a.path()).unwrap();
    let cfg_b = cli::config::Config::load(b.path()).unwrap();
    assert_ne!(cfg_a.replica_id, cfg_b.replica_id);

    a.write("x.txt", "from a");
    a.sync();
    b.sync();
    assert_eq!(b.read("x.txt"), "from a");
}

#[test]
fn joining_an_empty_project_is_a_noop() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "empty");
    let summary = a.sync();
    assert!(!summary.changed, "empty project with empty folder has nothing to do");
    assert!(a.files().is_empty());
}

#[test]
fn deleting_a_folder_does_not_affect_the_project() {
    // Removing a replica folder detaches that node; the server keeps the data and
    // a new folder can rejoin and get everything back.
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("durable.txt", "still here");
    a.sync();
    let repo = a.repo.clone();
    drop(a); // the TempDir is removed from disk

    let c = Replica::join(&s, &key, &repo);
    c.sync();
    assert_eq!(c.read("durable.txt"), "still here");
}
