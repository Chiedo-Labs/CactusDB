//! Physical operators. Each pulls batches from its input and pushes a batch downstream.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use super::agg;
use super::batch::{BATCH, Batch, Col, NULL_NODE};
use super::ctl::QueryCtl;
use super::eval::{BatchRow, EvalCtx, PExpr, RowSrc, eval, eval_col, eval_pred};
use super::join;
use super::plan::{ExpandDir, LabelSel, PathRel, Plan, TypeSel};
use super::val::{PathVal, Val};
use crate::error::{Error, Result};
use crate::store::{Dir, Graph, RelRef};

/// What a statement changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueryStats {
    /// Nodes created.
    pub nodes_created: u64,
    /// Relationships created.
    pub relationships_created: u64,
    /// Property values written (null values are not stored and not counted). Overwriting a value
    /// counts once here and once in `properties_removed`, as the openCypher TCK defines it.
    pub properties_set: u64,
    /// Labels that no node carried before the statement and some node carries after it.
    pub labels_added: u64,
    /// Nodes deleted.
    pub nodes_deleted: u64,
    /// Relationships deleted.
    pub relationships_deleted: u64,
    /// Property values removed, overwritten, or lost because their node or relationship was
    /// deleted.
    pub properties_removed: u64,
    /// Labels that some node carried before the statement and no node carries after it.
    pub labels_removed: u64,
    /// Indexes created (a uniqueness constraint's backing index is not counted).
    pub indexes_added: u64,
    /// Indexes dropped.
    pub indexes_removed: u64,
    /// Constraints created.
    pub constraints_added: u64,
    /// Constraints dropped.
    pub constraints_removed: u64,
}

impl QueryStats {
    /// `true` if the statement changed nothing.
    pub fn is_empty(&self) -> bool {
        *self == QueryStats::default()
    }
}

pub(crate) struct Ctx<'a> {
    pub graph: &'a Graph,
    pub params: &'a HashMap<String, Val>,
    pub ctl: &'a QueryCtl,
    /// Stack of outer batches for `Argument` operators.
    pub args: RefCell<Vec<Batch>>,
}

impl<'a> Ctx<'a> {
    pub(crate) fn ev(&self) -> EvalCtx<'a> {
        EvalCtx {
            graph: self.graph,
            params: self.params,
            ctl: self.ctl,
        }
    }
}

pub(crate) trait Op {
    /// The next non-empty batch, or `None` when exhausted.
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>>;
}

pub(crate) fn drain(op: &mut dyn Op, cx: &Ctx<'_>) -> Result<Vec<Batch>> {
    let mut out = Vec::new();
    while let Some(b) = op.next(cx)? {
        cx.ctl.check()?;
        out.push(b);
    }
    Ok(out)
}

/// Runs a sub-plan for one outer row. `width` outer slots are visible to the sub-plan.
pub(crate) fn run_subplan(
    plan: &Plan,
    width: usize,
    row: &dyn RowSrc,
    cx: &EvalCtx<'_>,
) -> Result<Vec<Batch>> {
    let cols = (0..width)
        .map(|s| Arc::new(Col::from_vals(vec![row.get(s)])))
        .collect();
    let sub = Ctx {
        graph: cx.graph,
        params: cx.params,
        ctl: cx.ctl,
        args: RefCell::new(vec![Batch::new(cols, 1)]),
    };
    let mut op = build(plan, &sub)?;
    drain(&mut *op, &sub)
}

pub(crate) struct Resolved {
    pub ids: Vec<u32>,
    pub impossible: bool,
}

pub(crate) fn resolve_labels(g: &Graph, l: &LabelSel) -> Resolved {
    let mut ids = Vec::new();
    for n in &l.0 {
        match g.label_id(n) {
            Some(i) => ids.push(i),
            None => {
                return Resolved {
                    ids: Vec::new(),
                    impossible: true,
                };
            }
        }
    }
    Resolved {
        ids,
        impossible: false,
    }
}

/// Resolves a type selection; `None` means "any type".
pub(crate) fn resolve_types(g: &Graph, t: &TypeSel) -> Option<Vec<u32>> {
    if t.0.is_empty() {
        return None;
    }
    Some(t.0.iter().filter_map(|n| g.rel_type_id(n)).collect())
}

fn all_types(g: &Graph, t: &Option<Vec<u32>>) -> Vec<u32> {
    match t {
        Some(v) => v.clone(),
        None => (0..g.rel_type_count() as u32).collect(),
    }
}

fn dirs_of(d: ExpandDir) -> Vec<Dir> {
    match d {
        ExpandDir::Out => vec![Dir::Out],
        ExpandDir::In => vec![Dir::In],
        ExpandDir::Both => vec![Dir::Out, Dir::In],
    }
}

pub(crate) fn build(plan: &Plan, cx: &Ctx<'_>) -> Result<Box<dyn Op>> {
    let op = build_op(plan, cx)?;
    if let Some(prof) = cx.ctl.profiler()
        && let Some(id) = prof.id_of(plan)
    {
        return Ok(Box::new(super::profile::Profiled { inner: op, id }));
    }
    Ok(op)
}

fn build_op(plan: &Plan, cx: &Ctx<'_>) -> Result<Box<dyn Op>> {
    let b = |p: &Plan| build(p, cx);
    Ok(match plan {
        Plan::Unit => Box::new(Once(Some(Batch::unit()))),
        Plan::Empty => Box::new(Once(None)),
        Plan::Argument => {
            let arg = cx.args.borrow().last().cloned();
            Box::new(Once(arg))
        }
        Plan::Materialized(batches) => {
            Box::new(Replay(batches.iter().cloned().collect::<VecDeque<_>>()))
        }
        Plan::NodeScan {
            input,
            slot,
            labels,
        } => {
            let r = resolve_labels(cx.graph, labels);
            Box::new(NodeScan::new(b(input)?, *slot, r))
        }
        Plan::IdSeek {
            input,
            slot,
            id,
            labels,
        } => Box::new(IdSeek {
            input: b(input)?,
            slot: *slot,
            id: id.clone(),
            labels: resolve_labels(cx.graph, labels),
        }),
        Plan::IndexSeek {
            input,
            slot,
            labels,
            access,
        } => {
            let resolved = resolve_labels(cx.graph, labels);
            Box::new(super::indexops::IndexSeekOp::new(
                b(input)?,
                *slot,
                resolved,
                access.clone(),
                cx.graph,
            )?)
        }
        Plan::Expand {
            input,
            from,
            rel,
            to,
            to_bound,
            types,
            dir,
            to_labels,
            uniq,
            tuple,
        } => Box::new(Expand {
            tuple: *tuple,
            input: b(input)?,
            from: *from,
            rel: *rel,
            to: *to,
            to_bound: *to_bound,
            types: all_types(cx.graph, &resolve_types(cx.graph, types)),
            dirs: dirs_of(*dir),
            both: *dir == ExpandDir::Both,
            labels: resolve_labels(cx.graph, to_labels),
            uniq: uniq.clone(),
        }),
        Plan::VarExpand {
            input,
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
        } => Box::new(VarExpand {
            input: b(input)?,
            from: *from,
            rels: *rels,
            to: *to,
            to_bound: *to_bound,
            types: all_types(cx.graph, &resolve_types(cx.graph, types)),
            dirs: dirs_of(*dir),
            both: *dir == ExpandDir::Both,
            min: *min,
            max: *max,
            labels: resolve_labels(cx.graph, to_labels),
            uniq: uniq.clone(),
        }),
        Plan::ShortestPath {
            input,
            from,
            to,
            path,
            types,
            dir,
            min,
            max,
            all,
        } => Box::new(ShortestPath {
            input: b(input)?,
            from: *from,
            to: *to,
            path: *path,
            types: all_types(cx.graph, &resolve_types(cx.graph, types)),
            dirs: dirs_of(*dir),
            both: *dir == ExpandDir::Both,
            min: *min,
            max: *max,
            all: *all,
        }),
        Plan::PathBuild {
            input,
            slot,
            start,
            rels,
            reverse,
        } => Box::new(PathBuild {
            input: b(input)?,
            slot: *slot,
            start: *start,
            rels: rels.clone(),
            reverse: *reverse,
        }),
        Plan::Filter { input, pred } => Box::new(Filter {
            input: b(input)?,
            pred: pred.clone(),
        }),
        Plan::Extend { input, exprs } => Box::new(Extend {
            input: b(input)?,
            exprs: exprs.clone(),
        }),
        Plan::Project { input, exprs } => Box::new(Project {
            input: b(input)?,
            exprs: exprs.clone(),
        }),
        Plan::Aggregate { input, keys, aggs } => {
            Box::new(agg::Aggregate::new(b(input)?, keys.clone(), aggs.clone()))
        }
        Plan::Distinct { input, width } => Box::new(agg::Distinct::new(b(input)?, *width)),
        Plan::Sort { input, keys, top } => {
            Box::new(agg::Sort::new(b(input)?, keys.clone(), top.clone()))
        }
        Plan::SkipLimit { input, skip, limit } => {
            Box::new(agg::SkipLimit::new(b(input)?, skip.clone(), limit.clone()))
        }
        Plan::Unwind { input, list, slot } => Box::new(Unwind {
            input: b(input)?,
            list: list.clone(),
            slot: *slot,
        }),
        Plan::Apply {
            left,
            right,
            optional,
            origin,
        } => Box::new(join::Apply::new(
            b(left)?,
            (**right).clone(),
            *optional,
            *origin,
        )),
        Plan::Cartesian { left, right, split } => {
            Box::new(join::Cartesian::new(b(left)?, b(right)?, *split))
        }
        Plan::HashJoin {
            left,
            right,
            split,
            lkeys,
            rkeys,
        } => Box::new(join::HashJoin::new(
            b(left)?,
            b(right)?,
            *split,
            lkeys.clone(),
            rkeys.clone(),
        )),
        Plan::Union { inputs } => {
            let ops = inputs
                .iter()
                .map(|p| build(p, cx))
                .collect::<Result<Vec<_>>>()?;
            Box::new(join::Union {
                inputs: ops.into_iter().collect(),
                cur: 0,
            })
        }
        Plan::Call { .. } => return Err(Error::Unsupported("CALL")),
        Plan::Create { .. }
        | Plan::Set { .. }
        | Plan::Remove { .. }
        | Plan::Delete { .. }
        | Plan::Merge { .. } => {
            unreachable!("write clauses are executed before operators are built")
        }
    })
}

struct Once(Option<Batch>);

impl Op for Once {
    fn next(&mut self, _cx: &Ctx<'_>) -> Result<Option<Batch>> {
        Ok(self.0.take())
    }
}

struct Replay(VecDeque<Batch>);

impl Op for Replay {
    fn next(&mut self, _cx: &Ctx<'_>) -> Result<Option<Batch>> {
        Ok(self.0.pop_front())
    }
}

/// Gathers every input column at `idx` (constants stay constant).
fn gather_all(b: &Batch, idx: &[u32]) -> Vec<Arc<Col>> {
    b.cols
        .iter()
        .map(|c| {
            if matches!(**c, Col::Const(_)) {
                c.clone()
            } else {
                Arc::new(c.gather(idx))
            }
        })
        .collect()
}

pub(crate) fn out_batch(b: &Batch, idx: &[u32], sets: Vec<(usize, Col)>) -> Batch {
    let mut out = Batch::new(gather_all(b, idx), idx.len());
    for (slot, col) in sets {
        out.set_col(slot, col);
    }
    out
}

struct NodeScan {
    input: Box<dyn Op>,
    slot: usize,
    labels: Resolved,
    nodes: Option<Vec<u64>>,
    cur: Option<(Batch, Vec<u32>)>,
    ri: usize,
    ni: usize,
}

impl NodeScan {
    fn new(input: Box<dyn Op>, slot: usize, labels: Resolved) -> Self {
        Self {
            input,
            slot,
            labels,
            nodes: None,
            cur: None,
            ri: 0,
            ni: 0,
        }
    }

    fn load(&mut self, g: &Graph, ctl: &QueryCtl) {
        if self.nodes.is_some() {
            return;
        }
        let nodes: Vec<u64> = if self.labels.impossible {
            Vec::new()
        } else if self.labels.ids.is_empty() {
            if g.nodes_dense() {
                (0..g.node_high_water()).collect()
            } else {
                g.live_nodes().collect()
            }
        } else {
            let first = *self
                .labels
                .ids
                .iter()
                .min_by_key(|l| g.label_count(**l))
                .unwrap();
            g.label_members(first)
                .filter(|&n| self.labels.ids.iter().all(|&l| g.node_has_label(n, l)))
                .collect()
        };
        ctl.hit(nodes.len());
        self.nodes = Some(nodes);
    }
}

impl Op for NodeScan {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        self.load(cx.graph, cx.ctl);
        let nodes_len = self.nodes.as_ref().map_or(0, Vec::len);
        loop {
            if self.cur.is_none() {
                match self.input.next(cx)? {
                    None => return Ok(None),
                    Some(b) => {
                        let rows = b.rows();
                        self.cur = Some((b, rows));
                        self.ri = 0;
                        self.ni = 0;
                    }
                }
            }
            let (b, rows) = self.cur.as_ref().unwrap();
            if self.ri >= rows.len() || nodes_len == 0 {
                self.cur = None;
                continue;
            }
            cx.ctl.check()?;
            let nodes = self.nodes.as_ref().unwrap();
            let mut idx = Vec::new();
            let mut ids = Vec::new();
            while self.ri < rows.len() && idx.len() < BATCH {
                let take = (BATCH - idx.len()).min(nodes_len - self.ni);
                idx.extend(std::iter::repeat_n(rows[self.ri], take));
                ids.extend_from_slice(&nodes[self.ni..self.ni + take]);
                self.ni += take;
                if self.ni == nodes_len {
                    self.ni = 0;
                    self.ri += 1;
                }
            }
            return Ok(Some(out_batch(b, &idx, vec![(self.slot, Col::Node(ids))])));
        }
    }
}

struct IdSeek {
    input: Box<dyn Op>,
    slot: usize,
    id: PExpr,
    labels: Resolved,
}

impl Op for IdSeek {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        let ev = cx.ev();
        while let Some(b) = self.input.next(cx)? {
            let mut idx = Vec::new();
            let mut ids = Vec::new();
            cx.ctl.hit(b.active_len());
            if !self.labels.impossible {
                for r in b.rows() {
                    if let Val::Int(i) = eval(
                        &self.id,
                        &BatchRow {
                            b: &b,
                            row: r as usize,
                        },
                        &ev,
                    )? && i >= 0
                        && cx.graph.node_exists(i as u64)
                        && self
                            .labels
                            .ids
                            .iter()
                            .all(|&l| cx.graph.node_has_label(i as u64, l))
                    {
                        idx.push(r);
                        ids.push(i as u64);
                    }
                }
            }
            if !idx.is_empty() {
                return Ok(Some(out_batch(&b, &idx, vec![(self.slot, Col::Node(ids))])));
            }
        }
        Ok(None)
    }
}

/// Relationships bound in `uniq` slots of one row.
fn bound_rels(b: &Batch, row: usize, uniq: &[usize]) -> Vec<RelRef> {
    let mut out = Vec::new();
    for &s in uniq {
        match b.get(s, row) {
            Val::Rel(r) => out.push(r),
            Val::List(l) => out.extend(
                l.iter()
                    .filter_map(|v| if let Val::Rel(r) = v { Some(*r) } else { None }),
            ),
            _ => {}
        }
    }
    out
}

struct Expand {
    tuple: bool,
    input: Box<dyn Op>,
    from: usize,
    rel: usize,
    to: usize,
    to_bound: bool,
    types: Vec<u32>,
    dirs: Vec<Dir>,
    both: bool,
    labels: Resolved,
    uniq: Vec<usize>,
}

impl Op for Expand {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        if self.labels.impossible {
            // Still drain nothing: no row can match.
            return Ok(None);
        }
        let g = cx.graph;
        while let Some(b) = self.input.next(cx)? {
            let rows = b.rows();
            let sources: Vec<(u32, u64)> = rows
                .iter()
                .filter_map(|&r| match b.get(self.from, r as usize) {
                    Val::Node(n) => Some((r, n)),
                    _ => None,
                })
                .collect();
            let (mut idx, mut dsts, mut rels) = (Vec::new(), Vec::new(), Vec::new());
            let mask = self.labels.ids.first().copied();
            let mut visited = 0usize;
            if self.tuple {
                // Small frontier: walk the CSR view row by row instead of paying for a matrix
                // product per batch.
                for (n, &(row, src)) in sources.iter().enumerate() {
                    if n % 256 == 0 {
                        cx.ctl.check()?;
                    }
                    for &ty in &self.types {
                        for &dir in &self.dirs {
                            for (dst, rel) in g.neighbors(ty, dir, src)? {
                                visited += 1;
                                if self.both && dir == Dir::In && src == dst {
                                    continue;
                                }
                                if !self.uniq.is_empty()
                                    && bound_rels(&b, row as usize, &self.uniq).contains(&rel)
                                {
                                    continue;
                                }
                                if self.to_bound {
                                    match b.get(self.to, row as usize) {
                                        Val::Node(t) if t == dst => {}
                                        _ => continue,
                                    }
                                }
                                if self.labels.ids.iter().any(|&l| !g.node_has_label(dst, l)) {
                                    continue;
                                }
                                idx.push(row);
                                dsts.push(dst);
                                rels.push(rel);
                            }
                        }
                    }
                }
                cx.ctl.check_transient(idx.len() * 40)?;
            }
            for chunk in sources.chunks(BATCH).filter(|_| !self.tuple) {
                cx.ctl.check()?;
                let srcs: Vec<u64> = chunk.iter().map(|c| c.1).collect();
                for &ty in &self.types {
                    for &dir in &self.dirs {
                        for (pos, dst, rel) in g.expand(ty, dir, &srcs, mask)? {
                            visited += 1;
                            let (row, src) = chunk[pos];
                            if self.both && dir == Dir::In && src == dst {
                                continue;
                            }
                            if !self.uniq.is_empty()
                                && bound_rels(&b, row as usize, &self.uniq).contains(&rel)
                            {
                                continue;
                            }
                            if self.to_bound {
                                match b.get(self.to, row as usize) {
                                    Val::Node(n) if n == dst => {}
                                    _ => continue,
                                }
                            }
                            if self
                                .labels
                                .ids
                                .iter()
                                .skip(1)
                                .any(|&l| !g.node_has_label(dst, l))
                            {
                                continue;
                            }
                            idx.push(row);
                            dsts.push(dst);
                            rels.push(rel);
                        }
                    }
                }
                cx.ctl.check_transient(idx.len() * 40)?;
            }
            cx.ctl.hit(visited);
            if idx.is_empty() {
                continue;
            }
            let mut sets = vec![(self.rel, Col::Rel(rels))];
            if !self.to_bound {
                sets.push((self.to, Col::Node(dsts)));
            }
            return Ok(Some(out_batch(&b, &idx, sets)));
        }
        Ok(None)
    }
}

struct VarExpand {
    input: Box<dyn Op>,
    from: usize,
    rels: usize,
    to: usize,
    to_bound: bool,
    types: Vec<u32>,
    dirs: Vec<Dir>,
    both: bool,
    min: u64,
    max: Option<u64>,
    labels: Resolved,
    uniq: Vec<usize>,
}

impl VarExpand {
    fn neighbors(&self, g: &Graph, node: u64) -> Result<Vec<(u64, RelRef)>> {
        let mut out = Vec::new();
        for &ty in &self.types {
            for &dir in &self.dirs {
                for (dst, rel) in g.neighbors(ty, dir, node)? {
                    if self.both && dir == Dir::In && dst == node {
                        continue;
                    }
                    out.push((dst, rel));
                }
            }
        }
        Ok(out)
    }
}

impl Op for VarExpand {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        if self.labels.impossible {
            return Ok(None);
        }
        let g = cx.graph;
        while let Some(b) = self.input.next(cx)? {
            let (mut idx, mut dsts, mut lists) = (Vec::new(), Vec::new(), Vec::new());
            let mut bytes = 0usize;
            for row in b.rows() {
                let Val::Node(start) = b.get(self.from, row as usize) else {
                    continue;
                };
                let used: HashSet<RelRef> = bound_rels(&b, row as usize, &self.uniq)
                    .into_iter()
                    .collect();
                let bound_to = if self.to_bound {
                    match b.get(self.to, row as usize) {
                        Val::Node(n) => Some(n),
                        _ => continue,
                    }
                } else {
                    None
                };
                let mut path: Vec<RelRef> = Vec::new();
                let emit = |path: &[RelRef],
                            node: u64,
                            idx: &mut Vec<u32>,
                            dsts: &mut Vec<u64>,
                            lists: &mut Vec<Val>|
                 -> usize {
                    if bound_to.is_some_and(|t| t != node) {
                        return 0;
                    }
                    if self.labels.ids.iter().any(|&l| !g.node_has_label(node, l)) {
                        return 0;
                    }
                    idx.push(row);
                    dsts.push(node);
                    lists.push(Val::list(path.iter().map(|r| Val::Rel(*r)).collect()));
                    64 + path.len() * 40
                };
                if self.min == 0 {
                    bytes += emit(&path, start, &mut idx, &mut dsts, &mut lists);
                }
                if self.max == Some(0) {
                    continue;
                }
                let mut stack: Vec<(Vec<(u64, RelRef)>, usize)> =
                    vec![(self.neighbors(g, start)?, 0)];
                while let Some(top) = stack.last_mut() {
                    cx.ctl.tick()?;
                    if top.1 >= top.0.len() {
                        stack.pop();
                        path.pop();
                        continue;
                    }
                    let (dst, rel) = top.0[top.1];
                    top.1 += 1;
                    if used.contains(&rel) || path.contains(&rel) {
                        continue;
                    }
                    path.push(rel);
                    let depth = path.len() as u64;
                    if depth >= self.min {
                        bytes += emit(&path, dst, &mut idx, &mut dsts, &mut lists);
                        if bytes > (1 << 20) {
                            cx.ctl.check_transient(bytes)?;
                        }
                    }
                    if self.max.is_none_or(|m| depth < m) {
                        let next = self.neighbors(g, dst)?;
                        stack.push((next, 0));
                    } else {
                        path.pop();
                    }
                }
            }
            cx.ctl.check_transient(bytes)?;
            if idx.is_empty() {
                continue;
            }
            let mut sets = vec![(self.rels, Col::Any(lists))];
            if !self.to_bound {
                sets.push((self.to, Col::Node(dsts)));
            }
            return Ok(Some(out_batch(&b, &idx, sets)));
        }
        Ok(None)
    }
}

struct ShortestPath {
    input: Box<dyn Op>,
    from: usize,
    to: usize,
    path: usize,
    types: Vec<u32>,
    dirs: Vec<Dir>,
    both: bool,
    min: u64,
    max: Option<u64>,
    all: bool,
}

impl ShortestPath {
    fn find(&self, cx: &Ctx<'_>, s: u64, t: u64) -> Result<Vec<PathVal>> {
        let g = cx.graph;
        if s == t {
            return Ok(if self.min == 0 {
                vec![PathVal {
                    nodes: vec![s],
                    rels: vec![],
                }]
            } else {
                Vec::new()
            });
        }
        // BFS recording every shortest-path parent.
        let mut dist: HashMap<u64, u64> = HashMap::from([(s, 0)]);
        let mut parents: HashMap<u64, Vec<(u64, RelRef)>> = HashMap::new();
        let mut frontier = vec![s];
        let mut depth = 0u64;
        'bfs: while !frontier.is_empty() && self.max.is_none_or(|m| depth < m) {
            depth += 1;
            let mut next = Vec::new();
            for &n in &frontier {
                for &ty in &self.types {
                    for &dir in &self.dirs {
                        for (dst, rel) in g.neighbors(ty, dir, n)? {
                            cx.ctl.tick()?;
                            if self.both && dir == Dir::In && dst == n {
                                continue;
                            }
                            match dist.get(&dst) {
                                None => {
                                    dist.insert(dst, depth);
                                    parents.entry(dst).or_default().push((n, rel));
                                    next.push(dst);
                                }
                                Some(&d) if d == depth => {
                                    parents.entry(dst).or_default().push((n, rel))
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            if dist.contains_key(&t) {
                break 'bfs;
            }
            frontier = next;
        }
        let Some(&d) = dist.get(&t) else {
            return Ok(Vec::new());
        };
        if d < self.min {
            return Ok(Vec::new());
        }
        // Enumerate paths back from t.
        let mut out = Vec::new();
        let mut stack: Vec<(u64, Vec<u64>, Vec<RelRef>)> = vec![(t, vec![t], vec![])];
        while let Some((n, nodes, rels)) = stack.pop() {
            cx.ctl.tick()?;
            if n == s {
                out.push(PathVal {
                    nodes: nodes.iter().rev().copied().collect(),
                    rels: rels.iter().rev().copied().collect(),
                });
                if !self.all {
                    break;
                }
                continue;
            }
            for &(p, r) in parents.get(&n).map_or(&[][..], Vec::as_slice) {
                let (mut nn, mut rr) = (nodes.clone(), rels.clone());
                nn.push(p);
                rr.push(r);
                stack.push((p, nn, rr));
            }
        }
        Ok(out)
    }
}

impl Op for ShortestPath {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        while let Some(b) = self.input.next(cx)? {
            let (mut idx, mut paths) = (Vec::new(), Vec::new());
            for row in b.rows() {
                let (Val::Node(s), Val::Node(t)) =
                    (b.get(self.from, row as usize), b.get(self.to, row as usize))
                else {
                    continue;
                };
                for p in self.find(cx, s, t)? {
                    idx.push(row);
                    paths.push(Val::Path(Arc::new(p)));
                }
            }
            if !idx.is_empty() {
                return Ok(Some(out_batch(
                    &b,
                    &idx,
                    vec![(self.path, Col::Any(paths))],
                )));
            }
        }
        Ok(None)
    }
}

struct PathBuild {
    input: Box<dyn Op>,
    slot: usize,
    start: usize,
    rels: Vec<PathRel>,
    reverse: bool,
}

impl Op for PathBuild {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        let Some(mut b) = self.input.next(cx)? else {
            return Ok(None);
        };
        let rows = b.rows();
        let mut vals = vec![Val::Null; b.len];
        for &r in &rows {
            let row = r as usize;
            let Val::Node(start) = b.get(self.start, row) else {
                continue;
            };
            let mut rels = Vec::new();
            let mut ok = true;
            for pr in &self.rels {
                match b.get(pr.slot, row) {
                    Val::Rel(x) if !pr.is_list => rels.push(x),
                    Val::List(l) if pr.is_list => {
                        rels.extend(
                            l.iter()
                                .filter_map(|v| if let Val::Rel(x) = v { Some(*x) } else { None }),
                        );
                    }
                    _ => ok = false,
                }
            }
            if !ok {
                continue;
            }
            let mut nodes = vec![start];
            let mut cur = start;
            for rel in &rels {
                let (s, d) = cx.graph.rel_endpoints(*rel);
                cur = if s == cur { d } else { s };
                nodes.push(cur);
            }
            if self.reverse {
                nodes.reverse();
                rels.reverse();
            }
            vals[row] = Val::Path(Arc::new(PathVal { nodes, rels }));
        }
        b.set_col(self.slot, Col::Any(vals));
        Ok(Some(b))
    }
}

struct Filter {
    input: Box<dyn Op>,
    pred: PExpr,
}

impl Op for Filter {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        let ev = cx.ev();
        while let Some(mut b) = self.input.next(cx)? {
            let rows = b.rows();
            let keep = eval_pred(&self.pred, &b, &rows, &ev)?;
            if keep.is_empty() {
                continue;
            }
            if keep.len() != rows.len() {
                b.sel = Some(keep);
            }
            return Ok(Some(b));
        }
        Ok(None)
    }
}

struct Extend {
    input: Box<dyn Op>,
    exprs: Vec<(usize, PExpr)>,
}

impl Op for Extend {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        let ev = cx.ev();
        let Some(b) = self.input.next(cx)? else {
            return Ok(None);
        };
        let mut b = b.compact();
        let rows: Vec<u32> = (0..b.len as u32).collect();
        for (slot, e) in &self.exprs {
            let col = eval_col(e, &b, &rows, &ev)?;
            b.cols
                .resize(b.cols.len().max(slot + 1), Arc::new(Col::null()));
            b.cols[*slot] = col;
        }
        Ok(Some(b))
    }
}

struct Project {
    input: Box<dyn Op>,
    exprs: Vec<PExpr>,
}

impl Op for Project {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        let ev = cx.ev();
        let Some(b) = self.input.next(cx)? else {
            return Ok(None);
        };
        let rows = b.rows();
        let cols = self
            .exprs
            .iter()
            .map(|e| eval_col(e, &b, &rows, &ev))
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(Batch::new(cols, rows.len())))
    }
}

struct Unwind {
    input: Box<dyn Op>,
    list: PExpr,
    slot: usize,
}

impl Op for Unwind {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        let ev = cx.ev();
        while let Some(b) = self.input.next(cx)? {
            let (mut idx, mut vals) = (Vec::new(), Vec::new());
            for r in b.rows() {
                match eval(
                    &self.list,
                    &BatchRow {
                        b: &b,
                        row: r as usize,
                    },
                    &ev,
                )? {
                    Val::Null => {}
                    Val::List(l) => {
                        cx.ctl.check_transient(l.len() * 24)?;
                        for v in l.iter() {
                            idx.push(r);
                            vals.push(v.clone());
                        }
                    }
                    other => {
                        idx.push(r);
                        vals.push(other);
                    }
                }
            }
            if !idx.is_empty() {
                return Ok(Some(out_batch(
                    &b,
                    &idx,
                    vec![(self.slot, Col::from_vals(vals))],
                )));
            }
        }
        Ok(None)
    }
}

#[allow(dead_code)]
const _: u64 = NULL_NODE;
