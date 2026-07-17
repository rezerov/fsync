//! Per-folder client configuration, stored in `<root>/.fsync/config.json`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fsync_core::chunk::ChunkerParams;
use fsync_core::{RepoId, ReplicaId};
use serde::{Deserialize, Serialize};

/// The control directory name inside a synced folder.
pub const CONTROL_DIR: &str = ".fsync";

/// Persistent configuration for one attached working tree (one replica).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    /// Base URL of the server, e.g. `http://127.0.0.1:8080`.
    pub server_url: String,
    /// The repo this folder is attached to (hex).
    pub repo_id: String,
    /// This replica's id (hex) — distinct per attached folder, even on one device.
    pub replica_id: String,
    /// Bearer token for the server.
    pub token: String,
    /// Account username (for reference/re-login).
    pub username: String,
    /// Chunker parameters, fixed at repo creation so all replicas agree.
    pub min_size: u32,
    /// Average chunk size.
    pub avg_size: u32,
    /// Maximum chunk size.
    pub max_size: u32,
}

impl Config {
    /// The `.fsync` control directory for `root`.
    pub fn control_dir(root: &Path) -> PathBuf {
        root.join(CONTROL_DIR)
    }

    /// The config file path for `root`.
    pub fn path(root: &Path) -> PathBuf {
        Self::control_dir(root).join("config.json")
    }

    /// The baseline database path for `root`.
    pub fn baseline_path(root: &Path) -> PathBuf {
        Self::control_dir(root).join("baseline.db")
    }

    /// Whether `root` is already initialized.
    pub fn exists(root: &Path) -> bool {
        Self::path(root).exists()
    }

    /// Load configuration for `root`.
    pub fn load(root: &Path) -> Result<Config> {
        let path = Self::path(root);
        let bytes = std::fs::read(&path)
            .with_context(|| format!("read config {} (is this folder initialized?)", path.display()))?;
        let cfg = serde_json::from_slice(&bytes).context("parse config")?;
        Ok(cfg)
    }

    /// Persist configuration for `root`, creating `.fsync/` if needed.
    pub fn save(&self, root: &Path) -> Result<()> {
        std::fs::create_dir_all(Self::control_dir(root)).context("create .fsync dir")?;
        let bytes = serde_json::to_vec_pretty(self).context("serialize config")?;
        std::fs::write(Self::path(root), bytes).context("write config")?;
        Ok(())
    }

    /// The repo id as a typed value.
    pub fn repo(&self) -> Result<RepoId> {
        RepoId::from_hex(&self.repo_id).map_err(|e| anyhow::anyhow!("bad repo id: {e}"))
    }

    /// The replica id as a typed value.
    pub fn replica(&self) -> Result<ReplicaId> {
        ReplicaId::from_hex(&self.replica_id).map_err(|e| anyhow::anyhow!("bad replica id: {e}"))
    }

    /// The chunker parameters as a typed value.
    pub fn params(&self) -> ChunkerParams {
        ChunkerParams { min_size: self.min_size, avg_size: self.avg_size, max_size: self.max_size }
    }
}
