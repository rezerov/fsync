//! The sync engine: one `sync` reconciles local disk, the server head, and the
//! baseline, converging all three. Server-mediated, state-based, keep-both
//! conflict resolution with the server's head CAS deciding the canonical winner.
//!
//! Milestone-1 simplifications are documented in `lib.rs` and the design docs.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use fsync_core::object::Manifest;
use fsync_core::{Digest, FileKind, NodeId, PathEntry, ReplicaId, Snapshot, VersionVector};
use proto::{CasOutcome, Transport};

use crate::baseline::{BaseEntry, Baseline};
use crate::client::HttpClient;
use crate::config::Config;
use crate::scan::{scan, ChunkLoc, LocalFile};

/// A summary of what one sync did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncSummary {
    /// Objects uploaded to the server.
    pub uploaded_objects: usize,
    /// Files written to disk from the server.
    pub downloaded_files: usize,
    /// Files deleted from disk.
    pub deleted_files: usize,
    /// Conflicts resolved (conflicted copies created).
    pub conflicts: usize,
    /// Whether anything changed (false ⇒ already converged).
    pub changed: bool,
    /// The head snapshot id after the sync (hex), if any.
    pub head: Option<String>,
    /// True when the sync was skipped because a git operation was in progress.
    pub quiesced: bool,
}

/// Run one reconcile cycle for the folder at `root`.
///
/// If a git operation (merge, rebase, checkout holding the index lock, …) is in
/// progress, the sync **quiesces**: it returns immediately without touching the
/// tree, because the working tree and `.git` are transiently inconsistent and
/// capturing them would propagate a half-applied state (design `02` §1.3).
pub fn sync(root: &Path) -> Result<SyncSummary> {
    if fsync_core::git::operation_in_progress(root) {
        return Ok(SyncSummary { quiesced: true, ..Default::default() });
    }
    let cfg = Config::load(root)?;
    let client = HttpClient::new(&cfg.server_url).with_key(cfg.workspace_key.clone());
    let repo = cfg.repo()?;
    let replica = cfg.replica()?;
    let params = cfg.params();
    let mut baseline = Baseline::open(&Config::baseline_path(root))?;
    let mut rng = rand::thread_rng();

    // Retry loop: if the head moves under us (another replica committed first),
    // re-reconcile against the new head and try again.
    for _attempt in 0..8 {
        let base = baseline.load()?;
        let local = scan(root, params, &base, &mut rng)?;
        let remote_head = client.get_head(repo).map_err(anyhow_from)?;
        let remote_snap = match remote_head {
            Some(h) => Snapshot::decode(&client.get_object(repo, h).map_err(anyhow_from)?)?,
            None => Snapshot::empty(),
        };
        let mut remote: BTreeMap<String, PathEntry> = BTreeMap::new();
        for e in &remote_snap.entries {
            remote.insert(e.path.clone(), e.clone());
        }

        let plan = build_plan(root, &base, &local, &remote, replica, &mut rng);

        // Converged? No pending disk/upload work and the target equals the remote.
        let target_entries: BTreeMap<&str, &PathEntry> =
            plan.new_entries.iter().map(|e| (e.path.as_str(), e)).collect();
        let remote_entries: BTreeMap<&str, &PathEntry> =
            remote_snap.entries.iter().map(|e| (e.path.as_str(), e)).collect();
        let no_ops = plan.uploads.is_empty()
            && plan.remote_writes.is_empty()
            && plan.deletes.is_empty()
            && plan.copies.is_empty();
        if no_ops && target_entries == remote_entries {
            baseline.replace_all(&plan.new_base)?;
            baseline.set_head(remote_head)?;
            return Ok(SyncSummary {
                changed: false,
                head: remote_head.map(|h| h.to_hex()),
                ..Default::default()
            });
        }

        // Build the new snapshot from the resolved target tree.
        let parents = remote_head.map(|h| vec![h]).unwrap_or_default();
        let snapshot = Snapshot::new(plan.new_entries.clone(), parents, replica, remote_snap.seq + 1);
        let snapshot_id = snapshot.id();

        // Ensure every referenced object is on the server (have/want), then push.
        let mut providers: BTreeMap<Digest, Provider> = BTreeMap::new();
        for u in &plan.uploads {
            providers.insert(u.manifest.id(), Provider::Bytes(u.manifest.encode()));
            for cl in &u.chunk_locs {
                providers
                    .entry(cl.digest)
                    .or_insert_with(|| Provider::Range(u.source.clone(), cl.offset, cl.len));
            }
        }
        providers.insert(snapshot_id, Provider::Bytes(snapshot.encode()));

        let have: Vec<Digest> = providers.keys().copied().collect();
        let missing = client.missing(repo, &have).map_err(anyhow_from)?;
        let mut uploaded = 0usize;
        for id in &missing {
            let bytes = match providers.get(id) {
                Some(Provider::Bytes(b)) => b.clone(),
                Some(Provider::Range(path, off, len)) => read_range(path, *off, *len)?,
                None => continue,
            };
            client.put_object(repo, *id, &bytes).map_err(anyhow_from)?;
            uploaded += 1;
        }

        // Advance the head; on rejection, another replica won — re-reconcile.
        match client.cas_head(repo, remote_head, snapshot_id).map_err(anyhow_from)? {
            CasOutcome::Rejected { .. } => continue,
            CasOutcome::Accepted => {}
        }

        // Apply disk changes now that the head is committed.
        let mut new_base = plan.new_base.clone();

        // Conflict copies first, while the original still holds local content.
        for (from, to) in &plan.copies {
            let src = rel_join(root, from);
            let dst = rel_join(root, to);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).ok();
            }
            fs::copy(&src, &dst).with_context(|| format!("write conflicted copy {to}"))?;
        }

        // Remote-sourced writes (downloads / overwrites).
        let mut downloaded = 0usize;
        for rw in &plan.remote_writes {
            let base_entry = write_remote_file(root, &client, repo, rw)?;
            new_base.insert(rw.path.clone(), base_entry);
            downloaded += 1;
        }

        // Local deletions.
        let mut deleted = 0usize;
        for path in &plan.deletes {
            let p = rel_join(root, path);
            if p.exists() {
                fs::remove_file(&p).ok();
                deleted += 1;
            }
            new_base.remove(path);
        }

        baseline.replace_all(&new_base)?;
        baseline.set_head(Some(snapshot_id))?;

        return Ok(SyncSummary {
            uploaded_objects: uploaded,
            downloaded_files: downloaded,
            deleted_files: deleted,
            conflicts: plan.conflicts,
            changed: true,
            head: Some(snapshot_id.to_hex()),
            quiesced: false,
        });
    }

    Err(anyhow!("head kept moving; another replica is very active — try again"))
}

/// Where to get an object's bytes when the server reports it missing.
enum Provider {
    Bytes(Vec<u8>),
    Range(PathBuf, u64, usize),
}

/// A file to upload: its manifest and where to read its chunk bytes.
struct Upload {
    manifest: Manifest,
    chunk_locs: Vec<ChunkLoc>,
    source: PathBuf,
}

/// A remote-sourced file to write to disk.
struct RemoteWrite {
    path: String,
    content_id: Digest,
    node_id: NodeId,
    vv: VersionVector,
}

/// The reconciliation plan.
#[derive(Default)]
struct Plan {
    new_entries: Vec<PathEntry>,
    uploads: Vec<Upload>,
    remote_writes: Vec<RemoteWrite>,
    copies: Vec<(String, String)>,
    deletes: Vec<String>,
    new_base: BTreeMap<String, BaseEntry>,
    conflicts: usize,
}

/// Three-way reconcile of base/local/remote into a [`Plan`].
fn build_plan(
    root: &Path,
    base: &BTreeMap<String, BaseEntry>,
    local: &BTreeMap<String, LocalFile>,
    remote: &BTreeMap<String, PathEntry>,
    replica: ReplicaId,
    rng: &mut rand::rngs::ThreadRng,
) -> Plan {
    let mut plan = Plan::default();

    let mut paths: Vec<&String> =
        base.keys().chain(local.keys()).chain(remote.keys()).collect();
    paths.sort();
    paths.dedup();

    for path in paths {
        let b = base.get(path).map(|e| e.content_id);
        let lf = local.get(path);
        let re = remote.get(path);
        let l = lf.map(|f| f.content_id);
        let r = re.map(|e| e.content);

        if l == r {
            // Both sides agree (including both-absent). Adopt the remote identity
            // when present so unchanged trees don't churn a new snapshot.
            if let (Some(lf), Some(re)) = (lf, re) {
                plan.new_entries.push(re.clone());
                plan.new_base.insert(
                    path.clone(),
                    BaseEntry {
                        node_id: re.node_id,
                        content_id: re.content,
                        mode: lf.mode,
                        size: lf.size,
                        mtime: lf.mtime,
                        vv: re.vv.clone(),
                    },
                );
            }
        } else if l == b {
            // Local unchanged; take remote (which may be a deletion).
            match re {
                Some(re) => keep_remote(&mut plan, path, re),
                None => plan.deletes.push(path.clone()),
            }
        } else if r == b {
            // Remote unchanged; take local (which may be a deletion).
            if let Some(lf) = lf {
                keep_local(root, &mut plan, path, lf, base.get(path), replica);
            }
            // local absent (deleted) ⇒ omit from snapshot: nothing to push.
        } else {
            // Genuine conflict.
            plan.conflicts += 1;
            match (lf, re) {
                (None, Some(re)) => keep_remote(&mut plan, path, re), // local del vs remote edit
                (Some(lf), None) => {
                    keep_local(root, &mut plan, path, lf, base.get(path), replica) // remote del vs local edit
                }
                (Some(lf), Some(re)) => {
                    // Keep the (already committed) remote at the canonical path;
                    // demote our local content to a deterministic conflicted copy.
                    keep_remote(&mut plan, path, re);
                    let cpath = conflict_name(path, replica);
                    if let Some(manifest) = &lf.manifest {
                        plan.uploads.push(Upload {
                            manifest: manifest.clone(),
                            chunk_locs: lf.chunk_locs.clone(),
                            source: rel_join(root, path),
                        });
                    }
                    let cnode = NodeId::generate(rng);
                    let mut vv = VersionVector::new();
                    vv.increment(replica);
                    plan.new_entries.push(PathEntry {
                        path: cpath.clone(),
                        node_id: cnode,
                        content: lf.content_id,
                        vv: vv.clone(),
                    });
                    plan.copies.push((path.clone(), cpath.clone()));
                    plan.new_base.insert(
                        cpath,
                        BaseEntry {
                            node_id: cnode,
                            content_id: lf.content_id,
                            mode: lf.mode,
                            size: lf.size,
                            mtime: lf.mtime,
                            vv,
                        },
                    );
                }
                (None, None) => {}
            }
        }
    }

    plan
}

fn keep_remote(plan: &mut Plan, path: &str, re: &PathEntry) {
    plan.new_entries.push(re.clone());
    plan.remote_writes.push(RemoteWrite {
        path: path.to_string(),
        content_id: re.content,
        node_id: re.node_id,
        vv: re.vv.clone(),
    });
    // Base row for this path is filled after the file is written.
}

fn keep_local(
    root: &Path,
    plan: &mut Plan,
    path: &str,
    lf: &LocalFile,
    base_entry: Option<&BaseEntry>,
    replica: ReplicaId,
) {
    let changed = lf.manifest.is_some();
    let mut vv = base_entry.map(|b| b.vv.clone()).unwrap_or_default();
    if changed {
        vv.increment(replica);
    }
    if let Some(manifest) = &lf.manifest {
        plan.uploads.push(Upload {
            manifest: manifest.clone(),
            chunk_locs: lf.chunk_locs.clone(),
            source: rel_join(root, path),
        });
    }
    plan.new_entries.push(PathEntry {
        path: path.to_string(),
        node_id: lf.node_id,
        content: lf.content_id,
        vv: vv.clone(),
    });
    plan.new_base.insert(
        path.to_string(),
        BaseEntry {
            node_id: lf.node_id,
            content_id: lf.content_id,
            mode: lf.mode,
            size: lf.size,
            mtime: lf.mtime,
            vv,
        },
    );
}

/// Fetch a remote file's manifest and chunks, write it atomically, and return
/// the baseline row describing what landed on disk.
fn write_remote_file(
    root: &Path,
    client: &HttpClient,
    repo: fsync_core::RepoId,
    rw: &RemoteWrite,
) -> Result<BaseEntry> {
    let manifest_bytes = client.get_object(repo, rw.content_id).map_err(anyhow_from)?;
    let manifest = Manifest::decode(&manifest_bytes)?;
    let dst = rel_join(root, &rw.path);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).ok();
    }

    match manifest.kind {
        FileKind::Symlink => {
            let target = manifest.symlink_target.clone().unwrap_or_default();
            let _ = fs::remove_file(&dst);
            make_symlink(&target, &dst)?;
        }
        FileKind::Regular => {
            let mut data = Vec::with_capacity(manifest.size as usize);
            for cd in &manifest.chunks {
                let chunk = client.get_object(repo, *cd).map_err(anyhow_from)?;
                data.extend_from_slice(&chunk);
            }
            let tmp = dst.with_extension("fsync-tmp");
            fs::write(&tmp, &data).with_context(|| format!("write {}", rw.path))?;
            fs::rename(&tmp, &dst)?;
            set_mode(&dst, manifest.mode)?;
        }
    }

    let meta = fs::symlink_metadata(&dst)?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    Ok(BaseEntry {
        node_id: rw.node_id,
        content_id: rw.content_id,
        mode: manifest.mode,
        size: manifest.size,
        mtime,
        vv: rw.vv.clone(),
    })
}

/// Deterministic conflicted-copy name: `<stem>.fsync-conflict-<replica8><ext>`.
fn conflict_name(path: &str, replica: ReplicaId) -> String {
    let rid = &replica.to_hex()[..8];
    let (dir, file) = match path.rfind('/') {
        Some(i) => (&path[..=i], &path[i + 1..]),
        None => ("", path),
    };
    let renamed = match file.rfind('.') {
        Some(i) if i > 0 => format!("{}.fsync-conflict-{}{}", &file[..i], rid, &file[i..]),
        _ => format!("{file}.fsync-conflict-{rid}"),
    };
    format!("{dir}{renamed}")
}

fn rel_join(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for comp in rel.split('/') {
        p.push(comp);
    }
    p
}

fn read_range(path: &Path, offset: u64, len: usize) -> Result<Vec<u8>> {
    let mut f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

fn anyhow_from(e: proto::TransportError) -> anyhow::Error {
    anyhow!(e.to_string())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).context("set mode")?;
    Ok(())
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn make_symlink(target: &str, dst: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, dst).context("create symlink")?;
    Ok(())
}

#[cfg(not(unix))]
fn make_symlink(_target: &str, _dst: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_core::ReplicaId;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    #[test]
    fn conflict_name_inserts_before_extension() {
        let mut rng = StdRng::seed_from_u64(1);
        let replica = ReplicaId::generate(&mut rng);
        let rid = &replica.to_hex()[..8];
        assert_eq!(conflict_name("a/b.txt", replica), format!("a/b.fsync-conflict-{rid}.txt"));
        assert_eq!(conflict_name("note", replica), format!("note.fsync-conflict-{rid}"));
        assert_eq!(conflict_name("x/.env", replica), format!("x/.env.fsync-conflict-{rid}"));
    }
}
