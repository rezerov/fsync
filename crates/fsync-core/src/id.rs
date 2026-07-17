//! Stable identifiers.
//!
//! fsync distinguishes four kinds of id, all 128-bit random values:
//!
//! - [`RepoId`]: one synchronized folder / namespace.
//! - [`DeviceId`]: one physical machine, used for authentication.
//! - [`ReplicaId`]: one attached working tree (one `.fsync/` control dir). A
//!   single device can host many replicas — e.g. two folders on the same machine
//!   synced to the same repo, or the same repo checked out twice. **Causality
//!   (version vectors) and conflict tiebreaks key on `ReplicaId`, not
//!   `DeviceId`**, which is what makes same-machine sync provably correct.
//! - [`NodeId`]: one file or directory, stable across renames/moves so a move is
//!   a one-node metadata change rather than a delete+create.
//!
//! Generation always takes a caller-supplied RNG so the higher layers stay
//! deterministic and seed-replayable under test (design decision Q8).

use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::hash::ParseError;

macro_rules! define_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        pub struct $name([u8; 16]);

        impl $name {
            /// The number of bytes in this id.
            pub const LEN: usize = 16;

            /// Wrap raw id bytes.
            pub const fn from_bytes(bytes: [u8; 16]) -> Self {
                $name(bytes)
            }

            /// The raw id bytes.
            pub const fn as_bytes(&self) -> &[u8; 16] {
                &self.0
            }

            /// Generate a fresh random id from a caller-supplied RNG.
            ///
            /// The RNG is injected (rather than sampled from a thread-local) so
            /// that code minting ids can be run deterministically under test.
            pub fn generate<R: RngCore + ?Sized>(rng: &mut R) -> Self {
                let mut bytes = [0u8; 16];
                rng.fill_bytes(&mut bytes);
                $name(bytes)
            }

            /// Lowercase hex encoding (32 characters).
            pub fn to_hex(&self) -> String {
                hex::encode(self.0)
            }

            /// Parse a hex-encoded id.
            pub fn from_hex(s: &str) -> Result<Self, ParseError> {
                let v = hex::decode(s).map_err(|_| ParseError::BadHex)?;
                let got = v.len();
                let arr: [u8; 16] = v
                    .try_into()
                    .map_err(|_| ParseError::BadLength { expected: 16, got })?;
                Ok($name(arr))
            }
        }

        impl core::fmt::Display for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str(&self.to_hex())
            }
        }

        impl core::fmt::Debug for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                write!(f, "{}({})", stringify!($name), self.to_hex())
            }
        }
    };
}

define_id! {
    /// Identifies one synchronized folder (repo / namespace).
    RepoId
}
define_id! {
    /// Identifies one physical machine, for authentication.
    DeviceId
}
define_id! {
    /// Identifies one attached working tree (one `.fsync/`). Version vectors and
    /// conflict tiebreaks key on this, so two folders on one machine are distinct
    /// replicas and their concurrent edits are detected as conflicts.
    ReplicaId
}
define_id! {
    /// Identifies one file or directory, stable across renames and moves.
    NodeId
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    use super::*;

    #[test]
    fn generation_from_same_seed_is_reproducible() {
        let mut a = StdRng::seed_from_u64(1);
        let mut b = StdRng::seed_from_u64(1);
        assert_eq!(NodeId::generate(&mut a), NodeId::generate(&mut b));
    }

    #[test]
    fn successive_ids_differ() {
        let mut rng = StdRng::seed_from_u64(7);
        let first = ReplicaId::generate(&mut rng);
        let second = ReplicaId::generate(&mut rng);
        assert_ne!(first, second);
    }

    #[test]
    fn hex_round_trips() {
        let mut rng = StdRng::seed_from_u64(99);
        let id = RepoId::generate(&mut rng);
        assert_eq!(RepoId::from_hex(&id.to_hex()).unwrap(), id);
    }

    #[test]
    fn from_hex_rejects_wrong_length() {
        assert!(matches!(
            DeviceId::from_hex("00"),
            Err(ParseError::BadLength { expected: 16, got: 1 })
        ));
    }

    #[test]
    fn ids_of_different_kinds_are_separate_types() {
        // This is a compile-time guarantee; the assertion just exercises both.
        let mut rng = StdRng::seed_from_u64(3);
        let repo = RepoId::generate(&mut rng);
        let node = NodeId::generate(&mut rng);
        assert_eq!(repo.as_bytes().len(), node.as_bytes().len());
    }
}
