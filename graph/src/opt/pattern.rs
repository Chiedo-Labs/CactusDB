//! Pattern re-planning: start node, traversal order and direction by estimated cost.
//!
//! The planner turns a `MATCH` pattern into a chain of scans, expansions and filters in the order
//! the query was written. That order is often a poor one: `MATCH (p:Person)-[:LIVES_IN]->(c:City
//! {name: 'Oslo'})` scans every person when it could find the city by index and walk the
//! relationship backwards.
//!
//! This rule takes a maximal chain of scans, expansions, filters and path constructions (a
//! *region*, which can span several `MATCH` clauses) and treats it as a pattern graph: nodes with
//! labels, relationships between them, and the conjuncts of the filters. It searches the valid
//! operator orders for the cheapest one under the cardinality model of [`super::card`]:
//!
//! * which node to start from, per connected component (a scan, or an index seek once
//!   [`super::rules::pick_indexes`] runs);
//! * in which order to follow the relationships;
//! * in which direction: a single-hop relationship can be walked from either end, and one that
//!   closes a cycle (both ends already bound) is checked from the end with the smaller degree;
//! * where each predicate goes: as soon as everything it reads is bound.
//!
//! Orders are enumerated exhaustively for up to [`EXHAUSTIVE_EDGES`] relationships and chosen
//! greedily beyond that. The new order replaces the written one only if it is estimated to cost
//! at least a fifth less, so plans do not flip on estimation noise, and ties keep the written
//! direction (which also avoids needless reversal of relationship directions).
//!
//! Semantics preserved: relationship uniqueness within a `MATCH` clause (recomputed from the
//! clause groups of the original `uniq` lists), nodes constrained by an id expression are only
//! ever started by an id seek, variable-length relationships are never walked backwards (their
//! list would come out reversed), and predicates the optimizer cannot analyze run last.

use std::collections::{BTreeSet, HashMap};

use super::OptCx;
use super::card::{Est, outputs};
use super::expr::{conjuncts, is_pure, slots_read};
use super::rules::{best_index_access, set_input};
use crate::exec::eval::PExpr;
use crate::exec::plan::{ExpandDir, LabelSel, Plan, TypeSel};

/// Up to this many relationships, every order is tried.
const EXHAUSTIVE_EDGES: usize = 7;
/// A new order must cost less than this fraction of the written one to be used.
const ADOPT_BELOW: f64 = 0.8;

type Slots = BTreeSet<usize>;

fn is_region_op(p: &Plan) -> bool {
    matches!(
        p,
        Plan::NodeScan { .. }
            | Plan::IdSeek { .. }
            | Plan::Expand { .. }
            | Plan::VarExpand { .. }
            | Plan::PathBuild { .. }
            | Plan::Filter { .. }
    )
}

/// Splits a node from its input: the node (with a placeholder input) and the input.
fn split_input(p: Plan) -> (Plan, Plan) {
    let mut taken = None;
    let node = p.map_children(&mut |c| {
        taken = Some(c);
        Plan::Unit
    });
    (node, taken.expect("a region operator has an input"))
}

pub(crate) fn reorder(plan: Plan, cx: &OptCx<'_>, arg: &Slots) -> Plan {
    walk(plan, cx, arg)
}

fn walk(p: Plan, cx: &OptCx<'_>, arg: &Slots) -> Plan {
    if is_region_op(&p) {
        return reorder_region(p, cx, arg);
    }
    match p {
        Plan::Apply {
            left,
            right,
            optional,
            origin,
        } => {
            let l = walk(*left, cx, arg);
            let la = outputs(&l, arg);
            let r = walk(*right, cx, &la);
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
            let i = walk(*input, cx, arg);
            let ia = outputs(&i, arg);
            let m = walk(*matcher, cx, &ia);
            Plan::Merge {
                input: Box::new(i),
                matcher: Box::new(m),
                create,
                on_create,
                on_match,
            }
        }
        other => other.map_children(&mut |c| walk(c, cx, arg)),
    }
}

#[derive(Debug, Clone)]
struct NodeInfo {
    slot: usize,
    labels: Vec<String>,
    /// Only an id seek may introduce this node.
    id: Option<PExpr>,
}

#[derive(Debug, Clone)]
struct Edge {
    u: usize,
    v: usize,
    /// The relationship slot (a list slot for a variable-length edge).
    rel: usize,
    types: TypeSel,
    dir: ExpandDir,
    var: Option<(u64, Option<u64>)>,
    /// Clause group: edges that must be pairwise distinct.
    group: usize,
    /// Slots from outside the region this edge must differ from.
    extra_uniq: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Move {
    Scan(usize),
    /// Walk edge `edge`, starting at its `u` end if `from_u`; `into`: both ends already bound.
    Expand {
        edge: usize,
        from_u: bool,
        into: bool,
    },
}

struct Model {
    nodes: Vec<NodeInfo>,
    edges: Vec<Edge>,
    filters: Vec<(PExpr, Option<Slots>)>,
    post: Vec<Plan>,
    orig: Vec<Move>,
    base_out: Slots,
}

fn find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

fn build_model(ops: &[Plan], base_out: &Slots) -> Option<Model> {
    let mut m = Model {
        nodes: Vec::new(),
        edges: Vec::new(),
        filters: Vec::new(),
        post: Vec::new(),
        orig: Vec::new(),
        base_out: base_out.clone(),
    };
    let node_idx = |m: &Model, slot: usize| m.nodes.iter().position(|n| n.slot == slot);
    let known = |m: &Model, slot: usize| node_idx(m, slot).is_some() || m.base_out.contains(&slot);
    let mut uniq_lists: Vec<Vec<usize>> = Vec::new();
    for op in ops {
        match op {
            Plan::NodeScan { slot, labels, .. } => {
                if known(&m, *slot) {
                    return None;
                }
                m.nodes.push(NodeInfo {
                    slot: *slot,
                    labels: labels.0.clone(),
                    id: None,
                });
                m.orig.push(Move::Scan(m.nodes.len() - 1));
            }
            Plan::IdSeek {
                slot, id, labels, ..
            } => {
                if known(&m, *slot) {
                    return None;
                }
                m.nodes.push(NodeInfo {
                    slot: *slot,
                    labels: labels.0.clone(),
                    id: Some(id.clone()),
                });
                m.orig.push(Move::Scan(m.nodes.len() - 1));
            }
            Plan::Expand {
                from,
                rel,
                to,
                to_bound,
                types,
                dir,
                to_labels,
                uniq,
                ..
            } => {
                if !known(&m, *from) {
                    return None;
                }
                if *to_bound {
                    if !known(&m, *to) {
                        return None;
                    }
                } else {
                    if known(&m, *to) {
                        return None;
                    }
                    m.nodes.push(NodeInfo {
                        slot: *to,
                        labels: to_labels.0.clone(),
                        id: None,
                    });
                }
                m.edges.push(Edge {
                    u: *from,
                    v: *to,
                    rel: *rel,
                    types: types.clone(),
                    dir: *dir,
                    var: None,
                    group: 0,
                    extra_uniq: Vec::new(),
                });
                uniq_lists.push(uniq.clone());
                m.orig.push(Move::Expand {
                    edge: m.edges.len() - 1,
                    from_u: true,
                    into: *to_bound,
                });
            }
            Plan::VarExpand {
                from,
                rels,
                to,
                to_bound,
                types,
                dir,
                min,
                max,
                to_labels,
                uniq,
                ..
            } => {
                if !known(&m, *from) {
                    return None;
                }
                if *to_bound {
                    if !known(&m, *to) {
                        return None;
                    }
                } else {
                    if known(&m, *to) {
                        return None;
                    }
                    m.nodes.push(NodeInfo {
                        slot: *to,
                        labels: to_labels.0.clone(),
                        id: None,
                    });
                }
                m.edges.push(Edge {
                    u: *from,
                    v: *to,
                    rel: *rels,
                    types: types.clone(),
                    dir: *dir,
                    var: Some((*min, *max)),
                    group: 0,
                    extra_uniq: Vec::new(),
                });
                uniq_lists.push(uniq.clone());
                m.orig.push(Move::Expand {
                    edge: m.edges.len() - 1,
                    from_u: true,
                    into: *to_bound,
                });
            }
            Plan::Filter { pred, .. } => {
                let mut cs = Vec::new();
                conjuncts(pred.clone(), &mut cs);
                for c in cs {
                    let deps = if is_pure(&c) { slots_read(&c) } else { None };
                    m.filters.push((c, deps));
                }
            }
            Plan::PathBuild { .. } => m.post.push(op.clone()),
            _ => return None,
        }
    }
    // Clause groups from the original uniqueness lists.
    let n = m.edges.len();
    let mut parent: Vec<usize> = (0..n).collect();
    for (i, list) in uniq_lists.iter().enumerate() {
        for s in list {
            match m.edges.iter().position(|e| e.rel == *s) {
                Some(j) => {
                    let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                    parent[a] = b;
                }
                None => m.edges[i].extra_uniq.push(*s),
            }
        }
    }
    for (i, e) in m.edges.iter_mut().enumerate().take(n) {
        e.group = find(&mut parent, i);
    }
    Some(m)
}

#[derive(Clone)]
struct State<'a> {
    est: Est<'a>,
    bound: Slots,
    placed: Vec<bool>,
    node_bound: Vec<bool>,
    attached: Vec<bool>,
    rows: f64,
    cost: f64,
    moves: Vec<Move>,
}

impl<'a> State<'a> {
    fn new(model: &Model, est: Est<'a>) -> Self {
        Self {
            est,
            bound: model.base_out.clone(),
            placed: vec![false; model.edges.len()],
            node_bound: vec![false; model.nodes.len()],
            attached: vec![false; model.filters.len()],
            rows: 1.0,
            cost: 0.0,
            moves: Vec::new(),
        }
    }

    fn is_bound(&self, slot: usize) -> bool {
        self.bound.contains(&slot)
    }

    /// Selectivity of every filter that became applicable; marks them attached.
    fn newly_applicable(&mut self, model: &Model) -> (f64, Vec<usize>) {
        let mut sel = 1.0;
        let mut which = Vec::new();
        for (i, (c, deps)) in model.filters.iter().enumerate() {
            if self.attached[i] {
                continue;
            }
            if let Some(d) = deps
                && d.iter().all(|s| self.bound.contains(s))
            {
                sel *= self.est.sel(c).clamp(1e-9, 1.0);
                self.attached[i] = true;
                which.push(i);
            }
        }
        (sel, which)
    }

    fn bind_node(&mut self, model: &Model, idx: usize) {
        let n = &model.nodes[idx];
        self.bound.insert(n.slot);
        self.node_bound[idx] = true;
        if !n.labels.is_empty() {
            self.est.labels.insert(n.slot, n.labels.clone());
        }
    }

    fn labels_of(&self, slot: usize) -> Vec<String> {
        self.est.labels.get(&slot).cloned().unwrap_or_default()
    }
}

fn node_of(model: &Model, slot: usize) -> Option<usize> {
    model.nodes.iter().position(|n| n.slot == slot)
}

/// Applies a move to the state, updating rows and cost.
fn apply(model: &Model, cx: &OptCx<'_>, st: &mut State<'_>, mv: Move) {
    match mv {
        Move::Scan(idx) => {
            let node = &model.nodes[idx];
            let in_rows = st.rows;
            let label_rows = if node.id.is_some() {
                1.0
            } else {
                st.est.scan_rows(&LabelSel(node.labels.clone())).max(0.0)
            };
            st.bind_node(model, idx);
            let avail_before: Slots = st
                .bound
                .iter()
                .copied()
                .filter(|s| *s != node.slot)
                .collect();
            let (sel, which) = st.newly_applicable(model);
            let mut access_cost = label_rows.max(1.0);
            if node.id.is_none() {
                let cs: Vec<PExpr> = which.iter().map(|&i| model.filters[i].0.clone()).collect();
                if let Some((c, _)) = best_index_access(
                    cx,
                    node.slot,
                    &LabelSel(node.labels.clone()),
                    &cs,
                    &avail_before,
                ) {
                    access_cost = access_cost.min(c);
                }
            } else {
                access_cost = 1.0;
            }
            st.cost += in_rows * access_cost;
            st.rows = in_rows * label_rows * sel;
        }
        Move::Expand { edge, from_u, into } => {
            let e = &model.edges[edge];
            st.placed[edge] = true;
            let (x, y) = if from_u { (e.u, e.v) } else { (e.v, e.u) };
            let dir = if from_u { e.dir } else { e.dir.flip() };
            let in_rows = st.rows;
            let (lx, ly) = (st.labels_of(x), st.labels_of(y));
            let (fanout, visited) = if into {
                let deg_xy = st.est.degree(&e.types, dir, &lx, &ly);
                let deg_yx = st.est.degree(&e.types, dir.flip(), &ly, &lx);
                let pop = match ly.first() {
                    Some(l) => st.est.st.label_nodes(l),
                    None => st.est.st.nodes(),
                }
                .max(1.0);
                (
                    (deg_xy / pop).min(1.0),
                    // Checked from the end with the smaller degree.
                    deg_xy.min(deg_yx),
                )
            } else {
                match e.var {
                    None => {
                        let d = st.est.degree(&e.types, dir, &lx, &ly);
                        (d, d)
                    }
                    Some((min, max)) => {
                        let d = st.est.degree(&e.types, dir, &lx, &[]);
                        let hi = max.unwrap_or(6).min(8);
                        let (mut reach, mut layer) = (0.0, 1.0f64);
                        for k in 0..=hi {
                            if k >= min {
                                reach += layer;
                            }
                            layer = (layer * d).min(1e12);
                        }
                        (reach, reach)
                    }
                }
            };
            st.cost += in_rows * (visited + 0.05);
            if !into && let Some(idx) = node_of(model, y) {
                // A first binding applies the node's labels.
                let share = match model.nodes[idx].labels.first() {
                    Some(l) if e.var.is_none() => {
                        // The degree between the two labels already accounts for it.
                        let _ = l;
                        1.0
                    }
                    Some(l) => st.est.st.label_nodes(l) / st.est.st.nodes().max(1.0),
                    None => 1.0,
                };
                st.rows = in_rows * fanout * share;
                st.bind_node(model, idx);
            } else {
                st.rows = in_rows * fanout;
            }
            st.bound.insert(e.rel);
            let (sel, _) = st.newly_applicable(model);
            st.rows *= sel;
        }
    }
    st.moves.push(mv);
}

fn components_attached(model: &Model) -> HashMap<usize, bool> {
    // slot -> does its connected component contain a slot bound outside the region
    let mut parent: HashMap<usize, usize> = HashMap::new();
    fn root(p: &mut HashMap<usize, usize>, x: usize) -> usize {
        let mut r = x;
        while let Some(&n) = p.get(&r) {
            if n == r {
                break;
            }
            r = n;
        }
        p.entry(r).or_insert(r);
        r
    }
    for e in &model.edges {
        let (a, b) = (root(&mut parent, e.u), root(&mut parent, e.v));
        parent.insert(a, b);
    }
    let mut attached: HashMap<usize, bool> = HashMap::new();
    let slots: Vec<usize> = model
        .nodes
        .iter()
        .map(|n| n.slot)
        .chain(model.base_out.iter().copied())
        .collect();
    for &s in &slots {
        let r = root(&mut parent, s);
        let e = attached.entry(r).or_insert(false);
        if model.base_out.contains(&s) {
            *e = true;
        }
    }
    slots
        .into_iter()
        .map(|s| {
            let r = root(&mut parent, s);
            (s, attached[&r])
        })
        .collect()
}

fn next_moves(model: &Model, st: &State<'_>, comp: &HashMap<usize, bool>) -> Vec<Move> {
    let mut out = Vec::new();
    for (i, e) in model.edges.iter().enumerate() {
        if st.placed[i] {
            continue;
        }
        let (bu, bv) = (st.is_bound(e.u), st.is_bound(e.v));
        let id_only = |slot: usize| {
            node_of(model, slot)
                .and_then(|n| model.nodes[n].id.as_ref())
                .is_some()
        };
        if e.u == e.v {
            if bu {
                out.push(Move::Expand {
                    edge: i,
                    from_u: true,
                    into: true,
                });
            }
        } else if bu && bv {
            out.push(Move::Expand {
                edge: i,
                from_u: true,
                into: true,
            });
        } else if bu {
            if !id_only(e.v) {
                out.push(Move::Expand {
                    edge: i,
                    from_u: true,
                    into: false,
                });
            }
        } else if bv && e.var.is_none() && !id_only(e.u) {
            out.push(Move::Expand {
                edge: i,
                from_u: false,
                into: false,
            });
        }
    }
    let unbound_with_edges: Vec<usize> = (0..model.nodes.len())
        .filter(|&n| !st.node_bound[n])
        .filter(|&n| {
            model.edges.iter().enumerate().any(|(i, e)| {
                !st.placed[i] && (e.u == model.nodes[n].slot || e.v == model.nodes[n].slot)
            })
        })
        .collect();
    if out.is_empty() {
        out.extend(unbound_with_edges.iter().map(|&n| Move::Scan(n)));
        if out.is_empty()
            && let Some(n) = (0..model.nodes.len()).find(|&n| !st.node_bound[n])
        {
            out.push(Move::Scan(n));
        }
    } else if st.moves.is_empty() {
        // A free choice of start for components not attached to anything bound.
        out.extend(
            unbound_with_edges
                .iter()
                .filter(|&&n| !comp.get(&model.nodes[n].slot).copied().unwrap_or(false))
                .map(|&n| Move::Scan(n)),
        );
    }
    out
}

fn done(st: &State<'_>) -> bool {
    st.placed.iter().all(|p| *p) && st.node_bound.iter().all(|b| *b)
}

fn search<'a>(
    model: &Model,
    cx: &OptCx<'_>,
    st: State<'a>,
    comp: &HashMap<usize, bool>,
    best: &mut Option<State<'a>>,
    exhaustive: bool,
) {
    if best.as_ref().is_some_and(|b| st.cost >= b.cost) {
        return;
    }
    if done(&st) {
        *best = Some(st);
        return;
    }
    let moves = next_moves(model, &st, comp);
    if moves.is_empty() {
        return; // cannot be completed (should not happen for models we accept)
    }
    if exhaustive {
        for mv in moves {
            let mut next = st.clone();
            apply(model, cx, &mut next, mv);
            search(model, cx, next, comp, best, true);
        }
    } else {
        // Greedy: the move with the smallest cost so far, earliest on ties.
        let mut pick: Option<State<'a>> = None;
        for mv in moves {
            let mut next = st.clone();
            apply(model, cx, &mut next, mv);
            if pick.as_ref().is_none_or(|p| next.cost < p.cost * 0.999) {
                pick = Some(next);
            }
        }
        if let Some(p) = pick {
            search(model, cx, p, comp, best, false);
        }
    }
}

fn flip_if(dir: ExpandDir, flip: bool) -> ExpandDir {
    if flip { dir.flip() } else { dir }
}

fn rebuild(base: Plan, model: &Model, cx: &OptCx<'_>, moves: &[Move]) -> Plan {
    let mut plan = base;
    let mut bound = model.base_out.clone();
    let mut node_bound = vec![false; model.nodes.len()];
    let mut attached = vec![false; model.filters.len()];
    let mut placed_rels: Vec<(usize, usize)> = Vec::new(); // (group, rel slot)
    let attach = |plan: Plan, bound: &Slots, attached: &mut Vec<bool>| -> Plan {
        let mut plan = plan;
        for (i, (c, deps)) in model.filters.iter().enumerate() {
            if attached[i] {
                continue;
            }
            if let Some(d) = deps
                && d.iter().all(|s| bound.contains(s))
            {
                attached[i] = true;
                plan = Plan::Filter {
                    input: Box::new(plan),
                    pred: c.clone(),
                };
            }
        }
        plan
    };
    let _ = cx;
    for mv in moves {
        match *mv {
            Move::Scan(idx) => {
                let n = &model.nodes[idx];
                plan = match &n.id {
                    Some(id) => Plan::IdSeek {
                        input: Box::new(plan),
                        slot: n.slot,
                        id: id.clone(),
                        labels: LabelSel(n.labels.clone()),
                    },
                    None => Plan::NodeScan {
                        input: Box::new(plan),
                        slot: n.slot,
                        labels: LabelSel(n.labels.clone()),
                    },
                };
                bound.insert(n.slot);
                node_bound[idx] = true;
            }
            Move::Expand { edge, from_u, into } => {
                let e = &model.edges[edge];
                let (x, y) = if from_u { (e.u, e.v) } else { (e.v, e.u) };
                let dir = flip_if(e.dir, !from_u);
                let mut uniq: Vec<usize> = placed_rels
                    .iter()
                    .filter(|(g, _)| *g == e.group)
                    .map(|(_, r)| *r)
                    .collect();
                uniq.extend(e.extra_uniq.iter().copied());
                let to_labels = if into {
                    LabelSel(Vec::new())
                } else {
                    node_of(model, y)
                        .map(|n| LabelSel(model.nodes[n].labels.clone()))
                        .unwrap_or_default()
                };
                plan = match e.var {
                    None => Plan::Expand {
                        input: Box::new(plan),
                        from: x,
                        rel: e.rel,
                        to: y,
                        to_bound: into,
                        types: e.types.clone(),
                        dir,
                        to_labels,
                        uniq,
                        tuple: false,
                    },
                    Some((min, max)) => Plan::VarExpand {
                        input: Box::new(plan),
                        from: x,
                        rels: e.rel,
                        to: y,
                        to_bound: into,
                        types: e.types.clone(),
                        dir,
                        min,
                        max,
                        to_labels,
                        uniq,
                    },
                };
                placed_rels.push((e.group, e.rel));
                bound.insert(e.rel);
                if !into && let Some(n) = node_of(model, y) {
                    bound.insert(y);
                    node_bound[n] = true;
                }
            }
        }
        plan = attach(plan, &bound, &mut attached);
    }
    // Path construction, then the predicates that read a path, then whatever nothing could
    // place (opaque or impure predicates).
    for post in &model.post {
        if let Plan::PathBuild { slot, .. } = post {
            bound.insert(*slot);
        }
        plan = set_input(post.clone(), plan);
    }
    plan = attach(plan, &bound, &mut attached);
    for (i, (c, _)) in model.filters.iter().enumerate() {
        if !attached[i] {
            plan = Plan::Filter {
                input: Box::new(plan),
                pred: c.clone(),
            };
        }
    }
    plan
}

fn rebuild_original(base: Plan, ops: Vec<Plan>) -> Plan {
    ops.into_iter().fold(base, |plan, op| set_input(op, plan))
}

fn reorder_region(top: Plan, cx: &OptCx<'_>, arg: &Slots) -> Plan {
    // Peel the region off, top first.
    let mut ops: Vec<Plan> = Vec::new();
    let mut cur = top;
    while is_region_op(&cur) {
        let (node, input) = split_input(cur);
        ops.push(node);
        cur = input;
    }
    ops.reverse(); // bottom first
    let base = walk(cur, cx, arg);
    let base_out = outputs(&base, arg);

    let has_edges = ops
        .iter()
        .any(|o| matches!(o, Plan::Expand { .. } | Plan::VarExpand { .. }));
    if !has_edges {
        return rebuild_original(base, ops);
    }
    let Some(model) = build_model(&ops, &base_out) else {
        return rebuild_original(base, ops);
    };
    let est = Est::new(cx.st);
    let comp = components_attached(&model);

    // Cost of the written order under the same model.
    let mut orig_state = State::new(&model, est.clone());
    for mv in &model.orig {
        apply(&model, cx, &mut orig_state, *mv);
    }
    let orig_cost = orig_state.cost;

    let mut best: Option<State<'_>> = None;
    let exhaustive = model.edges.len() <= EXHAUSTIVE_EDGES;
    search(
        &model,
        cx,
        State::new(&model, est),
        &comp,
        &mut best,
        exhaustive,
    );
    match best {
        Some(b) if b.cost < orig_cost * ADOPT_BELOW && b.moves != model.orig => {
            cx.note(format!(
                "re-planned a pattern of {} relationship(s): est. cost {:.0} -> {:.0}",
                model.edges.len(),
                orig_cost,
                b.cost
            ));
            rebuild(base, &model, cx, &b.moves)
        }
        _ => rebuild_original(base, ops),
    }
}
