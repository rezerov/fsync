//! Filesystem scanning: walk the working tree and build the local tree, chunking
//! only files whose fast-check (size + mtime) differs from the baseline.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use fsync_core::chunk::{chunk_with, ChunkerParams};
use fsync_core::object::{FileKind, Manifest};
use fsync_core::{Digest, NodeId};
use rand::rngs::ThreadRng;
use walkdir::WalkDir;

use crate::baseline::BaseEntry;
use crate::config::control_dir_name;

/// Where a chunk's bytes live in a local file, so they can be read for upload.
#[derive(Clone, Debug)]
pub struct ChunkLoc {
    /// The chunk's content digest.
    pub digest: Digest,
    /// Offset within the file.
    pub offset: u64,
    /// Length in bytes.
    pub len: usize,
}

/// A scanned local file.
#[derive(Clone, Debug)]
pub struct LocalFile {
    /// Stable node identity (reused from the baseline, or freshly minted).
    pub node_id: NodeId,
    /// Content id (manifest digest).
    pub content_id: Digest,
    /// The manifest, present only if the file was (re)chunked this scan. `None`
    /// means the fast-check matched the baseline, so its content is unchanged and
    /// already on the server.
    pub manifest: Option<Manifest>,
    /// Chunk locations for reading bytes to upload (empty if `manifest` is `None`).
    pub chunk_locs: Vec<ChunkLoc>,
    /// POSIX mode bits.
    pub mode: u32,
    /// Size in bytes.
    pub size: u64,
    /// Modification time (seconds since epoch).
    pub mtime: i64,
}

/// Scan `root`, returning the local tree keyed by relative `/`-separated path.
///
/// Skips the `.fsync` control directory. Uses the baseline for the fast-check
/// (unchanged size+mtime ⇒ reuse the baseline content id without re-hashing).
pub fn scan(
    root: &Path,
    params: ChunkerParams,
    base: &BTreeMap<String, BaseEntry>,
    rng: &mut ThreadRng,
) -> Result<BTreeMap<String, LocalFile>> {
    let mut out = BTreeMap::new();

    let control = control_dir_name();
    for entry in WalkDir::new(root).into_iter().filter_entry(|e| {
        // Skip the control directory entirely.
        !(e.file_type().is_dir() && e.file_name().to_str() == Some(control.as_str()))
    }) {
        let entry = entry.context("walk error")?;
        if entry.file_type().is_dir() {
            continue;
        }
        let abs = entry.path();
        let rel = match abs.strip_prefix(root) {
            Ok(r) => path_to_slash(r),
            Err(_) => continue,
        };
        if rel.is_empty() {
            continue;
        }

        let meta = std::fs::symlink_metadata(abs).with_context(|| format!("stat {rel}"))?;
        let mode = file_mode(&meta);
        let mtime = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(abs)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let manifest = Manifest {
                kind: FileKind::Symlink,
                chunks: Vec::new(),
                size: 0,
                mode,
                symlink_target: Some(target),
            };
            let content_id = manifest.id();
            let node_id = base.get(&rel).map(|b| b.node_id).unwrap_or_else(|| NodeId::generate(rng));
            out.insert(
                rel,
                LocalFile { node_id, content_id, manifest: Some(manifest), chunk_locs: Vec::new(), mode, size: 0, mtime },
            );
            continue;
        }

        let size = meta.len();
        let node_id = base.get(&rel).map(|b| b.node_id).unwrap_or_else(|| NodeId::generate(rng));

        // Fast-check: unchanged size + mtime (and same mode) ⇒ reuse baseline.
        if let Some(b) = base.get(&rel) {
            if b.size == size && b.mtime == mtime && b.mode == mode {
                out.insert(
                    rel,
                    LocalFile {
                        node_id,
                        content_id: b.content_id,
                        manifest: None,
                        chunk_locs: Vec::new(),
                        mode,
                        size,
                        mtime,
                    },
                );
                continue;
            }
        }

        // Changed (or new): read and chunk.
        let data = std::fs::read(abs).with_context(|| format!("read {rel}"))?;
        let chunks = chunk_with(&data, params);
        let chunk_locs: Vec<ChunkLoc> = chunks
            .iter()
            .map(|c| ChunkLoc { digest: c.digest, offset: c.offset as u64, len: c.len })
            .collect();
        let manifest = Manifest {
            kind: FileKind::Regular,
            chunks: chunks.iter().map(|c| c.digest).collect(),
            size: data.len() as u64,
            mode,
            symlink_target: None,
        };
        let content_id = manifest.id();
        out.insert(
            rel,
            LocalFile {
                node_id,
                content_id,
                manifest: Some(manifest),
                chunk_locs,
                mode,
                size,
                mtime,
            },
        );
    }

    Ok(out)
}

/// Convert a relative path to a `/`-separated string.
fn path_to_slash(p: &Path) -> String {
    let mut parts = Vec::new();
    for comp in p.components() {
        parts.push(comp.as_os_str().to_string_lossy().to_string());
    }
    parts.join("/")
}

#[cfg(unix)]
fn file_mode(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    meta.mode()
}

#[cfg(not(unix))]
fn file_mode(_meta: &std::fs::Metadata) -> u32 {
    0
}
