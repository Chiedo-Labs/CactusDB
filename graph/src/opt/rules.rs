//! The rewrite rules. Each is a function from plan to plan.
//!
//! The executable [`Plan`] is also the optimizer's IR: operators are already algebraic (scans,
//! expansions, filters, joins) and slots are unique within a query, so a rule can move or replace
//! operators as long as it respects which slots each one reads and produces.

use std::collections::BTreeSet;

use cactusdb_cypher::BinaryOp;

use super::OptCx;
use super::card::{Est, outputs};
use super::expr::{and_all, conjuncts, flip_cmp, fold, is_pure, slots_read};
use crate::exec::eval::PExpr;
use crate::exec::plan::{IndexAccess, LabelSel, Plan, RangeSpec};
use crate::exec::val::Val;
use crate::store::index::IndexKind;

type Slots = BTreeSet<usize>;

/// Recurses into every child with the right `Argument` context, then lets `f` rewrite the node.
pub(crate) fn bottom_up(p: Plan, arg: &Slots, f: &mut dyn FnMut(Plan, &Slots) -> Plan) -> Plan {
    let p = match p {
        Plan::Apply {
            left,
            right,
            optional,
            origin,
        } => {
            let l = bottom_up(*left, arg, f);
            let la = outputs(&l, arg);
            let r = bottom_up(*right, &la, f);
            Plan::Apply {
                left: Box::new(l),
                right: Box::new(r),
                optional,
                origin,
            }
        }
        Plan::Merge {
            input,
            matcher,
            create,
            on_create,
            on_match,
        } => {
            let i = bottom_up(*input, arg, f);
            let ia = outputs(&i, arg);
            let m = bottom_up(*matcher, &ia, f);
            Plan::Merge {
                input: Box::new(i),
                matcher: Box::new(m),
                create,
                on_create,
                on_match,
            }
        }
        other => other.map_children(&mut |c| bottom_up(c, arg, f)),
    };
    f(p, arg)
}

fn fold_opt(e: Option<PExpr>, cx: &OptCx<'_>, ch: &mut bool) -> Option<PExpr> {
    e.map(|e| fold(e, cx.g, ch))
}

pub(crate) fn fold_constants(plan: Plan, cx: &OptCx<'_>, arg: &Slots) -> (Plan, bool) {
    let mut changed = false;
    let ch = &mut changed;
    let out = bottom_up(plan, arg, &mut |p, _| match p {
        Plan::Filter { input, pred } => {
            let pred = fold(pred, cx.g, ch);
            match &pred {
                PExpr::Lit(Val::Bool(true)) => {
                    *ch = true;
                    *input
                }
                PExpr::Lit(Val::Bool(false) | Val::Null) if !input.has_writes() => {
                    *ch = true;
                    Plan::Empty
                }
                _ => Plan::Filter { input, pred },
            }
        }
        Plan::IdSeek {
            input,
            slot,
            id,
            labels,
        } => Plan::IdSeek {
            input,
            slot,
            id: fold(id, cx.g, ch),
            labels,
        },
        Plan::Extend { input, exprs } => Plan::Extend {
            input,
            exprs: exprs
                .into_iter()
                .map(|(s, e)| (s, fold(e, cx.g, ch)))
                .collect(),
        },
        Plan::Project { input, exprs } => Plan::Project {
            input,
            exprs: exprs.into_iter().map(|e| fold(e, cx.g, ch)).collect(),
        },
        Plan::Unwind { input, list, slot } => Plan::Unwind {
            input,
            list: fold(list, cx.g, ch),
            slot,
        },
        Plan::SkipLimit { input, skip, limit } => Plan::SkipLimit {
            input,
            skip: fold_opt(skip, cx, ch),
            limit: fold_opt(limit, cx, ch),
        },
        other => other,
    });
    (out, changed)
}

fn wrap(p: Plan, c: PExpr) -> Plan {
    Plan::Filter {
        input: Box::new(p),
        pred: c,
    }
}

/// Slots `p` itself adds to its input's rows, if `p` passes every input row's other slots
/// through unchanged (so a predicate not reading them can be applied below it).
fn passthrough_own(p: &Plan) -> Option<Vec<usize>> {
    Some(match p {
        Plan::NodeScan { slot, .. }
        | Plan::IdSeek { slot, .. }
        | Plan::IndexSeek { slot, .. }
        | Plan::Unwind { slot, .. }
        | Plan::PathBuild { slot, .. } => vec![*slot],
        Plan::Expand {
            rel, to, to_bound, ..
        } => {
            if *to_bound {
                vec![*rel]
            } else {
                vec![*rel, *to]
            }
        }
        Plan::VarExpand {
            rels, to, to_bound, ..
        } => {
            if *to_bound {
                vec![*rels]
            } else {
                vec![*rels, *to]
            }
        }
        Plan::ShortestPath { path, .. } => vec![*path],
        Plan::Extend { exprs, .. } => exprs.iter().map(|(s, _)| *s).collect(),
        Plan::Filter { .. } => vec![],
        _ => return None,
    })
}

pub(crate) fn set_input(p: Plan, new_input: Plan) -> Plan {
    let mut new_input = Some(new_input);
    p.map_children(&mut |_| new_input.take().expect("one input"))
}

/// Applies `c` as low in `p` as its dependencies allow.
fn place(p: Plan, c: PExpr, deps: &Slots, arg: &Slots) -> Plan {
    if let Some(own) = passthrough_own(&p)
        && own.iter().all(|s| !deps.contains(s))
        && let Some(input) = p.input()
    {
        // `deps` are all produced below this operator.
        let _ = input;
        let mut c = Some(c);
        return p.map_children(&mut |inp| place(inp, c.take().expect("one input"), deps, arg));
    }
    match p {
        Plan::Apply {
            left,
            right,
            optional,
            origin,
        } => {
            let lo = outputs(&left, arg);
            if deps.iter().all(|s| lo.contains(s)) {
                Plan::Apply {
                    left: Box::new(place(*left, c, deps, arg)),
                    right,
                    optional,
                    origin,
                }
            } else {
                wrap(
                    Plan::Apply {
                        left,
                        right,
                        optional,
                        origin,
                    },
                    c,
                )
            }
        }
        Plan::Cartesian { left, right, split } => {
            let (lo, ro) = (outputs(&left, arg), outputs(&right, arg));
            if deps.iter().all(|s| lo.contains(s)) {
                Plan::Cartesian {
                    left: Box::new(place(*left, c, deps, arg)),
                    right,
                    split,
                }
            } else if !deps.is_empty() && deps.iter().all(|s| ro.contains(s)) {
                Plan::Cartesian {
                    left,
                    right: Box::new(place(*right, c, deps, arg)),
                    split,
                }
            } else {
                wrap(Plan::Cartesian { left, right, split }, c)
            }
        }
        Plan::HashJoin {
            left,
            right,
            split,
            lkeys,
            rkeys,
        } => {
            let (lo, ro) = (outputs(&left, arg), outputs(&right, arg));
            if deps.iter().all(|s| lo.contains(s)) {
                Plan::HashJoin {
                    left: Box::new(place(*left, c, deps, arg)),
                    right,
                    split,
                    lkeys,
                    rkeys,
                }
            } else if !deps.is_empty() && deps.iter().all(|s| ro.contains(s)) {
                Plan::HashJoin {
                    left,
                    right: Box::new(place(*right, c, deps, arg)),
                    split,
                    lkeys,
                    rkeys,
                }
            } else {
                wrap(
                    Plan::HashJoin {
                        left,
                        right,
                        split,
                        lkeys,
                        rkeys,
                    },
                    c,
                )
            }
        }
        other => wrap(other, c),
    }
}

/// Splits every `Filter` into conjuncts and applies each as low as it can go.
pub(crate) fn push_filters(plan: Plan, arg: &Slots) -> Plan {
    bottom_up(plan, arg, &mut |p, arg| match p {
        Plan::Filter { input, pred } => {
            let mut cs = Vec::new();
            conjuncts(pred, &mut cs);
            let mut plan = *input;
            for c in cs {
                plan = match slots_read(&c) {
                    Some(deps) if is_pure(&c) => place(plan, c, &deps, arg),
                    _ => wrap(plan, c),
                };
            }
            plan
        }
        other => other,
    })
}

/// `Filter(Filter(x, a), b)` becomes `Filter(x, a AND b)`.
pub(crate) fn merge_filters(plan: Plan, arg: &Slots) -> Plan {
    bottom_up(plan, arg, &mut |p, _| match p {
        Plan::Filter { input, pred } => match *input {
            Plan::Filter {
                input: inner,
                pred: first,
            } => Plan::Filter {
                input: inner,
                pred: and_all(vec![first, pred]).expect("two predicates"),
            },
            other => Plan::Filter {
                input: Box::new(other),
                pred,
            },
        },
        other => other,
    })
}

#[derive(Debug, Clone)]
enum Sarg {
    Eq(PExpr),
    In(PExpr),
    Range(BinaryOp, PExpr),
    Prefix(PExpr),
    NotNull,
}

fn prop_key_of(e: &PExpr, slot: usize) -> Option<&str> {
    match e {
        PExpr::Prop(b, k) if matches!(&**b, PExpr::Slot(s) if *s == slot) => Some(k),
        _ => None,
    }
}

/// Reads `c` as a lookup on a property of `slot`, if it is one and the other side can be
/// evaluated from the rows entering the scan (`avail`).
fn sarg(c: &PExpr, slot: usize, avail: &Slots) -> Option<(String, Sarg)> {
    let ok = |e: &PExpr| is_pure(e) && slots_read(e).is_some_and(|s| s.is_subset(avail));
    match c {
        PExpr::IsNull(x, true) => prop_key_of(x, slot).map(|k| (k.to_string(), Sarg::NotNull)),
        PExpr::Bin(op, l, r) => {
            if let Some(k) = prop_key_of(l, slot)
                && ok(r)
            {
                let s = match op {
                    BinaryOp::Eq => Sarg::Eq((**r).clone()),
                    BinaryOp::In => Sarg::In((**r).clone()),
                    BinaryOp::StartsWith => Sarg::Prefix((**r).clone()),
                    BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                        Sarg::Range(*op, (**r).clone())
                    }
                    _ => return None,
                };
                return Some((k.to_string(), s));
            }
            if let Some(k) = prop_key_of(r, slot)
                && ok(l)
            {
                let s = match op {
                    BinaryOp::Eq => Sarg::Eq((**l).clone()),
                    BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                        Sarg::Range(flip_cmp(*op)?, (**l).clone())
                    }
                    _ => return None,
                };
                return Some((k.to_string(), s));
            }
            None
        }
        _ => None,
    }
}

/// Builds the access for one index from the sargable predicates, if the index can serve them.
fn access_for<'a>(
    cx: &OptCx<'_>,
    index: &str,
    kind: IndexKind,
    keys: &'a [String],
    sargs: &'a [(String, Sarg)],
) -> Option<IndexAccess> {
    let _ = cx;
    fn of_<'a>(sargs: &'a [(String, Sarg)], k: &'a str) -> impl Iterator<Item = &'a Sarg> + 'a {
        sargs.iter().filter(move |(n, _)| n == k).map(|(_, s)| s)
    }
    let of = |k: &'a str| of_(sargs, k);
    // Every column needs a predicate that implies a value, or entries missing it would be lost.
    if !keys.iter().all(|k| of(k).next().is_some()) {
        return None;
    }
    let mut eq = Vec::new();
    for k in keys {
        match of(k).find_map(|s| match s {
            Sarg::Eq(e) => Some(e.clone()),
            _ => None,
        }) {
            Some(e) => eq.push(e),
            None => break,
        }
    }
    if eq.len() == keys.len() {
        return Some(IndexAccess {
            index: index.to_string(),
            eq,
            in_list: None,
            range: None,
        });
    }
    if kind == IndexKind::Hash && keys.len() != 1 {
        return None;
    }
    let col = &keys[eq.len()];
    if keys.len() == 1
        && let Some(Sarg::In(e)) = of(col).find(|s| matches!(s, Sarg::In(_)))
    {
        return Some(IndexAccess {
            index: index.to_string(),
            eq: vec![],
            in_list: Some(e.clone()),
            range: None,
        });
    }
    if kind == IndexKind::Hash {
        return None;
    }
    let mut range = RangeSpec::default();
    for s in of(col) {
        match s {
            Sarg::Prefix(e)
                if range.prefix.is_none() && range.lo.is_none() && range.hi.is_none() =>
            {
                range.prefix = Some(e.clone());
            }
            Sarg::Range(op, e) if range.prefix.is_none() => match op {
                BinaryOp::Gt if range.lo.is_none() => range.lo = Some((e.clone(), false)),
                BinaryOp::Ge if range.lo.is_none() => range.lo = Some((e.clone(), true)),
                BinaryOp::Lt if range.hi.is_none() => range.hi = Some((e.clone(), false)),
                BinaryOp::Le if range.hi.is_none() => range.hi = Some((e.clone(), true)),
                _ => {}
            },
            _ => {}
        }
    }
    let has_range = range.prefix.is_some() || range.lo.is_some() || range.hi.is_some();
    Some(IndexAccess {
        index: index.to_string(),
        eq,
        in_list: None,
        range: has_range.then_some(range),
    })
}

/// The cheapest index access for a scan of `slot` with `labels` given the predicates `cs` that
/// hold at that point, as `(cost, access)`. `avail` are the slots the scan's input provides.
pub(crate) fn best_index_access(
    cx: &OptCx<'_>,
    slot: usize,
    labels: &LabelSel,
    cs: &[PExpr],
    avail: &Slots,
) -> Option<(f64, IndexAccess)> {
    let g = cx.g;
    if cs.is_empty() || labels.0.is_empty() || g.indexes().is_empty() {
        return None;
    }
    let sargs: Vec<(String, Sarg)> = cs.iter().filter_map(|c| sarg(c, slot, avail)).collect();
    if sargs.is_empty() {
        return None;
    }
    let mut best: Option<(f64, IndexAccess)> = None;
    for e in g.indexes() {
        if !labels.0.iter().any(|l| g.label_id(l) == Some(e.def.label)) {
            continue;
        }
        let keys: Vec<String> = e
            .def
            .props
            .iter()
            .map(|&k| g.prop_key_name(k).to_string())
            .collect();
        let Some(access) = access_for(cx, &e.def.name, e.def.kind, &keys, &sargs) else {
            continue;
        };
        let probe = Plan::IndexSeek {
            input: Box::new(Plan::Unit),
            slot,
            labels: labels.clone(),
            access: access.clone(),
        };
        let rows = Est::new(cx.st).estimate(&probe);
        let cost = 1.0 + rows;
        if best.as_ref().is_none_or(|(c, _)| cost < *c) {
            best = Some((cost, access));
        }
    }
    best
}

/// Replaces a label scan under a filter by an index seek when an index serves the filter's
/// predicates and is estimated to touch fewer nodes than the scan.
pub(crate) fn pick_indexes(plan: Plan, cx: &OptCx<'_>, arg: &Slots, changed: &mut bool) -> Plan {
    bottom_up(plan, arg, &mut |p, arg| {
        let Plan::Filter { input, pred } = p else {
            return p;
        };
        let Plan::NodeScan {
            input: scan_in,
            slot,
            labels,
        } = *input
        else {
            return Plan::Filter { input, pred };
        };
        let avail = outputs(&scan_in, arg);
        let mut cs = Vec::new();
        conjuncts(pred.clone(), &mut cs);
        let scan_cost = Est::new(cx.st).scan_rows(&labels).max(1.0);
        match best_index_access(cx, slot, &labels, &cs, &avail) {
            Some((cost, access)) if cost <= scan_cost => {
                *changed = true;
                cx.note(format!(
                    "index seek on `{}` replaces a label scan (est. {:.0} vs {:.0} rows)",
                    access.index,
                    cost - 1.0,
                    scan_cost
                ));
                Plan::Filter {
                    input: Box::new(Plan::IndexSeek {
                        input: scan_in,
                        slot,
                        labels,
                        access,
                    }),
                    pred,
                }
            }
            _ => Plan::Filter {
                input: Box::new(Plan::NodeScan {
                    input: scan_in,
                    slot,
                    labels,
                }),
                pred,
            },
        }
    })
}

/// The slots `p` itself reads from its input rows; `None` when unknown (nothing below it may be
/// pruned on its account).
fn reads(p: &Plan) -> Option<Slots> {
    let mut out = Slots::new();
    let mut add = |e: &PExpr| -> bool {
        match slots_read(e) {
            Some(s) => {
                out.extend(s);
                true
            }
            None => false,
        }
    };
    let ok = match p {
        Plan::Filter { pred, .. } => add(pred),
        Plan::NodeScan { .. } => true,
        Plan::IdSeek { id, .. } => add(id),
        Plan::IndexSeek { access, .. } => {
            let mut ok = access.eq.iter().all(&mut add);
            if let Some(l) = &access.in_list {
                ok &= add(l);
            }
            if let Some(r) = &access.range {
                for (e, _) in r.lo.iter().chain(r.hi.iter()) {
                    ok &= add(e);
                }
                if let Some(e) = &r.prefix {
                    ok &= add(e);
                }
            }
            ok
        }
        Plan::Expand {
            from,
            to,
            to_bound,
            uniq,
            ..
        }
        | Plan::VarExpand {
            from,
            to,
            to_bound,
            uniq,
            ..
        } => {
            out.insert(*from);
            if *to_bound {
                out.insert(*to);
            }
            out.extend(uniq.iter().copied());
            true
        }
        Plan::PathBuild { start, rels, .. } => {
            out.insert(*start);
            out.extend(rels.iter().map(|r| r.slot));
            true
        }
        Plan::Extend { exprs, .. } => exprs.iter().all(|(_, e)| add(e)),
        Plan::Sort { keys, top, .. } => {
            let mut ok = keys.iter().all(|(e, _)| add(e));
            if let Some((a, b)) = top {
                if let Some(a) = a {
                    ok &= add(a);
                }
                ok &= add(b);
            }
            ok
        }
        Plan::SkipLimit { skip, limit, .. } => skip.iter().chain(limit.iter()).all(&mut add),
        Plan::Distinct { width, .. } => {
            out.extend(0..*width);
            true
        }
        Plan::Unwind { list, .. } => add(list),
        Plan::Aggregate { keys, aggs, .. } => {
            let mut ok = keys.iter().all(&mut add);
            for a in aggs {
                if let Some(e) = &a.arg {
                    ok &= add(e);
                }
                if let Some(e) = &a.extra {
                    ok &= add(e);
                }
            }
            ok
        }
        _ => false,
    };
    ok.then_some(out)
}

/// Drops computations nothing above reads: `Extend` entries and `Project` columns (replaced by
/// null, because later operators address columns by position).
pub(crate) fn prune_projections(plan: Plan, changed: &mut bool) -> Plan {
    fn go(p: Plan, needed: Option<&Slots>, changed: &mut bool) -> Plan {
        match p {
            Plan::Project { input, exprs } => {
                let exprs: Vec<PExpr> = exprs
                    .into_iter()
                    .enumerate()
                    .map(|(i, e)| match needed {
                        Some(n)
                            if !n.contains(&i)
                                && is_pure(&e)
                                && !matches!(e, PExpr::Slot(_) | PExpr::Lit(_)) =>
                        {
                            *changed = true;
                            PExpr::Lit(Val::Null)
                        }
                        _ => e,
                    })
                    .collect();
                let mut below = Slots::new();
                let mut known = true;
                for e in &exprs {
                    match slots_read(e) {
                        Some(s) => below.extend(s),
                        None => known = false,
                    }
                }
                let below = known.then_some(below);
                Plan::Project {
                    input: Box::new(go(*input, below.as_ref(), changed)),
                    exprs,
                }
            }
            Plan::Extend { input, exprs } => {
                let kept: Vec<(usize, PExpr)> = exprs
                    .into_iter()
                    .filter(|(s, e)| match needed {
                        Some(n) if !n.contains(s) && is_pure(e) => {
                            *changed = true;
                            false
                        }
                        _ => true,
                    })
                    .collect();
                let below = needed.and_then(|n| {
                    let mut b = n.clone();
                    for (s, e) in &kept {
                        b.remove(s);
                        b.extend(slots_read(e)?);
                    }
                    Some(b)
                });
                let input = Box::new(go(*input, below.as_ref(), changed));
                if kept.is_empty() {
                    *input
                } else {
                    Plan::Extend { input, exprs: kept }
                }
            }
            other => {
                // What an operator needs from below: what is needed above, plus what it reads.
                let below = match (needed, reads(&other)) {
                    (Some(n), Some(r)) => Some(n.union(&r).copied().collect::<Slots>()),
                    _ => None,
                };
                let barrier = matches!(
                    other,
                    Plan::Aggregate { .. }
                        | Plan::Apply { .. }
                        | Plan::Cartesian { .. }
                        | Plan::HashJoin { .. }
                        | Plan::Union { .. }
                        | Plan::Merge { .. }
                );
                // Operators that start a fresh layout only need their own reads from below.
                let below = if matches!(other, Plan::Aggregate { .. }) {
                    reads(&other)
                } else if barrier {
                    None
                } else {
                    below
                };
                other.map_children(&mut |c| go(c, below.as_ref(), changed))
            }
        }
    }
    go(plan, None, changed)
}
