//! The content-addressed object model.
//!
//! fsync stores three kinds of object, all named by the [`Digest`] of their
//! canonical encoding:
//!
//! - [`Manifest`] — one file: its ordered chunk list plus durable metadata
//!   (size, mode, symlink target). **Its id excludes mtime**, so touching a file
//!   without changing bytes does not change its content id (design `02` §3).
//! - [`Snapshot`] — the whole synced folder at one instant: a sorted list of
//!   [`PathEntry`] plus parent links, author, and sequence. Snapshots form a DAG.
//!
//! Milestone-1 note: the snapshot is a *flat* sorted path list rather than a tree
//! of nested directory objects. Nested trees (for subtree skip-by-hash) and mtime
//! propagation are deliberate later refinements; the flat model is simpler to get
//! provably correct first. Directories are implicit in the paths.
//!
//! Canonical encoding uses `bincode`, which is deterministic for a fixed field
//! order and iterates [`std::collections::BTreeMap`] in key order — so identical
//! logical objects encode to identical bytes and therefore identical ids.

use serde::{Deserialize, Serialize};

use crate::hash::Digest;
use crate::id::{NodeId, ReplicaId};
use crate::version_vector::VersionVector;

/// Errors decoding a stored object.
#[derive(Debug, thiserror::Error)]
pub enum ObjectError {
    /// The bytes could not be decoded into the expected object.
    #[error("failed to decode object: {0}")]
    Decode(String),
}

/// The kind of a file's content.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum FileKind {
    /// A regular file whose bytes are the concatenation of its chunks.
    Regular,
    /// A symbolic link; the target is stored in [`Manifest::symlink_target`].
    Symlink,
}

/// The description of one file: how to reconstruct its bytes plus durable metadata.
///
/// `mode` (POSIX permission bits) is part of the identity because permissions are
/// durable, syncable state (decision Q5). `mtime` is intentionally absent — it is
/// advisory and tracked only in the local baseline (design `02` §3).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct Manifest {
    /// The file kind.
    pub kind: FileKind,
    /// Ordered chunk digests; concatenating the chunks yields the file bytes.
    pub chunks: Vec<Digest>,
    /// Total size in bytes.
    pub size: u64,
    /// POSIX permission bits (0 on platforms without them).
    pub mode: u32,
    /// Symlink target, present iff `kind == Symlink`.
    pub symlink_target: Option<String>,
}

impl Manifest {
    /// Canonical byte encoding.
    pub fn encode(&self) -> Vec<u8> {
        bincode::serialize(self).expect("manifest serialization is infallible")
    }

    /// Decode from canonical bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, ObjectError> {
        bincode::deserialize(bytes).map_err(|e| ObjectError::Decode(e.to_string()))
    }

    /// The content id (digest of the canonical encoding).
    pub fn id(&self) -> Digest {
        Digest::of(&self.encode())
    }
}

/// One path in a snapshot: its stable node id, content, and causal metadata.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct PathEntry {
    /// The relative path, using `/` separators, no leading slash.
    pub path: String,
    /// Stable identity across renames/moves.
    pub node_id: NodeId,
    /// The file's content id (a [`Manifest`] digest).
    pub content: Digest,
    /// Per-file version vector for causal conflict detection (decision Q3).
    pub vv: VersionVector,
}

/// A snapshot of the whole synced folder: a sorted list of path entries plus DAG
/// links and provenance. Named by the [`Digest`] of its canonical encoding.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
pub struct Snapshot {
    /// Path entries, kept sorted by `path` for a canonical encoding.
    pub entries: Vec<PathEntry>,
    /// Parent snapshot ids (0 for the initial snapshot, 1 normally, 2+ on merge).
    pub parents: Vec<Digest>,
    /// The replica that produced this snapshot (`None` only for the empty initial).
    pub author: Option<ReplicaId>,
    /// Author-local monotonic counter.
    pub seq: u64,
}

impl Snapshot {
    /// Build a snapshot from entries, sorting them into canonical order.
    pub fn new(
        mut entries: Vec<PathEntry>,
        parents: Vec<Digest>,
        author: ReplicaId,
        seq: u64,
    ) -> Self {
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Snapshot { entries, parents, author: Some(author), seq }
    }

    /// The empty initial snapshot (no entries, no parents).
    pub fn empty() -> Self {
        Snapshot::default()
    }

    /// Look up an entry by path.
    pub fn get(&self, path: &str) -> Option<&PathEntry> {
        self.entries
            .binary_search_by(|e| e.path.as_str().cmp(path))
            .ok()
            .map(|i| &self.entries[i])
    }

    /// Canonical byte encoding.
    pub fn encode(&self) -> Vec<u8> {
        bincode::serialize(self).expect("snapshot serialization is infallible")
    }

    /// Decode from canonical bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, ObjectError> {
        bincode::deserialize(bytes).map_err(|e| ObjectError::Decode(e.to_string()))
    }

    /// The snapshot id (digest of the canonical encoding).
    pub fn id(&self) -> Digest {
        Digest::of(&self.encode())
    }
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    use super::*;

    fn sample_manifest(byte: u8) -> Manifest {
        Manifest {
            kind: FileKind::Regular,
            chunks: vec![Digest::of(&[byte; 16])],
            size: 16,
            mode: 0o644,
            symlink_target: None,
        }
    }

    #[test]
    fn manifest_round_trips_and_id_is_stable() {
        let m = sample_manifest(1);
        let bytes = m.encode();
        assert_eq!(Manifest::decode(&bytes).unwrap(), m);
        // Encoding is deterministic, so the id is stable across calls.
        assert_eq!(m.id(), Manifest::decode(&bytes).unwrap().id());
    }

    #[test]
    fn manifest_id_changes_with_mode() {
        let mut a = sample_manifest(1);
        let mut b = a.clone();
        a.mode = 0o644;
        b.mode = 0o755;
        assert_ne!(a.id(), b.id(), "mode is part of content identity (Q5)");
    }

    #[test]
    fn snapshot_entries_are_canonically_sorted() {
        let mut rng = StdRng::seed_from_u64(11);
        let author = ReplicaId::generate(&mut rng);
        let mut mk = |p: &str| PathEntry {
            path: p.to_string(),
            node_id: NodeId::generate(&mut rng),
            content: sample_manifest(2).id(),
            vv: VersionVector::new(),
        };
        let snap = Snapshot::new(vec![mk("b.txt"), mk("a.txt"), mk("c/d.txt")], vec![], author, 1);
        let paths: Vec<_> = snap.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["a.txt", "b.txt", "c/d.txt"]);
    }

    #[test]
    fn snapshot_lookup_and_round_trip() {
        let mut rng = StdRng::seed_from_u64(12);
        let author = ReplicaId::generate(&mut rng);
        let entry = PathEntry {
            path: "dir/file.txt".to_string(),
            node_id: NodeId::generate(&mut rng),
            content: sample_manifest(3).id(),
            vv: VersionVector::new(),
        };
        let snap = Snapshot::new(vec![entry.clone()], vec![], author, 7);
        assert_eq!(snap.get("dir/file.txt"), Some(&entry));
        assert_eq!(snap.get("missing"), None);
        let decoded = Snapshot::decode(&snap.encode()).unwrap();
        assert_eq!(decoded, snap);
        assert_eq!(decoded.id(), snap.id());
    }
}
