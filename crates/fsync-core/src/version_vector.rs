//! Version vectors for causality tracking.
//!
//! A version vector maps each [`ReplicaId`] to a monotonic counter of the updates
//! that originated at that replica. Comparing two vectors tells us whether one
//! update causally descends from the other (a safe fast-forward) or whether the
//! two are concurrent (a genuine conflict). This is the classic Parker et al.
//! construction; see design doc `01-prior-art.md` §2.4 and `04-conflict-resolution.md`.
//!
//! The map is a [`BTreeMap`] so iteration order is deterministic, which matters
//! for canonical encoding and for reproducible tests.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::id::ReplicaId;

/// The causal relationship between two [`VersionVector`]s.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Causality {
    /// The two vectors are identical.
    Equal,
    /// `self` strictly dominates `other`: every component is `>=` and at least
    /// one is `>`. `other` is a causal ancestor — a safe fast-forward onto `self`.
    Dominates,
    /// `self` is strictly dominated by `other` (the mirror of [`Causality::Dominates`]).
    DominatedBy,
    /// Neither dominates: each has at least one component the other lacks. The two
    /// updates are concurrent — a conflict.
    Concurrent,
}

/// A version vector: `ReplicaId -> update count`.
///
/// Absent replicas are treated as `0`, so a missing entry and an explicit `0`
/// entry are equivalent. Constructed empty via [`VersionVector::new`] or
/// [`Default`].
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionVector(BTreeMap<ReplicaId, u64>);

impl VersionVector {
    /// An empty version vector (all components zero).
    pub fn new() -> Self {
        VersionVector(BTreeMap::new())
    }

    /// The counter for `replica`, or `0` if absent.
    pub fn get(&self, replica: &ReplicaId) -> u64 {
        self.0.get(replica).copied().unwrap_or(0)
    }

    /// Set the counter for `replica` explicitly.
    pub fn set(&mut self, replica: ReplicaId, value: u64) {
        if value == 0 {
            self.0.remove(&replica);
        } else {
            self.0.insert(replica, value);
        }
    }

    /// Record one new update originating at `replica` (increment its counter).
    pub fn increment(&mut self, replica: ReplicaId) -> u64 {
        let entry = self.0.entry(replica).or_insert(0);
        *entry += 1;
        *entry
    }

    /// Merge `other` into `self` by taking the componentwise maximum (the least
    /// upper bound). After merging, the result dominates or equals both inputs.
    pub fn merge(&mut self, other: &VersionVector) {
        for (replica, &value) in &other.0 {
            let entry = self.0.entry(*replica).or_insert(0);
            if value > *entry {
                *entry = value;
            }
        }
    }

    /// Classify the causal relationship between `self` and `other`.
    pub fn compare(&self, other: &VersionVector) -> Causality {
        let mut self_greater = false;
        let mut other_greater = false;

        // Walk the union of replica keys. Visiting a key twice (present in both
        // maps) is harmless: the comparison of a component with itself is stable.
        for replica in self.0.keys().chain(other.0.keys()) {
            let a = self.get(replica);
            let b = other.get(replica);
            if a > b {
                self_greater = true;
            } else if b > a {
                other_greater = true;
            }
            if self_greater && other_greater {
                return Causality::Concurrent;
            }
        }

        match (self_greater, other_greater) {
            (false, false) => Causality::Equal,
            (true, false) => Causality::Dominates,
            (false, true) => Causality::DominatedBy,
            (true, true) => Causality::Concurrent,
        }
    }

    /// Whether `self` dominates or equals `other` (i.e. `other` is not ahead in
    /// any component). True exactly when applying `self` over `other` is a safe
    /// fast-forward.
    pub fn dominates_or_equal(&self, other: &VersionVector) -> bool {
        matches!(self.compare(other), Causality::Dominates | Causality::Equal)
    }

    /// The number of non-zero components.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether every component is zero.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl core::fmt::Debug for VersionVector {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut map = f.debug_map();
        for (replica, count) in &self.0 {
            map.entry(&replica.to_hex(), count);
        }
        map.finish()
    }
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    use super::*;

    fn replicas(n: usize) -> Vec<ReplicaId> {
        let mut rng = StdRng::seed_from_u64(0xF5);
        (0..n).map(|_| ReplicaId::generate(&mut rng)).collect()
    }

    #[test]
    fn empty_vectors_are_equal() {
        assert_eq!(VersionVector::new().compare(&VersionVector::new()), Causality::Equal);
    }

    #[test]
    fn missing_entry_equals_explicit_zero() {
        let r = replicas(1);
        let mut a = VersionVector::new();
        a.set(r[0], 0);
        assert!(a.is_empty());
        assert_eq!(a.compare(&VersionVector::new()), Causality::Equal);
    }

    #[test]
    fn increment_dominates_prior() {
        let r = replicas(1);
        let base = VersionVector::new();
        let mut ahead = base.clone();
        ahead.increment(r[0]);
        assert_eq!(ahead.compare(&base), Causality::Dominates);
        assert_eq!(base.compare(&ahead), Causality::DominatedBy);
        assert!(ahead.dominates_or_equal(&base));
        assert!(!base.dominates_or_equal(&ahead));
    }

    #[test]
    fn divergent_edits_are_concurrent() {
        let r = replicas(2);
        let mut a = VersionVector::new();
        let mut b = VersionVector::new();
        a.increment(r[0]);
        b.increment(r[1]);
        assert_eq!(a.compare(&b), Causality::Concurrent);
        assert_eq!(b.compare(&a), Causality::Concurrent);
    }

    #[test]
    fn merge_is_least_upper_bound() {
        let r = replicas(2);
        let mut a = VersionVector::new();
        a.increment(r[0]); // {r0:1}
        let mut b = VersionVector::new();
        b.increment(r[1]); // {r1:1}
        let mut merged = a.clone();
        merged.merge(&b); // {r0:1, r1:1}
        assert_eq!(merged.compare(&a), Causality::Dominates);
        assert_eq!(merged.compare(&b), Causality::Dominates);
        assert_eq!(merged.get(&r[0]), 1);
        assert_eq!(merged.get(&r[1]), 1);
    }

    #[test]
    fn merge_of_concurrent_resolves_future_comparisons() {
        // Two replicas diverge, then one merges the other in: the merged vector
        // must dominate the un-merged one (the conflict is now behind us).
        let r = replicas(2);
        let mut a = VersionVector::new();
        a.increment(r[0]);
        let mut b = VersionVector::new();
        b.increment(r[1]);

        let mut reconciled = a.clone();
        reconciled.merge(&b);
        reconciled.increment(r[0]); // the reconciling replica records its own step
        assert_eq!(reconciled.compare(&b), Causality::Dominates);
    }
}
