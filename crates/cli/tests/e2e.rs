//! End-to-end sync tests using a real server (ephemeral port), real temp
//! folders, and the real engine — no mocks. This is the milestone-1 acceptance
//! test: two folders (two replicas) converge, including a concurrent-edit
//! conflict.

use std::fs;
use std::path::Path;

use cli::client::HttpClient;
use cli::config::Config;
use cli::engine::{self};
use fsync_core::chunk::ChunkerParams;
use fsync_core::ReplicaId;
use proto::Transport;
use tempfile::TempDir;

/// Start a server on an ephemeral port with its own data dir.
fn start_server() -> (server::Handle, TempDir) {
    let data = tempfile::tempdir().unwrap();
    let handle = server::spawn(data.path().to_path_buf(), "127.0.0.1:0").unwrap();
    (handle, data)
}

/// Log in, create a repo, and write config into `dir`. Returns the repo id (hex).
fn init_repo(url: &str, user: &str, pass: &str, dir: &Path) -> String {
    let params = ChunkerParams::default();
    let mut client = HttpClient::new(url);
    let session = client.login(user, pass).unwrap();
    let repo = client.create_repo("test", params).unwrap();
    let mut rng = rand::thread_rng();
    let cfg = Config {
        server_url: url.to_string(),
        repo_id: repo.to_hex(),
        replica_id: ReplicaId::generate(&mut rng).to_hex(),
        token: session.token,
        username: user.to_string(),
        min_size: params.min_size,
        avg_size: params.avg_size,
        max_size: params.max_size,
    };
    cfg.save(dir).unwrap();
    repo.to_hex()
}

/// Log in and attach `dir` to an existing repo.
fn attach_repo(url: &str, user: &str, pass: &str, repo: &str, dir: &Path) {
    let params = ChunkerParams::default();
    let mut client = HttpClient::new(url);
    let session = client.login(user, pass).unwrap();
    let mut rng = rand::thread_rng();
    let cfg = Config {
        server_url: url.to_string(),
        repo_id: repo.to_string(),
        replica_id: ReplicaId::generate(&mut rng).to_hex(),
        token: session.token,
        username: user.to_string(),
        min_size: params.min_size,
        avg_size: params.avg_size,
        max_size: params.max_size,
    };
    cfg.save(dir).unwrap();
}

fn write(dir: &Path, rel: &str, contents: &str) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn read(dir: &Path, rel: &str) -> String {
    fs::read_to_string(dir.join(rel)).unwrap()
}

fn find_conflict_copy(dir: &Path) -> Option<std::path::PathBuf> {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.contains(".fsync-conflict-") {
            return Some(entry.path());
        }
    }
    None
}

#[test]
fn two_folders_converge_and_propagate_edits() {
    let (server, _data) = start_server();
    let url = server.base_url();
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();

    // A creates the repo with one file and pushes.
    write(a.path(), "notes.txt", "hello from A");
    write(a.path(), "sub/dir/file.txt", "nested");
    let repo = init_repo(&url, "alice", "pw", a.path());
    let s = engine::sync(a.path()).unwrap();
    assert!(s.changed);

    // B attaches and pulls both files down.
    attach_repo(&url, "alice", "pw", &repo, b.path());
    let s = engine::sync(b.path()).unwrap();
    assert!(s.changed);
    assert_eq!(read(b.path(), "notes.txt"), "hello from A");
    assert_eq!(read(b.path(), "sub/dir/file.txt"), "nested");

    // A edits; the edit reaches B.
    write(a.path(), "notes.txt", "edited by A");
    engine::sync(a.path()).unwrap();
    let s = engine::sync(b.path()).unwrap();
    assert!(s.changed);
    assert_eq!(read(b.path(), "notes.txt"), "edited by A");

    // B creates a new file; it reaches A.
    write(b.path(), "from_b.txt", "made on B");
    engine::sync(b.path()).unwrap();
    engine::sync(a.path()).unwrap();
    assert_eq!(read(a.path(), "from_b.txt"), "made on B");

    // A second sync on each side is a no-op (converged).
    assert!(!engine::sync(a.path()).unwrap().changed);
    assert!(!engine::sync(b.path()).unwrap().changed);
}

#[test]
fn concurrent_edit_produces_deterministic_conflicted_copy() {
    let (server, _data) = start_server();
    let url = server.base_url();
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();

    write(a.path(), "doc.txt", "base");
    let repo = init_repo(&url, "bob", "pw", a.path());
    engine::sync(a.path()).unwrap();
    attach_repo(&url, "bob", "pw", &repo, b.path());
    engine::sync(b.path()).unwrap();
    assert_eq!(read(b.path(), "doc.txt"), "base");

    // Concurrent divergent edits, A commits first.
    write(a.path(), "doc.txt", "A version");
    write(b.path(), "doc.txt", "B version");
    engine::sync(a.path()).unwrap(); // A wins the canonical name (committed first)

    let s = engine::sync(b.path()).unwrap();
    assert_eq!(s.conflicts, 1, "B should detect exactly one conflict");
    // Canonical path takes the committed (remote) content.
    assert_eq!(read(b.path(), "doc.txt"), "A version");
    // B's content is preserved as a conflicted copy.
    let copy = find_conflict_copy(b.path()).expect("a conflicted copy should exist");
    assert_eq!(fs::read_to_string(&copy).unwrap(), "B version");

    // A syncs again and receives the conflicted copy, so both converge.
    engine::sync(a.path()).unwrap();
    let copy_a = find_conflict_copy(a.path()).expect("A should receive the conflicted copy");
    assert_eq!(fs::read_to_string(&copy_a).unwrap(), "B version");
    assert_eq!(read(a.path(), "doc.txt"), "A version");

    // Both sides now agree and are quiescent.
    assert!(!engine::sync(a.path()).unwrap().changed);
    assert!(!engine::sync(b.path()).unwrap().changed);
}
