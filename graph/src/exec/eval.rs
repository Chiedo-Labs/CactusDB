//! Planned expressions and their evaluation: row-wise for the full language, and vectorized over
//! a batch for the hot cases (typed comparisons, property reads, boolean connectives).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use cactusdb_cypher::{BinaryOp, Quantifier};

use super::batch::{Batch, Col, NULL_NODE};
use super::ctl::QueryCtl;
use super::funcs;
use super::plan::Plan;
use super::temporal_fns;
use super::val::{Val, cypher_cmp, cypher_eq};
use crate::error::{Error, Result};
use crate::store::{Graph, PropValue};

/// What an embedded sub-plan produces for one outer row.
#[derive(Debug, Clone)]
pub(crate) enum SubKind {
    /// `true` if the sub-plan yields at least one row (`EXISTS`, pattern predicates).
    Exists,
    /// A list with the value of this expression for every row (pattern comprehensions).
    Collect(Box<PExpr>),
}

/// A sub-plan evaluated once per outer row, starting from an `Argument` that carries the row.
#[derive(Debug, Clone)]
pub(crate) struct SubQuery {
    pub plan: Plan,
    /// Number of outer slots the sub-plan can read.
    pub width: usize,
    pub kind: SubKind,
}

/// A resolved expression: variables are slots, functions are names.
#[derive(Debug, Clone)]
pub(crate) enum PExpr {
    Lit(Val),
    Slot(usize),
    Param(String),
    Prop(Box<PExpr>, String),
    Index(Box<PExpr>, Box<PExpr>),
    Slice(Box<PExpr>, Option<Box<PExpr>>, Option<Box<PExpr>>),
    List(Vec<PExpr>),
    Map(Vec<(String, PExpr)>),
    Not(Box<PExpr>),
    Neg(Box<PExpr>),
    Bin(BinaryOp, Box<PExpr>, Box<PExpr>),
    IsNull(Box<PExpr>, bool),
    HasLabels(Box<PExpr>, Vec<String>),
    Func(&'static str, Vec<PExpr>),
    Case {
        operand: Option<Box<PExpr>>,
        whens: Vec<(PExpr, PExpr)>,
        otherwise: Option<Box<PExpr>>,
    },
    ListComp {
        slot: usize,
        list: Box<PExpr>,
        filter: Option<Box<PExpr>>,
        map: Option<Box<PExpr>>,
    },
    Quant {
        q: Quantifier,
        slot: usize,
        list: Box<PExpr>,
        pred: Option<Box<PExpr>>,
    },
    Reduce {
        acc: usize,
        init: Box<PExpr>,
        slot: usize,
        list: Box<PExpr>,
        body: Box<PExpr>,
    },
    Sub(Box<SubQuery>),
    /// Placeholder for the `j`-th aggregate; rewritten to a slot once the layout is known.
    AggRef(usize),
}

pub(crate) struct EvalCtx<'a> {
    pub graph: &'a Graph,
    pub params: &'a HashMap<String, Val>,
    pub ctl: &'a QueryCtl,
}

/// Read access to the slots of one row.
pub(crate) trait RowSrc {
    fn get(&self, slot: usize) -> Val;
}

pub(crate) struct BatchRow<'a> {
    pub b: &'a Batch,
    pub row: usize,
}

impl RowSrc for BatchRow<'_> {
    fn get(&self, slot: usize) -> Val {
        self.b.get(slot, self.row)
    }
}

impl RowSrc for Vec<Val> {
    fn get(&self, slot: usize) -> Val {
        <[Val]>::get(self, slot).cloned().unwrap_or(Val::Null)
    }
}

struct Overlay<'a> {
    base: &'a dyn RowSrc,
    slot: usize,
    val: Val,
    slot2: usize,
    val2: Val,
}

impl RowSrc for Overlay<'_> {
    fn get(&self, slot: usize) -> Val {
        if slot == self.slot {
            self.val.clone()
        } else if slot == self.slot2 {
            self.val2.clone()
        } else {
            self.base.get(slot)
        }
    }
}

fn type_err(op: &str, a: &Val, b: &Val) -> Error {
    Error::type_error(format!(
        "InvalidArgumentType: cannot apply {op} to {} and {}",
        a.type_name(),
        b.type_name()
    ))
}

fn as_bool(v: &Val) -> Result<Option<bool>> {
    match v {
        Val::Null => Ok(None),
        Val::Bool(b) => Ok(Some(*b)),
        other => Err(Error::type_error(format!(
            "InvalidArgumentType: expected Boolean or Null but was {}",
            other.type_name()
        ))),
    }
}

fn from_opt(b: Option<bool>) -> Val {
    b.map_or(Val::Null, Val::Bool)
}

fn overflow() -> Error {
    Error::classified("ArithmeticError", "IntegerOverflow: integer overflow")
}

/// Fails with `DeletedEntityAccess` if the node was deleted earlier in this statement.
pub(crate) fn live_node(graph: &Graph, id: u64) -> Result<()> {
    if graph.node_exists(id) {
        Ok(())
    } else {
        Err(Error::classified(
            "EntityNotFound",
            "DeletedEntityAccess: the node has been deleted in this transaction",
        ))
    }
}

/// Fails with `DeletedEntityAccess` if the relationship was deleted earlier in this statement.
pub(crate) fn live_rel(graph: &Graph, r: crate::store::RelRef) -> Result<()> {
    if graph.rel_exists(r) {
        Ok(())
    } else {
        Err(Error::classified(
            "EntityNotFound",
            "DeletedEntityAccess: the relationship has been deleted in this transaction",
        ))
    }
}

fn prop_of(graph: &Graph, v: &Val, key: &str) -> Result<Val> {
    Ok(match v {
        Val::Null => Val::Null,
        Val::Node(id) => {
            live_node(graph, *id)?;
            graph
                .prop_key_id(key)
                .and_then(|k| graph.node_prop(*id, k))
                .map_or(Val::Null, Val::from_prop)
        }
        Val::Rel(r) => {
            live_rel(graph, *r)?;
            graph
                .prop_key_id(key)
                .and_then(|k| graph.rel_prop(*r, k))
                .map_or(Val::Null, Val::from_prop)
        }
        Val::Map(m) => m.get(key).cloned().unwrap_or(Val::Null),
        Val::Temporal(_) | Val::Point(_) => temporal_fns::component(v, &key.to_lowercase())?,
        other => {
            return Err(Error::type_error(format!(
                "InvalidArgumentType: expected a Node, Relationship, Map or temporal value but was {} (accessing .{key})",
                other.type_name()
            )));
        }
    })
}

pub(crate) fn eval(e: &PExpr, row: &dyn RowSrc, cx: &EvalCtx<'_>) -> Result<Val> {
    Ok(match e {
        PExpr::Lit(v) => v.clone(),
        PExpr::Slot(i) => row.get(*i),
        PExpr::Param(name) => cx.params.get(name).cloned().ok_or_else(|| {
            Error::argument(format!(
                "MissingParameter: expected parameter ${name} was not provided"
            ))
        })?,
        PExpr::AggRef(_) => unreachable!("aggregate placeholder survived planning"),
        PExpr::Prop(inner, key) => prop_of(cx.graph, &eval(inner, row, cx)?, key)?,
        PExpr::Index(inner, idx) => {
            let (v, i) = (eval(inner, row, cx)?, eval(idx, row, cx)?);
            match (&v, &i) {
                (Val::Null, _) | (_, Val::Null) => Val::Null,
                (Val::List(l), Val::Int(i)) => {
                    let n = l.len() as i64;
                    let k = if *i < 0 { n + i } else { *i };
                    if (0..n).contains(&k) {
                        l[k as usize].clone()
                    } else {
                        Val::Null
                    }
                }
                (Val::List(_), other) => {
                    return Err(Error::type_error(format!(
                        "ListElementAccessByNonInteger: list index must be an integer, was {}",
                        other.type_name()
                    )));
                }
                (Val::Map(_) | Val::Node(_) | Val::Rel(_), Val::Str(k)) => {
                    prop_of(cx.graph, &v, k)?
                }
                (Val::Map(_) | Val::Node(_) | Val::Rel(_), other) => {
                    return Err(Error::type_error(format!(
                        "MapElementAccessByNonString: key must be a string, was {}",
                        other.type_name()
                    )));
                }
                _ => {
                    return Err(Error::type_error(format!(
                        "InvalidArgumentType: cannot index into a {}",
                        v.type_name()
                    )));
                }
            }
        }
        PExpr::Slice(inner, from, to) => {
            let v = eval(inner, row, cx)?;
            let f = from.as_ref().map(|x| eval(x, row, cx)).transpose()?;
            let t = to.as_ref().map(|x| eval(x, row, cx)).transpose()?;
            if v.is_null()
                || f.as_ref().is_some_and(Val::is_null)
                || t.as_ref().is_some_and(Val::is_null)
            {
                return Ok(Val::Null);
            }
            let Val::List(l) = &v else {
                return Err(Error::type_error(format!(
                    "InvalidArgumentType: cannot slice a {}",
                    v.type_name()
                )));
            };
            let n = l.len() as i64;
            let bound = |x: Option<Val>, dflt: i64| -> Result<i64> {
                match x {
                    None => Ok(dflt),
                    Some(Val::Int(i)) => Ok(if i < 0 { (n + i).max(0) } else { i.min(n) }),
                    Some(o) => Err(Error::type_error(format!(
                        "InvalidArgumentType: slice bound must be an integer, was {}",
                        o.type_name()
                    ))),
                }
            };
            let (a, b) = (bound(f, 0)?, bound(t, n)?);
            if a >= b {
                Val::list(Vec::new())
            } else {
                Val::list(l[a as usize..b as usize].to_vec())
            }
        }
        PExpr::List(items) => Val::list(
            items
                .iter()
                .map(|i| eval(i, row, cx))
                .collect::<Result<_>>()?,
        ),
        PExpr::Map(entries) => {
            let mut m = BTreeMap::new();
            for (k, v) in entries {
                m.insert(k.clone(), eval(v, row, cx)?);
            }
            Val::Map(Arc::new(m))
        }
        PExpr::Not(x) => from_opt(as_bool(&eval(x, row, cx)?)?.map(|b| !b)),
        PExpr::Neg(x) => match eval(x, row, cx)? {
            Val::Null => Val::Null,
            Val::Int(i) => Val::Int(i.checked_neg().ok_or_else(overflow)?),
            Val::Float(f) => Val::Float(-f),
            Val::Temporal(t) => match &*t {
                crate::temporal::Temporal::Duration(d) => {
                    Val::temporal(crate::temporal::Temporal::Duration(d.neg()))
                }
                _ => {
                    return Err(Error::type_error(
                        "InvalidArgumentType: cannot negate a temporal value",
                    ));
                }
            },
            other => {
                return Err(Error::type_error(format!(
                    "InvalidArgumentType: cannot negate {}",
                    other.type_name()
                )));
            }
        },
        PExpr::IsNull(x, negated) => {
            let n = eval(x, row, cx)?.is_null();
            Val::Bool(n != *negated)
        }
        PExpr::HasLabels(x, labels) => match eval(x, row, cx)? {
            Val::Null => Val::Null,
            Val::Node(id) => {
                live_node(cx.graph, id)?;
                Val::Bool(labels.iter().all(|l| {
                    cx.graph
                        .label_id(l)
                        .is_some_and(|lid| cx.graph.node_has_label(id, lid))
                }))
            }
            other => {
                return Err(Error::type_error(format!(
                    "InvalidArgumentType: label predicate expects a Node but was {}",
                    other.type_name()
                )));
            }
        },
        PExpr::Bin(op, a, b) => eval_binary(*op, a, b, row, cx)?,
        PExpr::Func(name, args) => {
            if *name == "coalesce" {
                for a in args {
                    let v = eval(a, row, cx)?;
                    if !v.is_null() {
                        return Ok(v);
                    }
                }
                return Ok(Val::Null);
            }
            let vals = args
                .iter()
                .map(|a| eval(a, row, cx))
                .collect::<Result<Vec<_>>>()?;
            funcs::call(name, &vals, cx)?
        }
        PExpr::Case {
            operand,
            whens,
            otherwise,
        } => {
            let base = operand.as_ref().map(|o| eval(o, row, cx)).transpose()?;
            for (w, t) in whens {
                let hit = match &base {
                    Some(b) => cypher_eq(b, &eval(w, row, cx)?) == Some(true),
                    None => as_bool(&eval(w, row, cx)?)? == Some(true),
                };
                if hit {
                    return eval(t, row, cx);
                }
            }
            match otherwise {
                Some(o) => eval(o, row, cx)?,
                None => Val::Null,
            }
        }
        PExpr::ListComp {
            slot,
            list,
            filter,
            map,
        } => {
            let l = match eval(list, row, cx)? {
                Val::Null => return Ok(Val::Null),
                Val::List(l) => l,
                other => {
                    return Err(Error::type_error(format!(
                        "InvalidArgumentType: expected a List but was {}",
                        other.type_name()
                    )));
                }
            };
            let mut out = Vec::new();
            for item in l.iter() {
                cx.ctl.tick()?;
                let ov = Overlay {
                    base: row,
                    slot: *slot,
                    val: item.clone(),
                    slot2: usize::MAX,
                    val2: Val::Null,
                };
                if let Some(f) = filter
                    && as_bool(&eval(f, &ov, cx)?)? != Some(true)
                {
                    continue;
                }
                out.push(match map {
                    Some(m) => eval(m, &ov, cx)?,
                    None => item.clone(),
                });
            }
            Val::list(out)
        }
        PExpr::Quant {
            q,
            slot,
            list,
            pred,
        } => {
            let l = match eval(list, row, cx)? {
                Val::Null => return Ok(Val::Null),
                Val::List(l) => l,
                other => {
                    return Err(Error::type_error(format!(
                        "InvalidArgumentType: expected a List but was {}",
                        other.type_name()
                    )));
                }
            };
            let (mut t, mut f, mut n) = (0usize, 0usize, 0usize);
            for item in l.iter() {
                cx.ctl.tick()?;
                let r = match pred {
                    None => Some(true),
                    Some(p) => {
                        let ov = Overlay {
                            base: row,
                            slot: *slot,
                            val: item.clone(),
                            slot2: usize::MAX,
                            val2: Val::Null,
                        };
                        as_bool(&eval(p, &ov, cx)?)?
                    }
                };
                match r {
                    Some(true) => t += 1,
                    Some(false) => f += 1,
                    None => n += 1,
                }
            }
            from_opt(match q {
                Quantifier::All => {
                    if f > 0 {
                        Some(false)
                    } else if n > 0 {
                        None
                    } else {
                        Some(true)
                    }
                }
                Quantifier::Any => {
                    if t > 0 {
                        Some(true)
                    } else if n > 0 {
                        None
                    } else {
                        Some(false)
                    }
                }
                Quantifier::None => {
                    if t > 0 {
                        Some(false)
                    } else if n > 0 {
                        None
                    } else {
                        Some(true)
                    }
                }
                Quantifier::Single => {
                    if t > 1 {
                        Some(false)
                    } else if n > 0 {
                        None
                    } else {
                        Some(t == 1)
                    }
                }
            })
        }
        PExpr::Reduce {
            acc,
            init,
            slot,
            list,
            body,
        } => {
            let mut a = eval(init, row, cx)?;
            let l = match eval(list, row, cx)? {
                Val::Null => return Ok(Val::Null),
                Val::List(l) => l,
                other => {
                    return Err(Error::type_error(format!(
                        "InvalidArgumentType: expected a List but was {}",
                        other.type_name()
                    )));
                }
            };
            for item in l.iter() {
                cx.ctl.tick()?;
                let ov = Overlay {
                    base: row,
                    slot: *acc,
                    val: a.clone(),
                    slot2: *slot,
                    val2: item.clone(),
                };
                a = eval(body, &ov, cx)?;
            }
            a
        }
        PExpr::Sub(sq) => {
            let batches = super::ops::run_subplan(&sq.plan, sq.width, row, cx)?;
            match &sq.kind {
                SubKind::Exists => Val::Bool(batches.iter().any(|b| b.active_len() > 0)),
                SubKind::Collect(m) => {
                    let mut out = Vec::new();
                    for b in &batches {
                        for r in b.rows() {
                            out.push(eval(m, &BatchRow { b, row: r as usize }, cx)?);
                        }
                    }
                    Val::list(out)
                }
            }
        }
    })
}

/// A predicate is satisfied only by `true` (false and null both reject the row).
pub(crate) fn eval_predicate(e: &PExpr, row: &dyn RowSrc, cx: &EvalCtx<'_>) -> Result<bool> {
    Ok(matches!(as_bool(&eval(e, row, cx)?)?, Some(true)))
}

fn eval_binary(
    op: BinaryOp,
    a: &PExpr,
    b: &PExpr,
    row: &dyn RowSrc,
    cx: &EvalCtx<'_>,
) -> Result<Val> {
    use BinaryOp::*;
    match op {
        And => {
            let l = as_bool(&eval(a, row, cx)?)?;
            if l == Some(false) {
                return Ok(Val::Bool(false));
            }
            let r = as_bool(&eval(b, row, cx)?)?;
            return Ok(match (l, r) {
                (_, Some(false)) => Val::Bool(false),
                (Some(true), Some(true)) => Val::Bool(true),
                _ => Val::Null,
            });
        }
        Or => {
            let l = as_bool(&eval(a, row, cx)?)?;
            if l == Some(true) {
                return Ok(Val::Bool(true));
            }
            let r = as_bool(&eval(b, row, cx)?)?;
            return Ok(match (l, r) {
                (_, Some(true)) => Val::Bool(true),
                (Some(false), Some(false)) => Val::Bool(false),
                _ => Val::Null,
            });
        }
        Xor => {
            let l = as_bool(&eval(a, row, cx)?)?;
            let r = as_bool(&eval(b, row, cx)?)?;
            return Ok(match (l, r) {
                (Some(x), Some(y)) => Val::Bool(x != y),
                _ => Val::Null,
            });
        }
        _ => {}
    }
    let l = eval(a, row, cx)?;
    let r = eval(b, row, cx)?;
    binary_values(op, l, r)
}

/// `<`, `<=`, `>`, `>=`: null for incomparable kinds, but `false` when a number is compared with
/// `NaN` (the same answer the vectorized float path gives).
fn ordered(l: &Val, r: &Val, test: impl Fn(Ordering) -> bool) -> Val {
    match cypher_cmp(l, r) {
        Some(o) => Val::Bool(test(o)),
        None => {
            let num = |v: &Val| matches!(v, Val::Int(_) | Val::Float(_));
            if num(l) && num(r) {
                Val::Bool(false)
            } else {
                Val::Null
            }
        }
    }
}

pub(crate) fn binary_values(op: BinaryOp, l: Val, r: Val) -> Result<Val> {
    use BinaryOp::*;
    Ok(match op {
        Eq => from_opt(cypher_eq(&l, &r)),
        Ne => from_opt(cypher_eq(&l, &r).map(|e| !e)),
        Lt => ordered(&l, &r, |o| o == Ordering::Less),
        Le => ordered(&l, &r, |o| o != Ordering::Greater),
        Gt => ordered(&l, &r, |o| o == Ordering::Greater),
        Ge => ordered(&l, &r, |o| o != Ordering::Less),
        In => match &r {
            Val::Null => Val::Null,
            Val::List(items) => from_opt(funcs::list_contains(items, &l)),
            other => {
                return Err(Error::type_error(format!(
                    "InvalidArgumentType: IN expects a List but was {}",
                    other.type_name()
                )));
            }
        },
        StartsWith | EndsWith | Contains => match (&l, &r) {
            (Val::Str(x), Val::Str(y)) => Val::Bool(match op {
                StartsWith => x.starts_with(&**y),
                EndsWith => x.ends_with(&**y),
                _ => x.contains(&**y),
            }),
            _ => Val::Null,
        },
        Add | Sub | Mul | Div | Mod | Pow => arithmetic(op, l, r)?,
        And | Or | Xor => unreachable!("handled by the caller"),
        _ => return Err(Error::runtime("operator not supported yet")),
    })
}

fn arithmetic(op: BinaryOp, l: Val, r: Val) -> Result<Val> {
    use BinaryOp::*;
    if l.is_null() || r.is_null() {
        return Ok(Val::Null);
    }
    let sym = match op {
        Add => "+",
        Sub => "-",
        Mul => "*",
        Div => "/",
        Mod => "%",
        _ => "^",
    };
    if let Some(res) = temporal_fns::arithmetic(sym, &l, &r) {
        return res;
    }
    Ok(match (op, &l, &r) {
        (Add, Val::List(x), Val::List(y)) => Val::list(x.iter().chain(y.iter()).cloned().collect()),
        (Add, Val::List(x), other) => {
            let mut v: Vec<Val> = x.to_vec();
            v.push(other.clone());
            Val::list(v)
        }
        (Add, other, Val::List(y)) => {
            let mut v = vec![other.clone()];
            v.extend(y.iter().cloned());
            Val::list(v)
        }
        (Add, Val::Str(_), _) | (Add, _, Val::Str(_)) => {
            match (funcs::to_text(&l), funcs::to_text(&r)) {
                (Some(x), Some(y)) => Val::str(&(x + &y)),
                _ => return Err(type_err("+", &l, &r)),
            }
        }
        (Add, Val::Int(x), Val::Int(y)) => Val::Int(x.checked_add(*y).ok_or_else(overflow)?),
        (Sub, Val::Int(x), Val::Int(y)) => Val::Int(x.checked_sub(*y).ok_or_else(overflow)?),
        (Mul, Val::Int(x), Val::Int(y)) => Val::Int(x.checked_mul(*y).ok_or_else(overflow)?),
        (Div | Mod, Val::Int(_), Val::Int(0)) => {
            return Err(Error::classified(
                "ArithmeticError",
                "DivisionByZero: / by zero",
            ));
        }
        (Div, Val::Int(x), Val::Int(y)) => Val::Int(x.checked_div(*y).ok_or_else(overflow)?),
        (Mod, Val::Int(x), Val::Int(y)) => Val::Int(x.checked_rem(*y).ok_or_else(overflow)?),
        (Pow, Val::Int(_) | Val::Float(_), Val::Int(_) | Val::Float(_)) => {
            Val::Float(num(&l).powf(num(&r)))
        }
        (_, Val::Int(_) | Val::Float(_), Val::Int(_) | Val::Float(_)) => {
            let (x, y) = (num(&l), num(&r));
            Val::Float(match op {
                Add => x + y,
                Sub => x - y,
                Mul => x * y,
                Div => x / y,
                Mod => x % y,
                _ => unreachable!(),
            })
        }
        _ => return Err(type_err(sym, &l, &r)),
    })
}

fn num(v: &Val) -> f64 {
    match v {
        Val::Int(i) => *i as f64,
        Val::Float(x) => *x,
        _ => f64::NAN,
    }
}

fn is_identity(b: &Batch, rows: &[u32]) -> bool {
    b.sel.is_none() && rows.len() == b.len && rows.iter().enumerate().all(|(i, &r)| i == r as usize)
}

fn generic_col(e: &PExpr, b: &Batch, rows: &[u32], cx: &EvalCtx<'_>) -> Result<Arc<Col>> {
    let mut out = Vec::with_capacity(rows.len());
    for &r in rows {
        cx.ctl.tick()?;
        out.push(eval(e, &BatchRow { b, row: r as usize }, cx)?);
    }
    Ok(Arc::new(Col::from_vals(out)))
}

/// Evaluates `e` for the given rows of `b`, producing a column with one entry per row.
pub(crate) fn eval_col(e: &PExpr, b: &Batch, rows: &[u32], cx: &EvalCtx<'_>) -> Result<Arc<Col>> {
    match e {
        PExpr::Lit(v) => Ok(Arc::new(Col::Const(v.clone()))),
        PExpr::Slot(i) => {
            let c = b.col(*i);
            if matches!(*c, Col::Const(_)) || is_identity(b, rows) {
                Ok(c)
            } else {
                Ok(Arc::new(c.gather(rows)))
            }
        }
        PExpr::Prop(inner, key) => {
            let c = eval_col(inner, b, rows, cx)?;
            let kid = cx.graph.prop_key_id(key);
            match &*c {
                Col::Const(Val::Null) => Ok(c),
                Col::Node(ids) => {
                    let Some(k) = kid else {
                        return Ok(Arc::new(Col::Const(Val::Null)));
                    };
                    if ids.iter().all(|&i| i != NULL_NODE) {
                        for &i in ids {
                            live_node(cx.graph, i)?;
                        }
                        Ok(Arc::new(Col::from_gathered(
                            cx.graph.node_prop_gather(ids, k),
                        )))
                    } else {
                        generic_col(e, b, rows, cx)
                    }
                }
                Col::Rel(refs) => {
                    let Some(k) = kid else {
                        return Ok(Arc::new(Col::Const(Val::Null)));
                    };
                    if refs.iter().all(|r| r.ty != u32::MAX) {
                        for &r in refs {
                            live_rel(cx.graph, r)?;
                        }
                        Ok(Arc::new(Col::from_gathered(
                            cx.graph.rel_prop_gather(refs, k),
                        )))
                    } else {
                        generic_col(e, b, rows, cx)
                    }
                }
                _ => generic_col(e, b, rows, cx),
            }
        }
        PExpr::Bin(op, x, y) if op.is_comparison() => {
            let (l, r) = (eval_col(x, b, rows, cx)?, eval_col(y, b, rows, cx)?);
            match cmp_typed(*op, &l, &r, rows.len()) {
                Some(c) => Ok(Arc::new(c)),
                None => generic_col(e, b, rows, cx),
            }
        }
        PExpr::IsNull(x, negated) => {
            let c = eval_col(x, b, rows, cx)?;
            let n = rows.len();
            let bools: Vec<bool> = (0..n).map(|i| c.get(i).is_null() != *negated).collect();
            Ok(Arc::new(Col::Bool(bools, vec![true; n])))
        }
        _ => generic_col(e, b, rows, cx),
    }
}

/// Typed comparison of two columns of equal length (or constants). `None` if the layout has no
/// fast path.
fn cmp_typed(op: BinaryOp, l: &Col, r: &Col, n: usize) -> Option<Col> {
    use BinaryOp::*;
    fn finish<T: PartialOrd + ?Sized>(op: BinaryOp, a: &T, b: &T) -> bool {
        match op {
            Eq => a == b,
            Ne => a != b,
            Lt => a < b,
            Le => a <= b,
            Gt => a > b,
            _ => a >= b,
        }
    }
    macro_rules! run {
        ($lv:expr, $lok:expr, $rv:expr, $rok:expr) => {{
            let mut out = Vec::with_capacity(n);
            let mut ok = Vec::with_capacity(n);
            for i in 0..n {
                let valid = $lok(i) && $rok(i);
                ok.push(valid);
                out.push(valid && finish(op, &$lv(i), &$rv(i)));
            }
            Some(Col::Bool(out, ok))
        }};
    }
    match (l, r) {
        (Col::Int(a, aok), Col::Int(b, bok)) => run!(
            |i: usize| a[i],
            |i: usize| aok[i],
            |i: usize| b[i],
            |i: usize| bok[i]
        ),
        (Col::Int(a, aok), Col::Const(Val::Int(k))) => run!(
            |i: usize| a[i],
            |i: usize| aok[i],
            |_i: usize| *k,
            |_i: usize| true
        ),
        (Col::Const(Val::Int(k)), Col::Int(b, bok)) => run!(
            |_i: usize| *k,
            |_i: usize| true,
            |i: usize| b[i],
            |i: usize| bok[i]
        ),
        (Col::Float(a, aok), Col::Float(b, bok)) if !matches!(op, Eq | Ne) => {
            run!(
                |i: usize| a[i],
                |i: usize| aok[i],
                |i: usize| b[i],
                |i: usize| bok[i]
            )
        }
        (Col::Float(a, aok), Col::Const(Val::Float(k))) if !matches!(op, Eq | Ne) => {
            run!(
                |i: usize| a[i],
                |i: usize| aok[i],
                |_i: usize| *k,
                |_i: usize| true
            )
        }
        (Col::Str(a, aok), Col::Const(Val::Str(k))) => {
            run!(
                |i: usize| a[i].as_ref().to_owned(),
                |i: usize| aok[i],
                |_i: usize| k.as_ref().to_owned(),
                |_i: usize| true
            )
        }
        (Col::Str(a, aok), Col::Str(b, bok)) => run!(
            |i: usize| a[i].as_ref().to_owned(),
            |i: usize| aok[i],
            |i: usize| b[i].as_ref().to_owned(),
            |i: usize| bok[i]
        ),
        _ => None,
    }
}

/// The subset of `rows` for which `e` is `true`.
pub(crate) fn eval_pred(e: &PExpr, b: &Batch, rows: &[u32], cx: &EvalCtx<'_>) -> Result<Vec<u32>> {
    match e {
        PExpr::Bin(BinaryOp::And, x, y) => {
            let first = eval_pred(x, b, rows, cx)?;
            if first.is_empty() {
                Ok(first)
            } else {
                eval_pred(y, b, &first, cx)
            }
        }
        PExpr::Bin(BinaryOp::Or, x, y) => {
            let first = eval_pred(x, b, rows, cx)?;
            let rest: Vec<u32> = rows
                .iter()
                .copied()
                .filter(|r| first.binary_search(r).is_err())
                .collect();
            let second = if rest.is_empty() {
                Vec::new()
            } else {
                eval_pred(y, b, &rest, cx)?
            };
            let mut out = first;
            out.extend(second);
            out.sort_unstable();
            Ok(out)
        }
        PExpr::HasLabels(inner, labels) if matches!(**inner, PExpr::Slot(_)) => {
            let c = eval_col(inner, b, rows, cx)?;
            let ids: Vec<Option<u32>> = labels.iter().map(|l| cx.graph.label_id(l)).collect();
            if let Col::Node(nodes) = &*c {
                if ids.iter().any(Option::is_none) {
                    return Ok(Vec::new());
                }
                return Ok(rows
                    .iter()
                    .zip(nodes)
                    .filter(|(_, n)| {
                        **n != NULL_NODE
                            && ids.iter().all(|l| cx.graph.node_has_label(**n, l.unwrap()))
                    })
                    .map(|(r, _)| *r)
                    .collect());
            }
            filter_generic(e, b, rows, cx)
        }
        _ => {
            let c = eval_col(e, b, rows, cx)?;
            match &*c {
                Col::Bool(v, ok) => Ok(rows
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| ok[*i] && v[*i])
                    .map(|(_, r)| *r)
                    .collect()),
                Col::Const(Val::Bool(true)) => Ok(rows.to_vec()),
                Col::Const(Val::Null | Val::Bool(false)) => Ok(Vec::new()),
                other => {
                    let mut out = Vec::new();
                    for (i, r) in rows.iter().enumerate() {
                        if as_bool(&other.get(i))? == Some(true) {
                            out.push(*r);
                        }
                    }
                    Ok(out)
                }
            }
        }
    }
}

fn filter_generic(e: &PExpr, b: &Batch, rows: &[u32], cx: &EvalCtx<'_>) -> Result<Vec<u32>> {
    let mut out = Vec::new();
    for &r in rows {
        if eval_predicate(e, &BatchRow { b, row: r as usize }, cx)? {
            out.push(r);
        }
    }
    Ok(out)
}

/// Stable text for a stored value used in tests.
#[allow(dead_code)]
pub(crate) fn prop_to_val(p: PropValue) -> Val {
    Val::from_prop(p)
}
