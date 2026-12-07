//! Dense identifier allocation with free-list reuse.
//!
//! Node ids index matrix rows and columns, and relationship indexes index per-type property
//! columns, so both must stay dense. [`IdAllocator`] hands out the lowest free id first: a
//! released id is reused before the high-water mark grows, which keeps matrices and columns
//! compact and makes allocation deterministic (the same sequence of operations always produces
//! the same ids, which write-ahead-log replay depends on).
//!
//! Reuse is safe across graph *versions* because every version owns its own allocator state
//! (copy-on-write chunks): a reader holding an older version never sees an id handed out again.
//! Liveness is a [`ChunkedBits`], so cloning an allocator for a new version costs one pointer per
//! 4096 ids, and the "first free id" search skips full chunks.

use crate::cow::ChunkedBits;

/// Allocates dense `u64` ids, lowest free id first.
#[derive(Debug, Default, Clone)]
pub(crate) struct IdAllocator {
    /// One past the largest id ever handed out.
    high_water: u64,
    /// Bit `id` is set while `id` is allocated.
    live: ChunkedBits,
    /// No id below `hint` is free.
    hint: u64,
}

impl IdAllocator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Returns the lowest id that is not currently allocated.
    pub(crate) fn alloc(&mut self) -> u64 {
        let id = match self.live.next_zero(self.hint, self.high_water) {
            Some(id) => id,
            None => {
                self.high_water += 1;
                self.high_water - 1
            }
        };
        let was = self.live.set(id, true);
        debug_assert!(!was, "allocated a live id");
        self.hint = id + 1;
        id
    }

    /// Marks a specific id as allocated (used for relationship property rows, which follow the
    /// relationship's local index). Returns `false` if it was already live.
    pub(crate) fn claim(&mut self, id: u64) -> bool {
        if self.live.get(id) {
            return false;
        }
        self.live.set(id, true);
        self.high_water = self.high_water.max(id + 1);
        if id == self.hint {
            self.hint = id + 1;
        }
        true
    }

    /// Frees `id` for reuse. Returns `false` (and changes nothing) if it was not allocated.
    pub(crate) fn release(&mut self, id: u64) -> bool {
        if !self.live.get(id) {
            return false;
        }
        self.live.set(id, false);
        self.hint = self.hint.min(id);
        true
    }

    pub(crate) fn is_live(&self, id: u64) -> bool {
        self.live.get(id)
    }

    /// Number of allocated ids.
    pub(crate) fn live_count(&self) -> u64 {
        self.live.count_ones()
    }

    /// One past the largest id ever allocated: the dimension a matrix indexed by these ids needs.
    pub(crate) fn high_water(&self) -> u64 {
        self.high_water
    }

    /// `true` if no id below the high-water mark is free, so scans can skip the liveness check.
    pub(crate) fn is_dense(&self) -> bool {
        self.live.count_ones() == self.high_water
    }

    /// Live ids, ascending.
    pub(crate) fn iter_live(&self) -> impl Iterator<Item = u64> + '_ {
        self.live.iter_ones()
    }

    /// The live ids as `(start, length)` runs (snapshot encoding).
    pub(crate) fn live_runs(&self) -> Vec<(u64, u64)> {
        self.live.runs()
    }

    /// Rebuilds an allocator from [`IdAllocator::live_runs`] and the high-water mark.
    pub(crate) fn from_runs(high_water: u64, runs: &[(u64, u64)]) -> Self {
        let mut live = ChunkedBits::new();
        for &(s, l) in runs {
            for i in s..s + l {
                live.set(i, true);
            }
        }
        let mut a = Self {
            high_water,
            live,
            hint: 0,
        };
        a.hint = a.live.next_zero(0, high_water).unwrap_or(high_water);
        a
    }

    /// `(chunks shared with other, chunks in self)`.
    pub(crate) fn sharing(&self, other: &Self) -> (usize, usize) {
        self.live.sharing(&other.live)
    }

    /// Chunk allocations shared with another allocator (copy-on-write evidence).
    #[cfg(test)]
    pub(crate) fn shared_chunks(&self, other: &Self) -> usize {
        self.live.shared_chunks(&other.live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hands_out_consecutive_ids_then_reuses_the_lowest_free_one() {
        let mut a = IdAllocator::new();
        let ids: Vec<u64> = (0..6).map(|_| a.alloc()).collect();
        assert_eq!(ids, [0, 1, 2, 3, 4, 5]);
        assert!(a.release(4) && a.release(1));
        assert!(!a.is_dense());
        assert_eq!(a.live_count(), 4);
        assert_eq!(a.high_water(), 6, "releasing does not shrink the dimension");
        assert_eq!(a.alloc(), 1, "lowest free id first");
        assert_eq!(a.alloc(), 4);
        assert_eq!(a.alloc(), 6, "then the high-water mark grows");
        assert!(a.is_dense());
    }

    #[test]
    fn double_release_and_unknown_ids_are_rejected() {
        let mut a = IdAllocator::new();
        let x = a.alloc();
        assert!(a.release(x));
        assert!(!a.release(x));
        assert!(!a.release(99));
        assert!(!a.is_live(x));
        assert_eq!(a.live_count(), 0);
    }

    #[test]
    fn churn_keeps_the_dimension_bounded() {
        let mut a = IdAllocator::new();
        let mut held: Vec<u64> = Vec::new();
        let mut x = 12345u64;
        for _ in 0..10_000 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            if held.len() < 50 || !x.is_multiple_of(3) {
                held.push(a.alloc());
            } else {
                let i = (x >> 33) as usize % held.len();
                a.release(held.swap_remove(i));
            }
        }
        let live: std::collections::HashSet<u64> = held.iter().copied().collect();
        assert_eq!(
            live.len() as u64,
            a.live_count(),
            "no id is handed out twice"
        );
        assert!(a.high_water() < 10_000);
    }

    #[test]
    fn a_clone_is_independent_and_shares_chunks() {
        let mut a = IdAllocator::new();
        for _ in 0..10_000 {
            a.alloc();
        }
        let snap = a.clone();
        a.release(5);
        assert_eq!(a.alloc(), 5);
        a.release(9_000);
        assert!(snap.is_live(9_000) && !a.is_live(9_000));
        assert!(a.shared_chunks(&snap) >= 1, "untouched chunks are shared");
        assert_eq!(snap.live_count(), 10_000);
    }

    #[test]
    fn claim_marks_a_specific_id() {
        let mut a = IdAllocator::new();
        assert!(a.claim(3));
        assert!(!a.claim(3));
        assert_eq!(a.high_water(), 4);
        assert_eq!(a.alloc(), 0);
    }

    #[test]
    fn runs_round_trip_preserves_allocation_order() {
        let mut a = IdAllocator::new();
        for _ in 0..50 {
            a.alloc();
        }
        for id in [3, 4, 20, 49] {
            a.release(id);
        }
        let mut b = IdAllocator::from_runs(a.high_water(), &a.live_runs());
        for _ in 0..8 {
            assert_eq!(a.alloc(), b.alloc());
        }
    }
}
