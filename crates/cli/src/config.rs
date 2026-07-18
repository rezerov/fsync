//! Per-folder client configuration, stored in the control directory
//! (`<root>/.fsync/config.json` by default).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fsync_core::chunk::ChunkerParams;
use fsync_core::{RepoId, ReplicaId};
use serde::{Deserialize, Serialize};

/// The default control directory name.
pub const DEFAULT_CONTROL_DIR: &str = ".fsync";

/// The control directory name to use.
///
/// Configurable via the `FSYNC_CONTROL_DIR` environment variable so software
/// embedding fsync (e.g. Delvisor) can use its own name like `.delvisor`.
/// Defaults to [`DEFAULT_CONTROL_DIR`].
pub fn control_dir_name() -> String {
    std::env::var("FSYNC_CONTROL_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_CONTROL_DIR.to_string())
}

/// Persistent configuration for one attached working tree (one replica).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    /// Base URL of the server, e.g. `http://127.0.0.1:8080`.
    pub server_url: String,
    /// The repo (project) this folder is attached to (hex).
    pub repo_id: String,
    /// This replica's id (hex) — distinct per attached folder, even on one device.
    pub replica_id: String,
    /// The workspace private key used to authenticate with the server.
    pub workspace_key: String,
    /// Chunker parameters, fixed at repo creation so all replicas agree.
    pub min_size: u32,
    /// Average chunk size.
    pub avg_size: u32,
    /// Maximum chunk size.
    pub max_size: u32,
}

impl Config {
    /// The control directory for `root`.
    pub fn control_dir(root: &Path) -> PathBuf {
        root.join(control_dir_name())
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
        let bytes = std::fs::read(&path).with_context(|| {
            format!("read config {} (is this folder initialized?)", path.display())
        })?;
        let cfg = serde_json::from_slice(&bytes).context("parse config")?;
        Ok(cfg)
    }

    /// Persist configuration for `root`, creating the control dir if needed.
    pub fn save(&self, root: &Path) -> Result<()> {
        std::fs::create_dir_all(Self::control_dir(root)).context("create control dir")?;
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
