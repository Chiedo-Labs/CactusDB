//! Cardinality estimation: how many rows each operator produces, from the statistics.
//!
//! The model is the textbook one, kept deliberately simple and conservative:
//!
//! * a property predicate's selectivity comes from the property statistics of the labels the
//!   variable is known to carry (equality: `1 / distinct`; ranges: the histogram when the bound
//!   is a literal, one third otherwise; `IS NOT NULL`: the non-null fraction);
//! * conjuncts multiply (independence), disjuncts combine as `a + b - ab`;
//! * an expansion multiplies by the average degree of the relationship type between the labels
//!   it connects, taken from the (source label, target label) counts;
//! * with no statistics for a predicate, fixed defaults apply.
//!
//! The same estimates drive plan choices (start node, expansion order, index or scan) and the
//! `EXPLAIN` output.

use std::collections::{BTreeSet, HashMap};

use cactusdb_cypher::BinaryOp;

use super::expr::{conjuncts, flip_cmp};
use super::stats::Stats;
use crate::exec::eval::PExpr;
use crate::exec::plan::{ExpandDir, IndexAccess, LabelSel, Plan, TypeSel};
use crate::exec::val::Val;

/// Selectivity of an equality when nothing is known.
pub(crate) const DEFAULT_EQ: f64 = 0.1;
/// Selectivity of a range comparison when nothing is known.
pub(crate) const DEFAULT_RANGE: f64 = 1.0 / 3.0;
/// Selectivity of a predicate the model cannot analyze.
pub(crate) const DEFAULT_OTHER: f64 = 0.25;
/// Rows assumed for a list whose length is not known.
const DEFAULT_LIST: f64 = 8.0;

/// The slots a plan's output rows have set.
pub(crate) fn outputs(p: &Plan, arg: &BTreeSet<usize>) -> BTreeSet<usize> {
    let mut out: BTreeSet<usize> = match p {
        Plan::Unit | Plan::Empty => BTreeSet::new(),
        Plan::Argument => arg.clone(),
        Plan::Materialized(b) => b
            .first()
            .map(|b| (0..b.cols.len()).collect())
            .unwrap_or_default(),
        Plan::Project { exprs, .. } => (0..exprs.len()).collect(),
        Plan::Aggregate { keys, aggs, .. } => (0..keys.len() + aggs.len()).collect(),
        Plan::Union { inputs } => inputs.first().map(|i| outputs(i, arg)).unwrap_or_default(),
        Plan::Apply { left, right, .. } => {
            let l = outputs(left, arg);
            let mut r = outputs(right, &l);
            r.extend(l);
            r
        }
        Plan::Cartesian { left, right, .. } | Plan::HashJoin { left, right, .. } => {
            let mut l = outputs(left, arg);
            l.extend(outputs(right, arg));
            l
        }
        Plan::Merge { input, matcher, .. } => {
            let i = outputs(input, arg);
            let mut m = outputs(matcher, &i);
            m.extend(i);
            m
        }
        other => other.input().map(|i| outputs(i, arg)).unwrap_or_default(),
    };
    match p {
        Plan::NodeScan { slot, .. }
        | Plan::IdSeek { slot, .. }
        | Plan::IndexSeek { slot, .. }
        | Plan::Unwind { slot, .. }
        | Plan::PathBuild { slot, .. } => {
            out.insert(*slot);
        }
        Plan::Expand { rel, to, .. } => {
            out.insert(*rel);
            out.insert(*to);
        }
        Plan::VarExpand { rels, to, .. } => {
            out.insert(*rels);
            out.insert(*to);
        }
        Plan::ShortestPath { path, .. } => {
            out.insert(*path);
        }
        Plan::Extend { exprs, .. } => out.extend(exprs.iter().map(|(s, _)| *s)),
        Plan::Call { outs, .. } => out.extend(outs.iter().map(|(_, s)| *s)),
        Plan::Create { items, .. } => {
            for it in items {
                match it {
                    crate::exec::plan::CreateItem::Node { slot, .. }
                    | crate::exec::plan::CreateItem::Path { slot, .. } => {
                        out.insert(*slot);
                    }
                    crate::exec::plan::CreateItem::Rel { slot, .. } => {
                        out.extend(*slot);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// Per-run estimation state: which labels each slot is known to carry.
#[derive(Clone)]
pub(crate) struct Est<'a> {
    pub st: &'a Stats<'a>,
    pub labels: HashMap<usize, Vec<String>>,
    /// Property keys an index seek already answers, by slot.
    covered: HashMap<usize, Vec<String>>,
}

fn lit_f64(e: &PExpr) -> Option<f64> {
    match e {
        PExpr::Lit(Val::Int(i)) => Some(*i as f64),
        PExpr::Lit(Val::Float(f)) => Some(*f),
        _ => None,
    }
}

fn prop_of(e: &PExpr) -> Option<(usize, &str)> {
    match e {
        PExpr::Prop(b, k) => match &**b {
            PExpr::Slot(s) => Some((*s, k.as_str())),
            _ => None,
        },
        _ => None,
    }
}

impl<'a> Est<'a> {
    pub(crate) fn new(st: &'a Stats<'a>) -> Self {
        Self {
            st,
            labels: HashMap::new(),
            covered: HashMap::new(),
        }
    }

    fn note_labels(&mut self, slot: usize, l: &LabelSel) {
        if l.0.is_empty() {
            return;
        }
        let e = self.labels.entry(slot).or_default();
        for x in &l.0 {
            if !e.contains(x) {
                e.push(x.clone());
            }
        }
    }

    /// Property statistics for `(slot, key)` from the first label of the slot that has them.
    fn prop(&self, slot: usize, key: &str) -> Option<std::sync::Arc<super::stats::PropStats>> {
        self.labels
            .get(&slot)?
            .iter()
            .find_map(|l| self.st.prop_stats(l, key))
    }

    fn eq_sel(&self, slot: usize, key: &str) -> f64 {
        match self.prop(slot, key) {
            Some(p) if p.nodes > 0 => (p.non_null / p.distinct.max(1.0)).clamp(1e-9, 1.0),
            _ => DEFAULT_EQ,
        }
    }

    fn not_null_sel(&self, slot: usize, key: &str) -> f64 {
        match self.prop(slot, key) {
            Some(p) if p.nodes > 0 => p.non_null.clamp(0.0, 1.0),
            _ => 0.9,
        }
    }

    /// Fraction of nodes `v` with `v < x` (`inclusive`: `v <= x`), for a numeric literal.
    fn range_sel(&self, slot: usize, key: &str, op: BinaryOp, bound: &PExpr) -> f64 {
        let (Some(p), Some(x)) = (self.prop(slot, key), lit_f64(bound)) else {
            return DEFAULT_RANGE;
        };
        let Some(cdf) = p.numeric_cdf(x) else {
            return DEFAULT_RANGE;
        };
        let below = matches!(op, BinaryOp::Lt | BinaryOp::Le);
        let frac = if below { cdf } else { 1.0 - cdf };
        (frac * p.non_null * p.numeric_share).clamp(1e-6, 1.0)
    }

    /// Selectivity of a (possibly compound) predicate over the current slot labels.
    pub(crate) fn sel(&self, e: &PExpr) -> f64 {
        let mut cs = Vec::new();
        conjuncts(e.clone(), &mut cs);
        if cs.len() > 1 {
            return self.sel_and(&cs);
        }
        self.sel_one(&cs[0])
    }

    fn sel_and(&self, cs: &[PExpr]) -> f64 {
        // A two-sided range on one property is one interval, not two independent halves.
        let mut used = vec![false; cs.len()];
        let mut sel = 1.0;
        for i in 0..cs.len() {
            if used[i] {
                continue;
            }
            if let Some((slot, key, lo_side, bound_i)) = self.range_part(&cs[i]) {
                for j in (i + 1)..cs.len() {
                    if used[j] {
                        continue;
                    }
                    if let Some((s2, k2, lo2, bound_j)) = self.range_part(&cs[j])
                        && s2 == slot
                        && k2 == key
                        && lo2 != lo_side
                        && let (Some(a), Some(b), Some(p)) =
                            (lit_f64(bound_i), lit_f64(bound_j), self.prop(slot, key))
                    {
                        let (lo, hi) = if lo_side { (a, b) } else { (b, a) };
                        if let (Some(c_hi), Some(c_lo)) = (p.numeric_cdf(hi), p.numeric_cdf(lo)) {
                            sel *= ((c_hi - c_lo).max(0.0) * p.non_null * p.numeric_share)
                                .clamp(1e-6, 1.0);
                            used[i] = true;
                            used[j] = true;
                            break;
                        }
                    }
                }
            }
            if !used[i] {
                sel *= self.sel_one(&cs[i]);
                used[i] = true;
            }
        }
        sel
    }

    /// `(slot, key, is_lower_bound, bound)` for `slot.key > bound` style predicates.
    fn range_part<'e>(&self, e: &'e PExpr) -> Option<(usize, &'e str, bool, &'e PExpr)> {
        let PExpr::Bin(op, l, r) = e else { return None };
        let (prop, bound, op) = match (prop_of(l), prop_of(r)) {
            (Some(p), _) => (p, &**r, *op),
            (None, Some(p)) => (p, &**l, flip_cmp(*op)?),
            (None, None) => return None,
        };
        match op {
            BinaryOp::Gt | BinaryOp::Ge => Some((prop.0, prop.1, true, bound)),
            BinaryOp::Lt | BinaryOp::Le => Some((prop.0, prop.1, false, bound)),
            _ => None,
        }
    }

    fn sel_one(&self, e: &PExpr) -> f64 {
        match e {
            PExpr::Lit(Val::Bool(true)) => 1.0,
            PExpr::Lit(Val::Bool(false) | Val::Null) => 0.0,
            PExpr::Not(x) => (1.0 - self.sel(x)).clamp(0.0, 1.0),
            PExpr::Bin(BinaryOp::And, ..) => self.sel(e),
            PExpr::Bin(BinaryOp::Or, a, b) => {
                let (x, y) = (self.sel(a), self.sel(b));
                (x + y - x * y).clamp(0.0, 1.0)
            }
            PExpr::IsNull(x, negated) => match prop_of(x) {
                Some((s, k)) => {
                    let nn = self.not_null_sel(s, k);
                    if *negated { nn } else { 1.0 - nn }
                }
                None => DEFAULT_OTHER,
            },
            PExpr::HasLabels(x, ls) => match &**x {
                PExpr::Slot(s) => {
                    let known = self.labels.get(s);
                    let n = self.st.nodes().max(1.0);
                    ls.iter()
                        .filter(|l| !known.is_some_and(|k| k.contains(l)))
                        .map(|l| (self.st.label_nodes(l) / n).clamp(0.0, 1.0))
                        .product()
                }
                _ => DEFAULT_OTHER,
            },
            PExpr::Bin(op, l, r) => {
                let (prop, other, op) = if let Some(p) = prop_of(l) {
                    (Some(p), &**r, *op)
                } else if let Some(p) = prop_of(r) {
                    (Some(p), &**l, flip_cmp(*op).unwrap_or(*op))
                } else {
                    (None, &**r, *op)
                };
                let Some((slot, key)) = prop else {
                    return match op {
                        BinaryOp::Eq => DEFAULT_EQ,
                        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => DEFAULT_RANGE,
                        _ => DEFAULT_OTHER,
                    };
                };
                if self
                    .covered
                    .get(&slot)
                    .is_some_and(|c| c.iter().any(|k| k == key))
                    && matches!(
                        op,
                        BinaryOp::Eq
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge
                            | BinaryOp::In
                            | BinaryOp::StartsWith
                    )
                    && prop_of(l).is_some()
                {
                    return 1.0;
                }
                match op {
                    BinaryOp::Eq => self.eq_sel(slot, key),
                    BinaryOp::Ne => 1.0 - self.eq_sel(slot, key),
                    BinaryOp::In => {
                        let n = match other {
                            PExpr::Lit(Val::List(v)) => v.len() as f64,
                            PExpr::List(v) => v.len() as f64,
                            _ => DEFAULT_LIST,
                        };
                        (n * self.eq_sel(slot, key)).clamp(0.0, 1.0)
                    }
                    BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                        self.range_sel(slot, key, op, other)
                    }
                    BinaryOp::StartsWith => 0.1,
                    BinaryOp::Contains | BinaryOp::EndsWith => 0.1,
                    _ => DEFAULT_OTHER,
                }
            }
            _ => DEFAULT_OTHER,
        }
    }

    /// Nodes matching a label selection.
    pub(crate) fn scan_rows(&self, l: &LabelSel) -> f64 {
        let n = self.st.nodes();
        let mut counts: Vec<f64> = l.0.iter().map(|x| self.st.label_nodes(x)).collect();
        counts.sort_by(f64::total_cmp);
        let Some(first) = counts.first().copied() else {
            return n;
        };
        let n = n.max(1.0);
        counts[1..].iter().fold(first, |acc, c| acc * (c / n))
    }

    /// Average number of relationships followed per source row.
    pub(crate) fn degree(
        &self,
        types: &TypeSel,
        dir: ExpandDir,
        from: &[String],
        to: &[String],
    ) -> f64 {
        let g = self.st.g;
        let names: Vec<String> = if types.0.is_empty() {
            (0..g.rel_type_count() as u32)
                .map(|t| g.rel_type_name(t).to_string())
                .collect()
        } else {
            types.0.clone()
        };
        let lid = |ls: &[String]| -> Option<u32> {
            // Use the rarest known label: the most selective constraint.
            ls.iter()
                .filter_map(|l| g.label_id(l).map(|id| (g.label_count(id), id)))
                .min()
                .map(|(_, id)| id)
        };
        // A label that does not exist matches nothing.
        if from.iter().chain(to).any(|l| g.label_id(l).is_none()) {
            return 0.0;
        }
        let (lf, lt) = (lid(from), lid(to));
        let any = u32::MAX;
        let mut total = 0.0;
        for t in &names {
            let Some(ts) = self.st.type_stats(t) else {
                continue;
            };
            let one = |out: bool| -> f64 {
                let (sl, dl) = if out { (lf, lt) } else { (lt, lf) };
                let pair = ts
                    .pairs
                    .get(&(sl.unwrap_or(any), dl.unwrap_or(any)))
                    .copied()
                    .unwrap_or(0) as f64;
                let denom = match lf {
                    Some(l) => g.label_count(l) as f64,
                    None if out => ts.sources as f64,
                    None => ts.targets as f64,
                };
                if denom <= 0.0 { 0.0 } else { pair / denom }
            };
            total += match dir {
                ExpandDir::Out => one(true),
                ExpandDir::In => one(false),
                ExpandDir::Both => one(true) + one(false),
            };
        }
        total
    }

    pub(crate) fn index_rows(&self, slot: usize, labels: &LabelSel, a: &IndexAccess) -> f64 {
        let base = self.scan_rows(labels);
        let def = self
            .st
            .g
            .index_position(&a.index)
            .map(|i| &self.st.g.indexes()[i].def);
        let Some(def) = def else { return base };
        let keys: Vec<String> = def
            .props
            .iter()
            .map(|&p| self.st.g.prop_key_name(p).to_string())
            .collect();
        let label = self.st.g.label_name(def.label).to_string();
        let mut s = 1.0;
        for k in keys.iter().take(a.eq.len()) {
            s *= self.eq_sel_label(&label, k);
        }
        if a.in_list.is_some() {
            // The list's length is not known at plan time.
            s *= (DEFAULT_LIST * self.eq_sel_label(&label, &keys[0])).min(1.0);
        }
        if let Some(r) = &a.range {
            let _ = slot;
            s *= if r.prefix.is_some() {
                0.1
            } else {
                DEFAULT_RANGE
            };
            if r.lo.is_some() && r.hi.is_some() {
                s *= 0.5;
            }
        }
        if a.eq.is_empty() && a.in_list.is_none() && a.range.is_none() {
            s *= self.not_null_label(&label, &keys[0]);
        }
        (base * s).max(if base > 0.0 { 1e-3 } else { 0.0 })
    }

    fn eq_sel_label(&self, label: &str, key: &str) -> f64 {
        match self.st.prop_stats(label, key) {
            Some(p) if p.nodes > 0 => (p.non_null / p.distinct.max(1.0)).clamp(1e-9, 1.0),
            _ => DEFAULT_EQ,
        }
    }

    fn not_null_label(&self, label: &str, key: &str) -> f64 {
        match self.st.prop_stats(label, key) {
            Some(p) if p.nodes > 0 => p.non_null,
            _ => 0.9,
        }
    }

    /// The rows `p` produces, given the rows of its children (in [`Plan::children`] order).
    /// Children must already have been visited (slot labels are learned bottom-up).
    pub(crate) fn rows(&mut self, p: &Plan, kids: &[f64]) -> f64 {
        let k0 = kids.first().copied().unwrap_or(1.0);
        match p {
            Plan::Unit | Plan::Argument => 1.0,
            Plan::Empty => 0.0,
            Plan::Materialized(b) => b.iter().map(|b| b.active_len() as f64).sum(),
            Plan::NodeScan { slot, labels, .. } => {
                self.note_labels(*slot, labels);
                k0 * self.scan_rows(labels)
            }
            Plan::IdSeek { slot, labels, .. } => {
                self.note_labels(*slot, labels);
                k0 * 1.0f64.min(self.scan_rows(labels).max(0.0))
            }
            Plan::IndexSeek {
                slot,
                labels,
                access,
                ..
            } => {
                self.note_labels(*slot, labels);
                let r = self.index_rows(*slot, labels, access);
                if let Some(i) = self.st.g.index_position(&access.index) {
                    let keys: Vec<String> = self.st.g.indexes()[i]
                        .def
                        .props
                        .iter()
                        .map(|&p| self.st.g.prop_key_name(p).to_string())
                        .collect();
                    self.covered.insert(*slot, keys);
                }
                k0 * r
            }
            Plan::Expand {
                from,
                to,
                to_bound,
                types,
                dir,
                to_labels,
                ..
            } => {
                let from_l = self.labels.get(from).cloned().unwrap_or_default();
                let to_l: Vec<String> = if *to_bound {
                    self.labels.get(to).cloned().unwrap_or_default()
                } else {
                    to_labels.0.clone()
                };
                let deg = self.degree(types, *dir, &from_l, &to_l);
                if *to_bound {
                    let pop = match to_l.first() {
                        Some(l) => self.st.label_nodes(l),
                        None => self.st.nodes(),
                    }
                    .max(1.0);
                    k0 * (deg / pop).min(1.0)
                } else {
                    self.note_labels(*to, to_labels);
                    k0 * deg
                }
            }
            Plan::VarExpand {
                from,
                to,
                to_bound,
                types,
                dir,
                min,
                max,
                to_labels,
                ..
            } => {
                let from_l = self.labels.get(from).cloned().unwrap_or_default();
                let deg = self.degree(types, *dir, &from_l, &[]);
                let hi = max.unwrap_or(6).min(8);
                let mut reach = 0.0;
                let mut layer = 1.0f64;
                for d in 0..=hi {
                    if d >= *min {
                        reach += layer;
                    }
                    layer = (layer * deg).min(1e12);
                }
                if !*to_bound {
                    self.note_labels(*to, to_labels);
                    let share = match to_labels.0.first() {
                        Some(l) => self.st.label_nodes(l) / self.st.nodes().max(1.0),
                        None => 1.0,
                    };
                    k0 * reach * share
                } else {
                    k0 * reach.min(1.0)
                }
            }
            Plan::ShortestPath { .. } | Plan::PathBuild { .. } | Plan::Extend { .. } => k0,
            Plan::Project { .. } | Plan::Sort { .. } => k0,
            Plan::Filter { pred, .. } => k0 * self.sel(pred),
            Plan::Aggregate { keys, .. } => {
                if keys.is_empty() {
                    1.0
                } else {
                    k0.powf(0.75).max(1.0).min(k0)
                }
            }
            Plan::Distinct { .. } => k0 * 0.7,
            Plan::SkipLimit { skip, limit, .. } => {
                let lit = |e: &Option<PExpr>| match e {
                    Some(PExpr::Lit(Val::Int(i))) => Some(*i as f64),
                    _ => None,
                };
                let after_skip = (k0 - lit(skip).unwrap_or(0.0)).max(0.0);
                match lit(limit) {
                    Some(l) => after_skip.min(l),
                    None => after_skip,
                }
            }
            Plan::Unwind { list, .. } => {
                k0 * match list {
                    PExpr::Lit(Val::List(v)) => v.len() as f64,
                    PExpr::List(v) => v.len() as f64,
                    _ => DEFAULT_LIST,
                }
            }
            Plan::Apply { optional, .. } => {
                let right = kids.get(1).copied().unwrap_or(1.0);
                let per = if *optional { right.max(1.0) } else { right };
                k0 * per
            }
            Plan::Cartesian { .. } => k0 * kids.get(1).copied().unwrap_or(1.0),
            Plan::HashJoin { .. } => {
                let (l, r) = (k0, kids.get(1).copied().unwrap_or(1.0));
                l.max(r)
            }
            Plan::Union { .. } => kids.iter().sum(),
            Plan::Merge { .. } => k0,
            Plan::Call { .. }
            | Plan::Create { .. }
            | Plan::Set { .. }
            | Plan::Remove { .. }
            | Plan::Delete { .. } => k0,
        }
    }

    /// Estimated rows of the whole plan (visits bottom-up).
    pub(crate) fn estimate(&mut self, p: &Plan) -> f64 {
        let kids: Vec<f64> = p.children().into_iter().map(|c| self.estimate(c)).collect();
        self.rows(p, &kids)
    }
}
