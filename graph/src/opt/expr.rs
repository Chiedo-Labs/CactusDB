//! Expression utilities for the optimizer: traversal, slot dependencies, determinism, conjunct
//! handling and constant folding.

use std::collections::{BTreeSet, HashMap};

use cactusdb_cypher::BinaryOp;

use crate::exec::ctl::{QueryCtl, QueryOptions};
use crate::exec::eval::{EvalCtx, PExpr, eval};
use crate::exec::val::Val;
use crate::store::Graph;

/// Rebuilds `e` with `f` applied to every direct child expression. Sub-plans are left alone.
pub(crate) fn map_children(e: PExpr, f: &mut dyn FnMut(PExpr) -> PExpr) -> PExpr {
    macro_rules! b {
        ($x:expr) => {
            Box::new(f(*$x))
        };
    }
    match e {
        PExpr::Lit(_) | PExpr::Slot(_) | PExpr::Param(_) | PExpr::AggRef(_) | PExpr::Sub(_) => e,
        PExpr::Prop(x, k) => PExpr::Prop(b!(x), k),
        PExpr::Index(x, i) => PExpr::Index(b!(x), b!(i)),
        PExpr::Slice(x, lo, hi) => PExpr::Slice(b!(x), lo.map(|v| b!(v)), hi.map(|v| b!(v))),
        PExpr::List(xs) => PExpr::List(xs.into_iter().map(&mut *f).collect()),
        PExpr::Map(kv) => PExpr::Map(kv.into_iter().map(|(k, v)| (k, f(v))).collect()),
        PExpr::Not(x) => PExpr::Not(b!(x)),
        PExpr::Neg(x) => PExpr::Neg(b!(x)),
        PExpr::Bin(op, l, r) => PExpr::Bin(op, b!(l), b!(r)),
        PExpr::IsNull(x, n) => PExpr::IsNull(b!(x), n),
        PExpr::HasLabels(x, ls) => PExpr::HasLabels(b!(x), ls),
        PExpr::Func(n, args) => PExpr::Func(n, args.into_iter().map(&mut *f).collect()),
        PExpr::Case {
            operand,
            whens,
            otherwise,
        } => PExpr::Case {
            operand: operand.map(|v| b!(v)),
            whens: whens.into_iter().map(|(w, t)| (f(w), f(t))).collect(),
            otherwise: otherwise.map(|v| b!(v)),
        },
        PExpr::ListComp {
            slot,
            list,
            filter,
            map,
        } => PExpr::ListComp {
            slot,
            list: b!(list),
            filter: filter.map(|v| b!(v)),
            map: map.map(|v| b!(v)),
        },
        PExpr::Quant {
            q,
            slot,
            list,
            pred,
        } => PExpr::Quant {
            q,
            slot,
            list: b!(list),
            pred: pred.map(|v| b!(v)),
        },
        PExpr::Reduce {
            acc,
            init,
            slot,
            list,
            body,
        } => PExpr::Reduce {
            acc,
            init: b!(init),
            slot,
            list: b!(list),
            body: b!(body),
        },
    }
}

/// Calls `f` on every direct child expression.
pub(crate) fn for_each_child(e: &PExpr, f: &mut dyn FnMut(&PExpr)) {
    match e {
        PExpr::Lit(_) | PExpr::Slot(_) | PExpr::Param(_) | PExpr::AggRef(_) | PExpr::Sub(_) => {}
        PExpr::Prop(x, _)
        | PExpr::Not(x)
        | PExpr::Neg(x)
        | PExpr::IsNull(x, _)
        | PExpr::HasLabels(x, _) => f(x),
        PExpr::Index(x, i) => {
            f(x);
            f(i);
        }
        PExpr::Slice(x, lo, hi) => {
            f(x);
            if let Some(l) = lo {
                f(l);
            }
            if let Some(h) = hi {
                f(h);
            }
        }
        PExpr::List(xs) | PExpr::Func(_, xs) => xs.iter().for_each(f),
        PExpr::Map(kv) => kv.iter().for_each(|(_, v)| f(v)),
        PExpr::Bin(_, l, r) => {
            f(l);
            f(r);
        }
        PExpr::Case {
            operand,
            whens,
            otherwise,
        } => {
            if let Some(o) = operand {
                f(o);
            }
            for (w, t) in whens {
                f(w);
                f(t);
            }
            if let Some(o) = otherwise {
                f(o);
            }
        }
        PExpr::ListComp {
            list, filter, map, ..
        } => {
            f(list);
            if let Some(x) = filter {
                f(x);
            }
            if let Some(x) = map {
                f(x);
            }
        }
        PExpr::Quant { list, pred, .. } => {
            f(list);
            if let Some(x) = pred {
                f(x);
            }
        }
        PExpr::Reduce {
            init, list, body, ..
        } => {
            f(init);
            f(list);
            f(body);
        }
    }
}

/// The slots `e` reads from its row. `None` when that cannot be told (it embeds a sub-plan or an
/// aggregate placeholder): such an expression must not be moved.
pub(crate) fn slots_read(e: &PExpr) -> Option<BTreeSet<usize>> {
    fn go(e: &PExpr, out: &mut BTreeSet<usize>) -> bool {
        match e {
            PExpr::Slot(s) => {
                out.insert(*s);
                true
            }
            PExpr::Sub(_) | PExpr::AggRef(_) => false,
            PExpr::ListComp {
                slot,
                list,
                filter,
                map,
            } => {
                let mut inner = BTreeSet::new();
                let mut ok = go(list, out);
                for x in [filter, map].into_iter().flatten() {
                    ok &= go(x, &mut inner);
                }
                inner.remove(slot);
                out.extend(inner);
                ok
            }
            PExpr::Quant {
                slot, list, pred, ..
            } => {
                let mut inner = BTreeSet::new();
                let mut ok = go(list, out);
                if let Some(p) = pred {
                    ok &= go(p, &mut inner);
                }
                inner.remove(slot);
                out.extend(inner);
                ok
            }
            PExpr::Reduce {
                acc,
                init,
                slot,
                list,
                body,
            } => {
                let mut inner = BTreeSet::new();
                let mut ok = go(init, out) & go(list, out);
                ok &= go(body, &mut inner);
                inner.remove(slot);
                inner.remove(acc);
                out.extend(inner);
                ok
            }
            other => {
                let mut ok = true;
                for_each_child(other, &mut |c| ok &= go(c, out));
                ok
            }
        }
    }
    let mut out = BTreeSet::new();
    go(e, &mut out).then_some(out)
}

/// Functions whose value changes from call to call or with the clock.
const NONDETERMINISTIC: &[&str] = &[
    "rand",
    "randomuuid",
    "timestamp",
    "date",
    "datetime",
    "localdatetime",
    "time",
    "localtime",
];

/// `true` if evaluating `e` twice, or in another order, gives the same result and has no
/// effect: no randomness, clock reads, or sub-plans.
pub(crate) fn is_pure(e: &PExpr) -> bool {
    match e {
        PExpr::Sub(_) | PExpr::AggRef(_) => false,
        PExpr::Func(n, args) => {
            !NONDETERMINISTIC.contains(&n.to_ascii_lowercase().as_str()) && args.iter().all(is_pure)
        }
        other => {
            let mut ok = true;
            for_each_child(other, &mut |c| ok &= is_pure(c));
            ok
        }
    }
}

/// Splits `AND`s into conjuncts, in order.
pub(crate) fn conjuncts(e: PExpr, out: &mut Vec<PExpr>) {
    match e {
        PExpr::Bin(BinaryOp::And, a, b) => {
            conjuncts(*a, out);
            conjuncts(*b, out);
        }
        other => out.push(other),
    }
}

/// Joins predicates with `AND`, keeping order.
pub(crate) fn and_all(mut preds: Vec<PExpr>) -> Option<PExpr> {
    let last = preds.pop()?;
    Some(preds.into_iter().rev().fold(last, |acc, p| {
        PExpr::Bin(BinaryOp::And, Box::new(p), Box::new(acc))
    }))
}

fn is_lit_bool(e: &PExpr, b: bool) -> bool {
    matches!(e, PExpr::Lit(Val::Bool(x)) if *x == b)
}

/// Folds constant sub-expressions into literals and drops `AND true` / `OR false`.
/// An expression whose evaluation fails is left as written, so the error still happens at run
/// time, in the row where it would have.
pub(crate) fn fold(e: PExpr, g: &Graph, changed: &mut bool) -> PExpr {
    let e = map_children(e, &mut |c| fold(c, g, changed));
    match &e {
        PExpr::Lit(_) | PExpr::Slot(_) | PExpr::Param(_) | PExpr::AggRef(_) | PExpr::Sub(_) => e,
        PExpr::Bin(BinaryOp::And, a, b) if is_lit_bool(a, true) => {
            *changed = true;
            (**b).clone()
        }
        PExpr::Bin(BinaryOp::And, a, b) if is_lit_bool(b, true) => {
            *changed = true;
            (**a).clone()
        }
        PExpr::Bin(BinaryOp::Or, a, b) if is_lit_bool(a, false) => {
            *changed = true;
            (**b).clone()
        }
        PExpr::Bin(BinaryOp::Or, a, b) if is_lit_bool(b, false) => {
            *changed = true;
            (**a).clone()
        }
        // Binding forms and lists/maps of literals stay as they are; everything else with only
        // literal children is evaluated.
        PExpr::ListComp { .. } | PExpr::Quant { .. } | PExpr::Reduce { .. } => e,
        PExpr::List(_) | PExpr::Map(_) => e,
        _ => {
            let mut all_lit = true;
            for_each_child(&e, &mut |c| all_lit &= matches!(c, PExpr::Lit(_)));
            if !all_lit || !is_pure(&e) {
                return e;
            }
            let params = HashMap::new();
            let ctl = QueryCtl::new(&QueryOptions::default());
            let cx = EvalCtx {
                graph: g,
                params: &params,
                ctl: &ctl,
            };
            match eval(&e, &Vec::<Val>::new(), &cx) {
                Ok(v) => {
                    *changed = true;
                    PExpr::Lit(v)
                }
                Err(_) => e,
            }
        }
    }
}

/// The comparison with its sides swapped (`a < b` is `b > a`).
pub(crate) fn flip_cmp(op: BinaryOp) -> Option<BinaryOp> {
    Some(match op {
        BinaryOp::Eq => BinaryOp::Eq,
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Le => BinaryOp::Ge,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Ge => BinaryOp::Le,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(i: i64) -> PExpr {
        PExpr::Lit(Val::Int(i))
    }

    fn graph() -> Graph {
        Graph::new(16)
    }

    #[test]
    fn folds_arithmetic_and_identities() {
        let g = graph();
        let mut ch = false;
        let e = PExpr::Bin(
            BinaryOp::Add,
            Box::new(int(1)),
            Box::new(PExpr::Bin(
                BinaryOp::Mul,
                Box::new(int(2)),
                Box::new(int(3)),
            )),
        );
        assert!(matches!(fold(e, &g, &mut ch), PExpr::Lit(Val::Int(7))));
        assert!(ch);
        let e = PExpr::Bin(
            BinaryOp::And,
            Box::new(PExpr::Lit(Val::Bool(true))),
            Box::new(PExpr::Slot(3)),
        );
        assert!(matches!(fold(e, &g, &mut ch), PExpr::Slot(3)));
    }

    #[test]
    fn errors_and_nondeterminism_are_not_folded() {
        let g = graph();
        let mut ch = false;
        let div = PExpr::Bin(BinaryOp::Div, Box::new(int(1)), Box::new(int(0)));
        assert!(matches!(
            fold(div, &g, &mut ch),
            PExpr::Bin(BinaryOp::Div, ..)
        ));
        let r = PExpr::Func("rand", vec![]);
        assert!(matches!(fold(r, &g, &mut ch), PExpr::Func("rand", _)));
    }

    #[test]
    fn dependencies_ignore_bound_locals() {
        let e = PExpr::Quant {
            q: cactusdb_cypher::Quantifier::All,
            slot: 9,
            list: Box::new(PExpr::Slot(1)),
            pred: Some(Box::new(PExpr::Bin(
                BinaryOp::Gt,
                Box::new(PExpr::Slot(9)),
                Box::new(PExpr::Slot(2)),
            ))),
        };
        assert_eq!(
            slots_read(&e).unwrap().into_iter().collect::<Vec<_>>(),
            [1, 2]
        );
    }
}
