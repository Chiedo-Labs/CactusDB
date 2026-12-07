//! The plan cache.
//!
//! A query's text (plus the names of its parameters) maps to its optimized plan, so a repeated
//! statement skips parsing, analysis, planning and optimization. A cached plan is valid for a
//! graph version while
//!
//! * the schema is the one it was planned against (indexes and constraints, tracked by the
//!   version's schema counter), and
//! * every count its estimates read (nodes, nodes per label, relationships per type) is within a
//!   quarter of the value it saw: past that the statistics have moved enough that the plan may no
//!   longer be a good one, and the next execution plans again.
//!
//! Entries are evicted least recently used.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::exec::plan::Planned;
use crate::opt::stats::Dep;
use crate::store::Graph;

/// What to do with a planned statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Run,
    /// `EXPLAIN`: describe the plan, do not run it.
    Explain,
    /// `PROFILE`: run it and report what each operator did.
    Profile,
}

/// A planned, optimized statement.
#[derive(Debug)]
pub(crate) struct CachedPlan {
    pub mode: Mode,
    pub planned: Planned,
    pub schema_version: u64,
    pub deps: Vec<(Dep, u64)>,
    /// What the optimizer did, for diagnostics.
    pub trace: Vec<String>,
}

fn drifted(seen: u64, now: u64) -> bool {
    let (a, b) = (seen as f64, now as f64);
    (a - b).abs() > 0.25 * a.max(b).max(8.0)
}

impl CachedPlan {
    /// `true` if the plan can still be used on `g`.
    pub(crate) fn valid_for(&self, g: &Graph) -> bool {
        if self.schema_version != g.schema_version() {
            return false;
        }
        self.deps.iter().all(|(d, seen)| {
            let now = match d {
                Dep::Nodes => g.node_count(),
                Dep::Label(l) => g.label_id(l).map_or(0, |id| g.label_count(id)),
                Dep::Type(t) => g.rel_type_id(t).map_or(0, |id| g.rel_count_of(id)),
            };
            !drifted(*seen, now)
        })
    }
}

#[derive(Debug, Default)]
struct Inner {
    map: HashMap<String, (Arc<CachedPlan>, u64)>,
    tick: u64,
}

/// A bounded, least-recently-used plan cache.
#[derive(Debug)]
pub(crate) struct PlanCache {
    inner: Mutex<Inner>,
    cap: usize,
    hits: AtomicU64,
    misses: AtomicU64,
    replans: AtomicU64,
}

/// Cache counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanCacheStats {
    /// Statements served from the cache.
    pub hits: u64,
    /// Statements planned because they were not cached.
    pub misses: u64,
    /// Cached plans discarded because the schema or the statistics had changed.
    pub replans: u64,
    /// Plans currently cached.
    pub entries: usize,
}

impl PlanCache {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            cap,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            replans: AtomicU64::new(0),
        }
    }

    pub(crate) fn get(&self, key: &str, g: &Graph) -> Option<Arc<CachedPlan>> {
        if self.cap == 0 {
            return None;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.tick += 1;
        let tick = inner.tick;
        let stale = match inner.map.get_mut(key) {
            Some((plan, last)) => {
                if plan.valid_for(g) {
                    *last = tick;
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Some(plan.clone());
                }
                true
            }
            None => false,
        };
        if stale {
            inner.map.remove(key);
            self.replans.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        None
    }

    pub(crate) fn put(&self, key: String, plan: Arc<CachedPlan>) {
        if self.cap == 0 {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.tick += 1;
        let tick = inner.tick;
        if inner.map.len() >= self.cap
            && !inner.map.contains_key(&key)
            && let Some(oldest) = inner
                .map
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone())
        {
            inner.map.remove(&oldest);
        }
        inner.map.insert(key, (plan, tick));
    }

    pub(crate) fn remove(&self, key: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .remove(key);
    }

    pub(crate) fn clear(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .clear();
    }

    pub(crate) fn stats(&self) -> PlanCacheStats {
        PlanCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            replans: self.replans.load(Ordering::Relaxed),
            entries: self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .map
                .len(),
        }
    }
}
