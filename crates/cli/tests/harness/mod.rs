//! Shared test harness: spin up a real server on an ephemeral port, create
//! workspaces and projects, and drive real folders on disk. No mocks anywhere —
//! every test exercises the same code paths the CLI does.

#![allow(dead_code)] // helpers are used selectively across test files

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use cli::client::HttpClient;
use cli::config::Config;
use cli::engine::{self, SyncSummary};
use fsync_core::chunk::ChunkerParams;
use fsync_core::ReplicaId;
use proto::Transport;
use tempfile::TempDir;

/// A running server plus its data directory (kept alive for the test's lifetime).
pub struct TestServer {
    pub handle: server::Handle,
    _data: TempDir,
}

impl TestServer {
    /// Start a server on an ephemeral port.
    pub fn start() -> TestServer {
        let data = tempfile::tempdir().expect("temp data dir");
        let handle =
            server::spawn(data.path().to_path_buf(), "127.0.0.1:0").expect("spawn server");
        TestServer { handle, _data: data }
    }

    /// Base URL for clients.
    pub fn url(&self) -> String {
        self.handle.base_url()
    }

    /// Create a workspace and return its key.
    pub fn workspace(&self) -> String {
        HttpClient::new(&self.url()).create_workspace().expect("create workspace")
    }

    /// An authenticated client for `key`.
    pub fn client(&self, key: &str) -> HttpClient {
        HttpClient::new(&self.url()).with_key(key.to_string())
    }
}

/// A synced folder on disk, attached to a project.
pub struct Replica {
    pub dir: TempDir,
    pub repo: String,
}

impl Replica {
    /// The folder path.
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Create a new project in `key`'s workspace and attach a fresh folder to it.
    pub fn create(server: &TestServer, key: &str, name: &str) -> Replica {
        let repo = server
            .client(key)
            .create_repo(name, ChunkerParams::default())
            .expect("create repo")
            .to_hex();
        let dir = tempfile::tempdir().expect("temp replica dir");
        write_config(&server.url(), key, &repo, dir.path());
        Replica { dir, repo }
    }

    /// Attach a new folder (a new replica) to an existing project.
    pub fn join(server: &TestServer, key: &str, repo: &str) -> Replica {
        let dir = tempfile::tempdir().expect("temp replica dir");
        write_config(&server.url(), key, repo, dir.path());
        Replica { dir, repo: repo.to_string() }
    }

    /// Run one sync cycle.
    pub fn sync(&self) -> SyncSummary {
        engine::sync(self.path()).expect("sync")
    }

    /// Run sync, expecting it to succeed, and assert it converged (no changes).
    pub fn sync_until_quiet(&self) {
        for _ in 0..5 {
            if !self.sync().changed {
                return;
            }
        }
        panic!("replica did not converge after 5 syncs");
    }

    /// Write a file (creating parent directories).
    pub fn write(&self, rel: &str, contents: &str) {
        write_file(self.path(), rel, contents.as_bytes());
    }

    /// Write raw bytes.
    pub fn write_bytes(&self, rel: &str, contents: &[u8]) {
        write_file(self.path(), rel, contents);
    }

    /// Read a file as a string.
    pub fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path().join(rel))
            .unwrap_or_else(|e| panic!("read {rel}: {e}"))
    }

    /// Read raw bytes.
    pub fn read_bytes(&self, rel: &str) -> Vec<u8> {
        fs::read(self.path().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    }

    /// Whether a path exists.
    pub fn exists(&self, rel: &str) -> bool {
        self.path().join(rel).exists()
    }

    /// Delete a file.
    pub fn remove(&self, rel: &str) {
        fs::remove_file(self.path().join(rel)).expect("remove file");
    }

    /// Create a directory.
    pub fn mkdir(&self, rel: &str) {
        fs::create_dir_all(self.path().join(rel)).expect("mkdir");
    }

    /// All synced-visible relative file paths, sorted (excludes the control dir).
    pub fn files(&self) -> Vec<String> {
        let mut out = Vec::new();
        collect(self.path(), self.path(), &mut out);
        out.sort();
        out
    }

    /// Find a conflicted copy, if any.
    pub fn conflict_copy(&self) -> Option<String> {
        self.files().into_iter().find(|f| f.contains(".fsync-conflict-"))
    }

    /// Run a git command in this folder, asserting success.
    pub fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(self.path())
            .output()
            .unwrap_or_else(|e| panic!("run git {args:?}: {e}"));
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    /// Initialize a git repo with a deterministic identity.
    pub fn git_init(&self) {
        self.git(&["init", "-q"]);
        self.git(&["config", "user.email", "test@example.com"]);
        self.git(&["config", "user.name", "Test"]);
        self.git(&["config", "commit.gpgsign", "false"]);
    }
}

fn write_config(url: &str, key: &str, repo: &str, dir: &Path) {
    let params = ChunkerParams::default();
    let mut rng = rand::thread_rng();
    let cfg = Config {
        server_url: url.to_string(),
        repo_id: repo.to_string(),
        replica_id: ReplicaId::generate(&mut rng).to_hex(),
        workspace_key: key.to_string(),
        min_size: params.min_size,
        avg_size: params.avg_size,
        max_size: params.max_size,
    };
    cfg.save(dir).expect("save config");
}

fn write_file(root: &Path, rel: &str, contents: &[u8]) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, contents).unwrap_or_else(|e| panic!("write {rel}: {e}"));
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let control = cli::config::control_dir_name();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == control {
            continue;
        }
        if path.is_dir() {
            collect(root, &path, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// Deterministic pseudo-random bytes, for binary/large-file tests.
pub fn pseudo_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    while out.len() < len {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// Whether a `git` binary is available (git-dependent tests skip without it).
pub fn have_git() -> bool {
    Command::new("git").arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

/// The path a test replica would use for its control dir.
pub fn control_dir(root: &Path) -> PathBuf {
    Config::control_dir(root)
}
