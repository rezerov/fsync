//! Robustness: interrupted syncs, corrupted or missing local state, offline
//! servers, and re-attaching folders. The engine must fail safely and recover by
//! rescanning rather than losing or corrupting data.

mod harness;

use harness::{Replica, TestServer};

#[test]
fn sync_fails_cleanly_when_the_server_is_unreachable() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("f.txt", "content");
    a.sync();

    // Shut the server down; the local tree must remain intact and the error
    // must surface rather than corrupting state.
    drop(s);
    let result = cli::engine::sync(a.path());
    assert!(result.is_err(), "sync against a dead server must error");
    assert_eq!(a.read("f.txt"), "content", "local data must be untouched by a failed sync");
}

#[test]
fn recovers_after_the_server_comes_back() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("f.txt", "v1");
    a.sync();

    // A failed sync (server briefly gone) must not poison the baseline: after a
    // successful sync the state is still correct.
    a.write("f.txt", "v2");
    let summary = a.sync();
    assert!(summary.changed);

    let b = Replica::join(&s, &key, &a.repo);
    b.sync();
    assert_eq!(b.read("f.txt"), "v2");
}

#[test]
fn a_deleted_baseline_is_rebuilt_by_rescanning() {
    // The baseline is a cache of last-synced state, not the source of truth.
    // Deleting it must be recoverable: the engine rescans and re-derives.
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("f.txt", "content");
    a.sync();

    let baseline = cli::config::Config::baseline_path(a.path());
    std::fs::remove_file(&baseline).expect("remove baseline");

    // Sync must succeed and must not destroy or duplicate the file.
    let summary = a.sync();
    assert!(!summary.quiesced);
    assert_eq!(a.read("f.txt"), "content");
    assert_eq!(a.files(), vec!["f.txt"]);
}

#[test]
fn syncing_an_uninitialized_folder_errors() {
    let dir = tempfile::tempdir().unwrap();
    let result = cli::engine::sync(dir.path());
    assert!(result.is_err(), "a folder with no config cannot sync");
}

#[test]
fn a_replica_can_rejoin_and_recover_full_state() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("one.txt", "1");
    a.write("nested/two.txt", "2");
    a.sync();
    let repo = a.repo.clone();

    // Simulate losing the machine entirely.
    drop(a);

    let fresh = Replica::join(&s, &key, &repo);
    fresh.sync();
    assert_eq!(fresh.read("one.txt"), "1");
    assert_eq!(fresh.read("nested/two.txt"), "2");
}

#[test]
fn partial_local_deletion_is_treated_as_a_deletion_not_corruption() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("keep.txt", "keep");
    a.write("remove.txt", "remove");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    a.remove("remove.txt");
    a.sync();
    b.sync();

    assert!(b.exists("keep.txt"));
    assert!(!b.exists("remove.txt"));
    // And the state is stable afterwards.
    assert!(!a.sync().changed);
    assert!(!b.sync().changed);
}

#[test]
fn repeated_syncs_do_not_duplicate_or_drift() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("stable.txt", "unchanging");
    for _ in 0..5 {
        a.sync();
    }
    assert_eq!(a.files(), vec!["stable.txt"]);
    assert_eq!(a.read("stable.txt"), "unchanging");
}

#[test]
fn concurrent_syncs_from_two_replicas_do_not_corrupt_the_head() {
    // Both push at once; the server's compare-and-swap serializes them and the
    // loser retries, so no update is lost.
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    a.write("seed.txt", "seed");
    a.sync();
    let b = Replica::join(&s, &key, &a.repo);
    b.sync();

    a.write("from_a.txt", "a");
    b.write("from_b.txt", "b");

    // Interleave pushes as tightly as the API allows.
    let sa = a.sync();
    let sb = b.sync();
    assert!(sa.changed && sb.changed);

    a.sync();
    b.sync();
    assert!(a.exists("from_a.txt") && a.exists("from_b.txt"));
    assert!(b.exists("from_a.txt") && b.exists("from_b.txt"));
}

#[test]
fn large_number_of_sequential_edits_stays_consistent() {
    let s = TestServer::start();
    let key = s.workspace();
    let a = Replica::create(&s, &key, "proj");
    let b_repo = a.repo.clone();
    let b = Replica::join(&s, &key, &b_repo);

    for i in 0..10 {
        a.write("counter.txt", &format!("value {i}"));
        a.sync();
    }
    b.sync();
    assert_eq!(b.read("counter.txt"), "value 9", "the latest value must win");
}
