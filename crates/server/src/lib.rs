//! The reference fsync server.
//!
//! Deliberately dumb (design `03` §1): it stores content-addressed objects,
//! answers have/want, holds the per-repo head advanced only by compare-and-swap,
//! appends a change journal, and enforces owner-only access. It never merges.
//!
//! Storage split (design `02` §6): immutable objects live on the filesystem
//! (`<data>/objects/<repo>/<ab>/<rest>`); mutable metadata (accounts, repos,
//! heads, journal) lives in SQLite (`<data>/meta.db`). Milestone-1 auth is
//! minimal built-in accounts (decision Q1): usernames + plaintext dev passwords +
//! bearer tokens. The server is single-threaded (one request at a time); requests
//! are short (no long-poll yet — clients poll `changes`).

#![forbid(unsafe_code)]

use std::io::{Cursor, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use fsync_core::{Digest, DeviceId, RepoId};
use proto::wire;
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use tiny_http::{Header, Method, Request, Response, Server};

type Resp = Response<Cursor<Vec<u8>>>;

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
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS users(
                 username TEXT PRIMARY KEY, password TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS tokens(
                 token TEXT PRIMARY KEY, username TEXT NOT NULL, device_id TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS repos(
                 repo_id TEXT PRIMARY KEY, name TEXT, owner TEXT NOT NULL,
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
            (Method::Post, ["v1", "login"]) => self.login(body),

            (Method::Post, ["v1", "repos"]) => {
                let user = require_auth(&self.conn, auth)?;
                match user {
                    Some(u) => self.create_repo(&u, body),
                    None => Ok(unauthorized()),
                }
            }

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
                let cursor = query
                    .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("cursor=")))
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                self.with_repo(auth, repo, |app, r| app.changes(r, cursor))
            }

            _ => Ok(json(404, &wire::ErrorResp { message: "not found".into() })),
        }
    }

    /// Resolve auth + repo ownership, then run `f` with the parsed repo id.
    fn with_repo(
        &mut self,
        auth: Option<&str>,
        repo_hex: &str,
        f: impl FnOnce(&mut App, RepoId) -> Result<Resp>,
    ) -> Result<Resp> {
        let user = match require_auth(&self.conn, auth)? {
            Some(u) => u,
            None => return Ok(unauthorized()),
        };
        let repo = match RepoId::from_hex(repo_hex) {
            Ok(r) => r,
            Err(_) => return Ok(json(400, &wire::ErrorResp { message: "bad repo id".into() })),
        };
        let owner: Option<String> = self
            .conn
            .query_row("SELECT owner FROM repos WHERE repo_id=?1", params![repo_hex], |r| r.get(0))
            .optional()?;
        match owner {
            Some(o) if o == user => f(self, repo),
            // Hide existence of repos the user doesn't own.
            _ => Ok(json(404, &wire::ErrorResp { message: "no such repo".into() })),
        }
    }

    fn login(&mut self, body: &[u8]) -> Result<Resp> {
        let req: wire::LoginReq = match serde_json::from_slice(body) {
            Ok(r) => r,
            Err(e) => return Ok(json(400, &wire::ErrorResp { message: e.to_string() })),
        };
        let existing: Option<String> = self
            .conn
            .query_row("SELECT password FROM users WHERE username=?1", params![req.username], |r| {
                r.get(0)
            })
            .optional()?;
        match existing {
            Some(pw) if pw != req.password => return Ok(unauthorized()),
            Some(_) => {}
            None => {
                self.conn.execute(
                    "INSERT INTO users(username, password) VALUES(?1, ?2)",
                    params![req.username, req.password],
                )?;
            }
        }
        let mut rng = rand::thread_rng();
        let device_id = DeviceId::generate(&mut rng).to_hex();
        let token = random_token();
        self.conn.execute(
            "INSERT INTO tokens(token, username, device_id) VALUES(?1, ?2, ?3)",
            params![token, req.username, device_id],
        )?;
        Ok(json(200, &wire::LoginResp { token, device_id }))
    }

    fn create_repo(&mut self, user: &str, body: &[u8]) -> Result<Resp> {
        let req: wire::CreateRepoReq = match serde_json::from_slice(body) {
            Ok(r) => r,
            Err(e) => return Ok(json(400, &wire::ErrorResp { message: e.to_string() })),
        };
        let mut rng = rand::thread_rng();
        let repo_id = RepoId::generate(&mut rng).to_hex();
        self.conn.execute(
            "INSERT INTO repos(repo_id, name, owner, min_size, avg_size, max_size, head)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, NULL)",
            params![repo_id, req.name, user, req.min_size, req.avg_size, req.max_size],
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
            // Reject: leave head untouched (transaction rolls back on drop).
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
        // Content-address integrity: the id must be the hash of the bytes.
        if Digest::of(body) != digest {
            return Ok(json(400, &wire::ErrorResp { message: "content does not match id".into() }));
        }
        let path = self.object_path(&repo, hash);
        if !path.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // Write to a temp file then rename for atomic, idempotent puts.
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
        let path = self.object_path(&repo, hash);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(octet_stream(200, bytes)),
            Err(_) => Ok(json(404, &wire::ErrorResp { message: "no such object".into() })),
        }
    }

    fn changes(&mut self, repo: RepoId, cursor: u64) -> Result<Resp> {
        let repo_hex = repo.to_hex();
        let mut stmt = self.conn.prepare(
            "SELECT seq, snapshot FROM journal WHERE repo_id=?1 AND seq>?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![repo_hex, cursor as i64], |r| {
            Ok(wire::ChangeEntryWire { seq: r.get::<_, i64>(0)? as u64, snapshot: r.get(1)? })
        })?;
        let mut entries = Vec::new();
        let mut max_seq = cursor;
        for row in rows {
            let e = row?;
            max_seq = max_seq.max(e.seq);
            entries.push(e);
        }
        Ok(json(200, &wire::ChangesResp { entries, cursor: max_seq }))
    }

    fn object_path(&self, repo: &RepoId, hash: &str) -> PathBuf {
        let (a, b) = hash.split_at(2.min(hash.len()));
        self.objects_dir.join(repo.to_hex()).join(a).join(b)
    }
}

/// A running server on a background thread, for tests and embedding.
pub struct Handle {
    /// The address the server bound to (useful with `:0` ephemeral ports).
    pub addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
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
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Bind a server and run it on a background thread. Pass `127.0.0.1:0` to get an
/// ephemeral port (read back from [`Handle::addr`]).
pub fn spawn(data_dir: PathBuf, bind: &str) -> Result<Handle> {
    let server = Server::http(bind).map_err(|e| anyhow!("bind {bind}: {e}"))?;
    let addr = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| anyhow!("server bound to a non-ip address"))?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let stop = shutdown.clone();
    let join = std::thread::spawn(move || {
        let mut app = App::open(&data_dir).expect("open server app");
        run(&mut app, &server, &stop);
    });
    Ok(Handle { addr, shutdown, join: Some(join) })
}

/// Run the accept loop until `shutdown` is set.
pub fn run(app: &mut App, server: &Server, shutdown: &AtomicBool) {
    while !shutdown.load(Ordering::Relaxed) {
        match server.recv_timeout(Duration::from_millis(200)) {
            Ok(Some(request)) => app.handle(request),
            Ok(None) => continue,
            Err(_) => break,
        }
    }
}

fn require_auth(conn: &Connection, auth: Option<&str>) -> Result<Option<String>> {
    let token = match auth.and_then(|h| h.strip_prefix("Bearer ")) {
        Some(t) => t,
        None => return Ok(None),
    };
    let user: Option<String> = conn
        .query_row("SELECT username FROM tokens WHERE token=?1", params![token], |r| r.get(0))
        .optional()?;
    Ok(user)
}

fn header_value(request: &Request, name: &str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.to_string().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().to_string())
}

fn random_token() -> String {
    let mut bytes = [0u8; 24];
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
