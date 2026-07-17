//! Content-defined chunking (FastCDC).
//!
//! Files are split into variable-length chunks whose boundaries are determined by
//! content, so an insertion or deletion only re-chunks the region around the edit
//! rather than shifting every downstream boundary (the fixed-block failure mode).
//! Each chunk is named by its [`Digest`], giving deduplication and resumable
//! transfer. See design docs `01-prior-art.md` §1.2 and `02-data-model.md` §2.
//!
//! Defaults are the decided parameters (Q2): 1 MiB average, 256 KiB minimum,
//! 4 MiB maximum. They are exposed as [`ChunkerParams`] so a repo can record and
//! reuse its own values (all replicas of a repo must chunk identically).

use fastcdc::v2020::FastCDC;
use serde::{Deserialize, Serialize};

use crate::hash::Digest;

/// Default minimum chunk size: 256 KiB.
pub const DEFAULT_MIN_SIZE: u32 = 256 * 1024;
/// Default average (target) chunk size: 1 MiB.
pub const DEFAULT_AVG_SIZE: u32 = 1024 * 1024;
/// Default maximum chunk size: 4 MiB.
pub const DEFAULT_MAX_SIZE: u32 = 4 * 1024 * 1024;

/// The chunker configuration for a repo. Recorded at repo creation so every
/// replica produces identical chunk boundaries (and therefore identical dedup).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ChunkerParams {
    /// Minimum chunk size in bytes.
    pub min_size: u32,
    /// Average (target) chunk size in bytes.
    pub avg_size: u32,
    /// Maximum chunk size in bytes.
    pub max_size: u32,
}

impl Default for ChunkerParams {
    fn default() -> Self {
        ChunkerParams {
            min_size: DEFAULT_MIN_SIZE,
            avg_size: DEFAULT_AVG_SIZE,
            max_size: DEFAULT_MAX_SIZE,
        }
    }
}

/// One chunk of a file: where it sits and what it hashes to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Chunk {
    /// Byte offset of the chunk within the original data.
    pub offset: usize,
    /// Length of the chunk in bytes.
    pub len: usize,
    /// Content digest of the chunk's bytes.
    pub digest: Digest,
}

/// Split `data` into content-defined chunks using the default parameters.
pub fn chunk(data: &[u8]) -> Vec<Chunk> {
    chunk_with(data, ChunkerParams::default())
}

/// Split `data` into content-defined chunks using explicit `params`.
///
/// Empty input yields no chunks. The result is deterministic: identical `data`
/// and `params` always produce identical chunk boundaries and digests.
pub fn chunk_with(data: &[u8], params: ChunkerParams) -> Vec<Chunk> {
    if data.is_empty() {
        return Vec::new();
    }
    FastCDC::new(data, params.min_size, params.avg_size, params.max_size)
        .map(|c| {
            let end = c.offset + c.length;
            Chunk {
                offset: c.offset,
                len: c.length,
                digest: Digest::of(&data[c.offset..end]),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::{RngCore, SeedableRng};

    use super::*;

    /// Deterministic pseudo-random bytes for reproducible chunking tests.
    fn seeded_bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut buf = vec![0u8; len];
        rng.fill_bytes(&mut buf);
        buf
    }

    /// Reassemble the chunks and confirm they reconstruct the original bytes.
    fn reassemble(data: &[u8], chunks: &[Chunk]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        for c in chunks {
            out.extend_from_slice(&data[c.offset..c.offset + c.len]);
        }
        out
    }

    #[test]
    fn empty_input_produces_no_chunks() {
        assert!(chunk(b"").is_empty());
    }

    #[test]
    fn small_input_is_a_single_chunk() {
        let data = b"a small file below the minimum chunk size";
        let chunks = chunk(data);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].offset, 0);
        assert_eq!(chunks[0].len, data.len());
        assert_eq!(chunks[0].digest, Digest::of(data));
    }

    #[test]
    fn chunks_cover_and_reassemble_the_input() {
        let data = seeded_bytes(1, 12 * 1024 * 1024);
        let chunks = chunk(&data);
        assert!(chunks.len() > 1, "large input should split into several chunks");
        // Contiguous, gapless coverage.
        let mut expected_offset = 0usize;
        for c in &chunks {
            assert_eq!(c.offset, expected_offset);
            expected_offset += c.len;
        }
        assert_eq!(expected_offset, data.len());
        assert_eq!(reassemble(&data, &chunks), data);
    }

    #[test]
    fn chunking_is_deterministic() {
        let data = seeded_bytes(2, 8 * 1024 * 1024);
        assert_eq!(chunk(&data), chunk(&data));
    }

    #[test]
    fn chunk_sizes_respect_bounds() {
        let params = ChunkerParams::default();
        let data = seeded_bytes(3, 20 * 1024 * 1024);
        let chunks = chunk_with(&data, params);
        for (i, c) in chunks.iter().enumerate() {
            assert!(c.len as u32 <= params.max_size, "chunk exceeds max size");
            // Every chunk except possibly the last respects the minimum
            // (the last may be a short remainder).
            if i + 1 < chunks.len() {
                assert!(c.len as u32 >= params.min_size, "interior chunk below min size");
            }
        }
    }

    #[test]
    fn insertion_near_front_only_disturbs_local_chunks() {
        // The core CDC property: inserting a small block near the start must
        // re-synchronize downstream, so most chunk digests are preserved. A
        // fixed-block splitter would change essentially every chunk instead.
        // Use finer-grained parameters so there are many chunks and the survival
        // ratio is robust (not dominated by a handful of large chunks).
        let params = ChunkerParams { min_size: 16 * 1024, avg_size: 64 * 1024, max_size: 256 * 1024 };
        let data = seeded_bytes(4, 8 * 1024 * 1024);
        let original = chunk_with(&data, params);
        assert!(original.len() > 50, "test needs many chunks to be meaningful");

        let mut edited = Vec::with_capacity(data.len() + 100);
        edited.extend_from_slice(&data[..500]);
        edited.extend_from_slice(&[0xAB; 100]); // inserted block
        edited.extend_from_slice(&data[500..]);
        let after = chunk_with(&edited, params);

        use std::collections::HashSet;
        let original_digests: HashSet<_> = original.iter().map(|c| c.digest).collect();
        let shared = after.iter().filter(|c| original_digests.contains(&c.digest)).count();

        // Expect the vast majority of chunks to survive the edit.
        let survival = shared as f64 / original.len() as f64;
        assert!(
            survival > 0.8,
            "expected >80% of chunks to be preserved after a small insertion, got {survival:.2}"
        );
    }
}
