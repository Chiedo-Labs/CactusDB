//! Statistics for the cost model.
//!
//! Three levels, from cheap and exact to sampled and cached:
//!
//! * **Counts** the store keeps or can answer in O(1) or O(n/64): nodes, nodes per label,
//!   relationships per type. Always exact, read fresh at planning time.
//! * **Type statistics** ([`TypeStats`]): distinct sources and targets of a relationship type
//!   and relationship counts per (source label, target label) pair, like Neo4j's count store.
//! * **Property statistics** ([`PropStats`]): per (label, key), the fraction of nodes with a
//!   value, the number of distinct values and an equi-depth histogram for range selectivity.
//!
//! The last two are built lazily by scanning (sampling above [`SAMPLE`] entities) and cached in a
//! [`StatsCache`] shared by every query. An entry is rebuilt once the count it was built from has
//! drifted by more than a quarter, or on request ([`StatsCache::clear`], `Database::analyze`).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::store::Graph;
use crate::store::index::KeyPart;

/// Entities examined at most per statistics build; larger populations are sampled evenly.
pub(crate) const SAMPLE: u64 = 50_000;

/// Number of histogram buckets.
const BUCKETS: usize = 32;

/// Marks "any label" in [`TypeStats::pairs`].
const ANY: u32 = u32::MAX;

/// Statistics of one relationship type.
#[derive(Debug, Clone, Default)]
pub(crate) struct TypeStats {
    /// Distinct nodes with at least one outgoing / incoming relationship of the type.
    pub sources: u64,
    pub targets: u64,
    /// Relationships by (source label, target label); [`ANY`] stands for every label.
    pub pairs: HashMap<(u32, u32), u64>,
}

/// Statistics of one (label, property key).
#[derive(Debug, Clone, Default)]
pub(crate) struct PropStats {
    /// Nodes of the label when built.
    pub nodes: u64,
    /// Fraction of them with a non-null value.
    pub non_null: f64,
    /// Estimated distinct values among the non-null ones.
    pub distinct: f64,
    /// Equi-depth bucket upper bounds over the numeric class, ascending (empty if the values are
    /// not numbers).
    pub numeric_bounds: Vec<f64>,
    /// Fraction of non-null values that are numbers.
    pub numeric_share: f64,
}

impl PropStats {
    /// Fraction of non-null values `v` with `v <= x` (numbers).
    pub(crate) fn numeric_cdf(&self, x: f64) -> Option<f64> {
        if self.numeric_bounds.is_empty() {
            return None;
        }
        let n = self.numeric_bounds.len() as f64;
        let below = self.numeric_bounds.iter().filter(|&&b| b <= x).count() as f64;
        Some((below / n).clamp(0.0, 1.0))
    }
}

#[derive(Debug, Clone)]
struct Slot<T> {
    value: Arc<T>,
    /// The count the entry was built from.
    built_from: u64,
}

/// Cached statistics shared by every query of a database.
#[derive(Debug, Default)]
pub(crate) struct StatsCache {
    types: Mutex<HashMap<String, Slot<TypeStats>>>,
    props: Mutex<HashMap<(String, String), Slot<PropStats>>>,
}

fn drifted(built_from: u64, now: u64) -> bool {
    let (a, b) = (built_from as f64, now as f64);
    (a - b).abs() > 0.25 * a.max(b).max(8.0)
}

impl StatsCache {
    /// Forgets everything; the next plan rebuilds what it needs.
    pub(crate) fn clear(&self) {
        self.types.lock().unwrap().clear();
        self.props.lock().unwrap().clear();
    }
}

/// What a cached plan depends on: a count it read and the value it saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Dep {
    Nodes,
    Label(String),
    Type(String),
}

/// The statistics one optimization run reads, remembering which counts it consulted.
pub(crate) struct Stats<'a> {
    pub(crate) g: &'a Graph,
    cache: &'a StatsCache,
    deps: RefCell<Vec<(Dep, u64)>>,
}

impl<'a> Stats<'a> {
    pub(crate) fn new(g: &'a Graph, cache: &'a StatsCache) -> Self {
        Self {
            g,
            cache,
            deps: RefCell::new(Vec::new()),
        }
    }

    pub(crate) fn into_deps(self) -> Vec<(Dep, u64)> {
        self.deps.into_inner()
    }

    fn note(&self, d: Dep, v: u64) {
        let mut deps = self.deps.borrow_mut();
        if !deps.iter().any(|(x, _)| *x == d) {
            deps.push((d, v));
        }
    }

    pub(crate) fn nodes(&self) -> f64 {
        let n = self.g.node_count();
        self.note(Dep::Nodes, n);
        n as f64
    }

    /// Nodes carrying `label` (0 for an unknown label).
    pub(crate) fn label_nodes(&self, label: &str) -> f64 {
        let n = self.g.label_id(label).map_or(0, |l| self.g.label_count(l));
        self.note(Dep::Label(label.to_string()), n);
        n as f64
    }

    pub(crate) fn type_stats(&self, ty: &str) -> Option<Arc<TypeStats>> {
        let id = self.g.rel_type_id(ty)?;
        let now = self.g.rel_count_of(id);
        self.note(Dep::Type(ty.to_string()), now);
        {
            let m = self.cache.types.lock().unwrap();
            if let Some(s) = m.get(ty)
                && !drifted(s.built_from, now)
            {
                return Some(s.value.clone());
            }
        }
        let built = Arc::new(build_type_stats(self.g, id));
        self.cache.types.lock().unwrap().insert(
            ty.to_string(),
            Slot {
                value: built.clone(),
                built_from: now,
            },
        );
        Some(built)
    }

    pub(crate) fn prop_stats(&self, label: &str, key: &str) -> Option<Arc<PropStats>> {
        let (l, k) = (self.g.label_id(label)?, self.g.prop_key_id(key)?);
        let now = self.g.label_count(l);
        let ck = (label.to_string(), key.to_string());
        {
            let m = self.cache.props.lock().unwrap();
            if let Some(s) = m.get(&ck)
                && !drifted(s.built_from, now)
            {
                return Some(s.value.clone());
            }
        }
        let built = Arc::new(build_prop_stats(self.g, l, k));
        self.cache.props.lock().unwrap().insert(
            ck,
            Slot {
                value: built.clone(),
                built_from: now,
            },
        );
        Some(built)
    }
}

fn build_type_stats(g: &Graph, ty: u32) -> TypeStats {
    let total = g.rel_count_of(ty);
    let step = (total / SAMPLE).max(1);
    let scale = step as f64;
    let hw = g.node_high_water() as usize;
    let mut src_seen = vec![false; hw];
    let mut dst_seen = vec![false; hw];
    let mut pairs: HashMap<(u32, u32), u64> = HashMap::new();
    let (mut sources, mut targets) = (0u64, 0u64);
    for (i, r) in g.rels_of_type(ty).enumerate() {
        if !(i as u64).is_multiple_of(step) {
            continue;
        }
        let (s, d) = g.rel_endpoints(r);
        if !src_seen[s as usize] {
            src_seen[s as usize] = true;
            sources += 1;
        }
        if !dst_seen[d as usize] {
            dst_seen[d as usize] = true;
            targets += 1;
        }
        let (sl, dl) = (g.node_labels(s), g.node_labels(d));
        let sk: Vec<u32> = sl.iter().copied().chain([ANY]).collect();
        let dk: Vec<u32> = dl.iter().copied().chain([ANY]).collect();
        for &a in &sk {
            for &b in &dk {
                *pairs.entry((a, b)).or_default() += 1;
            }
        }
    }
    let up = |x: u64| (x as f64 * scale).round() as u64;
    TypeStats {
        // Distinct counts do not scale linearly; sampling can only undercount them, so scale
        // gently and never beyond the population.
        sources: up(sources).min(g.node_count()).max(sources),
        targets: up(targets).min(g.node_count()).max(targets),
        pairs: pairs.into_iter().map(|(k, v)| (k, up(v))).collect(),
    }
}

fn build_prop_stats(g: &Graph, label: u32, key: u32) -> PropStats {
    let nodes = g.label_count(label);
    if nodes == 0 {
        return PropStats::default();
    }
    let step = (nodes / SAMPLE).max(1);
    let mut seen = 0u64;
    let mut with = 0u64;
    let mut distinct: HashSet<KeyPart> = HashSet::new();
    let mut nums: Vec<f64> = Vec::new();
    for (i, n) in g.label_members(label).enumerate() {
        if !(i as u64).is_multiple_of(step) {
            continue;
        }
        seen += 1;
        let Some(v) = g.node_prop(n, key) else {
            continue;
        };
        with += 1;
        let k = KeyPart::of(&v);
        match &k {
            KeyPart::Int(x) => nums.push(*x as f64),
            KeyPart::Float(x) if !x.is_nan() => nums.push(*x),
            _ => {}
        }
        distinct.insert(k);
    }
    if seen == 0 || with == 0 {
        return PropStats {
            nodes,
            non_null: 0.0,
            distinct: 0.0,
            ..PropStats::default()
        };
    }
    // Distinct-value extrapolation: if nearly every sampled value was new, the population is
    // (nearly) unique; otherwise the sample's distinct count is a good estimate.
    let d_sample = distinct.len() as f64;
    let ratio = d_sample / with as f64;
    let non_null = with as f64 / seen as f64;
    let pop_with = non_null * nodes as f64;
    let distinct_est = if ratio > 0.9 {
        pop_with * ratio
    } else {
        d_sample.max(1.0)
    };
    nums.sort_by(f64::total_cmp);
    let bounds = |len: usize| -> Vec<usize> {
        if len == 0 {
            return Vec::new();
        }
        (1..=BUCKETS)
            .map(|b| ((b * len) / BUCKETS).saturating_sub(1).min(len - 1))
            .collect()
    };
    PropStats {
        nodes,
        non_null,
        distinct: distinct_est.max(1.0),
        numeric_bounds: bounds(nums.len()).into_iter().map(|i| nums[i]).collect(),
        numeric_share: nums.len() as f64 / with as f64,
    }
}
