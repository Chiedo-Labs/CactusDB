//! `PROFILE`: per-operator row counts, time and database hits.
//!
//! Operators are numbered in pre-order by the address of their [`Plan`] node, so the numbering
//! survives sub-plans that are built again for every outer row (`Apply`, `MERGE`). Time and hits
//! are *exclusive*: a parent does not include what its inputs spent.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::batch::Batch;
use super::ops::{Ctx, Op};
use super::plan::Plan;
use crate::error::Result;

/// What one operator did.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OpStats {
    pub rows: u64,
    pub calls: u64,
    pub time: Duration,
    pub hits: u64,
}

#[derive(Debug, Default)]
struct Inner {
    stats: Vec<OpStats>,
    /// Inclusive (time, hits) of the children of each running `next` call.
    stack: Vec<(Duration, u64)>,
}

/// Collects [`OpStats`] while a plan runs.
#[derive(Debug)]
pub(crate) struct Profiler {
    ids: HashMap<usize, usize>,
    inner: RefCell<Inner>,
}

impl Profiler {
    /// Numbers every operator of `plan` in pre-order.
    pub(crate) fn new(plan: &Plan) -> Self {
        fn walk(p: &Plan, ids: &mut HashMap<usize, usize>) {
            let id = ids.len();
            ids.insert(p as *const Plan as usize, id);
            for c in p.children() {
                walk(c, ids);
            }
        }
        let mut ids = HashMap::new();
        walk(plan, &mut ids);
        let n = ids.len();
        Self {
            ids,
            inner: RefCell::new(Inner {
                stats: vec![OpStats::default(); n],
                stack: Vec::new(),
            }),
        }
    }

    pub(crate) fn id_of(&self, p: &Plan) -> Option<usize> {
        self.ids.get(&(p as *const Plan as usize)).copied()
    }

    pub(crate) fn stats(&self) -> Vec<OpStats> {
        self.inner.borrow().stats.clone()
    }
}

/// Wraps an operator to account for it.
pub(crate) struct Profiled {
    pub(crate) inner: Box<dyn Op>,
    pub(crate) id: usize,
}

impl Op for Profiled {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        let Some(prof) = cx.ctl.profiler() else {
            return self.inner.next(cx);
        };
        prof.inner.borrow_mut().stack.push((Duration::ZERO, 0));
        let hits0 = cx.ctl.hits();
        let t0 = Instant::now();
        let r = self.inner.next(cx);
        let elapsed = t0.elapsed();
        let hits = cx.ctl.hits() - hits0;
        let mut inner = prof.inner.borrow_mut();
        let (child_t, child_h) = inner.stack.pop().unwrap_or_default();
        let s = &mut inner.stats[self.id];
        s.calls += 1;
        s.time += elapsed.saturating_sub(child_t);
        s.hits += hits.saturating_sub(child_h);
        if let Ok(Some(b)) = &r {
            s.rows += b.active_len() as u64;
        }
        if let Some(parent) = inner.stack.last_mut() {
            parent.0 += elapsed;
            parent.1 += hits;
        }
        r
    }
}
