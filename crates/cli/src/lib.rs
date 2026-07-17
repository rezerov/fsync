//! The fsync client: configuration, HTTP transport, local baseline, scanner,
//! the three-way sync engine, and the watch daemon.
//!
//! The engine is server-mediated and state-based (design docs `03`, `04`). A
//! `sync` reconciles three trees — the local disk, the server's head snapshot,
//! and the last-synced baseline — and converges them, pushing only changed
//! chunks and surfacing conflicts as loss-free conflicted copies.
//!
//! Milestone-1 scope and simplifications are marked inline and in the design docs
//! (`02` §4): flat snapshots, path-keyed reconcile with stable node ids carried
//! but moves handled as delete+add, keep-both conflict resolution with the
//! server's CAS serialization deciding the canonical winner, and mode+content
//! metadata (mtime advisory, full ACL/xattr deferred).

#![forbid(unsafe_code)]

pub mod baseline;
pub mod client;
pub mod config;
pub mod daemon;
pub mod engine;
pub mod scan;

pub use config::Config;
pub use engine::{sync, SyncSummary};
