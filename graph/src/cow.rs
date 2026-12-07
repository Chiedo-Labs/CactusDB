//! Copy-on-write containers for graph versions.
//!
//! A graph *version* is cloned for every write transaction, so cloning must cost far less than the
//! data it describes. Both containers here keep their elements in fixed-size chunks behind `Arc`:
//!
//! * cloning copies one pointer per chunk (the "spine"), never an element;
//! * the first write to a chunk after a clone copies that chunk only (`Arc::make_mut`), so a write
//!   costs one chunk, independent of the size of the graph.
//!
//! The spine itself is still linear in `len / chunk size`; at 4096 rows per chunk that is about
//! 2,500 pointers for ten million rows.

use std::ops::Index;
use std::sync::Arc;

/// Elements per [`ChunkedVec`] chunk.
pub(crate) const VEC_CHUNK: usize = 1024;

/// A growable vector in `Arc`-shared chunks.
#[derive(Debug)]
pub(crate) struct ChunkedVec<T> {
    chunks: Vec<Arc<Vec<T>>>,
    len: usize,
}

impl<T> Clone for ChunkedVec<T> {
    fn clone(&self) -> Self {
        Self {
            chunks: self.chunks.clone(),
            len: self.len,
        }
    }
}

impl<T> Default for ChunkedVec<T> {
    fn default() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }
}

impl<T: Clone> ChunkedVec<T> {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn push(&mut self, v: T) {
        if self.len.is_multiple_of(VEC_CHUNK) {
            self.chunks.push(Arc::new(Vec::with_capacity(VEC_CHUNK)));
        }
        let last = self.chunks.last_mut().expect("a chunk was just ensured");
        Arc::make_mut(last).push(v);
        self.len += 1;
    }

    pub(crate) fn get(&self, i: usize) -> Option<&T> {
        self.chunks.get(i / VEC_CHUNK)?.get(i % VEC_CHUNK)
    }

    /// Replaces element `i`. Panics if `i` is out of range.
    pub(crate) fn set(&mut self, i: usize, v: T) {
        assert!(
            i < self.len,
            "ChunkedVec index {i} out of range {}",
            self.len
        );
        Arc::make_mut(&mut self.chunks[i / VEC_CHUNK])[i % VEC_CHUNK] = v;
    }

    /// Sets element `i`, growing the vector with `fill` first if needed.
    pub(crate) fn set_grow(&mut self, i: usize, v: T, fill: &T) {
        while self.len <= i {
            self.push(fill.clone());
        }
        self.set(i, v);
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.chunks.iter().flat_map(|c| c.iter())
    }

    /// Elements from index `start` on.
    pub(crate) fn iter_from(&self, start: usize) -> impl Iterator<Item = &T> {
        let first = start / VEC_CHUNK;
        let skip = start % VEC_CHUNK;
        self.chunks
            .iter()
            .enumerate()
            .skip(first)
            .flat_map(move |(ci, c)| c.iter().skip(if ci == first { skip } else { 0 }))
    }

    /// Number of chunk allocations shared with `other` (copy-on-write evidence for tests).
    #[cfg(test)]
    pub(crate) fn shared_chunks(&self, other: &Self) -> usize {
        self.sharing(other).0
    }

    /// `(chunks shared with other, chunks in self)`.
    pub(crate) fn sharing(&self, other: &Self) -> (usize, usize) {
        let shared = self
            .chunks
            .iter()
            .zip(&other.chunks)
            .filter(|(a, b)| Arc::ptr_eq(a, b))
            .count();
        (shared, self.chunks.len())
    }
}

impl<T: Clone> Index<usize> for ChunkedVec<T> {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        self.get(i).expect("ChunkedVec index out of range")
    }
}

const WORDS: usize = 64;
/// Bits per [`ChunkedBits`] chunk.
pub(crate) const BIT_CHUNK: u64 = (WORDS * 64) as u64;

#[derive(Debug, Clone)]
struct BitChunk {
    words: [u64; WORDS],
    ones: u32,
}

impl BitChunk {
    fn empty() -> Self {
        Self {
            words: [0; WORDS],
            ones: 0,
        }
    }
}

/// A growable bitset in `Arc`-shared chunks of 4096 bits, with a per-chunk population count so
/// "first clear bit" searches can skip full chunks.
#[derive(Debug, Clone, Default)]
pub(crate) struct ChunkedBits {
    chunks: Vec<Arc<BitChunk>>,
    ones: u64,
}

impl ChunkedBits {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get(&self, i: u64) -> bool {
        match self.chunks.get((i / BIT_CHUNK) as usize) {
            Some(c) => {
                let b = (i % BIT_CHUNK) as usize;
                c.words[b / 64] >> (b % 64) & 1 == 1
            }
            None => false,
        }
    }

    /// Sets bit `i` and returns its previous value. Clearing a bit that was never set allocates
    /// nothing.
    pub(crate) fn set(&mut self, i: u64, value: bool) -> bool {
        let ci = (i / BIT_CHUNK) as usize;
        if ci >= self.chunks.len() {
            if !value {
                return false;
            }
            self.chunks
                .resize_with(ci + 1, || Arc::new(BitChunk::empty()));
        }
        let b = (i % BIT_CHUNK) as usize;
        let was = self.chunks[ci].words[b / 64] >> (b % 64) & 1 == 1;
        if was == value {
            return was;
        }
        let chunk = Arc::make_mut(&mut self.chunks[ci]);
        if value {
            chunk.words[b / 64] |= 1 << (b % 64);
            chunk.ones += 1;
            self.ones += 1;
        } else {
            chunk.words[b / 64] &= !(1 << (b % 64));
            chunk.ones -= 1;
            self.ones -= 1;
        }
        was
    }

    pub(crate) fn count_ones(&self) -> u64 {
        self.ones
    }

    /// The first index `>= start` and `< limit` whose bit is clear.
    pub(crate) fn next_zero(&self, start: u64, limit: u64) -> Option<u64> {
        let mut i = start;
        while i < limit {
            let ci = (i / BIT_CHUNK) as usize;
            let Some(chunk) = self.chunks.get(ci) else {
                return Some(i); // beyond the allocated chunks every bit is clear
            };
            if u64::from(chunk.ones) == BIT_CHUNK {
                i = (ci as u64 + 1) * BIT_CHUNK;
                continue;
            }
            let base = ci as u64 * BIT_CHUNK;
            let mut b = (i - base) as usize;
            while b < BIT_CHUNK as usize {
                let w = chunk.words[b / 64] | ((1u64 << (b % 64)) - 1);
                if w != u64::MAX {
                    let found = base + (b / 64) as u64 * 64 + u64::from((!w).trailing_zeros());
                    return (found < limit).then_some(found);
                }
                b = (b / 64 + 1) * 64;
            }
            i = base + BIT_CHUNK;
        }
        None
    }

    /// Indices of the set bits, ascending.
    pub(crate) fn iter_ones(&self) -> impl Iterator<Item = u64> + '_ {
        self.chunks.iter().enumerate().flat_map(|(ci, c)| {
            let base = ci as u64 * BIT_CHUNK;
            c.words.iter().enumerate().flat_map(move |(wi, &w)| {
                let mut w = w;
                std::iter::from_fn(move || {
                    if w == 0 {
                        return None;
                    }
                    let t = w.trailing_zeros();
                    w &= w - 1;
                    Some(base + wi as u64 * 64 + u64::from(t))
                })
            })
        })
    }

    /// Maximal runs of set bits as `(start, length)`.
    pub(crate) fn runs(&self) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        for i in self.iter_ones() {
            match out.last_mut() {
                Some((s, l)) if *s + *l == i => *l += 1,
                _ => out.push((i, 1)),
            }
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn shared_chunks(&self, other: &Self) -> usize {
        self.sharing(other).0
    }

    /// `(chunks shared with other, chunks in self)`.
    pub(crate) fn sharing(&self, other: &Self) -> (usize, usize) {
        let shared = self
            .chunks
            .iter()
            .zip(&other.chunks)
            .filter(|(a, b)| Arc::ptr_eq(a, b))
            .count();
        (shared, self.chunks.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_vec_clone_shares_and_a_write_copies_one_chunk() {
        let mut v: ChunkedVec<u32> = ChunkedVec::new();
        for i in 0..(3 * VEC_CHUNK as u32 + 5) {
            v.push(i);
        }
        let snap = v.clone();
        assert_eq!(v.shared_chunks(&snap), 4);
        v.set(VEC_CHUNK + 1, 99);
        assert_eq!(v.shared_chunks(&snap), 3);
        assert_eq!(snap[VEC_CHUNK + 1], VEC_CHUNK as u32 + 1);
        assert_eq!(v[VEC_CHUNK + 1], 99);
        v.push(7);
        assert_eq!(v.len(), 3 * VEC_CHUNK + 6);
        assert_eq!(snap.len(), 3 * VEC_CHUNK + 5, "the snapshot did not grow");
        assert_eq!(
            v.iter_from(3 * VEC_CHUNK + 4).copied().collect::<Vec<_>>(),
            vec![3 * VEC_CHUNK as u32 + 4, 7]
        );
    }

    #[test]
    fn set_grow_fills_the_gap() {
        let mut v: ChunkedVec<u8> = ChunkedVec::new();
        v.set_grow(2500, 5, &0);
        assert_eq!(v.len(), 2501);
        assert_eq!((v[0], v[2499], v[2500]), (0, 0, 5));
    }

    #[test]
    fn bits_set_get_count_and_copy_on_write() {
        let mut b = ChunkedBits::new();
        assert!(!b.set(5, true));
        assert!(b.set(5, true), "setting twice reports the previous value");
        b.set(BIT_CHUNK * 2 + 1, true);
        let snap = b.clone();
        b.set(7, true);
        assert_eq!(b.count_ones(), 3);
        assert_eq!(snap.count_ones(), 2);
        assert!(!snap.get(7) && b.get(7));
        assert_eq!(b.shared_chunks(&snap), 2, "only chunk 0 was copied");
        assert!(
            !b.set(10_000_000, false),
            "clearing beyond the end allocates nothing"
        );
        assert_eq!(
            b.iter_ones().collect::<Vec<_>>(),
            vec![5, 7, BIT_CHUNK * 2 + 1]
        );
        assert_eq!(b.runs(), vec![(5, 1), (7, 1), (BIT_CHUNK * 2 + 1, 1)]);
    }

    #[test]
    fn next_zero_skips_full_chunks_and_respects_the_limit() {
        let mut b = ChunkedBits::new();
        for i in 0..(BIT_CHUNK * 2 + 10) {
            b.set(i, true);
        }
        assert_eq!(b.next_zero(0, u64::MAX), Some(BIT_CHUNK * 2 + 10));
        assert_eq!(b.next_zero(0, BIT_CHUNK * 2 + 10), None);
        b.set(BIT_CHUNK + 3, false);
        assert_eq!(b.next_zero(0, u64::MAX), Some(BIT_CHUNK + 3));
        assert_eq!(
            b.next_zero(BIT_CHUNK + 4, u64::MAX),
            Some(BIT_CHUNK * 2 + 10)
        );
        assert_eq!(b.next_zero(5, 5), None);
        let empty = ChunkedBits::new();
        assert_eq!(empty.next_zero(0, 3), Some(0));
        assert_eq!(empty.next_zero(0, 0), None);
    }

    #[test]
    fn runs_merge_adjacent_bits() {
        let mut b = ChunkedBits::new();
        for i in [0u64, 1, 2, 4, 5, 4095, 4096, 4097] {
            b.set(i, true);
        }
        assert_eq!(b.runs(), vec![(0, 3), (4, 2), (4095, 3)]);
    }
}
