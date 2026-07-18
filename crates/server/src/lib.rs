//! The reference fsync server.
//!
//! Deliberately dumb (design `03` §1): it stores content-addressed objects,
//! answers have/want, holds the per-repo head advanced only by compare-and-swap,
//! appends a change journal, and enforces workspace access. It never merges.
//!
//! Auth is a **workspace private key**: `POST /v1/workspaces` mints one; every
//! other request presents it as a bearer token. Repos ("projects") belong to a
//! workspace; a key can see and touch only its own workspace's repos.
//!
//! Storage split (design `02` §6): immutable objects on the filesystem
//! (`<data>/objects/<repo>/<ab>/<rest>`); mutable metadata (workspaces, repos,
//! heads, journal) in SQLite (`<data>/meta.db`). The server runs a small pool of
//! worker threads (each with its own SQLite connection) so a blocking long-poll
//! never starves other requests.

#![forbid(unsafe_code)]

use std::io::{Cursor, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use fsync_core::{Digest, RepoId};
use proto::wire;
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use tiny_http::{Header, Method, Request, Response, Server};

type Resp = Response<Cursor<Vec<u8>>>;

/// How long a long-poll request blocks before returning empty.
const LONGPOLL_TIMEOUT: Duration = Duration::from_secs(25);
/// How often the long-poll loop re-checks the journal.
const LONGPOLL_TICK: Duration = Duration::from_millis(250);
/// Number of request-handling worker threads.
const WORKERS: usize = 4;

/// The server application: its SQLite connection and object directory.
pub struct App {
    conn: Connection,
    objects_dir: PathBuf,
}

impl App {
    /// Open (creating if needed) the data directory and initialize the schema.
    pub fn open(data_dir: &Path) -> Result<App> {
        std::fs::create_dir_all(data_dir).context("create data dir")?;
        let objects_dir = data_dir.join("objects");
        std::fs::create_dir_all(&objects_dir).context("create objects dir")?;
        let conn = Connection::open(data_dir.join("meta.db")).context("open sqlite")?;
        conn.busy_timeout(Duration::from_secs(5)).ok();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS workspaces(key TEXT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS repos(
                 repo_id TEXT PRIMARY KEY, name TEXT, workspace TEXT NOT NULL,
                 min_size INTEGER, avg_size INTEGER, max_size INTEGER, head TEXT);
             CREATE TABLE IF NOT EXISTS journal(
                 repo_id TEXT NOT NULL, seq INTEGER NOT NULL, snapshot TEXT NOT NULL,
                 PRIMARY KEY(repo_id, seq));",
        )
        .context("init schema")?;
        Ok(App { conn, objects_dir })
    }

    /// Read, route, and respond to one request.
    pub fn handle(&mut self, mut request: Request) {
        let method = request.method().clone();
        let url = request.url().to_string();
        let auth = header_value(&request, "Authorization");
        let mut body = Vec::new();
        let _ = request.as_reader().read_to_end(&mut body);

        let resp = match self.route(&method, &url, auth.as_deref(), &body) {
            Ok(r) => r,
            Err(e) => json(500, &wire::ErrorResp { message: e.to_string() }),
        };
        let _ = request.respond(resp);
    }

    fn route(&mut self, method: &Method, url: &str, auth: Option<&str>, body: &[u8]) -> Result<Resp> {
        let (path, query) = match url.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (url, None),
        };
        let segs: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();

        match (method, segs.as_slice()) {
            (Method::Post, ["v1", "workspaces"]) => self.create_workspace(),

            (Method::Get, ["v1", "repos"]) => match self.workspace(auth)? {
                Some(ws) => self.list_repos(&ws),
                None => Ok(unauthorized()),
            },
            (Method::Post, ["v1", "repos"]) => match self.workspace(auth)? {
                Some(ws) => self.create_repo(&ws, body),
                None => Ok(unauthorized()),
            },

            (Method::Get, ["v1", "repos", repo, "head"]) => {
                let repo = *repo;
                self.with_repo(auth, repo, |app, r| app.get_head(r))
            }
            (Method::Post, ["v1", "repos", repo, "head"]) => {
                let repo = *repo;
                self.with_repo(auth, repo, |app, r| app.cas_head(r, body))
            }
            (Method::Post, ["v1", "repos", repo, "missing"]) => {
                let repo = *repo;
                self.with_repo(auth, repo, |app, r| app.missing(r, body))
            }
            (Method::Put, ["v1", "repos", repo, "objects", hash]) => {
                let (repo, hash) = (*repo, *hash);
                self.with_repo(auth, repo, |app, r| app.put_object(r, hash, body))
            }
            (Method::Get, ["v1", "repos", repo, "objects", hash]) => {
                let (repo, hash) = (*repo, *hash);
                self.with_repo(auth, repo, |app, r| app.get_object(r, hash))
            }
            (Method::Get, ["v1", "repos", repo, "changes"]) => {
                let repo = *repo;
                let cursor = parse_cursor(query);
                self.with_repo(auth, repo, |app, r| app.changes(r, cursor, false))
            }
            (Method::Get, ["v1", "repos", repo, "changes", "longpoll"]) => {
                let repo = *repo;
                let cursor = parse_cursor(query);
                self.with_repo(auth, repo, |app, r| app.changes(r, cursor, true))
            }

            _ => Ok(json(404, &wire::ErrorResp { message: "not found".into() })),
        }
    }

    /// Resolve the workspace key, verify repo ownership, then run `f`.
    fn with_repo(
        &mut self,
        auth: Option<&str>,
        repo_hex: &str,
        f: impl FnOnce(&mut App, RepoId) -> Result<Resp>,
    ) -> Result<Resp> {
        let ws = match self.workspace(auth)? {
            Some(w) => w,
            None => return Ok(unauthorized()),
        };
        let repo = match RepoId::from_hex(repo_hex) {
            Ok(r) => r,
            Err(_) => return Ok(json(400, &wire::ErrorResp { message: "bad repo id".into() })),
        };
        let owner: Option<String> = self
            .conn
            .query_row("SELECT workspace FROM repos WHERE repo_id=?1", params![repo_hex], |r| {
                r.get(0)
            })
            .optional()?;
        match owner {
            Some(o) if o == ws => f(self, repo),
            _ => Ok(json(404, &wire::ErrorResp { message: "no such repo".into() })),
        }
    }

    /// Resolve the authenticated workspace key, if valid.
    fn workspace(&self, auth: Option<&str>) -> Result<Option<String>> {
        let key = match auth.and_then(|h| h.strip_prefix("Bearer ")) {
            Some(k) => k,
            None => return Ok(None),
        };
        let exists: Option<String> = self
            .conn
            .query_row("SELECT key FROM workspaces WHERE key=?1", params![key], |r| r.get(0))
            .optional()?;
        Ok(exists)
    }

    fn create_workspace(&mut self) -> Result<Resp> {
        let key = random_key();
        self.conn.execute("INSERT INTO workspaces(key) VALUES(?1)", params![key])?;
        Ok(json(200, &wire::WorkspaceResp { key }))
    }

    fn list_repos(&mut self, ws: &str) -> Result<Resp> {
        let mut stmt = self.conn.prepare("SELECT repo_id, name FROM repos WHERE workspace=?1")?;
        let rows = stmt.query_map(params![ws], |r| {
            Ok(wire::RepoInfoWire { repo_id: r.get(0)?, name: r.get::<_, Option<String>>(1)?.unwrap_or_default() })
        })?;
        let mut repos = Vec::new();
        for row in rows {
            repos.push(row?);
        }
        Ok(json(200, &wire::RepoListResp { repos }))
    }

    fn create_repo(&mut self, ws: &str, body: &[u8]) -> Result<Resp> {
        let req: wire::CreateRepoReq = match serde_json::from_slice(body) {
            Ok(r) => r,
            Err(e) => return Ok(json(400, &wire::ErrorResp { message: e.to_string() })),
        };
        let mut rng = rand::thread_rng();
        let repo_id = RepoId::generate(&mut rng).to_hex();
        self.conn.execute(
            "INSERT INTO repos(repo_id, name, workspace, min_size, avg_size, max_size, head)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, NULL)",
            params![repo_id, req.name, ws, req.min_size, req.avg_size, req.max_size],
        )?;
        Ok(json(200, &wire::CreateRepoResp { repo_id }))
    }

    fn get_head(&mut self, repo: RepoId) -> Result<Resp> {
        let head: Option<String> = self.conn.query_row(
            "SELECT head FROM repos WHERE repo_id=?1",
            params![repo.to_hex()],
            |r| r.get::<_, Option<String>>(0),
        )?;
        Ok(json(200, &wire::HeadResp { head }))
    }

    fn cas_head(&mut self, repo: RepoId, body: &[u8]) -> Result<Resp> {
        let req: wire::CasReq = match serde_json::from_slice(body) {
            Ok(r) => r,
            Err(e) => return Ok(json(400, &wire::ErrorResp { message: e.to_string() })),
        };
        let repo_hex = repo.to_hex();
        let tx = self.conn.transaction()?;
        let current: Option<String> = tx.query_row(
            "SELECT head FROM repos WHERE repo_id=?1",
            params![repo_hex],
            |r| r.get::<_, Option<String>>(0),
        )?;
        let accepted = current == req.parent;
        let head = if accepted {
            tx.execute("UPDATE repos SET head=?1 WHERE repo_id=?2", params![req.new, repo_hex])?;
            let seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM journal WHERE repo_id=?1",
                params![repo_hex],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO journal(repo_id, seq, snapshot) VALUES(?1, ?2, ?3)",
                params![repo_hex, seq, req.new],
            )?;
            tx.commit()?;
            Some(req.new.clone())
        } else {
            current
        };
        Ok(json(200, &wire::CasResp { accepted, head }))
    }

    fn missing(&mut self, repo: RepoId, body: &[u8]) -> Result<Resp> {
        let req: wire::MissingReq = match serde_json::from_slice(body) {
            Ok(r) => r,
            Err(e) => return Ok(json(400, &wire::ErrorResp { message: e.to_string() })),
        };
        let mut missing = Vec::new();
        for hex_id in req.have {
            if Digest::from_hex(&hex_id).is_err() {
                return Ok(json(400, &wire::ErrorResp { message: "bad object id".into() }));
            }
            if !self.object_path(&repo, &hex_id).exists() {
                missing.push(hex_id);
            }
        }
        Ok(json(200, &wire::MissingResp { missing }))
    }

    fn put_object(&mut self, repo: RepoId, hash: &str, body: &[u8]) -> Result<Resp> {
        let digest = match Digest::from_hex(hash) {
            Ok(d) => d,
            Err(_) => return Ok(json(400, &wire::ErrorResp { message: "bad object id".into() })),
        };
        if Digest::of(body) != digest {
            return Ok(json(400, &wire::ErrorResp { message: "content does not match id".into() }));
        }
        let path = self.object_path(&repo, hash);
        if !path.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, body)?;
            std::fs::rename(&tmp, &path)?;
        }
        Ok(text(200, "ok"))
    }

    fn get_object(&mut self, repo: RepoId, hash: &str) -> Result<Resp> {
        if Digest::from_hex(hash).is_err() {
            return Ok(json(400, &wire::ErrorResp { message: "bad object id".into() }));
        }
        match std::fs::read(self.object_path(&repo, hash)) {
            Ok(bytes) => Ok(octet_stream(200, bytes)),
            Err(_) => Ok(json(404, &wire::ErrorResp { message: "no such object".into() })),
        }
    }

    /// Serve the change feed. When `longpoll` is set, block until there is
    /// something after `cursor` (or the timeout elapses).
    fn changes(&mut self, repo: RepoId, cursor: u64, longpoll: bool) -> Result<Resp> {
        let deadline = Instant::now() + LONGPOLL_TIMEOUT;
        loop {
            let (entries, max_seq) = self.query_changes(&repo, cursor)?;
            if !longpoll || !entries.is_empty() || Instant::now() >= deadline {
                return Ok(json(200, &wire::ChangesResp { entries, cursor: max_seq }));
            }
            std::thread::sleep(LONGPOLL_TICK);
        }
    }

    fn query_changes(&mut self, repo: &RepoId, cursor: u64) -> Result<(Vec<wire::ChangeEntryWire>, u64)> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, snapshot FROM journal WHERE repo_id=?1 AND seq>?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![repo.to_hex(), cursor as i64], |r| {
            Ok(wire::ChangeEntryWire { seq: r.get::<_, i64>(0)? as u64, snapshot: r.get(1)? })
        })?;
        let mut entries = Vec::new();
        let mut max_seq = cursor;
        for row in rows {
            let e = row?;
            max_seq = max_seq.max(e.seq);
            entries.push(e);
        }
        Ok((entries, max_seq))
    }

    fn object_path(&self, repo: &RepoId, hash: &str) -> PathBuf {
        let (a, b) = hash.split_at(2.min(hash.len()));
        self.objects_dir.join(repo.to_hex()).join(a).join(b)
    }
}

/// A running server on a pool of background threads.
pub struct Handle {
    /// The address the server bound to (useful with `:0` ephemeral ports).
    pub addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    joins: Vec<JoinHandle<()>>,
}

impl Handle {
    /// The base URL clients should use.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        for join in self.joins.drain(..) {
            let _ = join.join();
        }
    }
}

/// Bind a server and run a worker pool on background threads. Pass `127.0.0.1:0`
/// for an ephemeral port (read back from [`Handle::addr`]).
pub fn spawn(data_dir: PathBuf, bind: &str) -> Result<Handle> {
    // Migrate once up front so worker connections never race on table creation.
    App::open(&data_dir)?;
    let server = Arc::new(Server::http(bind).map_err(|e| anyhow!("bind {bind}: {e}"))?);
    let addr = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| anyhow!("server bound to a non-ip address"))?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut joins = Vec::new();
    for _ in 0..WORKERS {
        let server = server.clone();
        let data_dir = data_dir.clone();
        let stop = shutdown.clone();
        joins.push(std::thread::spawn(move || worker(&server, &data_dir, &stop)));
    }
    Ok(Handle { addr, shutdown, joins })
}

fn worker(server: &Server, data_dir: &Path, shutdown: &AtomicBool) {
    let mut app = App::open(data_dir).expect("open server app");
    while !shutdown.load(Ordering::Relaxed) {
        match server.recv_timeout(Duration::from_millis(200)) {
            Ok(Some(request)) => app.handle(request),
            Ok(None) => continue,
            Err(_) => break,
        }
    }
}

fn parse_cursor(query: Option<&str>) -> u64 {
    query
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("cursor=")))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
}

fn header_value(request: &Request, name: &str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.to_string().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().to_string())
}

fn random_key() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn json_header() -> Header {
    Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).expect("valid header")
}

fn octet_header() -> Header {
    Header::from_bytes(&b"Content-Type"[..], &b"application/octet-stream"[..]).expect("valid header")
}

fn json<T: Serialize>(code: u16, value: &T) -> Resp {
    let body = serde_json::to_vec(value).expect("serialize response");
    Response::from_data(body).with_status_code(code).with_header(json_header())
}

fn text(code: u16, msg: &str) -> Resp {
    Response::from_data(msg.as_bytes().to_vec()).with_status_code(code)
}

fn octet_stream(code: u16, bytes: Vec<u8>) -> Resp {
    Response::from_data(bytes).with_status_code(code).with_header(octet_header())
}

fn unauthorized() -> Resp {
    json(401, &wire::ErrorResp { message: "unauthorized".into() })
}
