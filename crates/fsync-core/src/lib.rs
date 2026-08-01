//! # fsync-core
//!
//! Core, dependency-light primitives shared by every part of fsync:
//!
//! - [`hash`]: content-addressed digests (BLAKE3-256).
//! - [`chunk`]: content-defined chunking (FastCDC) for delta transfer and dedup.
//! - [`id`]: stable identifiers ([`id::RepoId`], [`id::DeviceId`], [`id::ReplicaId`],
//!   [`id::NodeId`]).
//! - [`version_vector`]: per-replica causality tracking used to distinguish
//!   fast-forwards from concurrent (conflicting) updates.
//!
//! Everything here is pure and deterministic: identical inputs produce identical
//! outputs, with no ambient clock, threads, or randomness. Randomness (id
//! generation) is always driven by a caller-supplied RNG so the higher layers can
//! be seed-replayed under test — see the project design docs, decision Q8.

#![forbid(unsafe_code)]

pub mod chunk;
pub mod git;
pub mod hash;
pub mod id;
pub mod ignore;
pub mod object;
pub mod version_vector;

pub use chunk::{Chunk, ChunkerParams};
pub use git::GitPathClass;
pub use hash::Digest;
pub use id::{DeviceId, NodeId, RepoId, ReplicaId};
pub use ignore::IgnoreSet;
pub use object::{FileKind, Manifest, PathEntry, Snapshot};
pub use version_vector::{Causality, VersionVector};
