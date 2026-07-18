//! Wire protocol and transport abstraction for fsync.
//!
//! The control plane is small JSON messages ([`wire`]); object bodies are raw
//! bytes. The [`Transport`] trait is the narrow seam (decision Q9) between the
//! sync engine and however it talks to a server.
//!
//! Authentication is a **workspace private key**: creating a workspace returns a
//! key; every other call presents it as a bearer token. Repos ("projects") belong
//! to a workspace, and a key grants access to exactly its workspace's repos.
//!
//! Digests and ids cross the wire as lowercase hex strings.

#![forbid(unsafe_code)]

use fsync_core::chunk::ChunkerParams;
use fsync_core::{Digest, RepoId};

/// Errors a [`Transport`] can produce.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// The network request itself failed (connection, timeout, etc).
    #[error("transport i/o error: {0}")]
    Io(String),
    /// The server returned a non-success status.
    #[error("server error {status}: {message}")]
    Server { status: u16, message: String },
    /// A response could not be parsed / a field was malformed.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// Authentication is required or failed (bad or missing workspace key).
    #[error("unauthorized: {0}")]
    Unauthorized(String),
}

/// A repo (project) as listed for a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoInfo {
    /// The repo id.
    pub id: RepoId,
    /// The human-readable project name.
    pub name: String,
}

/// The outcome of a head compare-and-swap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CasOutcome {
    /// The head advanced to the proposed snapshot.
    Accepted,
    /// The head had already moved; the caller must reconcile against `current`.
    Rejected {
        /// The server's current head (None if the repo is still empty).
        current: Option<Digest>,
    },
}

/// One entry in a repo's change feed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeEntry {
    /// Monotonic journal sequence number.
    pub seq: u64,
    /// The snapshot id committed at this sequence.
    pub snapshot: Digest,
}

/// The narrow client-to-server transport. All sync logic depends only on this.
pub trait Transport {
    /// Create a new workspace and return its private key. No auth required.
    fn create_workspace(&self) -> Result<String, TransportError>;

    /// List the repos (projects) in the authenticated workspace.
    fn list_repos(&self) -> Result<Vec<RepoInfo>, TransportError>;

    /// Create a new repo in the authenticated workspace and return its id.
    fn create_repo(&self, name: &str, params: ChunkerParams) -> Result<RepoId, TransportError>;

    /// The current head snapshot id for a repo (None if empty).
    fn get_head(&self, repo: RepoId) -> Result<Option<Digest>, TransportError>;

    /// Attempt to advance the head from `parent` to `new` atomically.
    fn cas_head(
        &self,
        repo: RepoId,
        parent: Option<Digest>,
        new: Digest,
    ) -> Result<CasOutcome, TransportError>;

    /// Given candidate object ids, return the subset the server does *not* have.
    fn missing(&self, repo: RepoId, have: &[Digest]) -> Result<Vec<Digest>, TransportError>;

    /// Upload an object (idempotent — the id names the bytes).
    fn put_object(&self, repo: RepoId, id: Digest, bytes: &[u8]) -> Result<(), TransportError>;

    /// Download an object by id.
    fn get_object(&self, repo: RepoId, id: Digest) -> Result<Vec<u8>, TransportError>;

    /// Journal entries strictly after `cursor` (returns immediately).
    fn changes(&self, repo: RepoId, cursor: u64) -> Result<Vec<ChangeEntry>, TransportError>;

    /// Block until journal entries exist after `cursor` (or the server times out),
    /// then return them. An empty result means "timed out, nothing new yet".
    fn changes_longpoll(
        &self,
        repo: RepoId,
        cursor: u64,
    ) -> Result<Vec<ChangeEntry>, TransportError>;
}

/// JSON control-plane message types, shared by client and server.
pub mod wire {
    use serde::{Deserialize, Serialize};

    /// Response to `POST /v1/workspaces`.
    #[derive(Serialize, Deserialize)]
    pub struct WorkspaceResp {
        /// The new workspace private key.
        pub key: String,
    }

    /// One repo in a workspace listing.
    #[derive(Serialize, Deserialize)]
    pub struct RepoInfoWire {
        /// Repo id (hex).
        pub repo_id: String,
        /// Project name.
        pub name: String,
    }

    /// Response to `GET /v1/repos` (list).
    #[derive(Serialize, Deserialize)]
    pub struct RepoListResp {
        /// The workspace's repos.
        pub repos: Vec<RepoInfoWire>,
    }

    /// `POST /v1/repos`
    #[derive(Serialize, Deserialize)]
    pub struct CreateRepoReq {
        /// Human-readable repo name.
        pub name: String,
        /// Minimum chunk size.
        pub min_size: u32,
        /// Average chunk size.
        pub avg_size: u32,
        /// Maximum chunk size.
        pub max_size: u32,
    }

    /// Response carrying a new repo id (hex).
    #[derive(Serialize, Deserialize)]
    pub struct CreateRepoResp {
        /// The created repo id (hex).
        pub repo_id: String,
    }

    /// Response to `GET .../head`.
    #[derive(Serialize, Deserialize)]
    pub struct HeadResp {
        /// Current head snapshot id (hex), or null if empty.
        pub head: Option<String>,
    }

    /// `POST .../head` — compare-and-swap.
    #[derive(Serialize, Deserialize)]
    pub struct CasReq {
        /// Expected current head (hex), or null if expecting empty.
        pub parent: Option<String>,
        /// Proposed new head (hex).
        pub new: String,
    }

    /// Response to a CAS attempt.
    #[derive(Serialize, Deserialize)]
    pub struct CasResp {
        /// Whether the swap was accepted.
        pub accepted: bool,
        /// The server's current head after the attempt (hex), or null.
        pub head: Option<String>,
    }

    /// `POST .../missing`
    #[derive(Serialize, Deserialize)]
    pub struct MissingReq {
        /// Candidate object ids (hex).
        pub have: Vec<String>,
    }

    /// Response listing object ids (hex) the server lacks.
    #[derive(Serialize, Deserialize)]
    pub struct MissingResp {
        /// Ids the server does not have.
        pub missing: Vec<String>,
    }

    /// One change-feed entry on the wire.
    #[derive(Serialize, Deserialize)]
    pub struct ChangeEntryWire {
        /// Journal sequence.
        pub seq: u64,
        /// Snapshot id (hex).
        pub snapshot: String,
    }

    /// Response to `GET .../changes`.
    #[derive(Serialize, Deserialize)]
    pub struct ChangesResp {
        /// Entries after the requested cursor.
        pub entries: Vec<ChangeEntryWire>,
        /// The new cursor (highest seq returned, or the request cursor if none).
        pub cursor: u64,
    }

    /// Generic error body.
    #[derive(Serialize, Deserialize)]
    pub struct ErrorResp {
        /// Human-readable message.
        pub message: String,
    }
}
