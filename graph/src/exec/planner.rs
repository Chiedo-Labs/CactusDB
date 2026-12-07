//! AST to [`Plan`]. Patterns are planned left to right as scan-then-expand chains, a
//! chain is reversed when only its last node is already bound, `WHERE id(n) = c` becomes an id
//! seek, and a `WHERE a.x = b.y` between disconnected pattern parts becomes a hash join.

use std::collections::HashSet;
use std::fmt;

use cactusdb_cypher::{
    BinaryOp, Clause, CreateClause, Direction, ExistsBody, Expr, ExprKind, Literal, MatchClause,
    MergeClause, NodePattern, PatternPart, Query, RelPattern, RemoveItem, ReturnItem, SetItem,
    Span, UnaryOp,
};

use super::eval::{PExpr, SubKind, SubQuery};
use super::funcs;
use super::plan::{
    AggFn, AggSpec, CreateItem, ExpandDir, LabelSel, PathRel, Plan, Planned, RemoveOp, SetOp,
    TypeSel,
};
use super::val::Val;
use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VarKind {
    Node,
    Rel,
    RelList,
    Path,
    Value,
}

#[derive(Debug, Clone)]
struct Var {
    name: String,
    slot: usize,
    kind: VarKind,
}

enum Mode<'a> {
    Plain,
    Agg(&'a mut Vec<AggSpec>),
}

pub(crate) fn plan_query(query: &Query, src: &str, columns: &[String]) -> Result<Planned> {
    let mut p = Planner {
        src,
        scope: Vec::new(),
        nslots: 0,
        columns,
        names: std::collections::HashMap::new(),
    };
    let (first, cols) = p.plan_clauses(&query.clauses)?;
    let slot_names = std::mem::take(&mut p.names);
    if query.unions.is_empty() {
        return Ok(Planned {
            writes: first.has_writes(),
            plan: first,
            columns: cols,
            slot_names,
        });
    }
    let mut inputs = vec![first];
    let mut distinct = false;
    for u in &query.unions {
        distinct |= !u.all;
        let mut q = Planner {
            src,
            scope: Vec::new(),
            nslots: 0,
            columns,
            names: std::collections::HashMap::new(),
        };
        inputs.push(q.plan_clauses(&u.clauses)?.0);
    }
    let width = cols.len();
    let mut plan = Plan::Union { inputs };
    if distinct {
        plan = Plan::Distinct {
            input: Box::new(plan),
            width,
        };
    }
    Ok(Planned {
        writes: plan.has_writes(),
        plan,
        columns: cols,
        slot_names,
    })
}

struct Planner<'a> {
    src: &'a str,
    scope: Vec<Var>,
    nslots: usize,
    columns: &'a [String],
    /// Variable names by slot, for `EXPLAIN` output (a later variable may reuse a slot).
    names: std::collections::HashMap<usize, String>,
}

fn unsupported_syntax(what: &str, span: Span, src: &str) -> Error {
    let error =
        cactusdb_cypher::ParseError::unsupported(format!("{what} is not supported yet"), span);
    let rendered = error.render(src);
    Error::UnsupportedSyntax {
        error: Box::new(error),
        rendered,
    }
}

const AGG_NAMES: [&str; 10] = [
    "count",
    "sum",
    "min",
    "max",
    "avg",
    "collect",
    "stdev",
    "stdevp",
    "percentilecont",
    "percentiledisc",
];

fn contains_agg(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::CountStar => true,
        ExprKind::Call { name, .. } if AGG_NAMES.contains(&name.to_lowercase().as_str()) => true,
        _ => {
            let mut found = false;
            e.for_each_child(&mut |c| found |= contains_agg(c));
            found
        }
    }
}

fn mentions_variable(e: &Expr) -> bool {
    if matches!(
        e.kind,
        ExprKind::Variable(_)
            | ExprKind::PatternPredicate(_)
            | ExprKind::Exists(_)
            | ExprKind::PatternComprehension { .. }
    ) {
        return true;
    }
    let mut found = false;
    e.for_each_child(&mut |c| found |= mentions_variable(c));
    found
}

fn conjuncts<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    if let ExprKind::Binary(BinaryOp::And, a, b) = &e.kind {
        conjuncts(a, out);
        conjuncts(b, out);
    } else {
        out.push(e);
    }
}

fn id_hints(w: Option<&Expr>) -> Vec<(String, &Expr)> {
    let mut out = Vec::new();
    let Some(w) = w else { return out };
    let mut cs = Vec::new();
    conjuncts(w, &mut cs);
    for c in cs {
        if let ExprKind::Binary(BinaryOp::Eq, l, r) = &c.kind {
            for (x, y) in [(l, r), (r, l)] {
                if let ExprKind::Call { name, args, .. } = &x.kind
                    && name.eq_ignore_ascii_case("id")
                    && let [a] = args.as_slice()
                    && let ExprKind::Variable(v) = &a.kind
                    && !mentions_variable(y)
                {
                    out.push((v.clone(), &**y));
                }
            }
        }
    }
    out
}

fn map_children(e: PExpr, f: &mut dyn FnMut(PExpr) -> PExpr) -> PExpr {
    let mut b = |x: Box<PExpr>| Box::new(f(*x));
    match e {
        PExpr::Prop(x, k) => PExpr::Prop(b(x), k),
        PExpr::Index(x, y) => {
            let x = b(x);
            PExpr::Index(x, Box::new(f(*y)))
        }
        PExpr::Slice(x, a, c) => {
            let x = Box::new(f(*x));
            let a = a.map(|a| Box::new(f(*a)));
            let c = c.map(|c| Box::new(f(*c)));
            PExpr::Slice(x, a, c)
        }
        PExpr::List(v) => PExpr::List(v.into_iter().map(&mut *f).collect()),
        PExpr::Map(v) => PExpr::Map(v.into_iter().map(|(k, x)| (k, f(x))).collect()),
        PExpr::Not(x) => PExpr::Not(Box::new(f(*x))),
        PExpr::Neg(x) => PExpr::Neg(Box::new(f(*x))),
        PExpr::Bin(op, x, y) => {
            let x = Box::new(f(*x));
            PExpr::Bin(op, x, Box::new(f(*y)))
        }
        PExpr::IsNull(x, n) => PExpr::IsNull(Box::new(f(*x)), n),
        PExpr::HasLabels(x, l) => PExpr::HasLabels(Box::new(f(*x)), l),
        PExpr::Func(n, args) => PExpr::Func(n, args.into_iter().map(&mut *f).collect()),
        PExpr::Case {
            operand,
            whens,
            otherwise,
        } => PExpr::Case {
            operand: operand.map(|o| Box::new(f(*o))),
            whens: whens.into_iter().map(|(w, t)| (f(w), f(t))).collect(),
            otherwise: otherwise.map(|o| Box::new(f(*o))),
        },
        PExpr::ListComp {
            slot,
            list,
            filter,
            map,
        } => PExpr::ListComp {
            slot,
            list: Box::new(f(*list)),
            filter: filter.map(|x| Box::new(f(*x))),
            map: map.map(|x| Box::new(f(*x))),
        },
        PExpr::Quant {
            q,
            slot,
            list,
            pred,
        } => PExpr::Quant {
            q,
            slot,
            list: Box::new(f(*list)),
            pred: pred.map(|x| Box::new(f(*x))),
        },
        PExpr::Reduce {
            acc,
            init,
            slot,
            list,
            body,
        } => PExpr::Reduce {
            acc,
            init: Box::new(f(*init)),
            slot,
            list: Box::new(f(*list)),
            body: Box::new(f(*body)),
        },
        other => other,
    }
}

fn has_aggref(e: &PExpr) -> bool {
    if matches!(e, PExpr::AggRef(_)) {
        return true;
    }
    let mut found = false;
    map_children(e.clone(), &mut |c| {
        found |= has_aggref(&c);
        c
    });
    found
}

/// `true` if the expression reads any slot (or contains something that might).
fn reads_slots(e: &PExpr) -> bool {
    match e {
        PExpr::Slot(_) | PExpr::Sub(_) => true,
        PExpr::ListComp { .. } | PExpr::Quant { .. } | PExpr::Reduce { .. } => true,
        _ => {
            let mut found = false;
            map_children(e.clone(), &mut |c| {
                found |= reads_slots(&c);
                c
            });
            found
        }
    }
}

fn collect_slots(e: &PExpr, out: &mut HashSet<usize>) -> bool {
    match e {
        PExpr::Slot(s) => {
            out.insert(*s);
            true
        }
        PExpr::Sub(_) | PExpr::ListComp { .. } | PExpr::Quant { .. } | PExpr::Reduce { .. } => {
            false
        }
        _ => {
            let mut ok = true;
            map_children(e.clone(), &mut |c| {
                ok &= collect_slots(&c, out);
                c
            });
            ok
        }
    }
}

fn extract_keys(e: PExpr, keys: &mut Vec<PExpr>) -> PExpr {
    if !has_aggref(&e) {
        if !reads_slots(&e) {
            return e;
        }
        let k = format!("{e:?}");
        let pos = keys
            .iter()
            .position(|x| format!("{x:?}") == k)
            .unwrap_or_else(|| {
                keys.push(e);
                keys.len() - 1
            });
        return PExpr::Slot(pos);
    }
    // Comprehension bodies only see their own local variables: only the list (and the initial
    // accumulator) live in the grouping scope.
    match e {
        PExpr::ListComp {
            slot,
            list,
            filter,
            map,
        } => PExpr::ListComp {
            slot,
            list: Box::new(extract_keys(*list, keys)),
            filter,
            map,
        },
        PExpr::Quant {
            q,
            slot,
            list,
            pred,
        } => PExpr::Quant {
            q,
            slot,
            list: Box::new(extract_keys(*list, keys)),
            pred,
        },
        PExpr::Reduce {
            acc,
            init,
            slot,
            list,
            body,
        } => PExpr::Reduce {
            acc,
            init: Box::new(extract_keys(*init, keys)),
            slot,
            list: Box::new(extract_keys(*list, keys)),
            body,
        },
        other => map_children(other, &mut |c| extract_keys(c, keys)),
    }
}

fn shift_aggrefs(e: PExpr, base: usize) -> PExpr {
    match e {
        PExpr::AggRef(j) => PExpr::Slot(base + j),
        other => map_children(other, &mut |c| shift_aggrefs(c, base)),
    }
}

fn and_all(mut preds: Vec<PExpr>) -> Option<PExpr> {
    let first = preds.pop()?;
    Some(preds.into_iter().rev().fold(first, |acc, p| {
        PExpr::Bin(BinaryOp::And, Box::new(p), Box::new(acc))
    }))
}

struct ProjSpec<'e> {
    distinct: bool,
    star: bool,
    items: &'e [ReturnItem],
    order_by: &'e [cactusdb_cypher::SortItem],
    skip: Option<&'e Expr>,
    limit: Option<&'e Expr>,
    where_clause: Option<&'e Expr>,
    is_return: bool,
}

impl Planner<'_> {
    fn err(&self, span: Span, msg: impl fmt::Display) -> Error {
        let _ = span;
        Error::semantic(msg.to_string())
    }

    fn alloc(&mut self) -> usize {
        self.nslots += 1;
        self.nslots - 1
    }

    fn lookup(&self, name: &str) -> Option<&Var> {
        self.scope.iter().rev().find(|v| v.name == name)
    }

    fn declare(&mut self, name: &str, kind: VarKind) -> usize {
        let slot = self.alloc();
        self.names.insert(slot, name.to_string());
        self.scope.push(Var {
            name: name.to_string(),
            slot,
            kind,
        });
        slot
    }

    fn labels(&self, l: &[cactusdb_cypher::Ident]) -> LabelSel {
        LabelSel(l.iter().map(|i| i.name.clone()).collect())
    }

    fn types(&self, t: &[cactusdb_cypher::Ident]) -> TypeSel {
        TypeSel(t.iter().map(|i| i.name.clone()).collect())
    }

    fn plan_clauses(&mut self, clauses: &[Clause]) -> Result<(Plan, Vec<String>)> {
        let mut plan = Plan::Unit;
        let mut columns = Vec::new();
        for clause in clauses {
            match clause {
                Clause::Match(m) => plan = self.plan_match(plan, m)?,
                Clause::Unwind(u) => {
                    let list = self.tr_plain(&u.expr)?;
                    let slot = self.declare(&u.variable.name, VarKind::Value);
                    plan = Plan::Unwind {
                        input: Box::new(plan),
                        list,
                        slot,
                    };
                }
                Clause::Create(c) => plan = self.plan_create(plan, c)?,
                Clause::Set(c) => {
                    let ops = self.plan_set_items(&c.items)?;
                    plan = Plan::Set {
                        input: Box::new(plan),
                        ops,
                    };
                }
                Clause::Remove(c) => {
                    let mut ops = Vec::new();
                    for item in &c.items {
                        ops.push(match item {
                            RemoveItem::Property(e) => {
                                let ExprKind::Property(base, key) = &e.kind else {
                                    return Err(self.err(e.span, "REMOVE expects a property"));
                                };
                                RemoveOp::Prop {
                                    target: self.tr_plain(base)?,
                                    key: key.name.clone(),
                                }
                            }
                            RemoveItem::Labels { variable, labels } => RemoveOp::Labels {
                                target: self.var_expr(&variable.name, variable.span)?,
                                labels: labels.iter().map(|l| l.name.clone()).collect(),
                            },
                            _ => {
                                return Err(unsupported_syntax(
                                    "this REMOVE item",
                                    c.span,
                                    self.src,
                                ));
                            }
                        });
                    }
                    plan = Plan::Remove {
                        input: Box::new(plan),
                        ops,
                    };
                }
                Clause::Delete(c) => {
                    let exprs = c
                        .exprs
                        .iter()
                        .map(|e| self.tr_plain(e))
                        .collect::<Result<Vec<_>>>()?;
                    plan = Plan::Delete {
                        input: Box::new(plan),
                        exprs,
                        detach: c.detach,
                    };
                }
                Clause::Merge(m) => plan = self.plan_merge(plan, m)?,
                Clause::With(w) => {
                    let (p, _) = self.plan_projection(
                        plan,
                        ProjSpec {
                            distinct: w.distinct,
                            star: w.star,
                            items: &w.items,
                            order_by: &w.order_by,
                            skip: w.skip.as_ref(),
                            limit: w.limit.as_ref(),
                            where_clause: w.where_clause.as_ref(),
                            is_return: false,
                        },
                    )?;
                    plan = p;
                }
                Clause::Return(r) => {
                    let (p, cols) = self.plan_projection(
                        plan,
                        ProjSpec {
                            distinct: r.distinct,
                            star: r.star,
                            items: &r.items,
                            order_by: &r.order_by,
                            skip: r.skip.as_ref(),
                            limit: r.limit.as_ref(),
                            where_clause: None,
                            is_return: true,
                        },
                    )?;
                    plan = p;
                    columns = cols;
                }
                other => return Err(unsupported_syntax(other.name(), other.span(), self.src)),
            }
        }
        Ok((plan, columns))
    }

    fn plan_match(&mut self, input: Plan, m: &MatchClause) -> Result<Plan> {
        if m.optional {
            let right =
                self.plan_pattern(Plan::Argument, &m.pattern.parts, m.where_clause.as_ref())?;
            let origin = self.alloc();
            return Ok(Plan::Apply {
                left: Box::new(input),
                right: Box::new(right),
                optional: true,
                origin,
            });
        }
        self.plan_pattern(input, &m.pattern.parts, m.where_clause.as_ref())
    }

    fn node_is_bound(&self, n: &NodePattern) -> bool {
        n.variable
            .as_ref()
            .is_some_and(|v| self.lookup(&v.name).is_some())
    }

    fn plan_pattern(
        &mut self,
        input: Plan,
        parts: &[PatternPart],
        where_clause: Option<&Expr>,
    ) -> Result<Plan> {
        let hints = id_hints(where_clause);
        let mut uniq = Vec::new();
        let mut plan = input;
        let mut first = true;
        for part in parts {
            let connected = part.start.variable.is_some() && self.node_is_bound(&part.start)
                || part.steps.iter().any(|(_, n)| self.node_is_bound(n));
            if first || connected || matches!(plan, Plan::Unit) {
                plan = self.plan_part(plan, part, &mut uniq, &hints)?;
            } else {
                let split = self.nslots;
                let right = self.plan_part(Plan::Unit, part, &mut uniq, &hints)?;
                let (lk, rk) = self.join_keys(where_clause, split);
                plan = if lk.is_empty() {
                    Plan::Cartesian {
                        left: Box::new(plan),
                        right: Box::new(right),
                        split,
                    }
                } else {
                    Plan::HashJoin {
                        left: Box::new(plan),
                        right: Box::new(right),
                        split,
                        lkeys: lk,
                        rkeys: rk,
                    }
                };
            }
            first = false;
        }
        if let Some(w) = where_clause {
            let pred = self.tr_plain(w)?;
            plan = Plan::Filter {
                input: Box::new(plan),
                pred,
            };
        }
        Ok(plan)
    }

    /// Equality conjuncts of `WHERE` with one side over slots below `split` and the other over
    /// slots from `split` up: the keys of a hash join between the two sides.
    fn join_keys(&mut self, w: Option<&Expr>, split: usize) -> (Vec<PExpr>, Vec<PExpr>) {
        let (mut lk, mut rk) = (Vec::new(), Vec::new());
        let Some(w) = w else { return (lk, rk) };
        let mut cs = Vec::new();
        conjuncts(w, &mut cs);
        for c in cs {
            let ExprKind::Binary(BinaryOp::Eq, a, b) = &c.kind else {
                continue;
            };
            let saved = (self.scope.len(), self.nslots);
            let (Ok(pa), Ok(pb)) = (self.tr_plain(a), self.tr_plain(b)) else {
                self.scope.truncate(saved.0);
                continue;
            };
            let (mut sa, mut sb) = (HashSet::new(), HashSet::new());
            if !(collect_slots(&pa, &mut sa) && collect_slots(&pb, &mut sb))
                || sa.is_empty()
                || sb.is_empty()
            {
                continue;
            }
            let below = |s: &HashSet<usize>| s.iter().all(|&x| x < split);
            let above = |s: &HashSet<usize>| s.iter().all(|&x| x >= split);
            if below(&sa) && above(&sb) {
                lk.push(pa);
                rk.push(pb);
            } else if below(&sb) && above(&sa) {
                lk.push(pb);
                rk.push(pa);
            }
        }
        (lk, rk)
    }

    fn prop_filters(
        &mut self,
        slot: usize,
        props: &[(cactusdb_cypher::Ident, Expr)],
    ) -> Result<Vec<PExpr>> {
        props
            .iter()
            .map(|(k, v)| {
                Ok(PExpr::Bin(
                    BinaryOp::Eq,
                    Box::new(PExpr::Prop(Box::new(PExpr::Slot(slot)), k.name.clone())),
                    Box::new(self.tr_plain(v)?),
                ))
            })
            .collect()
    }

    fn filter(plan: Plan, preds: Vec<PExpr>) -> Plan {
        match and_all(preds) {
            Some(p) => Plan::Filter {
                input: Box::new(plan),
                pred: p,
            },
            None => plan,
        }
    }

    /// Makes sure the node pattern is bound; returns its slot and whether it was already bound.
    fn bind_node(
        &mut self,
        plan: Plan,
        n: &NodePattern,
        hints: &[(String, &Expr)],
    ) -> Result<(Plan, usize, bool)> {
        if n.param_properties.is_some() {
            return Err(unsupported_syntax(
                "parameters as property maps",
                n.span,
                self.src,
            ));
        }
        if let Some(v) = &n.variable
            && let Some(var) = self.lookup(&v.name).cloned()
        {
            if !matches!(var.kind, VarKind::Node | VarKind::Value) {
                return Err(self.err(v.span, format!("variable `{}` is not a node", v.name)));
            }
            let mut preds = Vec::new();
            if !n.labels.is_empty() {
                preds.push(PExpr::HasLabels(
                    Box::new(PExpr::Slot(var.slot)),
                    n.labels.iter().map(|l| l.name.clone()).collect(),
                ));
            }
            preds.extend(self.prop_filters(var.slot, &n.properties)?);
            return Ok((Self::filter(plan, preds), var.slot, true));
        }
        let slot = match &n.variable {
            Some(v) => self.declare(&v.name, VarKind::Node),
            None => self.alloc(),
        };
        let labels = self.labels(&n.labels);
        let hint = n
            .variable
            .as_ref()
            .and_then(|v| hints.iter().find(|(h, _)| *h == v.name));
        let plan = match hint {
            Some((_, e)) => {
                let id = self.tr_plain(e)?;
                Plan::IdSeek {
                    input: Box::new(plan),
                    slot,
                    id,
                    labels,
                }
            }
            None => Plan::NodeScan {
                input: Box::new(plan),
                slot,
                labels,
            },
        };
        let preds = self.prop_filters(slot, &n.properties)?;
        Ok((Self::filter(plan, preds), slot, false))
    }

    fn plan_part(
        &mut self,
        mut plan: Plan,
        part: &PatternPart,
        uniq: &mut Vec<usize>,
        hints: &[(String, &Expr)],
    ) -> Result<Plan> {
        let mut nodes: Vec<&NodePattern> = vec![&part.start];
        let mut rels: Vec<&RelPattern> = Vec::new();
        for (r, n) in &part.steps {
            rels.push(r);
            nodes.push(n);
        }
        let mut dirs: Vec<ExpandDir> = rels
            .iter()
            .map(|r| ExpandDir::from_ast(&r.direction))
            .collect();
        let first_bound = self.node_is_bound(nodes[0]);
        let last_bound = nodes.len() > 1 && self.node_is_bound(nodes[nodes.len() - 1]);
        let reverse = !first_bound && last_bound && part.mode.is_none();
        if reverse {
            nodes.reverse();
            rels.reverse();
            dirs.reverse();
            for d in &mut dirs {
                *d = d.flip();
            }
        }
        if let Some(mode) = &part.mode {
            return self.plan_shortest(
                plan,
                part,
                &nodes,
                &rels,
                &dirs,
                matches!(mode, cactusdb_cypher::PathMode::AllShortest),
                hints,
            );
        }
        let (p, start_slot, _) = self.bind_node(plan, nodes[0], hints)?;
        plan = p;
        let mut cur = start_slot;
        let mut path_rels: Vec<PathRel> = Vec::new();
        for (i, rel) in rels.iter().enumerate() {
            let node = nodes[i + 1];
            if node.param_properties.is_some() || rel.param_properties.is_some() {
                return Err(unsupported_syntax(
                    "parameters as property maps",
                    rel.span,
                    self.src,
                ));
            }
            let bound_rel = match &rel.variable {
                Some(v) => match self.lookup(&v.name).cloned() {
                    Some(var) if var.kind == VarKind::Rel && rel.length.is_none() => Some(var.slot),
                    Some(_) => {
                        return Err(unsupported_syntax(
                            "reusing a relationship variable here",
                            v.span,
                            self.src,
                        ));
                    }
                    None => None,
                },
                None => None,
            };
            let (to_slot, to_bound) = match &node.variable {
                Some(v) => match self.lookup(&v.name).cloned() {
                    Some(var) if matches!(var.kind, VarKind::Node | VarKind::Value) => {
                        (var.slot, true)
                    }
                    Some(_) => {
                        return Err(
                            self.err(v.span, format!("variable `{}` is not a node", v.name))
                        );
                    }
                    None => (self.declare(&v.name, VarKind::Node), false),
                },
                None => (self.alloc(), false),
            };
            let to_labels = if to_bound {
                LabelSel::default()
            } else {
                self.labels(&node.labels)
            };
            let types = self.types(&rel.types);
            let mut post: Vec<PExpr> = Vec::new();
            if to_bound && !node.labels.is_empty() {
                post.push(PExpr::HasLabels(
                    Box::new(PExpr::Slot(to_slot)),
                    node.labels.iter().map(|l| l.name.clone()).collect(),
                ));
            }

            match &rel.length {
                None => {
                    let rel_slot = match (&rel.variable, bound_rel) {
                        (Some(v), None) => self.declare(&v.name, VarKind::Rel),
                        _ => self.alloc(),
                    };
                    if let Some(prev) = bound_rel {
                        // A relationship variable that is already bound: expand, then require the
                        // very same relationship.
                        post.push(PExpr::Bin(
                            BinaryOp::Eq,
                            Box::new(PExpr::Slot(rel_slot)),
                            Box::new(PExpr::Slot(prev)),
                        ));
                    }
                    plan = Plan::Expand {
                        input: Box::new(plan),
                        from: cur,
                        rel: rel_slot,
                        to: to_slot,
                        to_bound,
                        types,
                        dir: dirs[i],
                        to_labels,
                        uniq: uniq.clone(),
                        tuple: false,
                    };
                    uniq.push(rel_slot);
                    path_rels.push(PathRel {
                        slot: rel_slot,
                        is_list: false,
                    });
                    post.extend(self.prop_filters(rel_slot, &rel.properties)?);
                }
                Some(len) => {
                    let (min, max) = if len.exact {
                        (len.min.unwrap_or(1), len.min)
                    } else {
                        (len.min.unwrap_or(1), len.max)
                    };
                    let rels_slot = match &rel.variable {
                        Some(v) => self.declare(&v.name, VarKind::RelList),
                        None => self.alloc(),
                    };
                    plan = Plan::VarExpand {
                        input: Box::new(plan),
                        from: cur,
                        rels: rels_slot,
                        to: to_slot,
                        to_bound,
                        types,
                        dir: dirs[i],
                        min,
                        max,
                        to_labels,
                        uniq: uniq.clone(),
                    };
                    uniq.push(rels_slot);
                    path_rels.push(PathRel {
                        slot: rels_slot,
                        is_list: true,
                    });
                    if !rel.properties.is_empty() {
                        let local = self.alloc();
                        let mut preds = Vec::new();
                        for (k, v) in &rel.properties {
                            preds.push(PExpr::Bin(
                                BinaryOp::Eq,
                                Box::new(PExpr::Prop(Box::new(PExpr::Slot(local)), k.name.clone())),
                                Box::new(self.tr_plain(v)?),
                            ));
                        }
                        post.push(PExpr::Quant {
                            q: cactusdb_cypher::Quantifier::All,
                            slot: local,
                            list: Box::new(PExpr::Slot(rels_slot)),
                            pred: and_all(preds).map(Box::new),
                        });
                    }
                }
            }
            post.extend(self.prop_filters(to_slot, &node.properties)?);
            plan = Self::filter(plan, post);
            cur = to_slot;
        }
        if let Some(v) = &part.variable {
            let slot = self.declare(&v.name, VarKind::Path);
            plan = Plan::PathBuild {
                input: Box::new(plan),
                slot,
                start: start_slot,
                rels: path_rels,
                reverse,
            };
        }
        Ok(plan)
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_shortest(
        &mut self,
        plan: Plan,
        part: &PatternPart,
        nodes: &[&NodePattern],
        rels: &[&RelPattern],
        dirs: &[ExpandDir],
        all: bool,
        hints: &[(String, &Expr)],
    ) -> Result<Plan> {
        if rels.len() != 1 || nodes.len() != 2 {
            return Err(unsupported_syntax(
                "shortest paths over more than one relationship pattern",
                part.span,
                self.src,
            ));
        }
        let rel = rels[0];
        let (p, from, _) = self.bind_node(plan, nodes[0], hints)?;
        let (p, to, _) = self.bind_node(p, nodes[1], hints)?;
        let (min, max) = match &rel.length {
            Some(l) if l.exact => (l.min.unwrap_or(1), l.min),
            Some(l) => (l.min.unwrap_or(1), l.max),
            None => (1, Some(1)),
        };
        let slot = match &part.variable {
            Some(v) => self.declare(&v.name, VarKind::Path),
            None => self.alloc(),
        };
        let mut plan = Plan::ShortestPath {
            input: Box::new(p),
            from,
            to,
            path: slot,
            types: self.types(&rel.types),
            dir: dirs[0],
            min,
            max,
            all,
        };
        if !rel.properties.is_empty() {
            return Err(unsupported_syntax(
                "relationship properties in shortest paths",
                rel.span,
                self.src,
            ));
        }
        plan = Self::filter(plan, Vec::new());
        Ok(plan)
    }

    fn create_node(&mut self, n: &NodePattern, items: &mut Vec<CreateItem>) -> Result<usize> {
        if let Some(v) = &n.variable
            && let Some(var) = self.lookup(&v.name)
        {
            if !matches!(var.kind, VarKind::Node | VarKind::Value) {
                return Err(self.err(v.span, format!("variable `{}` is not a node", v.name)));
            }
            if !n.labels.is_empty() || !n.properties.is_empty() {
                return Err(self.err(
                    n.span,
                    format!("cannot create node `{}` with labels or properties: the variable is already defined", v.name),
                ));
            }
            return Ok(var.slot);
        }
        if n.param_properties.is_some() {
            return Err(unsupported_syntax(
                "parameters as property maps",
                n.span,
                self.src,
            ));
        }
        let props = n
            .properties
            .iter()
            .map(|(k, v)| Ok((k.name.clone(), self.tr_plain(v)?)))
            .collect::<Result<Vec<_>>>()?;
        let slot = match &n.variable {
            Some(v) => self.declare(&v.name, VarKind::Node),
            None => self.alloc(),
        };
        items.push(CreateItem::Node {
            slot,
            labels: n.labels.iter().map(|l| l.name.clone()).collect(),
            props,
        });
        Ok(slot)
    }

    fn plan_create(&mut self, plan: Plan, c: &CreateClause) -> Result<Plan> {
        let mut items = Vec::new();
        for part in &c.pattern.parts {
            if part.mode.is_some() {
                return Err(unsupported_syntax(
                    "shortestPath in CREATE",
                    part.span,
                    self.src,
                ));
            }
            let track = part.variable.is_some();
            let mut node_slots = Vec::new();
            let mut rel_slots = Vec::new();
            let mut left = self.create_node(&part.start, &mut items)?;
            node_slots.push(left);
            for (rel, node) in &part.steps {
                if rel.length.is_some() {
                    return Err(unsupported_syntax(
                        "variable-length relationships",
                        rel.span,
                        self.src,
                    ));
                }
                if rel.param_properties.is_some() {
                    return Err(unsupported_syntax(
                        "parameters as property maps",
                        rel.span,
                        self.src,
                    ));
                }
                let right = self.create_node(node, &mut items)?;
                if rel.types.len() != 1 {
                    return Err(self.err(
                        rel.span,
                        "exactly one relationship type must be given when creating a relationship",
                    ));
                }
                let (src, dst) = match rel.direction {
                    Direction::Outgoing => (left, right),
                    Direction::Incoming => (right, left),
                    _ => {
                        return Err(
                            self.err(rel.span, "relationships must be directed when created")
                        );
                    }
                };
                if let Some(v) = &rel.variable
                    && self.lookup(&v.name).is_some()
                {
                    return Err(
                        self.err(v.span, format!("variable `{}` is already defined", v.name))
                    );
                }
                let props = rel
                    .properties
                    .iter()
                    .map(|(k, v)| Ok((k.name.clone(), self.tr_plain(v)?)))
                    .collect::<Result<Vec<_>>>()?;
                let slot = match &rel.variable {
                    Some(v) => Some(self.declare(&v.name, VarKind::Rel)),
                    None => track.then(|| self.alloc()),
                };
                if let Some(s) = slot {
                    rel_slots.push(s);
                }
                items.push(CreateItem::Rel {
                    slot,
                    ty: rel.types[0].name.clone(),
                    src,
                    dst,
                    props,
                });
                node_slots.push(right);
                left = right;
            }
            if let Some(v) = &part.variable {
                let slot = self.declare(&v.name, VarKind::Path);
                items.push(CreateItem::Path {
                    slot,
                    nodes: node_slots,
                    rels: rel_slots,
                });
            }
        }
        Ok(Plan::Create {
            input: Box::new(plan),
            items,
        })
    }

    fn var_expr(&self, name: &str, span: Span) -> Result<PExpr> {
        match self.lookup(name) {
            Some(v) => Ok(PExpr::Slot(v.slot)),
            None => Err(self.err(span, format!("variable `{name}` is not defined"))),
        }
    }

    fn plan_set_items(&mut self, items: &[SetItem]) -> Result<Vec<SetOp>> {
        let mut ops = Vec::new();
        for item in items {
            ops.push(match item {
                SetItem::Property { target, value } => {
                    let ExprKind::Property(base, key) = &target.kind else {
                        return Err(self.err(target.span, "SET expects a property"));
                    };
                    SetOp::Prop {
                        target: self.tr_plain(base)?,
                        key: key.name.clone(),
                        value: self.tr_plain(value)?,
                    }
                }
                SetItem::Map {
                    variable,
                    add,
                    value,
                } => SetOp::Map {
                    target: self.var_expr(&variable.name, variable.span)?,
                    add: *add,
                    value: self.tr_plain(value)?,
                },
                SetItem::Labels { variable, labels } => SetOp::Labels {
                    target: self.var_expr(&variable.name, variable.span)?,
                    labels: labels.iter().map(|l| l.name.clone()).collect(),
                },
                _ => {
                    return Err(unsupported_syntax(
                        "this SET item",
                        Span::default(),
                        self.src,
                    ));
                }
            });
        }
        Ok(ops)
    }

    fn merge_node(
        &mut self,
        n: &NodePattern,
        before: &HashSet<String>,
        items: &mut Vec<CreateItem>,
    ) -> Result<usize> {
        let slot = match &n.variable {
            Some(v) => match self.lookup(&v.name) {
                Some(var) => var.slot,
                None => self.declare(&v.name, VarKind::Node),
            },
            None => self.alloc(),
        };
        if let Some(v) = &n.variable
            && before.contains(&v.name)
        {
            return Ok(slot);
        }
        let props = n
            .properties
            .iter()
            .map(|(k, v)| Ok((k.name.clone(), self.tr_plain(v)?)))
            .collect::<Result<Vec<_>>>()?;
        items.push(CreateItem::Node {
            slot,
            labels: n.labels.iter().map(|l| l.name.clone()).collect(),
            props,
        });
        Ok(slot)
    }

    fn plan_merge(&mut self, input: Plan, m: &MergeClause) -> Result<Plan> {
        let part = &m.pattern;
        if part.mode.is_some() {
            return Err(unsupported_syntax(
                "shortestPath in MERGE",
                part.span,
                self.src,
            ));
        }
        let track = part.variable.is_some();
        let mut node_slots = Vec::new();
        let mut rel_slots = Vec::new();
        let before: HashSet<String> = self.scope.iter().map(|v| v.name.clone()).collect();
        // The matcher declares every new variable of the pattern; the create branch fills the
        // same slots.
        let matcher = self.plan_pattern(Plan::Argument, std::slice::from_ref(part), None)?;
        let mut create = Vec::new();
        let mut left = self.merge_node(&part.start, &before, &mut create)?;
        node_slots.push(left);
        for (rel, node) in &part.steps {
            if rel.length.is_some() {
                return Err(unsupported_syntax(
                    "variable-length relationships in MERGE",
                    rel.span,
                    self.src,
                ));
            }
            let right = self.merge_node(node, &before, &mut create)?;
            if rel.types.len() != 1 {
                return Err(self.err(
                    rel.span,
                    "exactly one relationship type must be given when merging a relationship",
                ));
            }
            let (src, dst) = match rel.direction {
                Direction::Incoming => (right, left),
                _ => (left, right),
            };
            let props = rel
                .properties
                .iter()
                .map(|(k, v)| Ok((k.name.clone(), self.tr_plain(v)?)))
                .collect::<Result<Vec<_>>>()?;
            let slot = match &rel.variable {
                Some(v) => self.lookup(&v.name).map(|var| var.slot),
                None => track.then(|| self.alloc()),
            };
            if let Some(s) = slot {
                rel_slots.push(s);
            }
            create.push(CreateItem::Rel {
                slot,
                ty: rel.types[0].name.clone(),
                src,
                dst,
                props,
            });
            node_slots.push(right);
            left = right;
        }
        if let Some(v) = &part.variable
            && let Some(var) = self.lookup(&v.name)
        {
            create.push(CreateItem::Path {
                slot: var.slot,
                nodes: node_slots,
                rels: rel_slots,
            });
        }
        let (mut on_create, mut on_match) = (Vec::new(), Vec::new());
        for a in &m.actions {
            let ops = self.plan_set_items(&a.items)?;
            if a.on_match {
                on_match.extend(ops);
            } else {
                on_create.extend(ops);
            }
        }
        Ok(Plan::Merge {
            input: Box::new(input),
            matcher: Box::new(matcher),
            create,
            on_create,
            on_match,
        })
    }

    fn plan_projection(&mut self, input: Plan, p: ProjSpec<'_>) -> Result<(Plan, Vec<String>)> {
        // Items: (name, expression). `*` expands to every named variable in scope.
        enum Src<'e> {
            Star(usize),
            Ast(&'e Expr),
        }
        let mut names: Vec<String> = Vec::new();
        let mut srcs: Vec<Src<'_>> = Vec::new();
        let mut kinds: Vec<VarKind> = Vec::new();
        if p.star {
            let mut seen = HashSet::new();
            let vars: Vec<Var> = self
                .scope
                .iter()
                .rev()
                .filter(|v| seen.insert(v.name.clone()))
                .cloned()
                .collect();
            let mut vars: Vec<Var> = vars.into_iter().rev().collect();
            vars.sort_by(|a, b| a.name.cmp(&b.name)); // `*` is alphabetical, as the TCK expects
            for v in vars {
                names.push(v.name.clone());
                srcs.push(Src::Star(v.slot));
                kinds.push(v.kind);
            }
        }
        for (i, it) in p.items.iter().enumerate() {
            let idx = names.len();
            let name = match (&it.alias, &it.expr.kind) {
                (Some(a), _) => a.name.clone(),
                (None, ExprKind::Variable(v)) => v.clone(),
                (None, _) => self
                    .columns
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| it.expr.to_string()),
            };
            let _ = i;
            kinds.push(match &it.expr.kind {
                ExprKind::Variable(v) => self.lookup(v).map_or(VarKind::Value, |x| x.kind),
                _ => VarKind::Value,
            });
            names.push(name);
            srcs.push(Src::Ast(&it.expr));
        }
        let aggregating = p.items.iter().any(|i| contains_agg(&i.expr));
        let old_scope = self.scope.clone();
        let old_n = self.nslots;
        let width = names.len();

        let mut plan;
        let mut where_done = false;
        let mut order_exprs: Vec<(PExpr, bool)> = Vec::new();
        let new_scope = |names: &[String], kinds: &[VarKind], base: usize| -> Vec<Var> {
            names
                .iter()
                .zip(kinds)
                .enumerate()
                .map(|(i, (n, k))| Var {
                    name: n.clone(),
                    slot: base + i,
                    kind: *k,
                })
                .collect()
        };
        let item_texts: Vec<Option<String>> = srcs
            .iter()
            .map(|s| match s {
                Src::Ast(e) => Some(e.to_string()),
                Src::Star(_) => None,
            })
            .collect();

        if aggregating {
            let mut aggs: Vec<AggSpec> = Vec::new();
            let mut keys: Vec<PExpr> = Vec::new();
            let mut key_of: Vec<Option<usize>> = Vec::new();
            let mut agg_items: Vec<(usize, PExpr)> = Vec::new();
            for (i, s) in srcs.iter().enumerate() {
                match s {
                    Src::Star(slot) => {
                        keys.push(PExpr::Slot(*slot));
                        key_of.push(Some(keys.len() - 1));
                    }
                    Src::Ast(e) if !contains_agg(e) => {
                        keys.push(self.tr_plain(e)?);
                        key_of.push(Some(keys.len() - 1));
                    }
                    Src::Ast(e) => {
                        let t = self.tr(e, &mut Mode::Agg(&mut aggs))?;
                        agg_items.push((i, t));
                        key_of.push(None);
                    }
                }
            }
            let mut finals: Vec<Option<PExpr>> = vec![None; width];
            for (i, t) in agg_items {
                finals[i] = Some(extract_keys(t, &mut keys));
            }
            // ORDER BY items: an output column, or a hidden extra column computed in the
            // pre-projection scope (so `ORDER BY a.x + count(*)` works).
            enum OrderSrc {
                Column(usize),
                Hidden(usize),
                Late,
            }
            let mut order_src = Vec::new();
            let mut hidden: Vec<PExpr> = Vec::new();
            for s in p.order_by {
                let text = s.expr.to_string();
                let by_text = item_texts
                    .iter()
                    .position(|t| t.as_deref() == Some(text.as_str()));
                let by_alias = match &s.expr.kind {
                    ExprKind::Variable(n) if !old_scope.iter().any(|v| v.name == *n) => {
                        names.iter().position(|x| x == n)
                    }
                    _ => None,
                };
                if let Some(i) = by_text.or(by_alias) {
                    order_src.push(OrderSrc::Column(i));
                    continue;
                }
                let saved = self.nslots;
                match self.tr(&s.expr, &mut Mode::Agg(&mut aggs)) {
                    Ok(t) => {
                        hidden.push(extract_keys(t, &mut keys));
                        order_src.push(OrderSrc::Hidden(hidden.len() - 1));
                    }
                    Err(_) => {
                        self.nslots = saved;
                        order_src.push(OrderSrc::Late);
                    }
                }
            }
            let nkeys = keys.len();
            let mut exprs: Vec<PExpr> = (0..width)
                .map(|i| match key_of[i] {
                    Some(k) => PExpr::Slot(k),
                    None => shift_aggrefs(finals[i].take().unwrap(), nkeys),
                })
                .collect();
            let nhidden = hidden.len();
            exprs.extend(hidden.into_iter().map(|h| shift_aggrefs(h, nkeys)));
            plan = Plan::Aggregate {
                input: Box::new(input),
                keys,
                aggs,
            };
            plan = Plan::Project {
                input: Box::new(plan),
                exprs,
            };
            self.scope = new_scope(&names, &kinds, 0);
            self.nslots = width + nhidden;
            if p.distinct {
                plan = Plan::Distinct {
                    input: Box::new(plan),
                    width: width + nhidden,
                };
            }
            for (s, src) in p.order_by.iter().zip(&order_src) {
                let e = match src {
                    OrderSrc::Column(i) => PExpr::Slot(*i),
                    OrderSrc::Hidden(j) => PExpr::Slot(width + j),
                    OrderSrc::Late => self.tr_plain(&s.expr)?,
                };
                order_exprs.push((e, s.descending));
            }
            plan = self.sort_limit(plan, order_exprs, p.skip, p.limit)?;
            if nhidden > 0 {
                plan = Plan::Project {
                    input: Box::new(plan),
                    exprs: (0..width).map(PExpr::Slot).collect(),
                };
            }
            self.nslots = width;
        } else if p.distinct || (p.order_by.is_empty() && p.where_clause.is_none()) {
            let exprs = srcs
                .iter()
                .map(|s| match s {
                    Src::Star(slot) => Ok(PExpr::Slot(*slot)),
                    Src::Ast(e) => self.tr_plain(e),
                })
                .collect::<Result<Vec<_>>>()?;
            plan = Plan::Project {
                input: Box::new(input),
                exprs,
            };
            self.scope = new_scope(&names, &kinds, 0);
            self.nslots = width;
            if p.distinct {
                plan = Plan::Distinct {
                    input: Box::new(plan),
                    width,
                };
            }
            for s in p.order_by {
                let text = s.expr.to_string();
                let e = match item_texts
                    .iter()
                    .position(|t| t.as_deref() == Some(text.as_str()))
                {
                    Some(i) => PExpr::Slot(i),
                    None => self.tr_plain(&s.expr)?,
                };
                order_exprs.push((e, s.descending));
            }
            plan = self.sort_limit(plan, order_exprs, p.skip, p.limit)?;
        } else {
            // Compute the items into fresh slots next to the old ones so ORDER BY can see both.
            let mut exprs = Vec::new();
            let mut slots = Vec::new();
            for s in &srcs {
                let e = match s {
                    Src::Star(slot) => PExpr::Slot(*slot),
                    Src::Ast(e) => self.tr_plain(e)?,
                };
                let slot = self.alloc();
                slots.push(slot);
                exprs.push((slot, e));
            }
            let mut ext = old_scope.clone();
            for (i, n) in names.iter().enumerate() {
                ext.push(Var {
                    name: n.clone(),
                    slot: slots[i],
                    kind: kinds[i],
                });
            }
            self.scope = ext;
            for s in p.order_by {
                order_exprs.push((self.tr_plain(&s.expr)?, s.descending));
            }
            let extended = Plan::Extend {
                input: Box::new(input),
                exprs,
            };
            let mut sorted = self.sort_limit(extended, order_exprs, p.skip, p.limit)?;
            // WITH ... WHERE may also read the variables that were in scope before the WITH.
            if let Some(w) = p.where_clause {
                let pred = self.tr_plain(w)?;
                sorted = Plan::Filter {
                    input: Box::new(sorted),
                    pred,
                };
                where_done = true;
            }
            plan = Plan::Project {
                input: Box::new(sorted),
                exprs: slots.into_iter().map(PExpr::Slot).collect(),
            };
            self.scope = new_scope(&names, &kinds, 0);
            self.nslots = width;
        }
        let _ = old_n;
        if let Some(w) = p.where_clause.filter(|_| !where_done) {
            let pred = self.tr_plain(w)?;
            plan = Plan::Filter {
                input: Box::new(plan),
                pred,
            };
        }
        let columns = if p.is_return { names } else { Vec::new() };
        Ok((plan, columns))
    }

    fn sort_limit(
        &mut self,
        mut plan: Plan,
        order: Vec<(PExpr, bool)>,
        skip: Option<&Expr>,
        limit: Option<&Expr>,
    ) -> Result<Plan> {
        let skip_e = skip.map(|e| self.tr_plain(e)).transpose()?;
        let limit_e = limit.map(|e| self.tr_plain(e)).transpose()?;
        if !order.is_empty() {
            let top = limit_e.clone().map(|l| (skip_e.clone(), l));
            plan = Plan::Sort {
                input: Box::new(plan),
                keys: order,
                top,
            };
        }
        if skip_e.is_some() || limit_e.is_some() {
            plan = Plan::SkipLimit {
                input: Box::new(plan),
                skip: skip_e,
                limit: limit_e,
            };
        }
        Ok(plan)
    }

    fn tr_plain(&mut self, e: &Expr) -> Result<PExpr> {
        self.tr(e, &mut Mode::Plain)
    }

    fn sub_from_part(
        &mut self,
        part: &PatternPart,
        filter: Option<&Expr>,
        map: Option<&Expr>,
    ) -> Result<PExpr> {
        let saved = (self.scope.len(), self.nslots);
        let width = self.nslots;
        let mut uniq = Vec::new();
        let hints = Vec::new();
        let mut plan = self.plan_part(Plan::Argument, part, &mut uniq, &hints)?;
        if let Some(f) = filter {
            let pred = self.tr_plain(f)?;
            plan = Plan::Filter {
                input: Box::new(plan),
                pred,
            };
        }
        let kind = match map {
            Some(m) => SubKind::Collect(Box::new(self.tr_plain(m)?)),
            None => SubKind::Exists,
        };
        self.scope.truncate(saved.0);
        let _ = saved.1;
        Ok(PExpr::Sub(Box::new(SubQuery { plan, width, kind })))
    }

    fn tr(&mut self, e: &Expr, mode: &mut Mode<'_>) -> Result<PExpr> {
        macro_rules! t {
            ($x:expr) => {
                Box::new(self.tr($x, mode)?)
            };
        }
        Ok(match &e.kind {
            ExprKind::Literal(l) => PExpr::Lit(match l {
                Literal::Null => Val::Null,
                Literal::Bool(b) => Val::Bool(*b),
                Literal::Int(i) => Val::Int(*i),
                Literal::Float(f) => Val::Float(*f),
                Literal::String(s) => Val::str(s),
            }),
            ExprKind::Variable(name) => match self.lookup(name) {
                Some(v) => PExpr::Slot(v.slot),
                None => return Err(self.err(e.span, format!("variable `{name}` not defined"))),
            },
            ExprKind::Parameter(p) => PExpr::Param(p.clone()),
            ExprKind::Property(x, k) => PExpr::Prop(t!(x), k.name.clone()),
            ExprKind::List(items) => PExpr::List(
                items
                    .iter()
                    .map(|i| self.tr(i, mode))
                    .collect::<Result<_>>()?,
            ),
            ExprKind::Map(entries) => PExpr::Map(
                entries
                    .iter()
                    .map(|(k, v)| Ok((k.name.clone(), self.tr(v, mode)?)))
                    .collect::<Result<_>>()?,
            ),
            ExprKind::Index(x, i) => PExpr::Index(t!(x), t!(i)),
            ExprKind::Slice { expr, from, to } => PExpr::Slice(
                t!(expr),
                from.as_ref()
                    .map(|f| self.tr(f, mode))
                    .transpose()?
                    .map(Box::new),
                to.as_ref()
                    .map(|f| self.tr(f, mode))
                    .transpose()?
                    .map(Box::new),
            ),
            ExprKind::Unary(UnaryOp::Not, x) => PExpr::Not(t!(x)),
            ExprKind::Unary(UnaryOp::Neg, x) => match &x.kind {
                ExprKind::Literal(Literal::Int(i)) => PExpr::Lit(Val::Int(-i)),
                ExprKind::Literal(Literal::Float(f)) => PExpr::Lit(Val::Float(-f)),
                _ => PExpr::Neg(t!(x)),
            },
            ExprKind::Unary(_, x) => *t!(x),
            ExprKind::Binary(op, a, b) => {
                if *op == BinaryOp::RegexMatch {
                    return Err(unsupported_syntax(
                        "regular expression matching",
                        e.span,
                        self.src,
                    ));
                }
                PExpr::Bin(*op, t!(a), t!(b))
            }
            ExprKind::Chain { operands, ops } => {
                let vals = operands
                    .iter()
                    .map(|o| self.tr(o, mode))
                    .collect::<Result<Vec<_>>>()?;
                let preds = ops
                    .iter()
                    .enumerate()
                    .map(|(i, op)| {
                        PExpr::Bin(
                            *op,
                            Box::new(vals[i].clone()),
                            Box::new(vals[i + 1].clone()),
                        )
                    })
                    .collect();
                and_all(preds).expect("a chain has at least one comparison")
            }
            ExprKind::IsNull { expr, negated } => PExpr::IsNull(t!(expr), *negated),
            ExprKind::HasLabels(x, labels) => {
                PExpr::HasLabels(t!(x), labels.iter().map(|l| l.name.clone()).collect())
            }
            ExprKind::CountStar => match mode {
                Mode::Agg(aggs) => {
                    aggs.push(AggSpec {
                        func: AggFn::Count,
                        distinct: false,
                        arg: None,
                        extra: None,
                    });
                    PExpr::AggRef(aggs.len() - 1)
                }
                Mode::Plain => return Err(self.err(e.span, "aggregate not allowed here")),
            },
            ExprKind::Call {
                name,
                distinct,
                args,
            } => {
                let lower = name.to_lowercase();
                if let Some(func) = match lower.as_str() {
                    "count" => Some(AggFn::Count),
                    "sum" => Some(AggFn::Sum),
                    "min" => Some(AggFn::Min),
                    "max" => Some(AggFn::Max),
                    "avg" => Some(AggFn::Avg),
                    "collect" => Some(AggFn::Collect),
                    "stdev" => Some(AggFn::StDev),
                    "stdevp" => Some(AggFn::StDevP),
                    "percentilecont" => Some(AggFn::PercentileCont),
                    "percentiledisc" => Some(AggFn::PercentileDisc),
                    _ => None,
                } {
                    let arg = args.first().map(|a| self.tr_plain(a)).transpose()?;
                    let extra = args.get(1).map(|a| self.tr_plain(a)).transpose()?;
                    return match mode {
                        Mode::Agg(aggs) => {
                            aggs.push(AggSpec {
                                func,
                                distinct: *distinct,
                                arg,
                                extra,
                            });
                            Ok(PExpr::AggRef(aggs.len() - 1))
                        }
                        Mode::Plain => Err(self.err(e.span, "aggregate not allowed here")),
                    };
                }
                match funcs::lookup(&lower) {
                    Some((canon, lo, hi)) => {
                        if args.len() < lo || args.len() > hi {
                            return Err(
                                self.err(e.span, format!("wrong number of arguments to {name}()"))
                            );
                        }
                        PExpr::Func(
                            canon,
                            args.iter()
                                .map(|a| self.tr(a, mode))
                                .collect::<Result<_>>()?,
                        )
                    }
                    None => {
                        return Err(unsupported_syntax(
                            &format!("function {name}()"),
                            e.span,
                            self.src,
                        ));
                    }
                }
            }
            ExprKind::Case {
                operand,
                whens,
                otherwise,
            } => PExpr::Case {
                operand: operand
                    .as_ref()
                    .map(|o| self.tr(o, mode))
                    .transpose()?
                    .map(Box::new),
                whens: whens
                    .iter()
                    .map(|(w, th)| Ok((self.tr(w, mode)?, self.tr(th, mode)?)))
                    .collect::<Result<_>>()?,
                otherwise: otherwise
                    .as_ref()
                    .map(|o| self.tr(o, mode))
                    .transpose()?
                    .map(Box::new),
            },
            ExprKind::ListComprehension {
                variable,
                list,
                filter,
                map,
            } => {
                let list = t!(list);
                let n = self.scope.len();
                let slot = self.declare(&variable.name, VarKind::Value);
                let filter = filter
                    .as_ref()
                    .map(|f| self.tr(f, mode))
                    .transpose()?
                    .map(Box::new);
                let map = map
                    .as_ref()
                    .map(|f| self.tr(f, mode))
                    .transpose()?
                    .map(Box::new);
                self.scope.truncate(n);
                PExpr::ListComp {
                    slot,
                    list,
                    filter,
                    map,
                }
            }
            ExprKind::Quantified {
                quantifier,
                variable,
                list,
                predicate,
            } => {
                let list = t!(list);
                let n = self.scope.len();
                let slot = self.declare(&variable.name, VarKind::Value);
                let pred = predicate
                    .as_ref()
                    .map(|f| self.tr(f, mode))
                    .transpose()?
                    .map(Box::new);
                self.scope.truncate(n);
                PExpr::Quant {
                    q: *quantifier,
                    slot,
                    list,
                    pred,
                }
            }
            ExprKind::Reduce {
                accumulator,
                init,
                variable,
                list,
                body,
            } => {
                let init = t!(init);
                let list = t!(list);
                let n = self.scope.len();
                let acc = self.declare(&accumulator.name, VarKind::Value);
                let slot = self.declare(&variable.name, VarKind::Value);
                let body = t!(body);
                self.scope.truncate(n);
                PExpr::Reduce {
                    acc,
                    init,
                    slot,
                    list,
                    body,
                }
            }
            ExprKind::PatternComprehension {
                pattern,
                filter,
                map,
            } => self.sub_from_part(pattern, filter.as_deref(), Some(map))?,
            ExprKind::PatternPredicate(part) => self.sub_from_part(part, None, None)?,
            ExprKind::Exists(ExistsBody::Pattern {
                pattern,
                where_clause,
            }) => {
                if pattern.parts.len() != 1 {
                    return Err(unsupported_syntax(
                        "EXISTS over several pattern parts",
                        e.span,
                        self.src,
                    ));
                }
                self.sub_from_part(&pattern.parts[0], where_clause.as_deref(), None)?
            }
            ExprKind::Exists(_) => {
                return Err(unsupported_syntax("EXISTS { subquery }", e.span, self.src));
            }
            _ => return Err(unsupported_syntax("this expression", e.span, self.src)),
        })
    }
}
