//! Filesystem scanning: walk the working tree and build the local tree, chunking
//! only files whose fast-check (size + mtime) differs from the baseline.
//!
//! Two filters shape what the scan admits (design `02` §8 and the git module):
//! the [`IgnoreSet`] (defaults plus `.fsyncignore`), and git classification —
//! machine-local `.git` state (index, locks, logs, config) is never synced, while
//! objects and refs are.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use fsync_core::chunk::{chunk_with, ChunkerParams};
use fsync_core::ignore::{IgnoreSet, IGNORE_FILE};
use fsync_core::object::{FileKind, Manifest};
use fsync_core::{git, Digest, NodeId};
use rand::rngs::ThreadRng;
use walkdir::WalkDir;

use crate::baseline::BaseEntry;
use crate::config::control_dir_name;

/// Load the effective ignore rules for `root`: built-in defaults plus the
/// repo's `.fsyncignore` if present.
pub fn load_ignore(root: &Path) -> IgnoreSet {
    match std::fs::read_to_string(root.join(IGNORE_FILE)) {
        Ok(contents) => IgnoreSet::with_file_contents(&contents),
        Err(_) => IgnoreSet::defaults(),
    }
}

/// Whether a repo-relative path is admitted into the synced set.
///
/// Excluded: the control directory, ignored paths, and machine-local `.git`
/// state. Included: ordinary files, and `.git` objects/refs (synced
/// semantically, never as opaque local state).
pub fn is_synced(path: &str, is_dir: bool, ignore: &IgnoreSet, control: &str) -> bool {
    if path == control || path.starts_with(&format!("{control}/")) {
        return false;
    }
    if git::is_git_path(path) {
        // Git paths bypass user ignore rules (a `.gitignore`-style rule must not
        // silently drop repository objects) but obey git classification.
        //
        // Directories are judged by whether they *lead to* syncable state: `.git`
        // itself is never synced as an entry, but must be walked to reach the
        // objects and refs beneath it.
        return if is_dir { git::should_descend(path) } else { git::should_sync(path) };
    }
    !ignore.is_ignored(path, is_dir)
}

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
    let ignore = load_ignore(root);
    let root_owned = root.to_path_buf();

    // Prune whole directories during the walk so we never descend into
    // node_modules/, target/, or machine-local .git state.
    let walker = WalkDir::new(root).into_iter().filter_entry(move |e| {
        let rel = match e.path().strip_prefix(&root_owned) {
            Ok(r) => path_to_slash(r),
            Err(_) => return true,
        };
        if rel.is_empty() {
            return true; // the root itself
        }
        is_synced(&rel, e.file_type().is_dir(), &ignore, &control)
    });

    for entry in walker {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> IgnoreSet {
        IgnoreSet::defaults()
    }

    #[test]
    fn control_directory_is_excluded() {
        let ig = defaults();
        assert!(!is_synced(".fsync", true, &ig, ".fsync"));
        assert!(!is_synced(".fsync/config.json", false, &ig, ".fsync"));
        // A differently-named control dir is honoured (FSYNC_CONTROL_DIR).
        assert!(!is_synced(".delvisor/config.json", false, &ig, ".delvisor"));
        assert!(is_synced(".fsync/config.json", false, &ig, ".delvisor"));
    }

    #[test]
    fn ordinary_files_are_synced() {
        let ig = defaults();
        assert!(is_synced("src/main.rs", false, &ig, ".fsync"));
        assert!(is_synced(".env", false, &ig, ".fsync"));
    }

    #[test]
    fn ignored_artifacts_are_excluded() {
        let ig = defaults();
        assert!(!is_synced("node_modules", true, &ig, ".fsync"));
        assert!(!is_synced("target/debug/app", false, &ig, ".fsync"));
        assert!(!is_synced("app.log", false, &ig, ".fsync"));
    }

    #[test]
    fn git_objects_and_refs_sync_but_local_state_does_not() {
        let ig = defaults();
        assert!(is_synced(".git/objects/ab/cdef", false, &ig, ".fsync"));
        assert!(is_synced(".git/refs/heads/main", false, &ig, ".fsync"));
        assert!(is_synced(".git/HEAD", false, &ig, ".fsync"));

        assert!(!is_synced(".git/index", false, &ig, ".fsync"));
        assert!(!is_synced(".git/config", false, &ig, ".fsync"));
        assert!(!is_synced(".git/logs/HEAD", false, &ig, ".fsync"));
        assert!(!is_synced(".git/index.lock", false, &ig, ".fsync"));
    }

    #[test]
    fn git_directories_are_walked_so_objects_are_reachable() {
        // Regression guard: pruning `.git` as a directory would make objects and
        // refs unreachable, silently disabling git sync entirely.
        let ig = defaults();
        assert!(is_synced(".git", true, &ig, ".fsync"), "must descend into .git");
        assert!(is_synced(".git/objects", true, &ig, ".fsync"));
        assert!(is_synced(".git/refs/heads", true, &ig, ".fsync"));
        assert!(!is_synced(".git/logs", true, &ig, ".fsync"), "local subtree is pruned");
        assert!(!is_synced(".git/hooks", true, &ig, ".fsync"));
    }

    #[test]
    fn user_ignore_rules_cannot_drop_git_objects() {
        // A broad user rule must not silently exclude repository objects.
        let mut ig = IgnoreSet::defaults();
        ig.add_lines("**\n");
        assert!(is_synced(".git/objects/ab/cdef", false, &ig, ".fsync"));
    }

    #[test]
    fn load_ignore_reads_the_repo_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".fsyncignore"), "custom-secret.txt\n").unwrap();
        let ig = load_ignore(dir.path());
        assert!(ig.is_ignored("custom-secret.txt", false));
        assert!(ig.is_ignored("node_modules/x", false), "defaults still apply");
    }

    #[test]
    fn load_ignore_falls_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let ig = load_ignore(dir.path());
        assert!(ig.is_ignored("target/x", false));
        assert!(!ig.is_ignored("src/main.rs", false));
    }
}
