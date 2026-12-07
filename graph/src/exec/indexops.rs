//! The index seek operator.

use std::collections::HashSet;
use std::ops::Bound;

use super::batch::{Batch, Col};
use super::eval::{BatchRow, PExpr, eval};
use super::ops::{Ctx, Op, Resolved, out_batch};
use super::plan::IndexAccess;
use super::val::Val;
use crate::error::{Error, Result};
use crate::store::Graph;
use crate::store::index::{IndexKind, KeyPart};

/// Looks nodes up through an index for every input row.
///
/// The predicates the lookup came from stay in a `Filter` above this operator, so whenever the
/// operator cannot answer exactly (a value of a kind the index cannot order, a list that is not
/// a list) it returns every node of the index's label and lets that filter decide.
pub(crate) struct IndexSeekOp {
    input: Box<dyn Op>,
    slot: usize,
    labels: Resolved,
    access: IndexAccess,
    pos: usize,
    label: u32,
    kind: IndexKind,
    width: usize,
}

impl IndexSeekOp {
    pub(crate) fn new(
        input: Box<dyn Op>,
        slot: usize,
        labels: Resolved,
        access: IndexAccess,
        g: &Graph,
    ) -> Result<Self> {
        let Some(pos) = g.index_position(&access.index) else {
            return Err(Error::classified(
                "StalePlan",
                format!("index `{}` no longer exists", access.index),
            ));
        };
        let def = &g.indexes()[pos].def;
        Ok(Self {
            input,
            slot,
            labels,
            pos,
            label: def.label,
            kind: def.kind,
            width: def.props.len(),
            access,
        })
    }

    fn ev<'a>(&self, cx: &Ctx<'a>, b: &Batch, row: u32, e: &PExpr) -> Result<Val> {
        eval(
            e,
            &BatchRow {
                b,
                row: row as usize,
            },
            &cx.ev(),
        )
    }

    /// Everything of the index's label: the safe superset.
    fn superset(&self, g: &Graph) -> Vec<u64> {
        g.label_members(self.label).collect()
    }

    /// A key part for `v`: `Ok(None)` means "no node can match" (null, NaN, not storable).
    fn part(v: &Val) -> Option<KeyPart> {
        match v.to_prop() {
            Ok(Some(p)) => {
                let k = KeyPart::of(&p);
                if k.is_nan() { None } else { Some(k) }
            }
            _ => None,
        }
    }

    fn lookup(&self, cx: &Ctx<'_>, b: &Batch, row: u32) -> Result<Vec<u64>> {
        let g = cx.graph;
        let data = &g.indexes()[self.pos].data;
        let a = &self.access;
        // Leading equality columns.
        let mut prefix: Vec<KeyPart> = Vec::with_capacity(a.eq.len());
        for e in &a.eq {
            let v = self.ev(cx, b, row, e)?;
            match Self::part(&v) {
                Some(k) if k.class() == crate::store::index::KeyClass::Other => {
                    return Ok(self.superset(g));
                }
                Some(k) => prefix.push(k),
                None => return Ok(Vec::new()),
            }
        }
        if let Some(list) = &a.in_list {
            return match self.ev(cx, b, row, list)? {
                Val::List(items) => {
                    let mut seen: HashSet<u64> = HashSet::new();
                    let mut out = Vec::new();
                    for it in items.iter() {
                        match Self::part(it) {
                            Some(k) if k.class() == crate::store::index::KeyClass::Other => {
                                return Ok(self.superset(g));
                            }
                            Some(k) => {
                                for n in data.seek_prefix(&[k]) {
                                    if seen.insert(n) {
                                        out.push(n);
                                    }
                                }
                            }
                            None => {}
                        }
                    }
                    out.sort_unstable();
                    Ok(out)
                }
                Val::Null => Ok(Vec::new()),
                _ => Ok(self.superset(g)),
            };
        }
        let Some(range) = &a.range else {
            return Ok(data.seek_prefix(&prefix));
        };
        if self.kind == IndexKind::Hash {
            return Ok(self.superset(g));
        }
        if let Some(p) = &range.prefix {
            return match self.ev(cx, b, row, p)? {
                Val::Str(s) => Ok(data.seek_str_prefix(&prefix, &s)),
                Val::Null => Ok(Vec::new()),
                _ => Ok(Vec::new()),
            };
        }
        let bound = |side: &Option<(PExpr, bool)>| -> Result<Option<Option<(KeyPart, bool)>>> {
            // Some(None): unbounded; Some(Some(..)): bound; None: nothing can match
            match side {
                None => Ok(Some(None)),
                Some((e, incl)) => {
                    let v = self.ev(cx, b, row, e)?;
                    Ok(Self::part(&v).map(|k| Some((k, *incl))))
                }
            }
        };
        let (Some(lo), Some(hi)) = (bound(&range.lo)?, bound(&range.hi)?) else {
            return Ok(Vec::new());
        };
        for k in [&lo, &hi].into_iter().flatten() {
            if k.0.class() == crate::store::index::KeyClass::Other {
                return Ok(self.superset(g));
            }
        }
        if let (Some(l), Some(h)) = (&lo, &hi)
            && l.0.class() != h.0.class()
        {
            return Ok(Vec::new());
        }
        fn as_bound(x: &Option<(KeyPart, bool)>) -> Bound<&KeyPart> {
            match x {
                None => Bound::Unbounded,
                Some((k, true)) => Bound::Included(k),
                Some((k, false)) => Bound::Excluded(k),
            }
        }
        Ok(data.seek_range(&prefix, as_bound(&lo), as_bound(&hi)))
    }
}

impl Op for IndexSeekOp {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        let _ = self.width;
        if self.labels.impossible {
            return Ok(None);
        }
        let g = cx.graph;
        while let Some(b) = self.input.next(cx)? {
            let mut idx = Vec::new();
            let mut ids = Vec::new();
            for r in b.rows() {
                cx.ctl.check()?;
                let found = self.lookup(cx, &b, r)?;
                cx.ctl.hit(found.len() + 1);
                for n in found {
                    if self.labels.ids.iter().all(|&l| g.node_has_label(n, l)) {
                        idx.push(r);
                        ids.push(n);
                    }
                }
                cx.ctl.check_transient(ids.len() * 16)?;
            }
            if !idx.is_empty() {
                return Ok(Some(out_batch(&b, &idx, vec![(self.slot, Col::Node(ids))])));
            }
        }
        Ok(None)
    }
}
