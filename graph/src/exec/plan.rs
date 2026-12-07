//! The executable plan: a tree of operators over slot-addressed columns.
//!
//! Names (labels, relationship types) stay as names in the plan and are resolved to ids when the
//! operators are built, so a plan stays valid when an earlier part of the same statement creates
//! the label or type.

use std::fmt;
use std::sync::Arc;

use cactusdb_cypher::Direction;

use super::batch::Batch;
use super::eval::PExpr;
use super::val::Val;

/// Labels a node must carry (all of them).
#[derive(Debug, Clone, Default)]
pub(crate) struct LabelSel(pub Vec<String>);

/// Relationship types to follow; empty means any type.
#[derive(Debug, Clone, Default)]
pub(crate) struct TypeSel(pub Vec<String>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExpandDir {
    Out,
    In,
    Both,
}

impl ExpandDir {
    pub(crate) fn from_ast(d: &Direction) -> ExpandDir {
        match d {
            Direction::Outgoing => ExpandDir::Out,
            Direction::Incoming => ExpandDir::In,
            _ => ExpandDir::Both,
        }
    }

    pub(crate) fn flip(self) -> ExpandDir {
        match self {
            ExpandDir::Out => ExpandDir::In,
            ExpandDir::In => ExpandDir::Out,
            ExpandDir::Both => ExpandDir::Both,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AggFn {
    Count,
    Sum,
    Min,
    Max,
    Avg,
    Collect,
    StDev,
    StDevP,
    PercentileCont,
    PercentileDisc,
}

#[derive(Debug, Clone)]
pub(crate) struct AggSpec {
    pub func: AggFn,
    pub distinct: bool,
    /// `None` for `count(*)`.
    pub arg: Option<PExpr>,
    /// The percentile for `percentileCont` / `percentileDisc`.
    pub extra: Option<PExpr>,
}

#[derive(Debug, Clone)]
pub(crate) enum CreateItem {
    Node {
        slot: usize,
        labels: Vec<String>,
        props: Vec<(String, PExpr)>,
    },
    Rel {
        slot: Option<usize>,
        ty: String,
        src: usize,
        dst: usize,
        props: Vec<(String, PExpr)>,
    },
    /// Binds a path variable to the nodes and relationships created by the items before it.
    Path {
        slot: usize,
        nodes: Vec<usize>,
        rels: Vec<usize>,
    },
}

/// One assignment of a `SET` (also used by `MERGE ... ON CREATE / ON MATCH SET`).
#[derive(Debug, Clone)]
pub(crate) enum SetOp {
    /// `target.key = value`; a null value removes the property.
    Prop {
        target: PExpr,
        key: String,
        value: PExpr,
    },
    /// `target = {map}` (replace, `add == false`) or `target += {map}`.
    Map {
        target: PExpr,
        add: bool,
        value: PExpr,
    },
    /// `target:A:B`
    Labels { target: PExpr, labels: Vec<String> },
}

/// One item of a `REMOVE`.
#[derive(Debug, Clone)]
pub(crate) enum RemoveOp {
    Prop { target: PExpr, key: String },
    Labels { target: PExpr, labels: Vec<String> },
}

/// Bounds of a range lookup on one index column (`bool`: the bound is inclusive).
#[derive(Debug, Clone, Default)]
pub(crate) struct RangeSpec {
    pub lo: Option<(PExpr, bool)>,
    pub hi: Option<(PExpr, bool)>,
    /// `STARTS WITH` prefix (instead of bounds).
    pub prefix: Option<PExpr>,
}

/// How a plan consults an index. The predicates it was derived from stay in a
/// `Filter` above the operator, so a lookup may return a superset.
#[derive(Debug, Clone)]
pub(crate) struct IndexAccess {
    pub index: String,
    /// Equality values for the leading columns.
    pub eq: Vec<PExpr>,
    /// Membership in a list on the first column (single-column lookups; `eq` is empty).
    pub in_list: Option<PExpr>,
    /// A range on the column after `eq` (range indexes only).
    pub range: Option<RangeSpec>,
}

/// One element of a path under construction.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PathRel {
    pub slot: usize,
    /// The slot holds a list of relationships (variable-length) rather than one.
    pub is_list: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum Plan {
    /// One empty row.
    Unit,
    /// No rows.
    #[allow(dead_code)] // produced by the optimizer (M6) for provably empty patterns
    Empty,
    /// The outer row(s) of an enclosing `Apply` or sub-query.
    Argument,
    /// Rows already computed (the result of a `CREATE` segment).
    Materialized(Arc<Vec<Batch>>),
    NodeScan {
        input: Box<Plan>,
        slot: usize,
        labels: LabelSel,
    },
    IdSeek {
        input: Box<Plan>,
        slot: usize,
        id: PExpr,
        labels: LabelSel,
    },
    /// Nodes found through an index, per input row. The index's label is among `labels`.
    IndexSeek {
        input: Box<Plan>,
        slot: usize,
        labels: LabelSel,
        access: IndexAccess,
    },
    Expand {
        input: Box<Plan>,
        from: usize,
        rel: usize,
        to: usize,
        to_bound: bool,
        types: TypeSel,
        dir: ExpandDir,
        to_labels: LabelSel,
        /// Slots holding relationships (or lists of them) that this one must differ from.
        uniq: Vec<usize>,
        /// Expand row by row from the CSR view instead of batching through a matrix product
        /// (chosen by the optimizer for small frontiers).
        tuple: bool,
    },
    VarExpand {
        input: Box<Plan>,
        from: usize,
        rels: usize,
        to: usize,
        to_bound: bool,
        types: TypeSel,
        dir: ExpandDir,
        min: u64,
        max: Option<u64>,
        to_labels: LabelSel,
        uniq: Vec<usize>,
    },
    ShortestPath {
        input: Box<Plan>,
        from: usize,
        to: usize,
        path: usize,
        types: TypeSel,
        dir: ExpandDir,
        min: u64,
        max: Option<u64>,
        all: bool,
    },
    PathBuild {
        input: Box<Plan>,
        slot: usize,
        start: usize,
        rels: Vec<PathRel>,
        reverse: bool,
    },
    Filter {
        input: Box<Plan>,
        pred: PExpr,
    },
    /// Computes expressions into slots, keeping every other column.
    Extend {
        input: Box<Plan>,
        exprs: Vec<(usize, PExpr)>,
    },
    /// New layout: output column `i` is `exprs[i]`.
    Project {
        input: Box<Plan>,
        exprs: Vec<PExpr>,
    },
    /// Output layout: group keys, then aggregates.
    Aggregate {
        input: Box<Plan>,
        keys: Vec<PExpr>,
        aggs: Vec<AggSpec>,
    },
    Distinct {
        input: Box<Plan>,
        width: usize,
    },
    Sort {
        input: Box<Plan>,
        keys: Vec<(PExpr, bool)>,
        top: Option<(Option<PExpr>, PExpr)>,
    },
    SkipLimit {
        input: Box<Plan>,
        skip: Option<PExpr>,
        limit: Option<PExpr>,
    },
    Unwind {
        input: Box<Plan>,
        list: PExpr,
        slot: usize,
    },
    /// Runs `right` (which starts at `Argument`) for the rows of `left`; with `optional`, a left
    /// row without a match is kept with the right-only slots null.
    Apply {
        left: Box<Plan>,
        right: Box<Plan>,
        optional: bool,
        origin: usize,
    },
    /// `right` is independent of `left`; its slots are `split` and above.
    Cartesian {
        left: Box<Plan>,
        right: Box<Plan>,
        split: usize,
    },
    HashJoin {
        left: Box<Plan>,
        right: Box<Plan>,
        split: usize,
        lkeys: Vec<PExpr>,
        rkeys: Vec<PExpr>,
    },
    Union {
        inputs: Vec<Plan>,
    },
    #[allow(dead_code)] // constructed once procedures are planned
    Call {
        input: Box<Plan>,
        name: String,
        args: Vec<PExpr>,
        outs: Vec<(String, usize)>,
    },
    Create {
        input: Box<Plan>,
        items: Vec<CreateItem>,
    },
    Set {
        input: Box<Plan>,
        ops: Vec<SetOp>,
    },
    Remove {
        input: Box<Plan>,
        ops: Vec<RemoveOp>,
    },
    Delete {
        input: Box<Plan>,
        exprs: Vec<PExpr>,
        detach: bool,
    },
    /// For each input row: run `matcher` (which starts at `Argument`); if it yields rows, apply
    /// `on_match` to each; otherwise apply `create`, then `on_create`. Rows are processed one at a
    /// time so that a later row sees what an earlier one created.
    Merge {
        input: Box<Plan>,
        matcher: Box<Plan>,
        create: Vec<CreateItem>,
        on_create: Vec<SetOp>,
        on_match: Vec<SetOp>,
    },
}

impl Plan {
    pub(crate) fn input(&self) -> Option<&Plan> {
        match self {
            Plan::NodeScan { input, .. }
            | Plan::IdSeek { input, .. }
            | Plan::IndexSeek { input, .. }
            | Plan::Expand { input, .. }
            | Plan::VarExpand { input, .. }
            | Plan::ShortestPath { input, .. }
            | Plan::PathBuild { input, .. }
            | Plan::Filter { input, .. }
            | Plan::Extend { input, .. }
            | Plan::Project { input, .. }
            | Plan::Aggregate { input, .. }
            | Plan::Distinct { input, .. }
            | Plan::Sort { input, .. }
            | Plan::SkipLimit { input, .. }
            | Plan::Unwind { input, .. }
            | Plan::Call { input, .. }
            | Plan::Create { input, .. }
            | Plan::Set { input, .. }
            | Plan::Remove { input, .. }
            | Plan::Delete { input, .. }
            | Plan::Merge { input, .. } => Some(input),
            _ => None,
        }
    }

    /// Every child plan: the input, both sides of a join or apply, union branches, and a
    /// `MERGE` matcher.
    pub(crate) fn children(&self) -> Vec<&Plan> {
        match self {
            Plan::Apply { left, right, .. }
            | Plan::Cartesian { left, right, .. }
            | Plan::HashJoin { left, right, .. } => vec![left, right],
            Plan::Union { inputs } => inputs.iter().collect(),
            Plan::Merge { input, matcher, .. } => vec![input, matcher],
            other => other.input().into_iter().collect(),
        }
    }

    /// Rebuilds this node with `f` applied to every child plan.
    pub(crate) fn map_children(self, f: &mut dyn FnMut(Plan) -> Plan) -> Plan {
        let mut b = |p: Box<Plan>| Box::new(f(*p));
        match self {
            Plan::NodeScan {
                input,
                slot,
                labels,
            } => Plan::NodeScan {
                input: b(input),
                slot,
                labels,
            },
            Plan::IdSeek {
                input,
                slot,
                id,
                labels,
            } => Plan::IdSeek {
                input: b(input),
                slot,
                id,
                labels,
            },
            Plan::IndexSeek {
                input,
                slot,
                labels,
                access,
            } => Plan::IndexSeek {
                input: b(input),
                slot,
                labels,
                access,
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
                input: b(input),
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
                input: b(input),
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
                input: b(input),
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
                input: b(input),
                slot,
                start,
                rels,
                reverse,
            },
            Plan::Filter { input, pred } => Plan::Filter {
                input: b(input),
                pred,
            },
            Plan::Extend { input, exprs } => Plan::Extend {
                input: b(input),
                exprs,
            },
            Plan::Project { input, exprs } => Plan::Project {
                input: b(input),
                exprs,
            },
            Plan::Aggregate { input, keys, aggs } => Plan::Aggregate {
                input: b(input),
                keys,
                aggs,
            },
            Plan::Distinct { input, width } => Plan::Distinct {
                input: b(input),
                width,
            },
            Plan::Sort { input, keys, top } => Plan::Sort {
                input: b(input),
                keys,
                top,
            },
            Plan::SkipLimit { input, skip, limit } => Plan::SkipLimit {
                input: b(input),
                skip,
                limit,
            },
            Plan::Unwind { input, list, slot } => Plan::Unwind {
                input: b(input),
                list,
                slot,
            },
            Plan::Apply {
                left,
                right,
                optional,
                origin,
            } => Plan::Apply {
                left: b(left),
                right: b(right),
                optional,
                origin,
            },
            Plan::Cartesian { left, right, split } => Plan::Cartesian {
                left: b(left),
                right: b(right),
                split,
            },
            Plan::HashJoin {
                left,
                right,
                split,
                lkeys,
                rkeys,
            } => Plan::HashJoin {
                left: b(left),
                right: b(right),
                split,
                lkeys,
                rkeys,
            },
            Plan::Union { inputs } => Plan::Union {
                inputs: inputs.into_iter().map(&mut *f).collect(),
            },
            Plan::Call {
                input,
                name,
                args,
                outs,
            } => Plan::Call {
                input: b(input),
                name,
                args,
                outs,
            },
            Plan::Create { input, items } => Plan::Create {
                input: b(input),
                items,
            },
            Plan::Set { input, ops } => Plan::Set {
                input: b(input),
                ops,
            },
            Plan::Remove { input, ops } => Plan::Remove {
                input: b(input),
                ops,
            },
            Plan::Delete {
                input,
                exprs,
                detach,
            } => Plan::Delete {
                input: b(input),
                exprs,
                detach,
            },
            Plan::Merge {
                input,
                matcher,
                create,
                on_create,
                on_match,
            } => Plan::Merge {
                input: b(input),
                matcher: b(matcher),
                create,
                on_create,
                on_match,
            },
            leaf @ (Plan::Unit | Plan::Empty | Plan::Argument | Plan::Materialized(_)) => leaf,
        }
    }

    /// `true` if executing the plan can change the graph.
    pub(crate) fn has_writes(&self) -> bool {
        match self {
            Plan::Create { .. }
            | Plan::Set { .. }
            | Plan::Remove { .. }
            | Plan::Delete { .. }
            | Plan::Merge { .. } => true,
            Plan::Apply { left, right, .. }
            | Plan::Cartesian { left, right, .. }
            | Plan::HashJoin { left, right, .. } => left.has_writes() || right.has_writes(),
            Plan::Union { inputs } => inputs.iter().any(Plan::has_writes),
            other => other.input().is_some_and(Plan::has_writes),
        }
    }

    pub(crate) fn describe(&self) -> String {
        let labels = |l: &LabelSel| {
            if l.0.is_empty() {
                String::new()
            } else {
                format!(":{}", l.0.join(":"))
            }
        };
        let types = |t: &TypeSel| {
            if t.0.is_empty() {
                String::new()
            } else {
                format!(":{}", t.0.join("|"))
            }
        };
        match self {
            Plan::Unit => "Unit".into(),
            Plan::Empty => "Empty".into(),
            Plan::Argument => "Argument".into(),
            Plan::Materialized(b) => format!("Materialized({} batches)", b.len()),
            Plan::NodeScan {
                slot, labels: l, ..
            } => {
                if l.0.is_empty() {
                    format!("AllNodeScan(${slot})")
                } else {
                    format!("LabelScan(${slot}{})", labels(l))
                }
            }
            Plan::IdSeek {
                slot, labels: l, ..
            } => format!("NodeByIdSeek(${slot}{})", labels(l)),
            Plan::IndexSeek {
                slot,
                labels: l,
                access,
                ..
            } => format!(
                "NodeIndexSeek(${slot}{} USING {}{})",
                labels(l),
                access.index,
                access.describe()
            ),
            Plan::Expand {
                from,
                rel,
                to,
                to_bound,
                types: t,
                dir,
                to_labels,
                tuple,
                ..
            } => format!(
                "Expand{}{}(${from})-[${rel}{}]{}(${to}{}) ",
                if *to_bound { "Into" } else { "All" },
                if *tuple { "[tuple]" } else { "" },
                types(t),
                match dir {
                    ExpandDir::Out => "->",
                    ExpandDir::In => "<-",
                    ExpandDir::Both => "-",
                },
                labels(to_labels)
            ),
            Plan::VarExpand {
                from,
                rels,
                to,
                types: t,
                min,
                max,
                ..
            } => format!(
                "VarLengthExpand(${from})-[${rels}{}*{}..{}](${to})",
                types(t),
                min,
                max.map_or(String::new(), |m| m.to_string())
            ),
            Plan::ShortestPath {
                from,
                to,
                path,
                all,
                ..
            } => format!(
                "{}(${from}, ${to}) -> ${path}",
                if *all {
                    "AllShortestPaths"
                } else {
                    "ShortestPath"
                }
            ),
            Plan::PathBuild { slot, .. } => format!("PathBuild(${slot})"),
            Plan::Filter { .. } => "Filter".into(),
            Plan::Extend { exprs, .. } => format!("Extend({})", exprs.len()),
            Plan::Project { exprs, .. } => format!("Project({})", exprs.len()),
            Plan::Aggregate { keys, aggs, .. } => {
                format!("Aggregate(keys={}, aggs={})", keys.len(), aggs.len())
            }
            Plan::Distinct { .. } => "Distinct".into(),
            Plan::Sort { keys, top, .. } => {
                format!(
                    "Sort({} keys{})",
                    keys.len(),
                    if top.is_some() { ", top-k" } else { "" }
                )
            }
            Plan::SkipLimit { .. } => "SkipLimit".into(),
            Plan::Unwind { slot, .. } => format!("Unwind(${slot})"),
            Plan::Apply { optional, .. } => {
                if *optional {
                    "OptionalApply".into()
                } else {
                    "Apply".into()
                }
            }
            Plan::Cartesian { .. } => "CartesianProduct".into(),
            Plan::HashJoin { lkeys, .. } => format!("HashJoin({} keys)", lkeys.len()),
            Plan::Union { inputs } => format!("Union({})", inputs.len()),
            Plan::Call { name, .. } => format!("Call({name})"),
            Plan::Create { items, .. } => format!("Create({} items)", items.len()),
            Plan::Set { ops, .. } => format!("Set({} items)", ops.len()),
            Plan::Remove { ops, .. } => format!("Remove({} items)", ops.len()),
            Plan::Delete { exprs, detach, .. } => format!(
                "{}Delete({} items)",
                if *detach { "Detach" } else { "" },
                exprs.len()
            ),
            Plan::Merge {
                create,
                on_create,
                on_match,
                ..
            } => format!(
                "Merge(create {} items, on create {}, on match {})",
                create.len(),
                on_create.len(),
                on_match.len()
            ),
        }
    }

    fn write(&self, f: &mut fmt::Formatter<'_>, depth: usize) -> fmt::Result {
        writeln!(f, "{}{}", "  ".repeat(depth), self.describe())?;
        match self {
            Plan::Apply { left, right, .. }
            | Plan::Cartesian { left, right, .. }
            | Plan::HashJoin { left, right, .. } => {
                left.write(f, depth + 1)?;
                right.write(f, depth + 1)
            }
            Plan::Union { inputs } => {
                for i in inputs {
                    i.write(f, depth + 1)?;
                }
                Ok(())
            }
            other => match other.input() {
                Some(i) => i.write(f, depth + 1),
                None => Ok(()),
            },
        }
    }
}

impl IndexAccess {
    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if !self.eq.is_empty() {
            parts.push(format!("{} eq", self.eq.len()));
        }
        if self.in_list.is_some() {
            parts.push("in-list".into());
        }
        if let Some(r) = &self.range {
            parts.push(if r.prefix.is_some() {
                "prefix".into()
            } else {
                "range".into()
            });
        }
        if parts.is_empty() {
            parts.push("scan".into());
        }
        format!(" [{}]", parts.join(", "))
    }
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(f, 0)
    }
}

/// A planned statement.
#[derive(Debug)]
pub(crate) struct Planned {
    pub plan: Plan,
    /// Result column names (empty for statements without `RETURN`).
    pub columns: Vec<String>,
    /// `true` if the statement can change the graph (and therefore needs a write transaction).
    pub writes: bool,
    /// Variable names by slot, for `EXPLAIN`.
    pub slot_names: std::collections::HashMap<usize, String>,
}

#[allow(dead_code)]
pub(crate) fn unit_val() -> Val {
    Val::Null
}
