//! The embedded API: open a database, run queries, use transactions.
//!
//! A [`Database`] is a cheap, cloneable handle that can be shared between threads.
//!
//! * [`Database::execute`] (and its variants) runs one statement. A read-only statement runs on a
//!   snapshot of the newest committed version and never waits for writers; a statement that
//!   writes is its own transaction (auto-commit).
//! * [`Database::begin_read`] pins one version for several statements: a *read transaction*.
//! * [`Database::begin_write`] starts a *write transaction*: it waits its turn for the single
//!   write latch, sees its own writes, and either [`WriteTransaction::commit`]s (becoming the new
//!   committed version) or rolls back (dropping it does the same). A statement that fails inside
//!   a write transaction poisons it: only rollback is possible afterwards.
//! * Opened on a directory ([`Database::open`]), commits are written to a write-ahead log and the
//!   database recovers its exact committed state after a crash; [`Database::checkpoint`] bounds
//!   the log with a snapshot.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use cactusdb_cypher::{
    AnalyzeOptions, AutoLiteral, SchemaCommand, Statement, parameterize, parse_statement,
};

pub use crate::engine::{CheckpointInfo, CommitInfo};
use crate::engine::{Shared, WriteTx};
use crate::error::{Error, Result, TxErrorKind};
use crate::exec::ctl::QueryCtl;
pub use crate::exec::ctl::{CancelToken, QueryOptions};
use crate::exec::ops::QueryStats;
use crate::exec::plan::Planned;
use crate::exec::planner::plan_query;
use crate::exec::profile::Profiler;
use crate::exec::val::Val;
use crate::exec::write::{execute_read, execute_write};
use crate::opt::card::Est;
use crate::opt::describe::describe;
use crate::opt::stats::Stats;
use crate::opt::{OptConfig, PlanNode, optimize};
use crate::plancache::{CachedPlan, Mode, PlanCacheStats};
use crate::store::{
    DEFAULT_BLOCK, DEFAULT_MERGE_MAX, DEFAULT_MERGE_RATIO, DEFAULT_MERGE_THRESHOLD, Graph,
    MergePolicy,
};
use crate::value::Value;
pub use crate::wal::FsyncPolicy;

/// Query parameters, referenced in queries as `$name`.
pub type Params = HashMap<String, Value>;

/// Database options.
#[derive(Debug, Clone)]
pub struct Config {
    /// Relationship matrices grow in multiples of this many nodes. Larger blocks mean
    /// fewer resizes; smaller blocks waste less memory on tiny graphs.
    pub node_capacity_block: u64,
    /// The *baseline* of the delta merge policy: a relationship type's delta (cells
    /// added, changed or hidden since its last merge) is never merged while it holds this many
    /// entries or fewer, however small the main matrix is. A write transaction publishes in time
    /// proportional to its own changes (the delta is a persistent map), a merge in time
    /// proportional to the main matrix.
    pub delta_merge_threshold: usize,
    /// The size-relative part of the merge policy: a delta is merged once it exceeds this
    /// fraction of its main matrix's entries (so a big graph merges proportionally less often),
    /// but not before `delta_merge_threshold` and not after `delta_merge_max`. The effective
    /// threshold is `max(delta_merge_threshold, min(ratio * main entries, delta_merge_max))`.
    /// `0.0` turns the relative rule off (a fixed `delta_merge_threshold`).
    pub delta_merge_ratio: f64,
    /// The ceiling of the merge policy: a delta larger than this is always merged. A commit no longer
    /// pays for the delta's size, but every traversal step merges the delta's rows into main's,
    /// so the ceiling bounds read cost and memory held by the delta.
    pub delta_merge_max: usize,
    /// How many writers may wait for the write latch; more are refused at once with a retryable
    /// error (backpressure).
    pub max_queued_writers: usize,
    /// How long a writer waits for the write latch before failing with a retryable error.
    pub write_acquire_timeout: Option<Duration>,
    /// An explicit write transaction idle for this long loses the latch when another writer
    /// waits.
    pub tx_idle_timeout: Option<Duration>,
    /// An explicit write transaction running longer than this fails its next statement or commit,
    /// and loses the latch if another writer waits.
    pub tx_max_duration: Option<Duration>,
    /// When commits reach stable storage (durable databases only).
    pub fsync: FsyncPolicy,
    /// Size at which the write-ahead log starts a new segment file.
    pub wal_segment_bytes: u64,
    /// Write a snapshot in the background once this many log bytes accumulate since the last one
    /// (`None` disables automatic checkpoints; [`Database::checkpoint`] still works).
    pub checkpoint_wal_bytes: Option<u64>,
    /// Which optimizer rules run (all of them by default).
    pub optimizer: OptConfig,
    /// How many optimized plans to keep (`0` turns the plan cache off).
    pub plan_cache_size: usize,
    /// Share plans between queries that differ only in their constants, by treating eligible
    /// literals as parameters (see `cactusdb_cypher::parameterize` for which). On by default.
    pub parameterize_literals: bool,
    /// Memory governance: a reader that has held its snapshot longer than this is
    /// *killed*: its running statement is cancelled and every later statement fails with
    /// [`TxErrorKind::SnapshotExpired`] until the reader is dropped, which is what frees the
    /// memory the old version pins. `None` never kills by age.
    pub read_snapshot_max_age: Option<Duration>,
    /// A reader whose snapshot is more than this many commits behind the newest version is killed
    /// the same way. A bound on how far write load can drag old versions away from the shared
    /// storage. `None` (the default) never kills by lag.
    pub read_snapshot_max_lag: Option<u64>,
    /// Group-commit tuning: the writer that performs the shared `fsync` first waits
    /// this long, if at least `group_commit_min_queued` other writers are queued, so that their
    /// records join it. Trades up to this much commit latency for fewer `fsync`s under write
    /// contention. `None` (the default) never waits.
    pub group_commit_delay: Option<Duration>,
    /// How many writers must be queued for `group_commit_delay` to apply.
    pub group_commit_min_queued: usize,
}

impl Config {
    pub(crate) fn merge_policy(&self) -> MergePolicy {
        MergePolicy {
            baseline: self.delta_merge_threshold,
            ratio: self.delta_merge_ratio.max(0.0),
            ceiling: self.delta_merge_max.max(self.delta_merge_threshold),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            node_capacity_block: DEFAULT_BLOCK,
            delta_merge_threshold: DEFAULT_MERGE_THRESHOLD,
            delta_merge_ratio: DEFAULT_MERGE_RATIO,
            delta_merge_max: DEFAULT_MERGE_MAX,
            max_queued_writers: 64,
            write_acquire_timeout: Some(Duration::from_secs(30)),
            tx_idle_timeout: Some(Duration::from_secs(60)),
            tx_max_duration: Some(Duration::from_secs(600)),
            fsync: FsyncPolicy::Always,
            wal_segment_bytes: 64 << 20,
            checkpoint_wal_bytes: Some(256 << 20),
            optimizer: OptConfig::default(),
            plan_cache_size: 512,
            parameterize_literals: true,
            read_snapshot_max_age: Some(Duration::from_secs(3600)),
            read_snapshot_max_lag: None,
            group_commit_delay: None,
            group_commit_min_queued: 1,
        }
    }
}

/// Counters describing the database, for monitoring and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DbStats {
    /// Live nodes in the newest committed version.
    pub nodes: u64,
    /// Live relationships.
    pub relationships: u64,
    /// Sequence number of the newest committed transaction.
    pub lsn: u64,
    /// Transactions committed since this handle opened the database.
    pub commits: u64,
    /// Delta entries awaiting a merge, summed over relationship types.
    pub delta_entries: usize,
    /// Write-ahead-log segment files (0 for an in-memory database).
    pub wal_segments: usize,
    /// Writers waiting for the latch right now.
    pub queued_writers: usize,
    /// Transactions evicted from the latch since open.
    pub evictions: u64,
    /// `true` if the database writes a log.
    pub durable: bool,
    /// Bytes of a torn or damaged log tail that recovery discarded when this database was opened
    /// (0 after a clean shutdown).
    pub recovery_truncated_bytes: u64,
    /// The error of the last background checkpoint, if it failed.
    pub last_checkpoint_error: Option<String>,
    /// Snapshots pinned by readers right now (read transactions and running read statements).
    pub pinned_snapshots: usize,
    /// How long the oldest pinned snapshot has been held (zero if none).
    pub oldest_snapshot_age: Duration,
    /// How many commits the oldest pinned snapshot is behind the newest version.
    pub oldest_snapshot_lag: u64,
    /// Readers killed by the memory-governance policy since open.
    pub snapshots_killed: u64,
    /// Write transactions that obtained the write latch since open.
    pub writes_started: u64,
    /// Total time writers spent waiting for the write latch since open.
    pub write_wait_total: Duration,
    /// Writers refused (queue full) or timed out at the latch since open.
    pub writes_rejected: u64,
    /// Total time commits took from start to acknowledgement since open.
    pub commit_time_total: Duration,
    /// `fsync` calls on the write-ahead log since open. `commits / fsyncs` is the group-commit
    /// factor.
    pub fsyncs: u64,
    /// Versions committed but not yet visible (waiting for their `fsync`).
    pub staged_versions: usize,
}

/// A property graph database.
///
/// Clone the handle to share the database between threads.
#[derive(Debug, Clone)]
pub struct Database {
    shared: Arc<Shared>,
}

fn cache_key(query: &str, params: &Params) -> String {
    let mut names: Vec<&str> = params.keys().map(String::as_str).collect();
    names.sort_unstable();
    format!("{}\u{0}{}", names.join(","), query)
}

fn to_vals(params: &Params) -> Result<HashMap<String, Val>> {
    params
        .iter()
        .map(|(k, v)| Ok((k.clone(), Val::from_value(v)?)))
        .collect()
}

/// A statement ready to run.
enum Prepared {
    Query(Arc<CachedPlan>),
    Schema(SchemaCommand),
}

/// Parses, analyzes, plans and optimizes `query` for the graph version `graph`, or finds the
/// plan in the cache. Also returns the values of the literals that were turned into parameters
/// (to be bound next to the caller's own).
fn prepare(
    shared: &Shared,
    graph: &Graph,
    query: &str,
    params: &Params,
    strict_params: bool,
) -> Result<(Prepared, Vec<(String, Val)>)> {
    let auto = if shared.config.parameterize_literals {
        parameterize(query)
    } else {
        None
    };
    let (key, extra) = match &auto {
        Some(a) => {
            let mut vals = Vec::with_capacity(a.literals.len());
            for (name, lit) in &a.literals {
                let v = match lit {
                    AutoLiteral::Int(i) => Value::Int(*i),
                    AutoLiteral::Float(f) => Value::Float(*f),
                    AutoLiteral::Str(s) => Value::String(s.clone()),
                    _ => return Err(Error::Unsupported("this literal kind")),
                };
                vals.push((name.clone(), Val::from_value(&v)?));
            }
            (cache_key(&a.key, params), vals)
        }
        None => (cache_key(query, params), Vec::new()),
    };
    if let Some(p) = shared.plans.get(&key, graph) {
        return Ok((Prepared::Query(p), extra));
    }
    // Errors are reported against the text the caller wrote.
    let stmt = parse_statement(query).map_err(|e| Error::from_parse(e, query))?;
    let (ast, mode) = match stmt {
        Statement::Query(q) => (q, Mode::Run),
        Statement::Explain(q) => (q, Mode::Explain),
        Statement::Profile(q) => (q, Mode::Profile),
        Statement::Schema(c) => return Ok((Prepared::Schema(c), Vec::new())),
        _ => return Err(Error::Unsupported("this kind of statement")),
    };
    let names: BTreeSet<String> = params.keys().cloned().collect();
    let mut opts = AnalyzeOptions::default();
    // `EXPLAIN` of a query with parameters needs no values for them.
    opts.parameters = strict_params.then_some(names);
    let analysis = cactusdb_cypher::analyze_with_source(&ast, query, &opts)
        .map_err(|e| Error::from_parse(e, query))?;
    // Plan the parameterized text, so the plan is the same for every value of the constants.
    let (plan_ast, plan_text, key) = match &auto {
        Some(a) => match parse_statement(&a.text) {
            Ok(Statement::Query(q) | Statement::Explain(q) | Statement::Profile(q)) => {
                (q, a.text.as_str(), key)
            }
            _ => (ast, query, cache_key(query, params)),
        },
        None => (ast, query, key),
    };
    let extra = if plan_text == query {
        Vec::new()
    } else {
        extra
    };
    let planned = plan_query(&plan_ast, plan_text, &analysis.columns)?;
    let Planned {
        plan,
        columns,
        writes,
        slot_names,
    } = planned;
    let opt = optimize(plan, graph, &shared.stats, &shared.config.optimizer);
    let cached = Arc::new(CachedPlan {
        mode,
        planned: Planned {
            plan: opt.plan,
            columns,
            writes,
            slot_names,
        },
        schema_version: graph.schema_version(),
        deps: opt.deps,
        trace: opt.trace,
    });
    shared.plans.put(key, cached.clone());
    Ok((Prepared::Query(cached), extra))
}

fn expired_error(reason: crate::pins::KillReason) -> Error {
    Error::tx(
        TxErrorKind::SnapshotExpired,
        match reason {
            crate::pins::KillReason::Age => {
                "the snapshot was held longer than the allowed maximum age and was released; \
                 begin a new transaction"
            }
            crate::pins::KillReason::Lag => {
                "the snapshot fell too many commits behind the newest version and was released; \
                 begin a new transaction"
            }
        },
    )
}

/// The caller's options with the pin's kill token linked into their cancellation.
fn with_pin(options: &QueryOptions, pin: &crate::pins::Pin) -> QueryOptions {
    let mut o = options.clone();
    o.cancel = Some(match &options.cancel {
        Some(c) => CancelToken::linked(c, pin.token()),
        None => pin.token().clone(),
    });
    o
}

/// A statement cancelled because its pin was killed reports that, not a bare cancellation.
fn killed_as_expired(r: Result<QueryResult>, pin: &crate::pins::Pin) -> Result<QueryResult> {
    match (r, pin.killed()) {
        (Err(Error::Cancelled), Some(reason)) => Err(expired_error(reason)),
        (r, _) => r,
    }
}

fn is_stale(e: &Error) -> bool {
    e.class() == Some("StalePlan")
}

fn plan_node(
    shared: &Shared,
    graph: &Graph,
    p: &CachedPlan,
    stats: Option<&[crate::exec::profile::OpStats]>,
) -> PlanNode {
    let st = Stats::new(graph, &shared.stats);
    let mut est = Est::new(&st);
    describe(&p.planned.plan, &mut est, stats, &p.planned.slot_names)
}

fn materialize(
    graph: &Graph,
    columns: &[String],
    batches: &[crate::exec::batch::Batch],
    ctl: &QueryCtl,
    stats: QueryStats,
) -> Result<QueryResult> {
    let ncols = columns.len();
    let mut rows = Vec::new();
    if ncols > 0 {
        for b in batches {
            for r in b.rows() {
                ctl.tick()?;
                let row: Vec<Value> = (0..ncols)
                    .map(|c| b.get(c, r as usize).materialize(graph))
                    .collect();
                ctl.reserve(64 * ncols)?;
                rows.push(row);
            }
        }
    }
    Ok(QueryResult {
        columns: columns.to_vec(),
        rows,
        stats,
        plan: None,
        schema: false,
    })
}

fn explained(shared: &Shared, graph: &Graph, p: &CachedPlan) -> QueryResult {
    QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
        stats: QueryStats::default(),
        plan: Some(plan_node(shared, graph, p, None)),
        schema: false,
    }
}

fn run_read(
    shared: &Shared,
    graph: &Graph,
    p: &CachedPlan,
    params: &HashMap<String, Val>,
    options: &QueryOptions,
) -> Result<QueryResult> {
    if p.mode == Mode::Explain {
        return Ok(explained(shared, graph, p));
    }
    let mut ctl = QueryCtl::new(options);
    let prof = (p.mode == Mode::Profile).then(|| Rc::new(Profiler::new(&p.planned.plan)));
    if let Some(prof) = &prof {
        ctl = ctl.with_profiler(prof.clone());
    }
    let batches = execute_read(&p.planned.plan, graph, params, &ctl)?;
    let mut r = materialize(
        graph,
        &p.planned.columns,
        &batches,
        &ctl,
        QueryStats::default(),
    )?;
    if let Some(prof) = prof {
        r.plan = Some(plan_node(shared, graph, p, Some(&prof.stats())));
    }
    Ok(r)
}

fn run_write(
    shared: &Shared,
    graph: &mut Graph,
    p: &CachedPlan,
    params: &HashMap<String, Val>,
    options: &QueryOptions,
) -> Result<QueryResult> {
    let ctl = QueryCtl::new(options);
    let mut stats = QueryStats::default();
    let plan = p.planned.plan.clone();
    let batches = execute_write(plan, graph, params, &ctl, &mut stats)?;
    // Constraints hold at the end of every statement, not between its steps.
    graph.verify_constraints()?;
    let mut r = materialize(graph, &p.planned.columns, &batches, &ctl, stats)?;
    if p.mode == Mode::Profile {
        // Operators of an updating statement run in lowered form, so only the estimates are
        // shown; the update counters are in `stats()`.
        r.plan = Some(plan_node(shared, graph, p, None));
    }
    Ok(r)
}

fn schema_result(cols: Vec<String>, rows: Vec<Vec<Value>>) -> QueryResult {
    QueryResult {
        columns: cols,
        rows,
        stats: QueryStats::default(),
        plan: None,
        schema: false,
    }
}

fn check_schema_allowed(options: &QueryOptions) -> Result<()> {
    if options.deny_schema {
        return Err(Error::classified(
            "Forbidden",
            "schema commands need the administrator role",
        ));
    }
    Ok(())
}

fn run_schema(graph: &mut Graph, cmd: &SchemaCommand) -> Result<QueryResult> {
    let stats = crate::schema_cmd::run(graph, cmd)?;
    // Settle first: building an index may read, and constraints must hold before commit.
    graph.verify_constraints()?;
    Ok(QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
        stats,
        plan: None,
        schema: true,
    })
}

impl Database {
    /// Opens an empty in-memory database with default options.
    pub fn open_in_memory() -> Result<Self> {
        Self::with_config(Config::default())
    }

    /// Opens an empty in-memory database.
    pub fn with_config(config: Config) -> Result<Self> {
        Ok(Self {
            shared: Shared::open_in_memory(config)?,
        })
    }

    /// Opens (creating it if needed) a durable database in `dir` with default options. Recovers
    /// the committed state from the newest snapshot and the write-ahead log.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_config(dir, Config::default())
    }

    /// Opens a durable database with explicit options.
    pub fn open_with_config(dir: impl AsRef<Path>, config: Config) -> Result<Self> {
        Ok(Self {
            shared: Shared::open_dir(dir.as_ref(), config)?,
        })
    }

    /// Runs a query without parameters.
    pub fn execute(&self, query: &str) -> Result<QueryResult> {
        self.execute_with_params(query, &Params::new())
    }

    /// Runs a query with parameters.
    pub fn execute_with_params(&self, query: &str, params: &Params) -> Result<QueryResult> {
        self.execute_with_options(query, params, &QueryOptions::default())
    }

    /// Runs a query with parameters and per-query limits (time, memory, cancellation).
    ///
    /// A read-only statement runs on a snapshot and never waits for writers. A statement that
    /// writes runs as its own transaction: it is atomic, so a statement that fails (including by
    /// timeout, cancellation or memory limit) changes nothing.
    pub fn execute_with_options(
        &self,
        query: &str,
        params: &Params,
        options: &QueryOptions,
    ) -> Result<QueryResult> {
        let shared = &self.shared;
        let base_vals = to_vals(params)?;
        for attempt in 0..2 {
            let (snap, pin) = shared.pinned_snapshot();
            let (prepared, auto) = prepare(shared, &snap, query, params, true)?;
            let mut vals = base_vals.clone();
            vals.extend(auto);
            match prepared {
                Prepared::Schema(cmd) if crate::schema_cmd::is_show(&cmd) => {
                    let (c, r) = crate::schema_cmd::show(&snap, &cmd);
                    return Ok(schema_result(c, r));
                }
                Prepared::Schema(cmd) => {
                    check_schema_allowed(options)?;
                    let mut tx = shared.begin_write(false)?;
                    tx.check()?;
                    return match run_schema(tx.graph_mut(), &cmd) {
                        Ok(r) => {
                            tx.commit()?;
                            Ok(r)
                        }
                        Err(e) => {
                            tx.rollback();
                            Err(e)
                        }
                    };
                }
                Prepared::Query(p) => {
                    if p.mode == Mode::Explain || !p.planned.writes {
                        let linked = with_pin(options, &pin);
                        match killed_as_expired(run_read(shared, &snap, &p, &vals, &linked), &pin) {
                            Err(e) if is_stale(&e) && attempt == 0 => {
                                shared.plans.remove(&cache_key(query, params));
                                continue;
                            }
                            r => return r,
                        }
                    }
                    let mut tx = shared.begin_write(false)?;
                    tx.check()?;
                    // The version this writer builds on may be newer than the one the plan was
                    // made for.
                    let p = if p.schema_version == tx.graph_mut().schema_version() {
                        p
                    } else {
                        match prepare(shared, tx.graph_mut(), query, params, true) {
                            Ok((Prepared::Query(p), _)) => p,
                            Ok((Prepared::Schema(_), _)) => unreachable!("same text, same kind"),
                            Err(e) => {
                                tx.rollback();
                                return Err(e);
                            }
                        }
                    };
                    let result = run_write(shared, tx.graph_mut(), &p, &vals, options);
                    return match result {
                        Ok(r) => {
                            tx.commit()?;
                            Ok(r)
                        }
                        Err(e) => {
                            tx.rollback();
                            Err(e)
                        }
                    };
                }
            }
        }
        unreachable!("the second attempt always returns")
    }

    /// Pins the newest committed version for a series of reads.
    pub fn begin_read(&self) -> ReadTransaction {
        let (graph, pin) = self.shared.pinned_snapshot();
        ReadTransaction {
            graph,
            shared: self.shared.clone(),
            pin: Arc::new(pin),
        }
    }

    /// Applies the memory-governance policy now: kills every reader whose snapshot is older than
    /// [`Config::read_snapshot_max_age`] or further behind than [`Config::read_snapshot_max_lag`].
    /// A background thread does this about four times per age limit; call it directly for
    /// deterministic tests. Returns how many readers were newly killed.
    pub fn reap_snapshots(&self) -> usize {
        self.shared.reap_pins()
    }

    /// Runs several statements as one write transaction and commits once: all of them take effect
    /// or none does. One latch acquisition, one log record and one `fsync` for the whole batch,
    /// which is how to push many small writes through the single writer. If a
    /// statement fails, its error is returned and nothing is committed.
    pub fn execute_batch(&self, statements: &[(&str, Params)]) -> Result<Vec<QueryResult>> {
        let mut tx = WriteTransaction {
            tx: self.shared.begin_write(false)?,
        };
        let mut out = Vec::with_capacity(statements.len());
        for (query, params) in statements {
            out.push(tx.execute_with_params(query, params)?);
        }
        tx.commit()?;
        Ok(out)
    }

    /// Stops this database taking writes for good (its registry dropped it). Readers holding a
    /// version finish on it.
    pub(crate) fn retire(&self) {
        self.shared.mark_dropped();
    }

    /// Starts a write transaction, waiting for its turn. Fails with a retryable error when the
    /// queue is full or the wait times out (see [`Error::is_transient`]).
    pub fn begin_write(&self) -> Result<WriteTransaction> {
        Ok(WriteTransaction {
            tx: self.shared.begin_write(true)?,
        })
    }

    /// Plans a query for the newest committed version and returns the operator tree (root first)
    /// as text, with the optimizer's row estimates. Not a stable format; see
    /// [`Database::explain_plan`] for the structured form.
    pub fn explain(&self, query: &str) -> Result<String> {
        Ok(self.explain_plan(query)?.render_tree())
    }

    /// Plans a query for the newest committed version and returns the operator tree with
    /// estimates, without running it. The same as running `EXPLAIN query`.
    pub fn explain_plan(&self, query: &str) -> Result<PlanNode> {
        let snap = self.shared.snapshot();
        match prepare(&self.shared, &snap, query, &Params::new(), false)?.0 {
            Prepared::Query(p) => Ok(plan_node(&self.shared, &snap, &p, None)),
            Prepared::Schema(_) => Err(Error::Unsupported("EXPLAIN of a schema command")),
        }
    }

    /// What the optimizer did to a query: one line per rule that changed the plan. For
    /// diagnostics and tests; the wording is not stable.
    pub fn optimizer_trace(&self, query: &str) -> Result<Vec<String>> {
        let snap = self.shared.snapshot();
        match prepare(&self.shared, &snap, query, &Params::new(), false)?.0 {
            Prepared::Query(p) => Ok(p.trace.clone()),
            Prepared::Schema(_) => Ok(Vec::new()),
        }
    }

    /// Forgets cached statistics and plans, so the next statements are planned from fresh
    /// numbers. (Statistics are otherwise refreshed when the data has drifted by about a
    /// quarter.)
    pub fn analyze(&self) {
        self.shared.stats.clear();
        self.shared.plans.clear();
    }

    /// Plan cache counters.
    pub fn plan_cache_stats(&self) -> PlanCacheStats {
        self.shared.plans.stats()
    }

    /// Number of nodes in the newest committed version.
    pub fn node_count(&self) -> u64 {
        self.shared.snapshot().node_count()
    }

    /// Number of relationships in the newest committed version.
    pub fn relationship_count(&self) -> u64 {
        self.shared.snapshot().rel_count()
    }

    /// Counters for monitoring.
    pub fn stats(&self) -> DbStats {
        let g = self.shared.snapshot();
        let pins = self.shared.pin_stats();
        let w = self.shared.write_stats();
        DbStats {
            nodes: g.node_count(),
            relationships: g.rel_count(),
            lsn: g.lsn,
            commits: self.shared.commits(),
            delta_entries: g.delta_entries(),
            wal_segments: self.shared.wal_segments(),
            queued_writers: self.shared.latch.queue_len(),
            evictions: self.shared.latch.evictions(),
            durable: self.shared.is_durable(),
            recovery_truncated_bytes: self.shared.recovery_truncated_bytes(),
            last_checkpoint_error: self.shared.last_checkpoint_error(),
            pinned_snapshots: pins.active,
            oldest_snapshot_age: pins.oldest_age,
            oldest_snapshot_lag: pins.oldest_lag,
            snapshots_killed: pins.killed_total,
            writes_started: w.started,
            write_wait_total: Duration::from_nanos(w.latch_wait_ns),
            writes_rejected: w.rejected,
            commit_time_total: Duration::from_nanos(w.commit_ns),
            fsyncs: w.fsyncs,
            staged_versions: w.staged,
        }
    }

    /// Runs `f` against a write transaction's graph and commits (auto-commit helper for loaders).
    pub(crate) fn write_with<T>(&self, f: impl FnOnce(&mut Graph) -> Result<T>) -> Result<T> {
        let mut tx = self.shared.begin_write(false)?;
        tx.check()?;
        match f(tx.graph_mut()) {
            Ok(v) => {
                tx.commit()?;
                Ok(v)
            }
            Err(e) => {
                tx.rollback();
                Err(e)
            }
        }
    }

    /// Bulk-creates `count` nodes with an optional label and returns the id of the first one.
    /// Ids are consecutive on a database without deleted nodes. One transaction.
    pub fn create_nodes(&self, label: Option<&str>, count: u64) -> Result<u64> {
        self.write_with(|g| {
            let first = g.node_high_water();
            let labels: Vec<u32> = label.map(|l| g.intern_label(l)).into_iter().collect();
            for _ in 0..count {
                g.create_node(&labels, Vec::new());
            }
            Ok(first)
        })
    }

    /// Bulk-creates relationships of one type between existing node ids, as one transaction.
    ///
    /// Parallel edges and self loops are allowed. Fails (creating nothing) if an id does not
    /// exist.
    pub fn create_relationships(&self, rel_type: &str, edges: &[(u64, u64)]) -> Result<()> {
        self.write_with(|g| {
            if let Some(&(s, d)) = edges
                .iter()
                .find(|&&(s, d)| !g.node_exists(s) || !g.node_exists(d))
            {
                return Err(Error::runtime(format!(
                    "relationship endpoint ({s}, {d}) refers to a node that does not exist"
                )));
            }
            let ty = g.intern_rel_type(rel_type)?;
            for &(s, d) in edges {
                g.create_edge(ty, s, d, Vec::new())?;
            }
            Ok(())
        })
    }

    /// Writes a snapshot of the newest committed version and removes the log it covers. Readers
    /// and writers keep running meanwhile. Fails on an in-memory database.
    pub fn checkpoint(&self) -> Result<CheckpointInfo> {
        self.shared.checkpoint()
    }

    /// How much of the newest version's storage `pinned` still shares, as `(shared, total)`
    /// chunks. The difference is what a long-lived reader keeps alive on top of the newest
    /// version. Diagnostics for benchmarks; the unit is an implementation detail.
    #[doc(hidden)]
    pub fn version_sharing(&self, pinned: &ReadTransaction) -> (usize, usize) {
        self.shared.snapshot().sharing(&pinned.graph)
    }

    pub(crate) fn snapshot_graph(&self) -> Arc<Graph> {
        self.shared.snapshot()
    }
}

/// A pinned, immutable version of the database. Statements see exactly the transactions that had
/// committed when it began, no matter what commits later. It never blocks, and never blocks
/// writers.
#[derive(Debug, Clone)]
pub struct ReadTransaction {
    graph: Arc<Graph>,
    shared: Arc<Shared>,
    /// Registers this snapshot with the memory-governance policy; shared by clones.
    pin: Arc<crate::pins::Pin>,
}

impl ReadTransaction {
    /// Runs a read-only query.
    pub fn execute(&self, query: &str) -> Result<QueryResult> {
        self.execute_with_params(query, &Params::new())
    }

    /// Runs a read-only query with parameters.
    pub fn execute_with_params(&self, query: &str, params: &Params) -> Result<QueryResult> {
        self.execute_with_options(query, params, &QueryOptions::default())
    }

    /// Runs a read-only query with parameters and limits. A statement that writes fails with a
    /// [`TxErrorKind::ReadOnly`] error.
    pub fn execute_with_options(
        &self,
        query: &str,
        params: &Params,
        options: &QueryOptions,
    ) -> Result<QueryResult> {
        if let Some(reason) = self.pin.killed() {
            return Err(expired_error(reason));
        }
        let options = &with_pin(options, &self.pin);
        let base_vals = to_vals(params)?;
        for attempt in 0..2 {
            let (prepared, auto) = prepare(&self.shared, &self.graph, query, params, true)?;
            let mut vals = base_vals.clone();
            vals.extend(auto);
            match prepared {
                Prepared::Schema(cmd) if crate::schema_cmd::is_show(&cmd) => {
                    let (c, r) = crate::schema_cmd::show(&self.graph, &cmd);
                    return Ok(schema_result(c, r));
                }
                Prepared::Schema(_) => {
                    return Err(Error::tx(
                        TxErrorKind::ReadOnly,
                        "a read transaction cannot run a schema command",
                    ));
                }
                Prepared::Query(p) => {
                    if p.planned.writes && p.mode != Mode::Explain {
                        return Err(Error::tx(
                            TxErrorKind::ReadOnly,
                            "a read transaction cannot run a statement that writes",
                        ));
                    }
                    match killed_as_expired(
                        run_read(&self.shared, &self.graph, &p, &vals, options),
                        &self.pin,
                    ) {
                        Err(e) if is_stale(&e) && attempt == 0 => {
                            self.shared.plans.remove(&cache_key(query, params));
                        }
                        r => return r,
                    }
                }
            }
        }
        unreachable!("the second attempt always returns")
    }

    /// Number of nodes in this version.
    pub fn node_count(&self) -> u64 {
        self.graph.node_count()
    }

    /// Number of relationships in this version.
    pub fn relationship_count(&self) -> u64 {
        self.graph.rel_count()
    }

    /// The sequence number of the newest transaction this version contains.
    pub fn lsn(&self) -> u64 {
        self.graph.lsn
    }

    /// `true` if the memory-governance policy killed this transaction: its snapshot grew too old
    /// or fell too far behind. Every later statement fails; drop it and begin a new one.
    pub fn is_expired(&self) -> bool {
        self.pin.killed().is_some()
    }
}

/// A write transaction: exclusive, and invisible to everyone else until it commits.
///
/// Dropping it without committing rolls it back.
pub struct WriteTransaction {
    tx: WriteTx,
}

impl fmt::Debug for WriteTransaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteTransaction")
            .field("open", &self.tx.is_open())
            .finish()
    }
}

impl WriteTransaction {
    /// Runs a statement in the transaction.
    pub fn execute(&mut self, query: &str) -> Result<QueryResult> {
        self.execute_with_params(query, &Params::new())
    }

    /// Runs a statement with parameters.
    pub fn execute_with_params(&mut self, query: &str, params: &Params) -> Result<QueryResult> {
        self.execute_with_options(query, params, &QueryOptions::default())
    }

    /// Runs a statement with parameters and limits. If it fails, the transaction can only be
    /// rolled back.
    pub fn execute_with_options(
        &mut self,
        query: &str,
        params: &Params,
        options: &QueryOptions,
    ) -> Result<QueryResult> {
        self.tx.check()?;
        let mut vals = to_vals(params)?;
        // A statement that does not even compile changed nothing, so it does not poison the
        // transaction.
        let shared = self.tx.shared().clone();
        let (prepared, auto) = prepare(&shared, self.tx.graph_mut(), query, params, true)?;
        vals.extend(auto);
        let r = match prepared {
            Prepared::Schema(cmd) if crate::schema_cmd::is_show(&cmd) => {
                let (c, r) = crate::schema_cmd::show(self.tx.graph_mut(), &cmd);
                Ok(schema_result(c, r))
            }
            Prepared::Schema(cmd) => match check_schema_allowed(options) {
                Ok(()) => run_schema(self.tx.graph_mut(), &cmd),
                Err(e) => return Err(e),
            },
            Prepared::Query(p) => {
                if p.planned.writes && p.mode != Mode::Explain {
                    run_write(&shared, self.tx.graph_mut(), &p, &vals, options)
                } else {
                    // Reads see the transaction's own writes; the working graph is always
                    // settled between statements.
                    let g: &Graph = self.tx.graph_mut();
                    run_read(&shared, g, &p, &vals, options)
                }
            }
        };
        if r.is_err() {
            self.tx.fail();
        }
        r
    }

    /// Makes the transaction's changes the newest committed version (and durable, on a durable
    /// database, per the fsync policy). On error nothing was published.
    pub fn commit(mut self) -> Result<CommitInfo> {
        self.tx.commit()
    }

    /// Discards the transaction's changes.
    pub fn rollback(mut self) {
        self.tx.rollback();
    }
}

/// The result of one statement. Rows are fully materialized.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
    stats: QueryStats,
    plan: Option<PlanNode>,
    schema: bool,
}

impl QueryResult {
    /// Column names, in `RETURN` order. Empty for statements without `RETURN`.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// All rows.
    pub fn rows(&self) -> &[Vec<Value>] {
        &self.rows
    }

    /// Iterates rows.
    pub fn iter(&self) -> impl Iterator<Item = Row<'_>> {
        self.rows.iter().map(|values| Row {
            columns: &self.columns,
            values,
        })
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// `true` if there are no rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// What the statement changed.
    pub fn stats(&self) -> QueryStats {
        self.stats
    }

    /// The operator tree of an `EXPLAIN` (estimates only; no rows) or `PROFILE` (estimates plus
    /// what each operator did, for read-only statements) statement.
    pub fn plan(&self) -> Option<&PlanNode> {
        self.plan.as_ref()
    }

    /// `true` for a statement that changed the schema (`CREATE INDEX`, `DROP CONSTRAINT`, ...).
    pub fn is_schema_change(&self) -> bool {
        self.schema
    }

    /// Consumes the result and returns the rows.
    pub fn into_rows(self) -> Vec<Vec<Value>> {
        self.rows
    }
}

impl<'a> IntoIterator for &'a QueryResult {
    type Item = Row<'a>;
    type IntoIter = Box<dyn Iterator<Item = Row<'a>> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

/// One result row, with access by position or column name.
#[derive(Debug, Clone, Copy)]
pub struct Row<'a> {
    columns: &'a [String],
    values: &'a [Value],
}

impl<'a> Row<'a> {
    /// The value in column `i`.
    pub fn get(&self, i: usize) -> Option<&'a Value> {
        self.values.get(i)
    }

    /// The value in the column called `name`.
    pub fn get_by_name(&self, name: &str) -> Option<&'a Value> {
        self.columns
            .iter()
            .position(|c| c == name)
            .and_then(|i| self.values.get(i))
    }

    /// All values.
    pub fn values(&self) -> &'a [Value] {
        self.values
    }
}

/// A plain-text table, for examples and debugging.
impl fmt::Display for QueryResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(plan) = &self.plan
            && self.columns.is_empty()
        {
            return write!(f, "{}", plan.render());
        }
        if self.columns.is_empty() {
            return writeln!(f, "(no result columns)");
        }
        let cells: Vec<Vec<String>> = self
            .rows
            .iter()
            .map(|r| r.iter().map(ToString::to_string).collect())
            .collect();
        let widths: Vec<usize> = (0..self.columns.len())
            .map(|i| {
                cells
                    .iter()
                    .map(|r| r[i].chars().count())
                    .chain([self.columns[i].chars().count()])
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let line = |f: &mut fmt::Formatter<'_>, items: &[String]| -> fmt::Result {
            let parts: Vec<String> = items
                .iter()
                .zip(&widths)
                .map(|(s, w)| format!("{s:<w$}"))
                .collect();
            writeln!(f, "| {} |", parts.join(" | "))
        };
        line(f, &self.columns)?;
        let sep: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
        line(f, &sep)?;
        for r in &cells {
            line(f, r)?;
        }
        write!(
            f,
            "({} row{})",
            self.rows.len(),
            if self.rows.len() == 1 { "" } else { "s" }
        )?;
        if let Some(plan) = &self.plan {
            write!(f, "\n\n{}", plan.render())?;
        }
        Ok(())
    }
}
