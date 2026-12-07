//! Relationship topology with delta matrices.
//!
//! One relationship type's topology is stored as
//!
//! * a **main** pair of matrices (forward and its transpose), completed and immutable, shared by
//!   every graph version that has not merged since (`Arc<MainTopo>`);
//! * a small **delta**: the cells *added or changed* since the last merge (`DP`, kept twice, keyed
//!   by `(src, dst)` and by `(dst, src)`) plus a set `DM` of main cells they hide (deleted or
//!   replaced). The visible topology is `(M ∖ DM) ∪ DP`, and `DP` is always disjoint from
//!   `M ∖ DM`. The delta lives in *persistent* ordered maps ([`PTree`]): a new version shares
//!   every node it did not change with the previous one;
//! * a writer-only **overlay** of cell changes not yet folded into the delta. It exists only inside
//!   a write transaction: [`RelTopo::settle`] folds it into the delta (and merges the delta into
//!   main past a threshold) before the version is read through matrices or published.
//!
//! A write therefore touches a hash map, and publishing a version costs `O(changes * log |delta|)`
//! (the overlay is folded into the persistent delta by path copying), independent of how large the
//! delta has grown; a merge costs `O(nnz)` and runs once per `threshold` changes. The main
//! matrices of a published version are completed (`GrB_wait`) and wrapped in [`Frozen`], and the
//! delta is immutable, so any number of reader threads may traverse a version concurrently.
//!
//! A cell holds the per-type local edge index or, with [`MULTI_FLAG`] set, an index into the
//! multi-edge arena for that `(src, dst)` pair. Editing a multi list in place needs no matrix
//! change at all, so the delta only sees a pair appear, disappear, or turn from single to multi.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use cactusdb_matrix::{Frozen, Kind, Matrix, Semiring, Vector, mxm, vxm};

use super::Dir;
use super::ptree::PTree;
use crate::error::Result;

/// When a relationship type's delta is merged into its main matrices.
///
/// A merge costs `O(nnz)` of main; a commit costs `O(changes * log |delta|)` (the delta is a
/// persistent map, so folding the overlay in copies only the changed paths). The policy trades
/// merge spikes against the memory and read cost of a big delta: the delta may grow to a fraction
/// of main before it is merged, so a big graph merges proportionally less often, but never below a
/// baseline (tiny matrices do not merge on every commit) and never above a ceiling (a reader
/// merges the delta's row into every traversal step, so the delta is kept small).
///
/// `threshold(nnz) = clamp(ratio * nnz, baseline, ceiling)`, i.e. `max(baseline, min(ratio * nnz,
/// ceiling))`. With `ratio == 0` it is the absolute `baseline`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MergePolicy {
    /// Never merge a delta smaller than this (the absolute safety threshold).
    pub baseline: usize,
    /// Merge once the delta exceeds this fraction of the main matrix's entries.
    pub ratio: f64,
    /// Always merge once the delta exceeds this, whatever the ratio says.
    pub ceiling: usize,
}

impl MergePolicy {
    /// A policy with a fixed threshold (no size-relative rule).
    pub(crate) fn absolute(n: usize) -> Self {
        Self {
            baseline: n,
            ratio: 0.0,
            ceiling: n,
        }
    }

    /// The delta size above which a main matrix with `main_nnz` entries is merged.
    pub(crate) fn threshold(&self, main_nnz: u64) -> usize {
        let relative = if self.ratio > 0.0 {
            (self.ratio * main_nnz as f64) as usize
        } else {
            0
        };
        self.baseline.max(relative.min(self.ceiling))
    }
}

/// High bit of a topology cell: the low bits index the multi-edge arena instead of an edge.
pub(crate) const MULTI_FLAG: u64 = 1 << 63;

/// Compressed-sparse-row view of one relationship matrix, for tuple-at-a-time traversal.
#[derive(Debug)]
pub(crate) struct Csr {
    offsets: Vec<usize>,
    dst: Vec<u64>,
    cell: Vec<u64>,
}

impl Csr {
    fn build(m: &Matrix, dim: u64) -> Result<Csr> {
        let triples = m.triples_u64()?;
        let mut offsets = vec![0usize; dim as usize + 1];
        for &(r, _, _) in &triples {
            offsets[r as usize + 1] += 1;
        }
        for i in 0..dim as usize {
            offsets[i + 1] += offsets[i];
        }
        Ok(Csr {
            offsets,
            dst: triples.iter().map(|t| t.1).collect(),
            cell: triples.iter().map(|t| t.2).collect(),
        })
    }

    fn row(&self, node: u64) -> std::ops::Range<usize> {
        match (
            self.offsets.get(node as usize),
            self.offsets.get(node as usize + 1),
        ) {
            (Some(&a), Some(&b)) => a..b,
            _ => 0..0,
        }
    }
}

/// The completed, immutable part of a relationship type's topology.
#[derive(Debug)]
pub(crate) struct MainTopo {
    fwd: Frozen,
    bwd: Frozen,
    /// Lazily built CSR views, shared by every version that shares this main.
    csr: [OnceLock<Csr>; 2],
}

impl MainTopo {
    fn new(fwd: Frozen, bwd: Frozen) -> Self {
        Self {
            fwd,
            bwd,
            csr: [OnceLock::new(), OnceLock::new()],
        }
    }

    fn csr(&self, dir: Dir) -> Result<&Csr> {
        let slot = &self.csr[usize::from(dir == Dir::In)];
        if let Some(c) = slot.get() {
            return Ok(c);
        }
        let m = if dir == Dir::Out {
            &self.fwd
        } else {
            &self.bwd
        };
        let built = Csr::build(m, m.nrows())?;
        Ok(slot.get_or_init(|| built))
    }
}

/// Added/changed cells `(src, dst, cell)` and hidden main cells `(src, dst)` of a delta.
pub(crate) type DeltaParts = (Vec<(u64, u64, u64)>, Vec<(u64, u64)>);

/// Cells added/changed (`fwd`, `bwd`) and main cells hidden (`dm`), as persistent maps. Cloning is
/// `O(1)`; every update copies one root-to-key path and shares the rest.
#[derive(Debug, Clone, Default)]
pub(crate) struct Delta {
    /// Added or changed cells keyed `(src, dst)`.
    fwd: PTree<u64>,
    /// The same cells keyed `(dst, src)`, for incoming traversal.
    bwd: PTree<u64>,
    /// Main cells hidden by this delta, keyed `(src, dst)`.
    dm: PTree<()>,
}

impl Delta {
    fn set(&mut self, s: u64, d: u64, cell: u64) {
        self.fwd.insert((s, d), cell);
        self.bwd.insert((d, s), cell);
    }

    fn unset(&mut self, s: u64, d: u64) {
        self.fwd.remove((s, d));
        self.bwd.remove((d, s));
    }

    fn hide(&mut self, s: u64, d: u64) {
        self.dm.insert((s, d), ());
    }

    fn unhide(&mut self, s: u64, d: u64) {
        self.dm.remove((s, d));
    }

    fn tree(&self, dir: Dir) -> &PTree<u64> {
        match dir {
            Dir::Out => &self.fwd,
            Dir::In => &self.bwd,
        }
    }

    fn len(&self) -> usize {
        self.fwd.len() + self.dm.len()
    }
}

/// One relationship type's topology inside a graph version. Cloning is `O(1)` plus the overlay
/// (empty in every published version).
#[derive(Debug, Clone)]
pub(crate) struct RelTopo {
    main: Arc<MainTopo>,
    delta: Delta,
    /// Dimension of the main and delta matrices.
    dim: u64,
    /// Cell changes not yet folded into the delta: `Some(cell)` = set, `None` = cleared.
    overlay: HashMap<(u64, u64), Option<u64>>,
}

/// Merges two ascending runs that never share a key.
fn merge_sorted<T, K: Ord>(a: Vec<T>, b: Vec<T>, key: impl Fn(&T) -> K) -> Vec<T> {
    if b.is_empty() {
        return a;
    }
    if a.is_empty() {
        return b;
    }
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut ia, mut ib) = (a.into_iter().peekable(), b.into_iter().peekable());
    loop {
        match (ia.peek(), ib.peek()) {
            (Some(x), Some(y)) => {
                if key(x) <= key(y) {
                    out.push(ia.next().expect("peeked"));
                } else {
                    out.push(ib.next().expect("peeked"));
                }
            }
            (Some(_), None) => out.push(ia.next().expect("peeked")),
            (None, Some(_)) => out.push(ib.next().expect("peeked")),
            (None, None) => break,
        }
    }
    out
}

/// Gathers the stored cells of `sources` rows from `m`: `(source position, column, cell)`.
fn gather(m: &Matrix, dim: u64, sources: &[u64]) -> Result<Vec<(usize, u64, u64)>> {
    if m.nvals() == 0 || sources.is_empty() {
        return Ok(Vec::new());
    }
    if let [s] = sources {
        let mut u = Vector::new(Kind::Bool, dim)?;
        u.set_bool(*s)?;
        let w = vxm(&u, m, Semiring::AnySecond)?;
        return Ok(w
            .entries_u64()?
            .into_iter()
            .map(|(j, c)| (0, j, c))
            .collect());
    }
    let pairs: Vec<(u64, u64)> = sources
        .iter()
        .enumerate()
        .map(|(i, &s)| (i as u64, s))
        .collect();
    let f = Matrix::from_pairs_bool(sources.len() as u64, dim, &pairs)?;
    let r = mxm(&f, m, Semiring::AnySecond)?;
    Ok(r.triples_u64()?
        .into_iter()
        .map(|(i, j, c)| (i as usize, j, c))
        .collect())
}

impl RelTopo {
    pub(crate) fn new(dim: u64) -> Result<Self> {
        let empty = || -> Result<Frozen> { Ok(Matrix::new(Kind::U64, dim, dim)?.freeze()?) };
        Ok(Self {
            main: Arc::new(MainTopo::new(empty()?, empty()?)),
            delta: Delta::default(),
            dim,
            overlay: HashMap::new(),
        })
    }

    /// Rebuilds a topology from snapshot parts (`fwd`/`bwd` are the main matrices).
    pub(crate) fn from_parts(
        fwd: Matrix,
        bwd: Matrix,
        dp: Vec<(u64, u64, u64)>,
        dm: Vec<(u64, u64)>,
    ) -> Result<Self> {
        let dim = fwd.nrows();
        let mut delta = Delta::default();
        for (s, d, v) in dp {
            delta.set(s, d, v);
        }
        for (s, d) in dm {
            delta.hide(s, d);
        }
        Ok(Self {
            main: Arc::new(MainTopo::new(fwd.freeze()?, bwd.freeze()?)),
            delta,
            dim,
            overlay: HashMap::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn dim(&self) -> u64 {
        self.dim
    }

    /// `true` if reads through matrices are valid (no unfolded overlay).
    pub(crate) fn is_settled(&self) -> bool {
        self.overlay.is_empty()
    }

    /// Number of delta entries (added/changed plus hidden).
    pub(crate) fn delta_len(&self) -> usize {
        self.delta.len()
    }

    #[cfg(test)]
    pub(crate) fn main_nvals(&self) -> u64 {
        self.main.fwd.nvals()
    }

    pub(crate) fn main_matrices(&self) -> (&Frozen, &Frozen) {
        (&self.main.fwd, &self.main.bwd)
    }

    pub(crate) fn delta_parts(&self) -> DeltaParts {
        let dp = self.delta.fwd.iter().map(|((s, d), v)| (s, d, v)).collect();
        let dm = self.delta.dm.iter().map(|(k, ())| k).collect();
        (dp, dm)
    }

    /// The cell stored for `(src, dst)` in the visible topology, overlay included. Never needs a
    /// settled topology.
    pub(crate) fn cell(&self, s: u64, d: u64) -> Result<Option<u64>> {
        if let Some(c) = self.overlay.get(&(s, d)) {
            return Ok(*c);
        }
        if let Some(v) = self.delta.fwd.get((s, d)) {
            return Ok(Some(v));
        }
        if self.delta.dm.contains((s, d)) {
            return Ok(None);
        }
        self.main_cell(s, d)
    }

    fn main_cell(&self, s: u64, d: u64) -> Result<Option<u64>> {
        if s >= self.main.fwd.nrows() || d >= self.main.fwd.ncols() {
            return Ok(None);
        }
        Ok(self.main.fwd.get_u64(s, d)?)
    }

    pub(crate) fn set_cell(&mut self, s: u64, d: u64, cell: u64) {
        self.overlay.insert((s, d), Some(cell));
    }

    pub(crate) fn clear_cell(&mut self, s: u64, d: u64) {
        self.overlay.insert((s, d), None);
    }

    /// Folds the overlay into the delta at dimension `dim`, merging the delta into a fresh main
    /// when `dim` grew or the delta exceeds the policy's threshold for this main's size.
    /// Afterwards every main matrix is completed. Returns `true` if a merge happened.
    ///
    /// Without a merge this costs `O(overlay * log |delta|)`: the delta is persistent, so only the
    /// paths to the changed cells are copied and the rest is shared with the previous version.
    pub(crate) fn settle(&mut self, dim: u64, policy: &MergePolicy) -> Result<bool> {
        // A type nobody wrote to keeps its old dimension: its matrices have no cell at a node that
        // appeared later, and `expand` treats such sources as having no edges.
        if self.overlay.is_empty() {
            return Ok(false);
        }
        let grow = dim != self.dim;
        let mut delta = self.delta.clone();
        let overlay = std::mem::take(&mut self.overlay);
        for ((s, d), change) in overlay {
            let in_main = self.main_cell(s, d)?;
            match change {
                Some(v) if in_main == Some(v) => {
                    delta.unset(s, d);
                    delta.unhide(s, d);
                }
                Some(v) => {
                    delta.set(s, d, v);
                    if in_main.is_some() {
                        delta.hide(s, d);
                    } else {
                        delta.unhide(s, d);
                    }
                }
                None => {
                    delta.unset(s, d);
                    if in_main.is_some() {
                        delta.hide(s, d);
                    } else {
                        delta.unhide(s, d);
                    }
                }
            }
        }
        if grow || delta.len() > policy.threshold(self.main.fwd.nvals()) {
            self.merge(&delta, dim)?;
            Ok(true)
        } else {
            self.delta = delta;
            self.dim = dim;
            Ok(false)
        }
    }

    /// Builds a new main from `(M ∖ dm) ∪ dp` at dimension `dim` and an empty delta.
    fn merge(&mut self, delta: &Delta, dim: u64) -> Result<()> {
        let (fwd, bwd) = if self.main.fwd.nvals() == 0 {
            let (mut r, mut c, mut v) = (Vec::new(), Vec::new(), Vec::new());
            for ((s, d), x) in delta.fwd.iter() {
                r.push(s);
                c.push(d);
                v.push(x);
            }
            (
                Matrix::from_triples_u64(dim, dim, &r, &c, &v)?,
                Matrix::from_triples_u64(dim, dim, &c, &r, &v)?,
            )
        } else {
            let mut fwd = self.main.fwd.thaw()?;
            let mut bwd = self.main.bwd.thaw()?;
            if fwd.nrows() != dim {
                fwd.resize(dim, dim)?;
                bwd.resize(dim, dim)?;
            }
            for ((s, d), ()) in delta.dm.iter() {
                fwd.remove(s, d)?;
                bwd.remove(d, s)?;
            }
            for ((s, d), x) in delta.fwd.iter() {
                fwd.set_u64(s, d, x)?;
                bwd.set_u64(d, s, x)?;
            }
            (fwd, bwd)
        };
        self.main = Arc::new(MainTopo::new(fwd.freeze()?, bwd.freeze()?));
        self.delta = Delta::default();
        self.dim = dim;
        Ok(())
    }

    fn hidden(&self, dir: Dir, node: u64, other: u64) -> bool {
        match dir {
            Dir::Out => self.delta.dm.contains((node, other)),
            Dir::In => self.delta.dm.contains((other, node)),
        }
    }

    /// One traversal step for a batch of sources: `(source position, neighbour, cell)` ordered by
    /// position then neighbour. A single source uses `vxm`, several use one `mxm` with a frontier
    /// matrix (`ANY.SECOND`); the main product has the hidden cells removed and the delta product
    /// is merged in. Requires a settled topology.
    pub(crate) fn expand(&self, dir: Dir, sources: &[u64]) -> Result<Vec<(usize, u64, u64)>> {
        debug_assert!(self.overlay.is_empty(), "expand before settle");
        let m = match dir {
            Dir::Out => &self.main.fwd,
            Dir::In => &self.main.bwd,
        };
        // Sources beyond this type's dimension (nodes created after its last write) have no cells.
        let in_range: Vec<(usize, u64)> = sources
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, s)| s < self.dim)
            .collect();
        if in_range.is_empty() {
            return Ok(Vec::new());
        }
        let positions: Vec<usize> = in_range.iter().map(|p| p.0).collect();
        let dense: Vec<u64> = in_range.iter().map(|p| p.1).collect();
        let remap = |v: Vec<(usize, u64, u64)>| -> Vec<(usize, u64, u64)> {
            v.into_iter()
                .map(|(i, j, c)| (positions[i], j, c))
                .collect()
        };
        let mut main = remap(gather(m, self.dim, &dense)?);
        if !self.delta.dm.is_empty() {
            main.retain(|&(i, j, _)| !self.hidden(dir, sources[i], j));
        }
        if self.delta.fwd.is_empty() {
            return Ok(main);
        }
        // The delta is a persistent ordered map, so a row is a range scan: no matrix product, and
        // the positions come out ascending, then neighbours ascending, as `merge_sorted` needs.
        let tree = self.delta.tree(dir);
        let mut added = Vec::new();
        for &(pos, s) in &in_range {
            added.extend(tree.row(s).map(|(j, c)| (pos, j, c)));
        }
        Ok(merge_sorted(main, added, |t| (t.0, t.1)))
    }

    /// Neighbours of one node: `(neighbour, cell)` ordered by neighbour, from the shared CSR of
    /// main with the delta applied. Requires a settled topology.
    pub(crate) fn neighbors(&self, dir: Dir, node: u64) -> Result<Vec<(u64, u64)>> {
        debug_assert!(self.overlay.is_empty(), "neighbors before settle");
        let csr = self.main.csr(dir)?;
        let range = csr.row(node);
        let mut main: Vec<(u64, u64)> = range
            .map(|k| (csr.dst[k], csr.cell[k]))
            .filter(|&(n, _)| !self.hidden(dir, node, n))
            .collect();
        let added: Vec<(u64, u64)> = self.delta.tree(dir).row(node).collect();
        if !added.is_empty() {
            main = merge_sorted(main, added, |t| t.0);
        }
        Ok(main)
    }

    /// Every visible cell `(src, dst, cell)` ordered by `(src, dst)`. Requires a settled topology.
    #[cfg(test)]
    pub(crate) fn all_cells(&self) -> Result<Vec<(u64, u64, u64)>> {
        debug_assert!(self.overlay.is_empty());
        let main: Vec<_> = self
            .main
            .fwd
            .triples_u64()?
            .into_iter()
            .filter(|&(s, d, _)| !self.delta.dm.contains((s, d)))
            .collect();
        let dp: Vec<_> = self.delta.fwd.iter().map(|((s, d), v)| (s, d, v)).collect();
        Ok(merge_sorted(main, dp, |t| (t.0, t.1)))
    }

    /// Identity of every node of the delta's persistent maps, for sharing tests.
    #[cfg(test)]
    pub(crate) fn delta_node_ids(&self) -> std::collections::HashSet<*const ()> {
        let mut ids = self.delta.fwd.node_ids();
        ids.extend(self.delta.bwd.node_ids());
        ids.extend(self.delta.dm.node_ids());
        ids
    }

    /// Whether `main` is shared with another version.
    pub(crate) fn shares_main(&self, other: &RelTopo) -> bool {
        Arc::ptr_eq(&self.main, &other.main)
    }

    #[cfg(test)]
    pub(crate) fn shares_main_with(&self, other: &RelTopo) -> bool {
        self.shares_main(other)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    fn check(t: &RelTopo, model: &BTreeMap<(u64, u64), u64>, n: u64) {
        let cells: Vec<_> = model.iter().map(|(&(s, d), &v)| (s, d, v)).collect();
        assert_eq!(t.all_cells().unwrap(), cells);
        for dir in [Dir::Out, Dir::In] {
            let sources: Vec<u64> = (0..n).rev().collect();
            let got = t.expand(dir, &sources).unwrap();
            let mut want = Vec::new();
            for (i, &s) in sources.iter().enumerate() {
                let mut row: Vec<(u64, u64)> = model
                    .iter()
                    .filter_map(|(&(a, b), &v)| match dir {
                        Dir::Out if a == s => Some((b, v)),
                        Dir::In if b == s => Some((a, v)),
                        _ => None,
                    })
                    .collect();
                row.sort_unstable();
                want.extend(row.iter().map(|&(j, v)| (i, j, v)));
                assert_eq!(t.neighbors(dir, s).unwrap(), row, "neighbors {dir:?} {s}");
                let single = t.expand(dir, &[s]).unwrap();
                assert_eq!(
                    single.iter().map(|x| (x.1, x.2)).collect::<Vec<_>>(),
                    row,
                    "single-source expand {dir:?} {s}"
                );
            }
            assert_eq!(got, want, "batched expand {dir:?}");
        }
    }

    #[test]
    fn matches_a_model_through_random_edits_settles_and_merges() {
        let n = 40u64;
        let mut rng = Rng(7);
        let mut t = RelTopo::new(n).unwrap();
        let mut model: BTreeMap<(u64, u64), u64> = BTreeMap::new();
        for round in 0..60 {
            for _ in 0..(1 + rng.next() % 12) {
                let (s, d) = (rng.next() % n, rng.next() % n);
                if rng.next().is_multiple_of(3) {
                    t.clear_cell(s, d);
                    model.remove(&(s, d));
                } else {
                    let v = rng.next() % 1000;
                    t.set_cell(s, d, v);
                    model.insert((s, d), v);
                }
                assert_eq!(t.cell(s, d).unwrap(), model.get(&(s, d)).copied());
            }
            // a small threshold forces frequent merges; round-dependent to cover both paths
            let threshold = if round % 7 == 0 { 0 } else { 15 };
            t.settle(n, &MergePolicy::absolute(threshold)).unwrap();
            check(&t, &model, n);
        }
    }

    #[test]
    fn a_published_clone_is_unaffected_by_later_writes_and_merges() {
        let mut t = RelTopo::new(10).unwrap();
        t.set_cell(1, 2, 5);
        t.settle(10, &MergePolicy::absolute(100)).unwrap();
        let before = t.clone();
        t.set_cell(3, 4, 6);
        t.clear_cell(1, 2);
        t.settle(10, &MergePolicy::absolute(0)).unwrap(); // merge
        assert!(!t.shares_main_with(&before));
        assert_eq!(before.all_cells().unwrap(), vec![(1, 2, 5)]);
        assert_eq!(t.all_cells().unwrap(), vec![(3, 4, 6)]);
    }

    #[test]
    fn setting_a_cell_back_to_its_main_value_shrinks_the_delta() {
        let mut t = RelTopo::new(10).unwrap();
        t.set_cell(1, 2, 5);
        t.settle(10, &MergePolicy::absolute(0)).unwrap();
        assert_eq!(t.main_nvals(), 1);
        t.clear_cell(1, 2);
        t.settle(10, &MergePolicy::absolute(100)).unwrap();
        assert_eq!(t.delta_len(), 1);
        t.set_cell(1, 2, 5);
        t.settle(10, &MergePolicy::absolute(100)).unwrap();
        assert_eq!(t.delta_len(), 0);
        assert_eq!(t.cell(1, 2).unwrap(), Some(5));
    }

    #[test]
    fn growing_the_dimension_merges_and_keeps_old_cells() {
        let mut t = RelTopo::new(4).unwrap();
        t.set_cell(0, 3, 1);
        t.settle(4, &MergePolicy::absolute(100)).unwrap();
        t.set_cell(9, 0, 2);
        assert!(t.settle(16, &MergePolicy::absolute(100)).unwrap());
        assert_eq!(t.dim(), 16);
        assert_eq!(t.all_cells().unwrap(), vec![(0, 3, 1), (9, 0, 2)]);
        assert_eq!(t.delta_len(), 0);
    }

    #[test]
    fn the_merge_threshold_is_relative_to_main_between_a_floor_and_a_ceiling() {
        let p = MergePolicy {
            baseline: 100,
            ratio: 0.1,
            ceiling: 5_000,
        };
        assert_eq!(p.threshold(0), 100, "tiny mains use the baseline");
        assert_eq!(p.threshold(500), 100);
        assert_eq!(p.threshold(20_000), 2_000, "10% of main");
        assert_eq!(p.threshold(10_000_000), 5_000, "capped");
        assert_eq!(MergePolicy::absolute(7).threshold(1_000_000), 7);
        let off = MergePolicy { ratio: 0.0, ..p };
        assert_eq!(off.threshold(10_000_000), 100, "ratio 0 means absolute");
    }

    #[test]
    fn settle_merges_at_the_relative_threshold() {
        let policy = MergePolicy {
            baseline: 5,
            ratio: 0.5,
            ceiling: 1_000,
        };
        let n = 200;
        let mut t = RelTopo::new(n).unwrap();
        for i in 0..40 {
            t.set_cell(i, i + 1, 1);
        }
        assert!(
            t.settle(n, &policy).unwrap(),
            "40 > baseline 5 with an empty main"
        );
        assert_eq!(t.main_nvals(), 40);
        // threshold is now max(5, 0.5 * 40) = 20
        for i in 0..20 {
            t.set_cell(100 + i, 101 + i, 2);
        }
        assert!(!t.settle(n, &policy).unwrap(), "20 is not above 20");
        assert_eq!(t.delta_len(), 20);
        t.set_cell(150, 151, 3);
        assert!(t.settle(n, &policy).unwrap(), "21 is above 20");
        assert_eq!((t.delta_len(), t.main_nvals()), (0, 61));
    }

    #[test]
    fn a_larger_model_run_with_a_big_delta_and_rare_merges() {
        let n = 300u64;
        let mut rng = Rng(99);
        let mut t = RelTopo::new(n).unwrap();
        let mut model: BTreeMap<(u64, u64), u64> = BTreeMap::new();
        for round in 0..120 {
            for _ in 0..(1 + rng.next() % 60) {
                let (s, d) = (rng.next() % n, rng.next() % n);
                if rng.next().is_multiple_of(4) {
                    t.clear_cell(s, d);
                    model.remove(&(s, d));
                } else {
                    let v = rng.next() % 100_000;
                    t.set_cell(s, d, v);
                    model.insert((s, d), v);
                }
            }
            let threshold = if round % 40 == 20 { 0 } else { 5_000 };
            t.settle(n, &MergePolicy::absolute(threshold)).unwrap();
            if round % 10 == 9 {
                check(&t, &model, n);
            }
        }
        check(&t, &model, n);
        assert!(t.delta_len() > 0, "the run should end with a live delta");
    }

    #[test]
    fn a_commit_costs_its_changes_not_the_delta() {
        let n = 60_000u64;
        let mut t = RelTopo::new(n).unwrap();
        for i in 0..30_000 {
            t.set_cell(i, i + 1, 1);
        }
        assert!(t.settle(n, &MergePolicy::absolute(0)).unwrap());
        // A large delta that stays a delta (a high threshold), partly hiding main cells.
        let policy = MergePolicy::absolute(1_000_000);
        for i in 0..40_000 {
            t.set_cell(i, (i * 7) % n, 2);
        }
        for i in 0..5_000 {
            t.clear_cell(i * 3, i * 3 + 1);
        }
        assert!(!t.settle(n, &policy).unwrap());
        assert!(t.delta_len() >= 45_000);
        let before = t.clone();
        let ids_before = before.delta_node_ids();
        assert!(ids_before.len() > 80_000, "three persistent maps");

        // A commit of three changed cells.
        t.set_cell(5, 6, 3);
        t.clear_cell(100, 101);
        t.set_cell(7, 8, 4);
        assert!(!t.settle(n, &policy).unwrap());
        let fresh = t.delta_node_ids().difference(&ids_before).count();
        assert!(
            fresh < 600,
            "{fresh} new nodes for 3 changed cells on a delta of {} entries",
            t.delta_len()
        );
        assert!(t.shares_main_with(&before), "no merge happened");
        // The earlier version still reads as it did.
        assert_eq!(before.cell(5, 6).unwrap(), Some(1));
        assert_eq!(t.cell(5, 6).unwrap(), Some(3));
        assert_eq!(t.cell(100, 101).unwrap(), None);
        assert_eq!(before.cell(100, 101).unwrap(), Some(1));
        assert_eq!(t.neighbors(Dir::Out, 7).unwrap().len(), 2);
    }

    #[test]
    fn from_parts_round_trips() {
        let mut t = RelTopo::new(8).unwrap();
        for (s, d, v) in [(0, 1, 1), (2, 3, 2), (4, 5, 3)] {
            t.set_cell(s, d, v);
        }
        t.settle(8, &MergePolicy::absolute(0)).unwrap();
        t.clear_cell(2, 3);
        t.set_cell(6, 7, 9);
        t.settle(8, &MergePolicy::absolute(100)).unwrap();
        let (f, b) = t.main_matrices();
        let (dp, dm) = t.delta_parts();
        let u = RelTopo::from_parts(f.thaw().unwrap(), b.thaw().unwrap(), dp, dm).unwrap();
        assert_eq!(u.all_cells().unwrap(), t.all_cells().unwrap());
    }
}
