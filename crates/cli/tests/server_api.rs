//! Server contract tests: workspace isolation, authentication, content-addressed
//! object storage, have/want negotiation, head compare-and-swap, and the change
//! journal. These drive the real HTTP server over a real socket.

mod harness;

use fsync_core::chunk::ChunkerParams;
use fsync_core::Digest;
use harness::TestServer;
use proto::{CasOutcome, Transport, TransportError};

#[test]
fn workspace_creation_yields_distinct_keys() {
    let s = TestServer::start();
    let k1 = s.workspace();
    let k2 = s.workspace();
    assert_ne!(k1, k2);
    assert!(k1.len() >= 32, "keys should be long enough to be unguessable");
}

#[test]
fn requests_without_a_valid_key_are_rejected() {
    let s = TestServer::start();
    let anon = s.client("not-a-real-key");
    match anon.list_repos() {
        Err(TransportError::Unauthorized(_)) => {}
        other => panic!("expected unauthorized, got {other:?}"),
    }
}

#[test]
fn workspaces_are_isolated_from_each_other() {
    let s = TestServer::start();
    let k1 = s.workspace();
    let k2 = s.workspace();
    let repo = s.client(&k1).create_repo("private", ChunkerParams::default()).unwrap();

    // The other workspace cannot see it...
    assert!(s.client(&k2).list_repos().unwrap().is_empty());
    // ...nor read its head.
    assert!(s.client(&k2).get_head(repo).is_err(), "cross-workspace access must fail");
}

#[test]
fn repos_are_listed_for_their_workspace() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    assert!(c.list_repos().unwrap().is_empty());

    let a = c.create_repo("alpha", ChunkerParams::default()).unwrap();
    let b = c.create_repo("beta", ChunkerParams::default()).unwrap();
    let repos = c.list_repos().unwrap();

    assert_eq!(repos.len(), 2);
    let names: Vec<_> = repos.iter().map(|r| r.name.as_str()).collect();
    assert!(names.contains(&"alpha") && names.contains(&"beta"));
    let ids: Vec<_> = repos.iter().map(|r| r.id).collect();
    assert!(ids.contains(&a) && ids.contains(&b));
}

#[test]
fn objects_round_trip_by_content_hash() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let repo = c.create_repo("objs", ChunkerParams::default()).unwrap();

    let data = b"some object bytes".to_vec();
    let id = Digest::of(&data);
    c.put_object(repo, id, &data).unwrap();
    assert_eq!(c.get_object(repo, id).unwrap(), data);
}

#[test]
fn uploads_are_idempotent() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let repo = c.create_repo("objs", ChunkerParams::default()).unwrap();
    let data = b"repeated".to_vec();
    let id = Digest::of(&data);

    c.put_object(repo, id, &data).unwrap();
    c.put_object(repo, id, &data).unwrap(); // second put must not error
    assert_eq!(c.get_object(repo, id).unwrap(), data);
}

#[test]
fn mismatched_content_is_rejected() {
    // The id names the bytes; the server verifies rather than trusting the client.
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let repo = c.create_repo("objs", ChunkerParams::default()).unwrap();

    let lie = Digest::of(b"one thing");
    let result = c.put_object(repo, lie, b"a completely different thing");
    assert!(result.is_err(), "server must reject content that does not hash to its id");
}

#[test]
fn missing_reports_only_absent_objects() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let repo = c.create_repo("objs", ChunkerParams::default()).unwrap();

    let present = b"i am here".to_vec();
    let present_id = Digest::of(&present);
    let absent_id = Digest::of(b"i am not here");
    c.put_object(repo, present_id, &present).unwrap();

    let missing = c.missing(repo, &[present_id, absent_id]).unwrap();
    assert_eq!(missing, vec![absent_id], "have/want must only request what is absent");
}

#[test]
fn fetching_an_unknown_object_fails() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let repo = c.create_repo("objs", ChunkerParams::default()).unwrap();
    assert!(c.get_object(repo, Digest::of(b"never uploaded")).is_err());
}

#[test]
fn head_starts_empty_and_advances_by_cas() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let repo = c.create_repo("heads", ChunkerParams::default()).unwrap();
    assert_eq!(c.get_head(repo).unwrap(), None);

    let first = Digest::of(b"snapshot 1");
    assert_eq!(c.cas_head(repo, None, first).unwrap(), CasOutcome::Accepted);
    assert_eq!(c.get_head(repo).unwrap(), Some(first));

    let second = Digest::of(b"snapshot 2");
    assert_eq!(c.cas_head(repo, Some(first), second).unwrap(), CasOutcome::Accepted);
    assert_eq!(c.get_head(repo).unwrap(), Some(second));
}

#[test]
fn cas_rejects_a_stale_parent_and_reports_the_current_head() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let repo = c.create_repo("heads", ChunkerParams::default()).unwrap();

    let first = Digest::of(b"snapshot 1");
    c.cas_head(repo, None, first).unwrap();

    // A second writer that still believes the repo is empty must lose.
    let racy = Digest::of(b"racy snapshot");
    match c.cas_head(repo, None, racy).unwrap() {
        CasOutcome::Rejected { current } => assert_eq!(current, Some(first)),
        CasOutcome::Accepted => panic!("stale CAS must be rejected"),
    }
    assert_eq!(c.get_head(repo).unwrap(), Some(first), "head must be unchanged");
}

#[test]
fn journal_records_each_accepted_head_advance() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let repo = c.create_repo("journal", ChunkerParams::default()).unwrap();

    assert!(c.changes(repo, 0).unwrap().is_empty());

    let s1 = Digest::of(b"s1");
    let s2 = Digest::of(b"s2");
    c.cas_head(repo, None, s1).unwrap();
    c.cas_head(repo, Some(s1), s2).unwrap();

    let entries = c.changes(repo, 0).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].snapshot, s1);
    assert_eq!(entries[1].snapshot, s2);
    assert!(entries[1].seq > entries[0].seq, "sequence must be monotonic");

    // A cursor past the first entry returns only later ones.
    let after = c.changes(repo, entries[0].seq).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].snapshot, s2);
}

#[test]
fn rejected_cas_does_not_append_to_the_journal() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let repo = c.create_repo("journal", ChunkerParams::default()).unwrap();
    let s1 = Digest::of(b"s1");
    c.cas_head(repo, None, s1).unwrap();
    c.cas_head(repo, None, Digest::of(b"loser")).unwrap(); // rejected

    assert_eq!(c.changes(repo, 0).unwrap().len(), 1, "only accepted advances are journalled");
}

#[test]
fn longpoll_returns_immediately_when_changes_already_exist() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let repo = c.create_repo("lp", ChunkerParams::default()).unwrap();
    let s1 = Digest::of(b"s1");
    c.cas_head(repo, None, s1).unwrap();

    let start = std::time::Instant::now();
    let entries = c.changes_longpoll(repo, 0).unwrap();
    assert_eq!(entries.len(), 1);
    assert!(start.elapsed() < std::time::Duration::from_secs(5), "should not block when data exists");
}

#[test]
fn longpoll_wakes_when_another_client_commits() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let repo = c.create_repo("lp", ChunkerParams::default()).unwrap();

    let url = s.url();
    let key2 = key.clone();
    // Commit from another thread shortly after the long-poll starts.
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        let c2 = cli::client::HttpClient::new(&url).with_key(key2);
        c2.cas_head(repo, None, Digest::of(b"late snapshot")).unwrap();
    });

    let start = std::time::Instant::now();
    let entries = c.changes_longpoll(repo, 0).unwrap();
    let waited = start.elapsed();
    writer.join().unwrap();

    assert_eq!(entries.len(), 1, "long-poll should deliver the new snapshot");
    assert!(waited < std::time::Duration::from_secs(20), "should wake on commit, not time out");
}

#[test]
fn unknown_repo_ids_are_not_found() {
    let s = TestServer::start();
    let key = s.workspace();
    let c = s.client(&key);
    let mut rng = rand::thread_rng();
    let ghost = fsync_core::RepoId::generate(&mut rng);
    assert!(c.get_head(ghost).is_err());
}
