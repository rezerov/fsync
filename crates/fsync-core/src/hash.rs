//! Content-addressed digests.
//!
//! fsync names every stored object (chunk, manifest, tree, snapshot) by the
//! BLAKE3-256 digest of its bytes. BLAKE3 is chosen for software speed, built-in
//! tree hashing (parallel + verified partial reads), and a 128-bit collision
//! target — see design doc `02-data-model.md` §1.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Errors produced when parsing a hex-encoded digest or id.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseError {
    /// The string was not valid hexadecimal.
    #[error("invalid hex encoding")]
    BadHex,
    /// The decoded byte length did not match the expected size.
    #[error("wrong byte length: expected {expected}, got {got}")]
    BadLength { expected: usize, got: usize },
}

/// A 256-bit BLAKE3 content digest.
///
/// This is the name of an object in the content-addressed store. Two byte
/// sequences hash to the same `Digest` iff they are identical (up to BLAKE3's
/// collision resistance), which is what gives fsync deduplication and
/// verifiable transfer.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Digest([u8; 32]);

impl Digest {
    /// The number of bytes in a digest.
    pub const LEN: usize = 32;

    /// Compute the digest of `bytes` in one shot.
    pub fn of(bytes: &[u8]) -> Self {
        Digest(*blake3::hash(bytes).as_bytes())
    }

    /// Wrap raw digest bytes without hashing.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Digest(bytes)
    }

    /// The raw digest bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Lowercase hex encoding (64 characters).
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// Parse a lowercase-or-uppercase hex digest.
    pub fn from_hex(s: &str) -> Result<Self, ParseError> {
        let v = hex::decode(s).map_err(|_| ParseError::BadHex)?;
        let got = v.len();
        let arr: [u8; 32] = v
            .try_into()
            .map_err(|_| ParseError::BadLength { expected: 32, got })?;
        Ok(Digest(arr))
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({})", self.to_hex())
    }
}

/// Incremental hasher, for objects assembled from many pieces (e.g. hashing a
/// manifest's canonical encoding) without buffering the whole thing.
pub struct Hasher(blake3::Hasher);

impl Default for Hasher {
    fn default() -> Self {
        Hasher::new()
    }
}

impl Hasher {
    /// Start a new hasher.
    pub fn new() -> Self {
        Hasher(blake3::Hasher::new())
    }

    /// Feed more bytes.
    pub fn update(&mut self, bytes: &[u8]) -> &mut Self {
        self.0.update(bytes);
        self
    }

    /// Finish and produce the digest.
    pub fn finalize(&self) -> Digest {
        Digest(*self.0.finalize().as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The canonical BLAKE3 digest of the empty input, from the BLAKE3 test
    // vectors. If this ever changes, the hash implementation changed under us.
    const EMPTY_HEX: &str = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";

    #[test]
    fn empty_input_matches_known_vector() {
        assert_eq!(Digest::of(b"").to_hex(), EMPTY_HEX);
    }

    #[test]
    fn hashing_is_deterministic() {
        assert_eq!(Digest::of(b"the quick brown fox"), Digest::of(b"the quick brown fox"));
    }

    #[test]
    fn distinct_inputs_differ() {
        assert_ne!(Digest::of(b"alpha"), Digest::of(b"beta"));
    }

    #[test]
    fn hex_round_trips() {
        let d = Digest::of(b"round trip me");
        let parsed = Digest::from_hex(&d.to_hex()).unwrap();
        assert_eq!(d, parsed);
    }

    #[test]
    fn from_hex_rejects_bad_length() {
        assert_eq!(Digest::from_hex("abcd"), Err(ParseError::BadLength { expected: 32, got: 2 }));
    }

    #[test]
    fn from_hex_rejects_non_hex() {
        assert_eq!(Digest::from_hex("zz"), Err(ParseError::BadHex));
    }

    #[test]
    fn incremental_matches_one_shot() {
        let mut h = Hasher::new();
        h.update(b"hello, ").update(b"world");
        assert_eq!(h.finalize(), Digest::of(b"hello, world"));
    }
}
