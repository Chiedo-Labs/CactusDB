//! The columnar batch: operators exchange up to [`BATCH`] rows as typed columns plus an optional
//! *selection vector*. A filter does not move data: it only narrows the list of active row
//! positions, and the columns stay shared (`Arc`) between operators.

use std::sync::Arc;

use super::val::Val;
use crate::store::{Gathered, RelRef};

/// Maximum rows per batch handed between operators.
pub(crate) const BATCH: usize = 1024;

pub(crate) const NULL_NODE: u64 = u64::MAX;
pub(crate) const NULL_REL: RelRef = RelRef {
    ty: u32::MAX,
    idx: u64::MAX,
};

/// One typed column. Typed variants carry a validity vector (`false` = null); `Node` and `Rel`
/// use sentinel ids for null.
#[derive(Debug, Clone)]
pub(crate) enum Col {
    /// The same value in every row (no storage per row).
    Const(Val),
    Node(Vec<u64>),
    Rel(Vec<RelRef>),
    Int(Vec<i64>, Vec<bool>),
    Float(Vec<f64>, Vec<bool>),
    Bool(Vec<bool>, Vec<bool>),
    Str(Vec<Arc<str>>, Vec<bool>),
    Any(Vec<Val>),
}

impl Col {
    pub(crate) fn null() -> Col {
        Col::Const(Val::Null)
    }

    /// Number of rows, or `None` for a constant column (which fits any length).
    #[allow(dead_code)]
    pub(crate) fn len(&self) -> Option<usize> {
        Some(match self {
            Col::Const(_) => return None,
            Col::Node(v) => v.len(),
            Col::Rel(v) => v.len(),
            Col::Int(v, _) => v.len(),
            Col::Float(v, _) => v.len(),
            Col::Bool(v, _) => v.len(),
            Col::Str(v, _) => v.len(),
            Col::Any(v) => v.len(),
        })
    }

    pub(crate) fn get(&self, i: usize) -> Val {
        match self {
            Col::Const(v) => v.clone(),
            Col::Node(v) => match v[i] {
                NULL_NODE => Val::Null,
                n => Val::Node(n),
            },
            Col::Rel(v) => {
                if v[i].ty == u32::MAX {
                    Val::Null
                } else {
                    Val::Rel(v[i])
                }
            }
            Col::Int(v, ok) => {
                if ok[i] {
                    Val::Int(v[i])
                } else {
                    Val::Null
                }
            }
            Col::Float(v, ok) => {
                if ok[i] {
                    Val::Float(v[i])
                } else {
                    Val::Null
                }
            }
            Col::Bool(v, ok) => {
                if ok[i] {
                    Val::Bool(v[i])
                } else {
                    Val::Null
                }
            }
            Col::Str(v, ok) => {
                if ok[i] {
                    Val::Str(v[i].clone())
                } else {
                    Val::Null
                }
            }
            Col::Any(v) => v[i].clone(),
        }
    }

    /// New column holding the rows at `idx`, in that order (rows may repeat).
    pub(crate) fn gather(&self, idx: &[u32]) -> Col {
        fn pick<T: Clone>(v: &[T], idx: &[u32]) -> Vec<T> {
            idx.iter().map(|&i| v[i as usize].clone()).collect()
        }
        match self {
            Col::Const(v) => Col::Const(v.clone()),
            Col::Node(v) => Col::Node(pick(v, idx)),
            Col::Rel(v) => Col::Rel(pick(v, idx)),
            Col::Int(v, ok) => Col::Int(pick(v, idx), pick(ok, idx)),
            Col::Float(v, ok) => Col::Float(pick(v, idx), pick(ok, idx)),
            Col::Bool(v, ok) => Col::Bool(pick(v, idx), pick(ok, idx)),
            Col::Str(v, ok) => Col::Str(pick(v, idx), pick(ok, idx)),
            Col::Any(v) => Col::Any(pick(v, idx)),
        }
    }

    /// Concatenates columns (each with its row count) into one.
    pub(crate) fn concat(parts: &[(Arc<Col>, usize)]) -> Col {
        macro_rules! cat {
            ($variant:ident, $($f:tt)*) => {{
                let mut out = Vec::new();
                $( let _ = $f; )*
                for (c, _) in parts {
                    if let Col::$variant(v) = &**c {
                        out.extend(v.iter().cloned());
                    }
                }
                Col::$variant(out)
            }};
        }
        if parts.iter().all(|(c, _)| matches!(**c, Col::Node(_))) && !parts.is_empty() {
            return cat!(Node, 0);
        }
        if parts.iter().all(|(c, _)| matches!(**c, Col::Rel(_))) && !parts.is_empty() {
            return cat!(Rel, 0);
        }
        macro_rules! cat2 {
            ($variant:ident) => {{
                let mut d = Vec::new();
                let mut ok = Vec::new();
                for (c, _) in parts {
                    if let Col::$variant(v, o) = &**c {
                        d.extend(v.iter().cloned());
                        ok.extend(o.iter().copied());
                    }
                }
                return Col::$variant(d, ok);
            }};
        }
        if !parts.is_empty() {
            if parts.iter().all(|(c, _)| matches!(**c, Col::Int(..))) {
                cat2!(Int)
            }
            if parts.iter().all(|(c, _)| matches!(**c, Col::Float(..))) {
                cat2!(Float)
            }
            if parts.iter().all(|(c, _)| matches!(**c, Col::Bool(..))) {
                cat2!(Bool)
            }
            if parts.iter().all(|(c, _)| matches!(**c, Col::Str(..))) {
                cat2!(Str)
            }
        }
        let mut vals = Vec::new();
        for (c, n) in parts {
            for i in 0..*n {
                vals.push(c.get(i));
            }
        }
        Col::from_vals(vals)
    }

    /// Builds the most specific column that holds `vals`.
    pub(crate) fn from_vals(vals: Vec<Val>) -> Col {
        #[derive(PartialEq, Clone, Copy)]
        enum K {
            None,
            Int,
            Float,
            Bool,
            Str,
            Node,
            Rel,
            Mixed,
        }
        let mut k = K::None;
        for v in &vals {
            let this = match v {
                Val::Null => continue,
                Val::Int(_) => K::Int,
                Val::Float(_) => K::Float,
                Val::Bool(_) => K::Bool,
                Val::Str(_) => K::Str,
                Val::Node(_) => K::Node,
                Val::Rel(_) => K::Rel,
                _ => K::Mixed,
            };
            if k == K::None {
                k = this;
            } else if k != this {
                k = K::Mixed;
            }
            if k == K::Mixed {
                break;
            }
        }
        let n = vals.len();
        macro_rules! typed {
            ($variant:ident, $pat:pat => $x:expr, $dflt:expr) => {{
                let mut d = Vec::with_capacity(n);
                let mut ok = Vec::with_capacity(n);
                for v in vals {
                    match v {
                        $pat => {
                            d.push($x);
                            ok.push(true);
                        }
                        _ => {
                            d.push($dflt);
                            ok.push(false);
                        }
                    }
                }
                Col::$variant(d, ok)
            }};
        }
        match k {
            K::None => Col::Const(Val::Null),
            K::Int => typed!(Int, Val::Int(i) => i, 0),
            K::Float => typed!(Float, Val::Float(x) => x, 0.0),
            K::Bool => typed!(Bool, Val::Bool(b) => b, false),
            K::Str => typed!(Str, Val::Str(s) => s, Arc::from("")),
            K::Node => Col::Node(
                vals.into_iter()
                    .map(|v| if let Val::Node(n) = v { n } else { NULL_NODE })
                    .collect(),
            ),
            K::Rel => Col::Rel(
                vals.into_iter()
                    .map(|v| if let Val::Rel(r) = v { r } else { NULL_REL })
                    .collect(),
            ),
            K::Mixed => Col::Any(vals),
        }
    }

    /// Column from the storage layer's typed read.
    pub(crate) fn from_gathered(g: Gathered) -> Col {
        match g {
            Gathered::Int(v, ok) => Col::Int(v, ok),
            Gathered::Float(v, ok) => Col::Float(v, ok),
            Gathered::Bool(v, ok) => Col::Bool(v, ok),
            Gathered::Str(v, ok) => Col::Str(v, ok),
            Gathered::Mixed(v) => Col::from_vals(
                v.into_iter()
                    .map(|p| p.map_or(Val::Null, Val::from_prop))
                    .collect(),
            ),
        }
    }

    pub(crate) fn approx_size(&self, rows: usize) -> usize {
        match self {
            Col::Const(_) => 24,
            Col::Node(_) => rows * 8,
            Col::Rel(_) => rows * 16,
            Col::Int(..) | Col::Float(..) => rows * 9,
            Col::Bool(..) => rows * 2,
            Col::Str(v, _) => rows * 17 + v.iter().map(|s| s.len()).sum::<usize>() / 4,
            Col::Any(v) => v.iter().map(Val::approx_size).sum(),
        }
    }
}

/// A batch of rows. `cols[slot]` is the column of query-variable slot `slot`; constant columns
/// fit any length. `sel`, when present, lists the *active* row positions (ascending).
#[derive(Debug, Clone)]
pub(crate) struct Batch {
    pub cols: Vec<Arc<Col>>,
    /// Physical rows in the typed columns.
    pub len: usize,
    pub sel: Option<Vec<u32>>,
}

impl Batch {
    pub(crate) fn new(cols: Vec<Arc<Col>>, len: usize) -> Batch {
        Batch {
            cols,
            len,
            sel: None,
        }
    }

    /// One row with no columns (the input of a query that starts with a scan).
    pub(crate) fn unit() -> Batch {
        Batch::new(Vec::new(), 1)
    }

    pub(crate) fn active_len(&self) -> usize {
        self.sel.as_ref().map_or(self.len, Vec::len)
    }

    /// The active row positions.
    pub(crate) fn rows(&self) -> Vec<u32> {
        match &self.sel {
            Some(s) => s.clone(),
            None => (0..self.len as u32).collect(),
        }
    }

    pub(crate) fn col(&self, slot: usize) -> Arc<Col> {
        self.cols
            .get(slot)
            .cloned()
            .unwrap_or_else(|| Arc::new(Col::null()))
    }

    pub(crate) fn get(&self, slot: usize, row: usize) -> Val {
        match self.cols.get(slot) {
            Some(c) => c.get(row),
            None => Val::Null,
        }
    }

    pub(crate) fn set_col(&mut self, slot: usize, col: Col) {
        if self.cols.len() <= slot {
            self.cols.resize(slot + 1, Arc::new(Col::null()));
        }
        self.cols[slot] = Arc::new(col);
    }

    /// All slots of one row as values.
    pub(crate) fn row_vals(&self, row: usize, width: usize) -> Vec<Val> {
        (0..width).map(|s| self.get(s, row)).collect()
    }

    /// Materializes the selection: dense columns with exactly the active rows.
    pub(crate) fn compact(self) -> Batch {
        match self.sel {
            None => self,
            Some(sel) => {
                let cols = self.cols.iter().map(|c| Arc::new(c.gather(&sel))).collect();
                Batch {
                    cols,
                    len: sel.len(),
                    sel: None,
                }
            }
        }
    }

    /// Builds a batch from row-major values.
    pub(crate) fn from_rows(width: usize, rows: Vec<Vec<Val>>) -> Batch {
        let len = rows.len();
        let mut cols: Vec<Vec<Val>> = (0..width).map(|_| Vec::with_capacity(len)).collect();
        for r in rows {
            for (c, v) in cols.iter_mut().zip(r) {
                c.push(v);
            }
        }
        Batch::new(
            cols.into_iter()
                .map(|c| Arc::new(Col::from_vals(c)))
                .collect(),
            len,
        )
    }

    pub(crate) fn approx_size(&self) -> usize {
        self.cols.iter().map(|c| c.approx_size(self.len)).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_vals_picks_typed_columns() {
        assert!(matches!(
            Col::from_vals(vec![Val::Int(1), Val::Null, Val::Int(3)]),
            Col::Int(..)
        ));
        assert!(matches!(
            Col::from_vals(vec![Val::Null, Val::Null]),
            Col::Const(Val::Null)
        ));
        assert!(matches!(
            Col::from_vals(vec![Val::Int(1), Val::Float(2.0)]),
            Col::Any(_)
        ));
        let c = Col::from_vals(vec![Val::Node(4), Val::Null, Val::Node(9)]);
        assert!(matches!(c.get(1), Val::Null));
        assert!(matches!(c.get(2), Val::Node(9)));
    }

    #[test]
    fn selection_does_not_move_data_until_compacted() {
        let col = Arc::new(Col::from_vals((0..6).map(Val::Int).collect()));
        let mut b = Batch::new(vec![col.clone()], 6);
        b.sel = Some(vec![1, 4]);
        assert_eq!(b.active_len(), 2);
        assert!(Arc::ptr_eq(&b.cols[0], &col), "filtering shares the column");
        let d = b.compact();
        assert_eq!(d.len, 2);
        assert!(matches!(d.get(0, 1), Val::Int(4)));
    }

    #[test]
    fn gather_repeats_rows() {
        let c = Col::from_vals(vec![Val::str("a"), Val::str("b")]);
        let g = c.gather(&[1, 1, 0]);
        assert!(matches!(g.get(0), Val::Str(s) if &*s == "b"));
        assert_eq!(g.len(), Some(3));
    }
}
