//! Write execution: `CREATE`, `SET`, `REMOVE`, `DELETE` and `MERGE`.
//!
//! Write clauses run *eagerly*, one clause at a time: the plan below the clause is executed to
//! completion, the clause is applied to the transaction's private working graph row by row, and the
//! clause is replaced by its (materialized) output so that the rest of the plan only reads. That
//! gives every clause a stable view of its input (no "Halloween problem": `MATCH (n) SET n.v =
//! n.v + 1` cannot see its own updates), while later clauses see everything earlier ones wrote.
//! `MERGE` is the exception inside a clause: it handles one row at a time so that a later row
//! matches what an earlier row created.
//!
//! Every change goes through [`Graph`]'s mutation methods, which record the logical mutation log
//! the transaction writes to the WAL on commit. A failing statement leaves the working graph
//! partially modified; the caller discards it (see `db`), so nothing partial is ever published.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use super::batch::{BATCH, Batch};
use super::ctl::QueryCtl;
use super::eval::{EvalCtx, PExpr, eval, live_node, live_rel};
use super::ops::{Ctx, QueryStats, build, drain};
use super::plan::{CreateItem, Plan, RemoveOp, SetOp};
use super::val::Val;
use crate::error::{Error, Result};
use crate::store::{Graph, PropValue, RelRef};

/// Tracks what a statement did so its statistics can be the *net* difference between the state
/// before and after (the openCypher TCK's definition): a node created and deleted in the same
/// statement counts for nothing, a property set twice counts once, an overwritten property counts
/// as one set and one removed.
#[derive(Default)]
pub(crate) struct Tracker {
    created_nodes: HashSet<u64>,
    created_rels: HashSet<RelRef>,
    /// Original properties of pre-existing entities, recorded the first time they are touched.
    orig_nodes: HashMap<u64, Vec<(u32, PropValue)>>,
    orig_rels: HashMap<RelRef, Vec<(u32, PropValue)>>,
    deleted_nodes: HashSet<u64>,
    deleted_rels: HashSet<RelRef>,
}

fn diff_props(orig: &[(u32, PropValue)], now: &[(u32, PropValue)], s: &mut QueryStats) {
    for (k, ov) in orig {
        match now.iter().find(|(nk, _)| nk == k) {
            None => s.properties_removed += 1,
            Some((_, nv)) if nv != ov => {
                s.properties_set += 1;
                s.properties_removed += 1;
            }
            _ => {}
        }
    }
    for (k, _) in now {
        if !orig.iter().any(|(ok, _)| ok == k) {
            s.properties_set += 1;
        }
    }
}

impl Tracker {
    fn touch_node(&mut self, g: &Graph, id: u64) {
        if !self.created_nodes.contains(&id) && !self.orig_nodes.contains_key(&id) {
            self.orig_nodes.insert(id, g.node_props(id));
        }
    }

    fn touch_rel(&mut self, g: &Graph, r: RelRef) {
        if !self.created_rels.contains(&r) && !self.orig_rels.contains_key(&r) {
            self.orig_rels.insert(r, g.rel_props(r));
        }
    }

    /// Computes the property, node and relationship counters from the net change.
    fn finish(&self, g: &Graph, s: &mut QueryStats) {
        for &n in &self.created_nodes {
            s.nodes_created += 1;
            s.properties_set += g.node_props(n).len() as u64;
        }
        for &r in &self.created_rels {
            s.relationships_created += 1;
            s.properties_set += g.rel_props(r).len() as u64;
        }
        s.nodes_deleted += self.deleted_nodes.len() as u64;
        s.relationships_deleted += self.deleted_rels.len() as u64;
        for (id, orig) in &self.orig_nodes {
            if self.deleted_nodes.contains(id) {
                s.properties_removed += orig.len() as u64;
            } else {
                diff_props(orig, &g.node_props(*id), s);
            }
        }
        for (r, orig) in &self.orig_rels {
            if self.deleted_rels.contains(r) {
                s.properties_removed += orig.len() as u64;
            } else {
                diff_props(orig, &g.rel_props(*r), s);
            }
        }
    }
}

pub(crate) struct WriteCtx<'a> {
    pub graph: &'a mut Graph,
    pub params: &'a HashMap<String, Val>,
    pub ctl: &'a QueryCtl,
    pub tracker: &'a mut Tracker,
}

type Rows = (Vec<Vec<Val>>, usize);

fn eval_one(e: &PExpr, row: &Vec<Val>, w: &WriteCtx<'_>) -> Result<Val> {
    let ev = EvalCtx {
        graph: &*w.graph,
        params: w.params,
        ctl: w.ctl,
    };
    eval(e, row, &ev)
}

fn eval_props(
    props: &[(String, PExpr)],
    row: &Vec<Val>,
    w: &WriteCtx<'_>,
    merge: bool,
) -> Result<Vec<(String, PropValue)>> {
    let mut out = Vec::new();
    for (k, e) in props {
        match eval_one(e, row, w)?.to_prop()? {
            Some(p) => out.push((k.clone(), p)),
            None if merge => {
                return Err(Error::classified(
                    "SemanticError",
                    "MergeReadOwnWrites: cannot merge a pattern with a null property value",
                ));
            }
            None => {}
        }
    }
    Ok(out)
}

/// Runs the part of the plan below a write clause and collects its rows.
fn rows_of(input: Plan, w: &mut WriteCtx<'_>) -> Result<Rows> {
    let input = lower_writes(input, w)?;
    let cx = Ctx {
        graph: &*w.graph,
        params: w.params,
        ctl: w.ctl,
        args: RefCell::new(Vec::new()),
    };
    let mut op = build(&input, &cx)?;
    let batches = drain(&mut *op, &cx)?;
    let mut rows = Vec::new();
    let mut width = 0;
    for b in batches {
        width = width.max(b.cols.len());
        for r in b.rows() {
            rows.push(b.row_vals(r as usize, b.cols.len()));
        }
    }
    Ok((rows, width))
}

fn finish(rows: Vec<Vec<Val>>, width: usize) -> Vec<Batch> {
    let width = rows.iter().map(Vec::len).max().unwrap_or(0).max(width);
    let mut rows = rows;
    for r in &mut rows {
        r.resize(width, Val::Null);
    }
    rows.chunks(BATCH)
        .map(|c| Batch::from_rows(width, c.to_vec()))
        .collect()
}

fn set_slot(row: &mut Vec<Val>, slot: usize, v: Val) {
    if row.len() <= slot {
        row.resize(slot + 1, Val::Null);
    }
    row[slot] = v;
}

fn create_one(
    w: &mut WriteCtx<'_>,
    row: &mut Vec<Val>,
    item: &CreateItem,
    merge: bool,
) -> Result<()> {
    match item {
        CreateItem::Path { slot, nodes, rels } => {
            let node_ids = nodes
                .iter()
                .map(|s| match row.get(*s) {
                    Some(Val::Node(id)) => Ok(*id),
                    _ => Err(Error::runtime("a path needs a node at every position")),
                })
                .collect::<Result<Vec<_>>>()?;
            let rel_refs = rels
                .iter()
                .map(|s| match row.get(*s) {
                    Some(Val::Rel(r)) => Ok(*r),
                    _ => Err(Error::runtime("a path needs a relationship at every step")),
                })
                .collect::<Result<Vec<_>>>()?;
            let path = super::val::PathVal {
                nodes: node_ids,
                rels: rel_refs,
            };
            set_slot(row, *slot, Val::Path(Arc::new(path)));
        }
        CreateItem::Node {
            slot,
            labels,
            props,
        } => {
            let props = eval_props(props, row, w, merge)?;
            let label_ids: Vec<u32> = labels.iter().map(|l| w.graph.intern_label(l)).collect();
            let props: Vec<(u32, PropValue)> = props
                .into_iter()
                .map(|(k, v)| (w.graph.intern_prop_key(&k), v))
                .collect();
            let id = w.graph.create_node(&label_ids, props);
            w.tracker.created_nodes.insert(id);
            set_slot(row, *slot, Val::Node(id));
        }
        CreateItem::Rel {
            slot,
            ty,
            src,
            dst,
            props,
        } => {
            let (Some(Val::Node(s)), Some(Val::Node(d))) = (
                <[Val]>::get(row, *src).cloned(),
                <[Val]>::get(row, *dst).cloned(),
            ) else {
                return Err(Error::runtime(
                    "CREATE needs nodes at both ends of a relationship",
                ));
            };
            live_node(w.graph, s)?;
            live_node(w.graph, d)?;
            let props = eval_props(props, row, w, merge)?;
            let ty = w.graph.intern_rel_type(ty)?;
            let props: Vec<(u32, PropValue)> = props
                .into_iter()
                .map(|(k, v)| (w.graph.intern_prop_key(&k), v))
                .collect();
            let r = w.graph.create_edge(ty, s, d, props)?;
            w.tracker.created_rels.insert(r);
            if let Some(slot) = slot {
                set_slot(row, *slot, Val::Rel(r));
            }
        }
    }
    Ok(())
}

fn apply_create(w: &mut WriteCtx<'_>, input: Rows, items: &[CreateItem]) -> Result<Vec<Batch>> {
    let (rows, width) = input;
    let mut out_rows = Vec::with_capacity(rows.len());
    for mut row in rows {
        for item in items {
            w.ctl.tick()?;
            create_one(w, &mut row, item, false)?;
        }
        out_rows.push(row);
    }
    w.graph.prepare()?;
    Ok(finish(out_rows, width))
}

enum Entity {
    Node(u64),
    Rel(RelRef),
}

fn entity_of(v: &Val, what: &str) -> Result<Option<Entity>> {
    match v {
        Val::Null => Ok(None),
        Val::Node(id) => Ok(Some(Entity::Node(*id))),
        Val::Rel(r) => Ok(Some(Entity::Rel(*r))),
        other => Err(Error::type_error(format!(
            "InvalidArgumentType: {what} expects a node or relationship but was {}",
            other.type_name()
        ))),
    }
}

/// Sets or removes one property and updates the statistics.
fn write_prop(
    w: &mut WriteCtx<'_>,
    ent: &Entity,
    key: &str,
    value: Option<PropValue>,
) -> Result<()> {
    let kid = match (&value, w.graph.prop_key_id(key)) {
        (_, Some(k)) => k,
        (Some(_), None) => w.graph.intern_prop_key(key),
        (None, None) => return Ok(()), // removing a key nobody ever set
    };
    match ent {
        Entity::Node(id) => {
            live_node(w.graph, *id)?;
            w.tracker.touch_node(w.graph, *id);
            w.graph.set_node_prop(*id, kid, value);
        }
        Entity::Rel(r) => {
            live_rel(w.graph, *r)?;
            w.tracker.touch_rel(w.graph, *r);
            w.graph.set_rel_prop(*r, kid, value);
        }
    }
    Ok(())
}

fn entity_props(w: &WriteCtx<'_>, ent: &Entity) -> Vec<(u32, PropValue)> {
    match ent {
        Entity::Node(id) => w.graph.node_props(*id),
        Entity::Rel(r) => w.graph.rel_props(*r),
    }
}

fn apply_set_ops(w: &mut WriteCtx<'_>, row: &Vec<Val>, ops: &[SetOp]) -> Result<()> {
    for op in ops {
        w.ctl.tick()?;
        match op {
            SetOp::Prop { target, key, value } => {
                let Some(ent) = entity_of(&eval_one(target, row, w)?, "SET")? else {
                    continue;
                };
                let v = eval_one(value, row, w)?.to_prop()?;
                write_prop(w, &ent, key, v)?;
            }
            SetOp::Map { target, add, value } => {
                let Some(ent) = entity_of(&eval_one(target, row, w)?, "SET")? else {
                    continue;
                };
                let src = eval_one(value, row, w)?;
                let new: Vec<(String, Option<PropValue>)> = match &src {
                    Val::Map(m) => m
                        .iter()
                        .map(|(k, v)| Ok((k.clone(), v.to_prop()?)))
                        .collect::<Result<_>>()?,
                    Val::Node(id) => {
                        live_node(w.graph, *id)?;
                        w.graph
                            .node_props(*id)
                            .into_iter()
                            .map(|(k, v)| (w.graph.prop_key_name(k).to_string(), Some(v)))
                            .collect()
                    }
                    Val::Rel(r) => {
                        live_rel(w.graph, *r)?;
                        w.graph
                            .rel_props(*r)
                            .into_iter()
                            .map(|(k, v)| (w.graph.prop_key_name(k).to_string(), Some(v)))
                            .collect()
                    }
                    other => {
                        return Err(Error::type_error(format!(
                            "InvalidArgumentType: SET expects a map, node or relationship but was {}",
                            other.type_name()
                        )));
                    }
                };
                if !*add {
                    for (k, _) in entity_props(w, &ent) {
                        let name = w.graph.prop_key_name(k).to_string();
                        if !new.iter().any(|(n, v)| *n == name && v.is_some()) {
                            write_prop(w, &ent, &name, None)?;
                        }
                    }
                }
                for (k, v) in new {
                    write_prop(w, &ent, &k, v)?;
                }
            }
            SetOp::Labels { target, labels } => {
                let v = eval_one(target, row, w)?;
                match entity_of(&v, "SET")? {
                    None => {}
                    Some(Entity::Node(id)) => {
                        live_node(w.graph, id)?;
                        for l in labels {
                            let lid = w.graph.intern_label(l);
                            w.graph.add_label(id, lid);
                        }
                    }
                    Some(Entity::Rel(_)) => {
                        return Err(Error::type_error(
                            "InvalidArgumentType: labels can only be set on nodes",
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

fn apply_set(w: &mut WriteCtx<'_>, input: Rows, ops: &[SetOp]) -> Result<Vec<Batch>> {
    let (rows, width) = input;
    for row in &rows {
        apply_set_ops(w, row, ops)?;
    }
    w.graph.prepare()?;
    Ok(finish(rows, width))
}

fn apply_remove(w: &mut WriteCtx<'_>, input: Rows, ops: &[RemoveOp]) -> Result<Vec<Batch>> {
    let (rows, width) = input;
    for row in &rows {
        for op in ops {
            w.ctl.tick()?;
            match op {
                RemoveOp::Prop { target, key } => {
                    if let Some(ent) = entity_of(&eval_one(target, row, w)?, "REMOVE")? {
                        write_prop(w, &ent, key, None)?;
                    }
                }
                RemoveOp::Labels { target, labels } => {
                    match entity_of(&eval_one(target, row, w)?, "REMOVE")? {
                        None => {}
                        Some(Entity::Node(id)) => {
                            live_node(w.graph, id)?;
                            for l in labels {
                                if let Some(lid) = w.graph.label_id(l) {
                                    w.graph.remove_label(id, lid);
                                }
                            }
                        }
                        Some(Entity::Rel(_)) => {
                            return Err(Error::type_error(
                                "InvalidArgumentType: labels can only be removed from nodes",
                            ));
                        }
                    }
                }
            }
        }
    }
    w.graph.prepare()?;
    Ok(finish(rows, width))
}

fn apply_delete(
    w: &mut WriteCtx<'_>,
    input: Rows,
    exprs: &[PExpr],
    detach: bool,
) -> Result<Vec<Batch>> {
    let (rows, width) = input;
    let mut nodes: BTreeSet<u64> = BTreeSet::new();
    let mut rels: BTreeSet<RelRef> = BTreeSet::new();
    for row in &rows {
        for e in exprs {
            w.ctl.tick()?;
            match eval_one(e, row, w)? {
                Val::Null => {}
                Val::Node(id) => {
                    nodes.insert(id);
                }
                Val::Rel(r) => {
                    rels.insert(r);
                }
                Val::Path(p) => {
                    nodes.extend(p.nodes.iter().copied());
                    rels.extend(p.rels.iter().copied());
                }
                other => {
                    return Err(Error::type_error(format!(
                        "InvalidArgumentType: DELETE expects a node, relationship or path but was {}",
                        other.type_name()
                    )));
                }
            }
        }
    }
    if detach {
        for &n in &nodes {
            if w.graph.node_exists(n) {
                rels.extend(w.graph.incident_rels(n)?);
            }
        }
    }
    // Relationships first, so `DELETE n, r` and DETACH DELETE can empty a node before it goes.
    for r in rels {
        if !w.graph.rel_exists(r) {
            continue; // deleted earlier in this statement
        }
        if !w.tracker.created_rels.remove(&r) {
            w.tracker.touch_rel(w.graph, r);
            w.tracker.deleted_rels.insert(r);
        }
        w.graph.delete_rel(r)?;
        w.ctl.tick()?;
    }
    for n in nodes {
        if !w.graph.node_exists(n) {
            continue;
        }
        if !w.tracker.created_nodes.remove(&n) {
            w.tracker.touch_node(w.graph, n);
            w.tracker.deleted_nodes.insert(n);
        }
        w.graph.delete_node(n)?;
        w.ctl.tick()?;
    }
    w.graph.prepare()?;
    Ok(finish(rows, width))
}

fn apply_merge(
    w: &mut WriteCtx<'_>,
    input: Rows,
    matcher: &Plan,
    create: &[CreateItem],
    on_create: &[SetOp],
    on_match: &[SetOp],
) -> Result<Vec<Batch>> {
    let (rows, width) = input;
    let mut out_rows: Vec<Vec<Val>> = Vec::with_capacity(rows.len());
    for row in rows {
        w.ctl.tick()?;
        // The graph is prepared (settled) here: the previous row's creations were folded in.
        let matched = {
            let cx = Ctx {
                graph: &*w.graph,
                params: w.params,
                ctl: w.ctl,
                args: RefCell::new(vec![Batch::from_rows(row.len(), vec![row.clone()])]),
            };
            let mut op = build(matcher, &cx)?;
            let batches = drain(&mut *op, &cx)?;
            let mut m: Vec<Vec<Val>> = Vec::new();
            for b in batches {
                for r in b.rows() {
                    m.push(b.row_vals(r as usize, b.cols.len()));
                }
            }
            m
        };
        if matched.is_empty() {
            let mut row = row;
            for item in create {
                create_one(w, &mut row, item, true)?;
            }
            apply_set_ops(w, &row, on_create)?;
            w.graph.prepare()?;
            out_rows.push(row);
        } else {
            for m in matched {
                apply_set_ops(w, &m, on_match)?;
                out_rows.push(m);
            }
        }
    }
    Ok(finish(out_rows, width))
}

/// The set of labels that currently have at least one node.
fn label_presence(g: &Graph) -> Vec<bool> {
    (0..g.label_count_total() as u32)
        .map(|l| g.label_count(l) > 0)
        .collect()
}

/// Rewrites `plan` so that every `Create` has been executed and replaced by its (materialized)
/// output, leaving a plan that only reads.
pub(crate) fn lower_writes(plan: Plan, w: &mut WriteCtx<'_>) -> Result<Plan> {
    #[allow(clippy::boxed_local)]
    fn lower_box(p: Box<Plan>, w: &mut WriteCtx<'_>) -> Result<Box<Plan>> {
        Ok(Box::new(lower_writes(*p, w)?))
    }
    Ok(match plan {
        Plan::Create { input, items } => {
            let rows = rows_of(*input, w)?;
            let out = apply_create(w, rows, &items)?;
            Plan::Materialized(Arc::new(out))
        }
        Plan::Set { input, ops } => {
            let rows = rows_of(*input, w)?;
            Plan::Materialized(Arc::new(apply_set(w, rows, &ops)?))
        }
        Plan::Remove { input, ops } => {
            let rows = rows_of(*input, w)?;
            Plan::Materialized(Arc::new(apply_remove(w, rows, &ops)?))
        }
        Plan::Delete {
            input,
            exprs,
            detach,
        } => {
            let rows = rows_of(*input, w)?;
            Plan::Materialized(Arc::new(apply_delete(w, rows, &exprs, detach)?))
        }
        Plan::Merge {
            input,
            matcher,
            create,
            on_create,
            on_match,
        } => {
            let rows = rows_of(*input, w)?;
            let out = apply_merge(w, rows, &matcher, &create, &on_create, &on_match)?;
            Plan::Materialized(Arc::new(out))
        }
        Plan::NodeScan {
            input,
            slot,
            labels,
        } => Plan::NodeScan {
            input: lower_box(input, w)?,
            slot,
            labels,
        },
        Plan::IdSeek {
            input,
            slot,
            id,
            labels,
        } => Plan::IdSeek {
            input: lower_box(input, w)?,
            slot,
            id,
            labels,
        },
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
        } => Plan::Expand {
            input: lower_box(input, w)?,
            from,
            rel,
            to,
            to_bound,
            types,
            dir,
            to_labels,
            uniq,
            tuple,
        },
        Plan::IndexSeek {
            input,
            slot,
            labels,
            access,
        } => Plan::IndexSeek {
            input: lower_box(input, w)?,
            slot,
            labels,
            access,
        },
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
        } => Plan::VarExpand {
            input: lower_box(input, w)?,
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
        },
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
        } => Plan::ShortestPath {
            input: lower_box(input, w)?,
            from,
            to,
            path,
            types,
            dir,
            min,
            max,
            all,
        },
        Plan::PathBuild {
            input,
            slot,
            start,
            rels,
            reverse,
        } => Plan::PathBuild {
            input: lower_box(input, w)?,
            slot,
            start,
            rels,
            reverse,
        },
        Plan::Filter { input, pred } => Plan::Filter {
            input: lower_box(input, w)?,
            pred,
        },
        Plan::Extend { input, exprs } => Plan::Extend {
            input: lower_box(input, w)?,
            exprs,
        },
        Plan::Project { input, exprs } => Plan::Project {
            input: lower_box(input, w)?,
            exprs,
        },
        Plan::Aggregate { input, keys, aggs } => Plan::Aggregate {
            input: lower_box(input, w)?,
            keys,
            aggs,
        },
        Plan::Distinct { input, width } => Plan::Distinct {
            input: lower_box(input, w)?,
            width,
        },
        Plan::Sort { input, keys, top } => Plan::Sort {
            input: lower_box(input, w)?,
            keys,
            top,
        },
        Plan::SkipLimit { input, skip, limit } => Plan::SkipLimit {
            input: lower_box(input, w)?,
            skip,
            limit,
        },
        Plan::Unwind { input, list, slot } => Plan::Unwind {
            input: lower_box(input, w)?,
            list,
            slot,
        },
        Plan::Call {
            input,
            name,
            args,
            outs,
        } => Plan::Call {
            input: lower_box(input, w)?,
            name,
            args,
            outs,
        },
        Plan::Apply {
            left,
            right,
            optional,
            origin,
        } => Plan::Apply {
            left: lower_box(left, w)?,
            right,
            optional,
            origin,
        },
        Plan::Cartesian { left, right, split } => Plan::Cartesian {
            left: lower_box(left, w)?,
            right,
            split,
        },
        Plan::HashJoin {
            left,
            right,
            split,
            lkeys,
            rkeys,
        } => Plan::HashJoin {
            left: lower_box(left, w)?,
            right,
            split,
            lkeys,
            rkeys,
        },
        Plan::Union { inputs } => Plan::Union {
            inputs: inputs
                .into_iter()
                .map(|p| lower_writes(p, w))
                .collect::<Result<_>>()?,
        },
        leaf => leaf,
    })
}

/// Executes a statement that writes: runs the write clauses against the working graph (recording
/// mutations), then streams the final read-only plan. Fills `stats`.
pub(crate) fn execute_write(
    plan: Plan,
    graph: &mut Graph,
    params: &HashMap<String, Val>,
    ctl: &QueryCtl,
    stats: &mut QueryStats,
) -> Result<Vec<Batch>> {
    let before = label_presence(graph);
    let mut tracker = Tracker::default();
    let plan = {
        let mut w = WriteCtx {
            graph,
            params,
            ctl,
            tracker: &mut tracker,
        };
        lower_writes(plan, &mut w)?
    };
    graph.prepare()?;
    tracker.finish(graph, stats);
    let after = label_presence(graph);
    for (l, &now) in after.iter().enumerate() {
        let was = before.get(l).copied().unwrap_or(false);
        stats.labels_added += u64::from(now && !was);
        stats.labels_removed += u64::from(was && !now);
    }
    execute_read(&plan, graph, params, ctl)
}

/// Streams a plan that only reads.
pub(crate) fn execute_read(
    plan: &Plan,
    graph: &Graph,
    params: &HashMap<String, Val>,
    ctl: &QueryCtl,
) -> Result<Vec<Batch>> {
    let cx = Ctx {
        graph,
        params,
        ctl,
        args: RefCell::new(Vec::new()),
    };
    let mut op = build(plan, &cx)?;
    drain(&mut *op, &cx)
}
