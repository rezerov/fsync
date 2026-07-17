//! The local baseline: the last-synced state of every path, which is the *base*
//! tree of the three-way reconcile. Stored in SQLite at `<root>/.fsync/baseline.db`.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use fsync_core::{Digest, NodeId, VersionVector};
use rusqlite::{params, Connection, OptionalExtension};

/// One path's last-synced facts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseEntry {
    /// Stable node identity.
    pub node_id: NodeId,
    /// Last-synced content id (manifest digest).
    pub content_id: Digest,
    /// POSIX mode bits.
    pub mode: u32,
    /// Size in bytes.
    pub size: u64,
    /// Advisory modification time (seconds since epoch), for fast change checks.
    pub mtime: i64,
    /// Per-file version vector.
    pub vv: VersionVector,
}

/// The baseline database.
pub struct Baseline {
    conn: Connection,
}

impl Baseline {
    /// Open (creating if needed) the baseline database.
    pub fn open(path: &Path) -> Result<Baseline> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(path).context("open baseline db")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS entries(
                 path TEXT PRIMARY KEY,
                 node_id TEXT NOT NULL,
                 content_id TEXT NOT NULL,
                 mode INTEGER NOT NULL,
                 size INTEGER NOT NULL,
                 mtime INTEGER NOT NULL,
                 vv BLOB NOT NULL);
             CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);",
        )
        .context("init baseline schema")?;
        Ok(Baseline { conn })
    }

    /// Load the entire baseline as a path-keyed map.
    pub fn load(&self) -> Result<BTreeMap<String, BaseEntry>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, node_id, content_id, mode, size, mtime, vv FROM entries")?;
        let rows = stmt.query_map([], |r| {
            let path: String = r.get(0)?;
            let node_hex: String = r.get(1)?;
            let content_hex: String = r.get(2)?;
            let mode: i64 = r.get(3)?;
            let size: i64 = r.get(4)?;
            let mtime: i64 = r.get(5)?;
            let vv_blob: Vec<u8> = r.get(6)?;
            Ok((path, node_hex, content_hex, mode, size, mtime, vv_blob))
        })?;
        let mut map = BTreeMap::new();
        for row in rows {
            let (path, node_hex, content_hex, mode, size, mtime, vv_blob) = row?;
            let entry = BaseEntry {
                node_id: NodeId::from_hex(&node_hex).map_err(to_anyhow)?,
                content_id: Digest::from_hex(&content_hex).map_err(to_anyhow)?,
                mode: mode as u32,
                size: size as u64,
                mtime,
                vv: bincode::deserialize(&vv_blob).context("decode vv")?,
            };
            map.insert(path, entry);
        }
        Ok(map)
    }

    /// Replace the entire baseline atomically with `entries`.
    pub fn replace_all(&mut self, entries: &BTreeMap<String, BaseEntry>) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM entries", [])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO entries(path, node_id, content_id, mode, size, mtime, vv)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for (path, e) in entries {
                let vv_blob = bincode::serialize(&e.vv).context("encode vv")?;
                stmt.execute(params![
                    path,
                    e.node_id.to_hex(),
                    e.content_id.to_hex(),
                    e.mode as i64,
                    e.size as i64,
                    e.mtime,
                    vv_blob,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The last-synced head snapshot id, if any.
    pub fn head(&self) -> Result<Option<Digest>> {
        let v: Option<String> = self
            .conn
            .query_row("SELECT v FROM meta WHERE k='head'", [], |r| r.get(0))
            .optional()?;
        match v {
            Some(h) => Ok(Some(Digest::from_hex(&h).map_err(to_anyhow)?)),
            None => Ok(None),
        }
    }

    /// Record the last-synced head snapshot id.
    pub fn set_head(&mut self, head: Option<Digest>) -> Result<()> {
        match head {
            Some(h) => self.conn.execute(
                "INSERT INTO meta(k, v) VALUES('head', ?1)
                 ON CONFLICT(k) DO UPDATE SET v=excluded.v",
                params![h.to_hex()],
            )?,
            None => self.conn.execute("DELETE FROM meta WHERE k='head'", [])?,
        };
        Ok(())
    }
}

fn to_anyhow<E: std::fmt::Display>(e: E) -> anyhow::Error {
    anyhow::anyhow!("{e}")
}
