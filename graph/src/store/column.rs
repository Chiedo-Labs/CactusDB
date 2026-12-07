//! Chunked, typed columnar property storage with string interning.
//!
//! A [`Column`] holds one property key for one table. Rows are grouped into fixed-size chunks
//! behind `Arc`, which is the copy-on-write unit: cloning a column copies only chunk pointers, and
//! a write copies only the chunk it touches (`Arc::make_mut`). Each chunk is typed on its own: it
//! starts untyped, becomes a typed vector on the first value, and degrades to a generic vector
//! when a value of another type arrives, without touching its neighbours. A validity vector
//! separates "absent" from a default value. Strings are dictionary-encoded through a
//! [`StringPool`] shared by the whole graph.

use std::collections::HashMap;
use std::sync::Arc;

use super::ids::IdAllocator;
use crate::cow::ChunkedVec;
use crate::temporal::{Point, Temporal};

/// Rows per chunk. A power of two so that row-to-chunk arithmetic is a shift.
pub(crate) const CHUNK_ROWS: usize = 4096;

/// A storable property value: scalars, strings, temporal values, points, and lists of those.
/// (Maps, nodes, relationships and paths cannot be stored as properties.)
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PropValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    List(Arc<Vec<PropValue>>),
    Temporal(Temporal),
    Point(Point),
}

/// Dictionary of interned strings. Ids are never reused (the pool only grows).
///
/// Readers only need id → string, which lives in copy-on-write chunks that every graph version
/// shares. The reverse index (string → id) is only needed by the single writer, so it is *not*
/// part of a published version: the engine hands the writer's index to the working version for the
/// duration of a write transaction ([`StringPool::attach_index`] / [`StringPool::detach_index`]),
/// and removes the strings a rolled-back transaction added ([`StringPool::forget_from`]). A pool
/// that was never given an index rebuilds one on first use, which is what standalone graphs
/// (tests, snapshot loading) do.
#[derive(Debug, Default, Clone)]
pub(crate) struct StringPool {
    strs: ChunkedVec<Arc<str>>,
    index: Option<HashMap<Arc<str>, u32>>,
}

impl StringPool {
    fn index_mut(&mut self) -> &mut HashMap<Arc<str>, u32> {
        let strs = &self.strs;
        self.index.get_or_insert_with(|| {
            strs.iter()
                .enumerate()
                .map(|(i, s)| (s.clone(), i as u32))
                .collect()
        })
    }

    pub(crate) fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.index_mut().get(s) {
            return id;
        }
        let a: Arc<str> = Arc::from(s);
        let id = u32::try_from(self.strs.len()).expect("string pool overflow");
        self.strs.push(a.clone());
        self.index_mut().insert(a, id);
        id
    }

    #[allow(dead_code)] // tests and diagnostics
    pub(crate) fn lookup(&mut self, s: &str) -> Option<u32> {
        self.index_mut().get(s).copied()
    }

    pub(crate) fn get(&self, id: u32) -> &Arc<str> {
        &self.strs[id as usize]
    }

    pub(crate) fn len(&self) -> usize {
        self.strs.len()
    }

    /// Takes the reverse index out (the engine keeps it between write transactions).
    pub(crate) fn detach_index(&mut self) -> Option<HashMap<Arc<str>, u32>> {
        self.index.take()
    }

    /// Installs the writer's reverse index. It must describe exactly this pool's strings.
    pub(crate) fn attach_index(&mut self, index: HashMap<Arc<str>, u32>) {
        debug_assert_eq!(index.len(), self.strs.len());
        self.index = Some(index);
    }

    /// Removes from `index` every string this pool holds at id `>= len`. Used to roll the writer's
    /// index back to the committed pool after an aborted transaction.
    pub(crate) fn forget_from(&self, len: usize, index: &mut HashMap<Arc<str>, u32>) {
        for s in self.strs.iter_from(len) {
            index.remove(s);
        }
    }
}

#[derive(Debug, Clone)]
enum ChunkData {
    Empty,
    Bool(Vec<bool>),
    Int(Vec<i64>),
    Float(Vec<f64>),
    Str(Vec<u32>),
    Mixed(Vec<PropValue>),
}

#[derive(Debug, Clone)]
struct Chunk {
    data: ChunkData,
    valid: Vec<bool>,
}

/// Typed result of reading many rows of one column.
#[derive(Debug)]
pub(crate) enum Gathered {
    Int(Vec<i64>, Vec<bool>),
    Float(Vec<f64>, Vec<bool>),
    Bool(Vec<bool>, Vec<bool>),
    Str(Vec<Arc<str>>, Vec<bool>),
    Mixed(Vec<Option<PropValue>>),
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Column {
    chunks: Vec<Arc<Chunk>>,
    len: usize,
}

impl Chunk {
    fn new() -> Self {
        Self {
            data: ChunkData::Empty,
            valid: Vec::new(),
        }
    }

    fn extend_to(&mut self, len: usize) {
        if self.valid.len() >= len {
            return;
        }
        self.valid.resize(len, false);
        match &mut self.data {
            ChunkData::Empty => {}
            ChunkData::Bool(v) => v.resize(len, false),
            ChunkData::Int(v) => v.resize(len, 0),
            ChunkData::Float(v) => v.resize(len, 0.0),
            ChunkData::Str(v) => v.resize(len, 0),
            ChunkData::Mixed(v) => v.resize(len, PropValue::Bool(false)),
        }
    }

    fn make_mixed(&mut self, pool: &StringPool) {
        if matches!(self.data, ChunkData::Mixed(_)) {
            return;
        }
        let old = std::mem::replace(&mut self.data, ChunkData::Empty);
        let n = self.valid.len();
        let v = (0..n)
            .map(|i| match &old {
                ChunkData::Bool(d) => PropValue::Bool(d[i]),
                ChunkData::Int(d) => PropValue::Int(d[i]),
                ChunkData::Float(d) => PropValue::Float(d[i]),
                ChunkData::Str(d) => PropValue::Str(pool.get(d[i]).clone()),
                ChunkData::Empty | ChunkData::Mixed(_) => PropValue::Bool(false),
            })
            .collect();
        self.data = ChunkData::Mixed(v);
    }

    fn set(&mut self, i: usize, value: PropValue, pool: &mut StringPool) {
        self.extend_to(i + 1);
        let n = self.valid.len();
        if matches!(self.data, ChunkData::Empty) {
            self.data = match &value {
                PropValue::Bool(_) => ChunkData::Bool(vec![false; n]),
                PropValue::Int(_) => ChunkData::Int(vec![0; n]),
                PropValue::Float(_) => ChunkData::Float(vec![0.0; n]),
                PropValue::Str(_) => ChunkData::Str(vec![0; n]),
                _ => ChunkData::Mixed(vec![PropValue::Bool(false); n]),
            };
        }
        self.valid[i] = true;
        match (&mut self.data, value) {
            (ChunkData::Bool(d), PropValue::Bool(x)) => d[i] = x,
            (ChunkData::Int(d), PropValue::Int(x)) => d[i] = x,
            (ChunkData::Float(d), PropValue::Float(x)) => d[i] = x,
            (ChunkData::Str(d), PropValue::Str(x)) => d[i] = pool.intern(&x),
            (ChunkData::Mixed(d), x) => d[i] = x,
            (_, x) => {
                self.make_mixed(pool);
                if let ChunkData::Mixed(d) = &mut self.data {
                    d[i] = x;
                }
            }
        }
    }

    fn get(&self, i: usize, pool: &StringPool) -> Option<PropValue> {
        if !*self.valid.get(i)? {
            return None;
        }
        Some(match &self.data {
            ChunkData::Empty => return None,
            ChunkData::Bool(d) => PropValue::Bool(d[i]),
            ChunkData::Int(d) => PropValue::Int(d[i]),
            ChunkData::Float(d) => PropValue::Float(d[i]),
            ChunkData::Str(d) => PropValue::Str(pool.get(d[i]).clone()),
            ChunkData::Mixed(d) => d[i].clone(),
        })
    }

    fn layout(&self) -> &'static str {
        match self.data {
            ChunkData::Empty => "empty",
            ChunkData::Bool(_) => "bool",
            ChunkData::Int(_) => "int",
            ChunkData::Float(_) => "float",
            ChunkData::Str(_) => "str",
            ChunkData::Mixed(_) => "mixed",
        }
    }
}

impl Column {
    pub(crate) fn set(&mut self, row: usize, value: PropValue, pool: &mut StringPool) {
        let (c, i) = (row / CHUNK_ROWS, row % CHUNK_ROWS);
        while self.chunks.len() <= c {
            self.chunks.push(Arc::new(Chunk::new()));
        }
        Arc::make_mut(&mut self.chunks[c]).set(i, value, pool);
        self.len = self.len.max(row + 1);
    }

    /// `(chunks shared with other, chunks in self)`.
    pub(crate) fn sharing(&self, other: &Column) -> (usize, usize) {
        let shared = self
            .chunks
            .iter()
            .zip(&other.chunks)
            .filter(|(a, b)| Arc::ptr_eq(a, b))
            .count();
        (shared, self.chunks.len())
    }

    /// Marks `row` absent. Returns `true` if it held a value.
    pub(crate) fn clear(&mut self, row: usize) -> bool {
        let (c, i) = (row / CHUNK_ROWS, row % CHUNK_ROWS);
        let present = self
            .chunks
            .get(c)
            .is_some_and(|ch| ch.valid.get(i).copied().unwrap_or(false));
        if present {
            Arc::make_mut(&mut self.chunks[c]).valid[i] = false;
        }
        present
    }

    pub(crate) fn get(&self, row: usize, pool: &StringPool) -> Option<PropValue> {
        self.chunks
            .get(row / CHUNK_ROWS)?
            .get(row % CHUNK_ROWS, pool)
    }

    /// Reads `rows` at once. Stays typed when every touched chunk has the same layout.
    pub(crate) fn gather(&self, rows: &[usize], pool: &StringPool) -> Gathered {
        let layout = |r: usize| self.chunks.get(r / CHUNK_ROWS).map(|c| c.layout());
        let mut kinds = rows
            .iter()
            .filter_map(|&r| layout(r))
            .filter(|l| *l != "empty");
        let first = kinds.next();
        if let Some(k) = first
            && k != "mixed"
            && kinds.all(|x| x == k)
        {
            let n = rows.len();
            let mut valid = Vec::with_capacity(n);
            macro_rules! typed {
                ($variant:ident, $dflt:expr, $get:expr) => {{
                    let mut out = Vec::with_capacity(n);
                    for &r in rows {
                        let ch = self.chunks.get(r / CHUNK_ROWS);
                        let i = r % CHUNK_ROWS;
                        match ch {
                            Some(ch) if ch.valid.get(i).copied().unwrap_or(false) => {
                                if let ChunkData::$variant(d) = &ch.data {
                                    out.push($get(d, i));
                                    valid.push(true);
                                    continue;
                                }
                                out.push($dflt);
                                valid.push(false);
                            }
                            _ => {
                                out.push($dflt);
                                valid.push(false);
                            }
                        }
                    }
                    out
                }};
            }
            return match k {
                "int" => {
                    let o = typed!(Int, 0i64, |d: &Vec<i64>, i: usize| d[i]);
                    Gathered::Int(o, valid)
                }
                "float" => {
                    let o = typed!(Float, 0f64, |d: &Vec<f64>, i: usize| d[i]);
                    Gathered::Float(o, valid)
                }
                "bool" => {
                    let o = typed!(Bool, false, |d: &Vec<bool>, i: usize| d[i]);
                    Gathered::Bool(o, valid)
                }
                _ => {
                    let empty: Arc<str> = Arc::from("");
                    let o = typed!(Str, empty.clone(), |d: &Vec<u32>, i: usize| pool
                        .get(d[i])
                        .clone());
                    Gathered::Str(o, valid)
                }
            };
        }
        Gathered::Mixed(rows.iter().map(|&r| self.get(r, pool)).collect())
    }

    /// Physical layout of each chunk (tests and diagnostics).
    #[cfg(test)]
    fn layouts(&self) -> Vec<&'static str> {
        self.chunks.iter().map(|c| c.layout()).collect()
    }

    #[allow(dead_code)] // used by tests
    pub(crate) fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Bytes shared with `other` (chunks that are the same allocation): copy-on-write evidence.
    #[cfg(test)]
    fn shared_chunks(&self, other: &Column) -> usize {
        self.chunks
            .iter()
            .zip(&other.chunks)
            .filter(|(a, b)| Arc::ptr_eq(a, b))
            .count()
    }
}

/// A table of rows with one column per property key. Rows come from an [`IdAllocator`], so a
/// deleted row is cleared and reused before the table grows.
#[derive(Debug, Default, Clone)]
pub(crate) struct PropTable {
    rows: IdAllocator,
    columns: HashMap<u32, Column>,
}

impl PropTable {
    /// Allocates the lowest free row.
    pub(crate) fn add_row(&mut self) -> usize {
        self.rows.alloc() as usize
    }

    /// Allocates a specific row (relationship tables, whose rows follow the local edge index).
    pub(crate) fn claim_row(&mut self, row: usize) {
        let fresh = self.rows.claim(row as u64);
        debug_assert!(fresh, "row {row} already allocated");
    }

    /// Clears every property of `row` and frees it for reuse. Returns how many properties it held.
    pub(crate) fn free_row(&mut self, row: usize) -> usize {
        let mut n = 0;
        for c in self.columns.values_mut() {
            n += usize::from(c.clear(row));
        }
        self.rows.release(row as u64);
        n
    }

    /// `(chunks shared with other, chunks in self)` over the allocator and every column.
    pub(crate) fn sharing(&self, other: &PropTable) -> (usize, usize) {
        let (mut s, mut t) = self.rows.sharing(&other.rows);
        for (k, c) in &self.columns {
            let (cs, ct) = match other.columns.get(k) {
                Some(o) => c.sharing(o),
                None => (0, c.chunks.len()),
            };
            s += cs;
            t += ct;
        }
        (s, t)
    }

    /// One past the highest row ever allocated.
    #[allow(dead_code)] // tests and diagnostics
    pub(crate) fn rows(&self) -> usize {
        self.rows.high_water() as usize
    }

    pub(crate) fn set(&mut self, row: usize, key: u32, value: PropValue, pool: &mut StringPool) {
        debug_assert!(self.rows.is_live(row as u64));
        self.columns.entry(key).or_default().set(row, value, pool);
    }

    /// Removes one property. Returns `true` if it was present.
    pub(crate) fn remove(&mut self, row: usize, key: u32) -> bool {
        self.columns.get_mut(&key).is_some_and(|c| c.clear(row))
    }

    pub(crate) fn get(&self, row: usize, key: u32, pool: &StringPool) -> Option<PropValue> {
        self.columns.get(&key)?.get(row, pool)
    }

    pub(crate) fn column(&self, key: u32) -> Option<&Column> {
        self.columns.get(&key)
    }

    /// All present properties of a row, sorted by key id.
    pub(crate) fn row_props(&self, row: usize, pool: &StringPool) -> Vec<(u32, PropValue)> {
        let mut out: Vec<_> = self
            .columns
            .iter()
            .filter_map(|(k, c)| c.get(row, pool).map(|v| (*k, v)))
            .collect();
        out.sort_by_key(|p| p.0);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_until_a_different_type_arrives_per_chunk() {
        let mut pool = StringPool::default();
        let mut t = PropTable::default();
        for _ in 0..(CHUNK_ROWS + 4) {
            t.add_row();
        }
        t.set(0, 1, PropValue::Int(10), &mut pool);
        t.set(2, 1, PropValue::Int(30), &mut pool);
        t.set(CHUNK_ROWS + 1, 1, PropValue::Int(7), &mut pool);
        assert_eq!(t.column(1).unwrap().layouts(), ["int", "int"]);
        assert_eq!(t.get(1, 1, &pool), None, "unset rows are absent, not zero");
        t.set(3, 1, PropValue::Str("x".into()), &mut pool);
        assert_eq!(
            t.column(1).unwrap().layouts(),
            ["mixed", "int"],
            "only the chunk that saw the new type degrades"
        );
        assert_eq!(t.get(0, 1, &pool), Some(PropValue::Int(10)));
        assert_eq!(t.get(3, 1, &pool), Some(PropValue::Str("x".into())));
        assert_eq!(t.get(CHUNK_ROWS + 1, 1, &pool), Some(PropValue::Int(7)));
    }

    #[test]
    fn strings_are_interned_once() {
        let mut pool = StringPool::default();
        let mut t = PropTable::default();
        for i in 0..100 {
            let r = t.add_row();
            t.set(
                r,
                0,
                PropValue::Str(format!("city{}", i % 3).into()),
                &mut pool,
            );
        }
        assert_eq!(pool.len(), 3);
        assert_eq!(t.get(4, 0, &pool), Some(PropValue::Str("city1".into())));
        let id = pool.lookup("city2").unwrap();
        assert!(Arc::ptr_eq(pool.get(id), pool.get(2)));
    }

    #[test]
    fn clone_is_cheap_and_a_write_copies_one_chunk() {
        let mut pool = StringPool::default();
        let mut c = Column::default();
        for r in 0..(3 * CHUNK_ROWS) {
            c.set(r, PropValue::Int(r as i64), &mut pool);
        }
        let snapshot = c.clone();
        assert_eq!(c.shared_chunks(&snapshot), 3);
        c.set(CHUNK_ROWS + 5, PropValue::Int(-1), &mut pool);
        assert_eq!(
            c.shared_chunks(&snapshot),
            2,
            "only the touched chunk was copied"
        );
        assert_eq!(
            snapshot.get(CHUNK_ROWS + 5, &pool),
            Some(PropValue::Int((CHUNK_ROWS + 5) as i64))
        );
        assert_eq!(c.get(CHUNK_ROWS + 5, &pool), Some(PropValue::Int(-1)));
    }

    #[test]
    fn gather_stays_typed_and_falls_back_when_mixed() {
        let mut pool = StringPool::default();
        let mut c = Column::default();
        for r in 0..10 {
            if r != 4 {
                c.set(r, PropValue::Float(r as f64), &mut pool);
            }
        }
        match c.gather(&[1, 4, 9, 50], &pool) {
            Gathered::Float(v, valid) => {
                assert_eq!(valid, [true, false, true, false]);
                assert_eq!((v[0], v[2]), (1.0, 9.0));
            }
            other => panic!("expected typed floats, got {other:?}"),
        }
        c.set(2, PropValue::Bool(true), &mut pool);
        assert!(matches!(c.gather(&[1, 2], &pool), Gathered::Mixed(_)));
    }

    #[test]
    fn lists_temporal_and_points_are_storable() {
        let mut pool = StringPool::default();
        let mut c = Column::default();
        c.set(
            0,
            PropValue::List(Arc::new(vec![PropValue::Int(1), PropValue::Int(2)])),
            &mut pool,
        );
        c.set(
            1,
            PropValue::Temporal(Temporal::Date { days: 5 }),
            &mut pool,
        );
        c.set(
            2,
            PropValue::Point(Point {
                srid: 7203,
                x: 1.0,
                y: 2.0,
                z: None,
            }),
            &mut pool,
        );
        assert!(matches!(c.get(0, &pool), Some(PropValue::List(_))));
        assert!(matches!(c.get(1, &pool), Some(PropValue::Temporal(_))));
        assert!(matches!(c.get(2, &pool), Some(PropValue::Point(_))));
    }

    #[test]
    fn freed_rows_are_cleared_and_reused() {
        let mut pool = StringPool::default();
        let mut t = PropTable::default();
        let r0 = t.add_row();
        let r1 = t.add_row();
        t.set(r0, 1, PropValue::Int(1), &mut pool);
        t.set(r0, 2, PropValue::Str("a".into()), &mut pool);
        t.set(r1, 1, PropValue::Int(2), &mut pool);
        assert_eq!(t.free_row(r0), 2);
        assert_eq!(t.add_row(), r0, "lowest free row is reused");
        assert_eq!(t.get(r0, 1, &pool), None, "no property survives reuse");
        assert_eq!(t.get(r0, 2, &pool), None);
        assert_eq!(t.get(r1, 1, &pool), Some(PropValue::Int(2)));
        assert!(t.remove(r1, 1));
        assert!(!t.remove(r1, 1));
    }

    #[test]
    fn pool_index_can_be_detached_and_rolled_back() {
        let mut pool = StringPool::default();
        pool.intern("a");
        pool.intern("b");
        let index = pool.detach_index().unwrap();
        let mut working = pool.clone();
        working.attach_index(index);
        working.intern("c");
        working.intern("d");
        let mut index = working.detach_index().unwrap();
        working.forget_from(2, &mut index);
        pool.attach_index(index);
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.intern("c"), 2, "the aborted strings are forgotten");
        assert_eq!(working.len(), 4, "the working copy is a separate pool");
    }
}
