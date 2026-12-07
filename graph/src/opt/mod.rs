//! The query optimizer.
//!
//! [`optimize`] takes the plan the planner built (a literal translation of the query, left to
//! right) and rewrites it using the graph's schema and statistics. The pipeline, in order:
//!
//! 1. constant folding;
//! 2. filter pushdown: split conjunctions, apply each predicate as low as its inputs allow;
//! 3. pattern re-planning ([`pattern`]): choose the start node, the traversal order and the
//!    direction of each relationship by estimated cost;
//! 4. index selection: a label scan under a sargable filter becomes an index seek when that is
//!    estimated to touch fewer nodes;
//! 5. expansion mode: small frontiers expand row by row, large ones through matrix products;
//! 6. projection pruning.
//!
//! Every rule preserves the query's result (the differential tests run each query with and
//! without the optimizer and compare). Rules that look at data read statistics through
//! [`stats::Stats`], which records the counts a plan depended on so the plan cache can tell when
//! the data has drifted far enough to plan again.

use std::cell::RefCell;
use std::collections::BTreeSet;

pub(crate) mod card;
pub(crate) mod describe;
pub(crate) mod expr;
pub(crate) mod pattern;
pub(crate) mod rules;
pub(crate) mod stats;

pub use describe::PlanNode;

use crate::exec::plan::Plan;
use crate::store::Graph;
use card::Est;
use stats::{Dep, Stats, StatsCache};

/// Expansions entered by at most this many estimated rows run row by row.
const TUPLE_ROWS: f64 = 64.0;

/// Which rules run. Everything is on by default; tests and benchmarks switch rules off to
/// compare plans.
#[derive(Debug, Clone, Copy)]
pub struct OptConfig {
    /// Run the optimizer at all.
    pub enabled: bool,
    /// Re-plan patterns by cost.
    pub reorder: bool,
    /// Use indexes.
    pub indexes: bool,
    /// Choose the expansion mode by estimated frontier size.
    pub expand_mode: bool,
    /// Prune unused projections.
    pub prune: bool,
}

impl Default for OptConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            reorder: true,
            indexes: true,
            expand_mode: true,
            prune: true,
        }
    }
}

/// Shared state of one optimization run.
pub(crate) struct OptCx<'a> {
    pub g: &'a Graph,
    pub st: &'a Stats<'a>,
    trace: RefCell<Vec<String>>,
}

impl OptCx<'_> {
    pub(crate) fn note(&self, what: impl Into<String>) {
        self.trace.borrow_mut().push(what.into());
    }
}

/// A plan after optimization, with what it depends on.
pub(crate) struct Optimized {
    pub plan: Plan,
    /// Counts the plan's estimates were based on.
    pub deps: Vec<(Dep, u64)>,
    /// What each rule did, in order.
    #[allow(dead_code)] // surfaced by `Database::explain_trace` and tests
    pub trace: Vec<String>,
}

fn mark_expand_mode(p: Plan, est: &mut Est<'_>, changed: &mut bool) -> (Plan, f64) {
    let mut kids: Vec<f64> = Vec::new();
    let p = p.map_children(&mut |c| {
        let (c, rows) = mark_expand_mode(c, est, changed);
        kids.push(rows);
        c
    });
    let rows = est.rows(&p, &kids);
    let input_rows = kids.first().copied().unwrap_or(1.0);
    let p = match p {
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
            tuple: _,
        } => {
            let tuple = input_rows <= TUPLE_ROWS;
            if tuple {
                *changed = true;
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
            }
        }
        other => other,
    };
    (p, rows)
}

/// Optimizes `plan` for the graph version `g`.
pub(crate) fn optimize(plan: Plan, g: &Graph, cache: &StatsCache, cfg: &OptConfig) -> Optimized {
    let st = Stats::new(g, cache);
    if !cfg.enabled {
        return Optimized {
            plan,
            deps: Vec::new(),
            trace: Vec::new(),
        };
    }
    let cx = OptCx {
        g,
        st: &st,
        trace: RefCell::new(Vec::new()),
    };
    let arg = BTreeSet::new();

    let (mut plan, ch) = rules::fold_constants(plan, &cx, &arg);
    if ch {
        cx.note("folded constant expressions");
    }
    plan = rules::push_filters(plan, &arg);
    if cfg.reorder {
        plan = pattern::reorder(plan, &cx, &arg);
    }
    plan = rules::merge_filters(plan, &arg);
    if cfg.indexes && !g.indexes().is_empty() {
        let mut ch = false;
        plan = rules::pick_indexes(plan, &cx, &arg, &mut ch);
    }
    if cfg.expand_mode {
        let mut est = Est::new(&st);
        let mut ch = false;
        plan = mark_expand_mode(plan, &mut est, &mut ch).0;
        if ch {
            cx.note("small frontiers expand row by row");
        }
    }
    if cfg.prune {
        let mut ch = false;
        plan = rules::prune_projections(plan, &mut ch);
        if ch {
            cx.note("pruned unused projections");
        }
    }
    let trace = cx.trace.into_inner();
    Optimized {
        plan,
        deps: st.into_deps(),
        trace,
    }
}
