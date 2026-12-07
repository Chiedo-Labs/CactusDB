//! The storage engine behind [`crate::Database`]: published versions, the write path, durability.
//!
//! * `head` is the newest *published* graph version, an `Arc` swapped under a lock held only for
//!   the swap itself. A reader clones the `Arc` and then runs on an immutable version for as long
//!   as it likes; nothing a writer does can affect it, and no reader ever waits for a writer.
//! * A write transaction takes the FIFO write latch, forks the newest version, mutates the fork,
//!   and on commit settles the fork's deltas and appends its mutation log to the WAL. A failed or
//!   abandoned transaction just drops its fork.
//! * **A commit becomes visible, and is acknowledged, only after its log record is on stable
//!   storage** (with `FsyncPolicy::Always`). To keep group commit, the latch is released as soon
//!   as the record is appended: the next writer forks `latest`, the newest *staged* version
//!   (committed in log order but not yet visible), while readers keep seeing `head`. Each
//!   committer then waits for the shared `fsync` and publishes its own version; versions are
//!   published in log order and never regress. If the `fsync` fails the staged versions are never
//!   published and the engine stops taking writes.
//! * With a directory the engine is durable: opening recovers the newest valid snapshot and
//!   replays the log after it; [`Shared::checkpoint`] writes a new snapshot of the current head
//!   (without blocking readers or writers) and lets the log drop everything the snapshot covers.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::codec::{decode_mutations, encode_mutations};
use crate::db::Config;
use crate::error::{Error, Result, TxErrorKind};
use crate::failpoint;
use crate::latch::{Latch, LatchPolicy, Ticket};
use crate::pins::{Pin, PinRegistry, PinStats};
use crate::publish::{Versioned, Versions};
use crate::store::Graph;
use crate::wal::{FsyncPolicy, Wal, sync_dir};

type PoolIndex = HashMap<Arc<str>, u32>;

struct Durable {
    dir: PathBuf,
    wal: Wal,
    _lock: File,
    ckpt: Mutex<()>,
    ckpt_running: AtomicBool,
    ckpt_error: Mutex<Option<String>>,
    /// Bytes of a damaged log tail removed when the database was opened.
    recovery_truncated_bytes: u64,
}

/// State shared by every handle to one database.
pub(crate) struct Shared {
    pub(crate) config: Config,
    /// The published head and the staged versions (see `publish.rs` for the protocol).
    versions: Versions<Graph>,
    /// The newest version a writer should fork: `head`, or a staged version ahead of it. Only
    /// touched by the holder of the write latch (and by recovery).
    latest: Mutex<Arc<Graph>>,
    pub(crate) latch: Latch,
    /// The string pool's reverse index for `latest`, parked between write transactions.
    writer_index: Mutex<Option<PoolIndex>>,
    durable: Option<Durable>,
    /// Set when the log can no longer be trusted (a failed fsync, an injected crash): every later
    /// write fails with `Unavailable`.
    failed: AtomicBool,
    commits: AtomicU64,
    /// Every live reader pin (memory governance, ADR 0021).
    pins: Arc<PinRegistry>,
    /// Set when the graph is dropped from its registry: writes stop, readers finish on their
    /// snapshots.
    dropped: AtomicBool,
    write_stats: WriteCounters,
    /// Cached statistics for the optimizer.
    pub(crate) stats: crate::opt::stats::StatsCache,
    /// Cached optimized plans.
    pub(crate) plans: crate::plancache::PlanCache,
}

/// Counters of the write path, for monitoring and for tuning (ADR 0021).
#[derive(Debug, Default)]
pub(crate) struct WriteCounters {
    /// Write transactions that obtained the latch.
    pub(crate) started: AtomicU64,
    /// Nanoseconds writers spent waiting for the latch.
    pub(crate) latch_wait_ns: AtomicU64,
    /// Writers refused or timed out at the latch.
    pub(crate) rejected: AtomicU64,
    /// Nanoseconds from the start of a commit to its acknowledgement (log append, shared fsync,
    /// publication).
    pub(crate) commit_ns: AtomicU64,
}

/// Write-path counters as a plain value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WriteStatsSnapshot {
    pub(crate) started: u64,
    pub(crate) latch_wait_ns: u64,
    pub(crate) rejected: u64,
    pub(crate) commit_ns: u64,
    pub(crate) fsyncs: u64,
    pub(crate) staged: usize,
}

impl Versioned for Graph {
    fn lsn(&self) -> u64 {
        self.lsn
    }
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("durable", &self.durable.is_some())
            .field("lsn", &self.snapshot().lsn)
            .finish()
    }
}

/// The result of a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitInfo {
    /// The log sequence number of the transaction (0 if it changed nothing and wrote no record).
    pub lsn: u64,
}

/// What a checkpoint did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointInfo {
    /// The version the snapshot captures: every transaction up to this lsn.
    pub lsn: u64,
    /// Size of the snapshot file.
    pub snapshot_bytes: u64,
    /// Log segments removed because the snapshot covers them.
    pub wal_segments_removed: usize,
}

fn snapshot_name(lsn: u64) -> String {
    format!("snap-{lsn:016x}.cdb")
}

fn parse_snapshot_name(name: &str) -> Option<u64> {
    let hex = name.strip_prefix("snap-")?.strip_suffix(".cdb")?;
    (hex.len() == 16)
        .then(|| u64::from_str_radix(hex, 16).ok())
        .flatten()
}

impl Shared {
    fn latch_policy(&self) -> LatchPolicy {
        LatchPolicy {
            max_queue: self.config.max_queued_writers,
            acquire_timeout: self.config.write_acquire_timeout,
            idle_timeout: self.config.tx_idle_timeout,
            max_duration: self.config.tx_max_duration,
        }
    }

    pub(crate) fn open_in_memory(config: Config) -> Result<Arc<Shared>> {
        let mut g = Graph::new(config.node_capacity_block);
        g.set_merge_policy(config.merge_policy());
        let head = Arc::new(g);
        let shared = Arc::new(Shared {
            plans: crate::plancache::PlanCache::new(config.plan_cache_size),
            stats: crate::opt::stats::StatsCache::default(),
            config,
            latest: Mutex::new(head.clone()),
            versions: Versions::new(head),
            latch: Latch::default(),
            writer_index: Mutex::new(None),
            durable: None,
            failed: AtomicBool::new(false),
            commits: AtomicU64::new(0),
            pins: Arc::new(PinRegistry::default()),
            dropped: AtomicBool::new(false),
            write_stats: WriteCounters::default(),
        });
        Shared::start_reaper(&shared)?;
        Ok(shared)
    }

    /// Opens (creating if needed) a durable database in `dir` and recovers it.
    pub(crate) fn open_dir(dir: &Path, config: Config) -> Result<Arc<Shared>> {
        fs::create_dir_all(dir.join("wal"))
            .map_err(|e| Error::io("create database directory", &e))?;
        fs::create_dir_all(dir.join("snapshots"))
            .map_err(|e| Error::io("create snapshot directory", &e))?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("LOCK"))
            .map_err(|e| Error::io("open lock file", &e))?;
        lock.try_lock().map_err(|_| {
            Error::Io(format!(
                "{} is in use by another database handle or process",
                dir.display()
            ))
        })?;

        // Newest snapshot that verifies; older ones are fallbacks.
        let mut snaps: Vec<(u64, PathBuf)> = Vec::new();
        for entry in
            fs::read_dir(dir.join("snapshots")).map_err(|e| Error::io("list snapshots", &e))?
        {
            let entry = entry.map_err(|e| Error::io("list snapshots", &e))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.ends_with(".tmp") {
                let _ = fs::remove_file(entry.path()); // an interrupted checkpoint
            } else if let Some(lsn) = parse_snapshot_name(name) {
                snaps.push((lsn, entry.path()));
            }
        }
        snaps.sort_by_key(|a| std::cmp::Reverse(a.0));
        let mut graph: Option<Graph> = None;
        let mut last_err = None;
        for (_, path) in &snaps {
            let loaded = fs::read(path)
                .map_err(|e| Error::io("read snapshot", &e))
                .and_then(|b| Graph::decode_snapshot(&b, config.merge_policy()));
            match loaded {
                Ok(g) => {
                    graph = Some(g);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let mut graph = match graph {
            Some(g) => g,
            None => {
                if let Some(e) = last_err
                    && snaps.len() == 1
                {
                    // The only snapshot is damaged: only a log that starts at 1 can stand in.
                    let _ = e;
                }
                let mut g = Graph::new(config.node_capacity_block);
                g.set_merge_policy(config.merge_policy());
                g
            }
        };
        let after = graph.lsn;
        let (wal, replayed) = Wal::open(&dir.join("wal"), config.wal_segment_bytes, after)?;
        graph.set_logging(false);
        for (lsn, payload) in &replayed.records {
            for m in decode_mutations(payload)? {
                graph.apply(&m)?;
            }
            graph.lsn = *lsn;
        }
        graph.prepare()?;
        let index = graph.pool.detach_index();
        let head = Arc::new(graph);
        let shared = Arc::new(Shared {
            plans: crate::plancache::PlanCache::new(config.plan_cache_size),
            stats: crate::opt::stats::StatsCache::default(),
            config: config.clone(),
            latest: Mutex::new(head.clone()),
            versions: Versions::new(head),
            latch: Latch::default(),
            writer_index: Mutex::new(index),
            durable: Some(Durable {
                dir: dir.to_path_buf(),
                wal,
                _lock: lock,
                ckpt: Mutex::new(()),
                ckpt_running: AtomicBool::new(false),
                ckpt_error: Mutex::new(None),
                recovery_truncated_bytes: replayed.truncated_bytes,
            }),
            failed: AtomicBool::new(false),
            commits: AtomicU64::new(0),
            pins: Arc::new(PinRegistry::default()),
            dropped: AtomicBool::new(false),
            write_stats: WriteCounters::default(),
        });
        Shared::start_reaper(&shared)?;
        if let FsyncPolicy::Interval(every) = config.fsync {
            let weak: Weak<Shared> = Arc::downgrade(&shared);
            std::thread::Builder::new()
                .name("cactusdb-wal-flush".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(every);
                        let Some(s) = weak.upgrade() else { return };
                        if let Some(d) = &s.durable
                            && d.wal.sync_all().is_err()
                        {
                            s.failed.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                })
                .map_err(|e| Error::io("spawn flusher", &e))?;
        }
        Ok(shared)
    }

    /// The newest published version.
    pub(crate) fn snapshot(&self) -> Arc<Graph> {
        self.versions.head()
    }

    /// The newest published version, registered as a pinned snapshot for as long as the returned
    /// [`Pin`] lives (memory governance: its age is reported and the policy may kill it).
    pub(crate) fn pinned_snapshot(&self) -> (Arc<Graph>, Pin) {
        let g = self.snapshot();
        let pin = self.pins.register(g.lsn);
        (g, pin)
    }

    /// Counters of the pinned snapshots.
    pub(crate) fn pin_stats(&self) -> PinStats {
        self.pins.stats(self.snapshot().lsn)
    }

    /// Applies the kill policy once; returns how many readers were newly killed.
    pub(crate) fn reap_pins(&self) -> usize {
        self.pins.reap(
            self.snapshot().lsn,
            self.config.read_snapshot_max_age,
            self.config.read_snapshot_max_lag,
        )
    }

    /// Starts the thread that applies the kill policy, if a limit is configured. It holds only a
    /// weak reference, so it ends with the database.
    fn start_reaper(shared: &Arc<Shared>) -> Result<()> {
        let c = &shared.config;
        if c.read_snapshot_max_age.is_none() && c.read_snapshot_max_lag.is_none() {
            return Ok(());
        }
        // Check a few times per limit period, but never busier than every 50 ms or lazier than 1 s.
        let every = c
            .read_snapshot_max_age
            .map_or(Duration::from_secs(1), |a| a / 4)
            .clamp(Duration::from_millis(50), Duration::from_secs(1));
        let weak: Weak<Shared> = Arc::downgrade(shared);
        std::thread::Builder::new()
            .name("cactusdb-snapshot-reaper".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(every);
                    let Some(s) = weak.upgrade() else { return };
                    s.reap_pins();
                }
            })
            .map_err(|e| Error::io("spawn snapshot reaper", &e))?;
        Ok(())
    }

    /// Stops this database taking writes (it was dropped from its registry). Readers holding a
    /// version finish on it.
    pub(crate) fn mark_dropped(&self) {
        self.dropped.store(true, Ordering::SeqCst);
    }

    pub(crate) fn write_stats(&self) -> WriteStatsSnapshot {
        let w = &self.write_stats;
        WriteStatsSnapshot {
            started: w.started.load(Ordering::Relaxed),
            latch_wait_ns: w.latch_wait_ns.load(Ordering::Relaxed),
            rejected: w.rejected.load(Ordering::Relaxed),
            commit_ns: w.commit_ns.load(Ordering::Relaxed),
            fsyncs: self.durable.as_ref().map_or(0, |d| d.wal.fsyncs()),
            staged: self.versions.staged_len(),
        }
    }

    pub(crate) fn is_durable(&self) -> bool {
        self.durable.is_some()
    }

    pub(crate) fn wal_segments(&self) -> usize {
        self.durable.as_ref().map_or(0, |d| d.wal.segment_count())
    }

    pub(crate) fn commits(&self) -> u64 {
        self.commits.load(Ordering::Relaxed)
    }

    pub(crate) fn recovery_truncated_bytes(&self) -> u64 {
        self.durable
            .as_ref()
            .map_or(0, |d| d.recovery_truncated_bytes)
    }

    pub(crate) fn last_checkpoint_error(&self) -> Option<String> {
        self.durable.as_ref().and_then(|d| {
            d.ckpt_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        })
    }

    /// The newest version a writer must build on (staged or published).
    fn latest(&self) -> Arc<Graph> {
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Starts a write transaction: waits for the latch, forks the newest version.
    pub(crate) fn begin_write(self: &Arc<Self>, evictable: bool) -> Result<WriteTx> {
        if self.failed.load(Ordering::SeqCst) {
            return Err(Error::tx(
                TxErrorKind::Unavailable,
                "the database stopped accepting writes after a log failure; reopen it",
            ));
        }
        if self.dropped.load(Ordering::SeqCst) {
            return Err(Error::tx(
                TxErrorKind::Unavailable,
                "this graph was dropped and no longer accepts writes",
            ));
        }
        let waited = Instant::now();
        let ticket = match self.latch.acquire(&self.latch_policy(), evictable) {
            Ok(t) => t,
            Err(e) => {
                self.write_stats.rejected.fetch_add(1, Ordering::Relaxed);
                return Err(e);
            }
        };
        self.write_stats.started.fetch_add(1, Ordering::Relaxed);
        self.write_stats
            .latch_wait_ns
            .fetch_add(waited.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let base = self.latest();
        let mut graph = base.fork();
        let base_pool = base.pool.len();
        if let Some(index) = self
            .writer_index
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            graph.pool.attach_index(index);
        }
        Ok(WriteTx {
            shared: self.clone(),
            ticket,
            graph: Some(graph),
            base_pool,
            state: TxState::Active,
            started: Instant::now(),
        })
    }

    /// Writes a snapshot of the current head and drops the log it covers.
    pub(crate) fn checkpoint(&self) -> Result<CheckpointInfo> {
        let d = self.durable.as_ref().ok_or(Error::Unsupported(
            "checkpoint requires a database opened on a directory",
        ))?;
        let _one_at_a_time = d.ckpt.lock().unwrap_or_else(|e| e.into_inner());
        let g = self.snapshot();
        let lsn = g.lsn;
        let bytes = g.encode_snapshot()?;
        let dir = d.dir.join("snapshots");
        let tmp = dir.join(format!("{}.tmp", snapshot_name(lsn)));
        let fin = dir.join(snapshot_name(lsn));
        {
            let mut f = File::create(&tmp).map_err(|e| Error::io("create snapshot", &e))?;
            f.write_all(&bytes)
                .map_err(|e| Error::io("write snapshot", &e))?;
            f.sync_all().map_err(|e| Error::io("sync snapshot", &e))?;
        }
        if failpoint::hit("checkpoint.before_rename") {
            return Err(failpoint::crash("checkpoint.before_rename"));
        }
        fs::rename(&tmp, &fin).map_err(|e| Error::io("publish snapshot", &e))?;
        sync_dir(&dir)?;
        if failpoint::hit("checkpoint.after_rename") {
            return Err(failpoint::crash("checkpoint.after_rename"));
        }
        // Keep the two newest snapshots, and keep the log back to the older of them, so that if
        // the newest one is ever damaged, the older snapshot plus the log still recovers
        // everything. (With a single snapshot there is no fallback to protect.)
        let mut all: Vec<(u64, PathBuf)> = Vec::new();
        for e in fs::read_dir(&dir)
            .map_err(|e| Error::io("list snapshots", &e))?
            .flatten()
        {
            if let Some(l) = e.file_name().to_str().and_then(parse_snapshot_name) {
                all.push((l, e.path()));
            }
        }
        all.sort_by_key(|a| std::cmp::Reverse(a.0));
        let keep_log_from = all.get(1).map_or(lsn, |s| s.0);
        let removed = d.wal.truncate_through(keep_log_from)?;
        for (_, p) in all.into_iter().skip(2) {
            let _ = fs::remove_file(p);
        }
        Ok(CheckpointInfo {
            lsn,
            snapshot_bytes: bytes.len() as u64,
            wal_segments_removed: removed,
        })
    }

    fn maybe_auto_checkpoint(self: &Arc<Self>) {
        let (Some(d), Some(limit)) = (&self.durable, self.config.checkpoint_wal_bytes) else {
            return;
        };
        if d.wal.bytes_since_checkpoint() < limit || d.ckpt_running.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("cactusdb-checkpoint".into())
            .spawn(move || {
                let r = me.checkpoint();
                if let Some(d) = &me.durable {
                    *d.ckpt_error.lock().unwrap_or_else(|e| e.into_inner()) =
                        r.err().map(|e| e.to_string());
                    d.ckpt_running.store(false, Ordering::SeqCst);
                }
            });
        if spawned.is_err()
            && let Some(d) = &self.durable
        {
            d.ckpt_running.store(false, Ordering::SeqCst);
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(d) = &self.durable {
            let _ = d.wal.sync_all();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxState {
    Active,
    /// A statement failed: only rollback is possible.
    Failed,
    Done,
}

/// A running write transaction (the engine side of [`crate::WriteTransaction`]).
pub(crate) struct WriteTx {
    shared: Arc<Shared>,
    ticket: Ticket,
    graph: Option<Graph>,
    base_pool: usize,
    state: TxState,
    started: Instant,
}

impl WriteTx {
    fn eviction_error(&self) -> Error {
        let too_long = self
            .shared
            .config
            .tx_max_duration
            .is_some_and(|m| self.started.elapsed() > m);
        if too_long {
            Error::tx(
                TxErrorKind::MaxDurationExceeded,
                "the transaction ran longer than the maximum duration and lost the write latch",
            )
        } else {
            Error::tx(
                TxErrorKind::IdleTimeout,
                "the transaction was idle while another writer waited and lost the write latch",
            )
        }
    }

    /// Checks the transaction may still act, and resets its idle clock.
    pub(crate) fn check(&mut self) -> Result<()> {
        match self.state {
            TxState::Done => {
                return Err(Error::tx(TxErrorKind::Closed, "the transaction is closed"));
            }
            TxState::Failed => {
                return Err(Error::tx(
                    TxErrorKind::Failed,
                    "an earlier statement failed; roll the transaction back",
                ));
            }
            TxState::Active => {}
        }
        if self.ticket.is_evicted() || !self.shared.latch.touch(&self.ticket) {
            self.state = TxState::Failed;
            return Err(self.eviction_error());
        }
        if let Some(max) = self.shared.config.tx_max_duration
            && self.started.elapsed() > max
        {
            self.state = TxState::Failed;
            return Err(Error::tx(
                TxErrorKind::MaxDurationExceeded,
                format!("the transaction exceeded its maximum duration of {max:?}"),
            ));
        }
        Ok(())
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// The working graph, after [`WriteTx::check`].
    pub(crate) fn graph_mut(&mut self) -> &mut Graph {
        self.graph
            .as_mut()
            .expect("graph is present while the transaction is open")
    }

    /// Marks the transaction failed (a statement errored).
    pub(crate) fn fail(&mut self) {
        if self.state == TxState::Active {
            self.state = TxState::Failed;
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.state != TxState::Done
    }

    fn release(&mut self, keep_pool: Option<Graph>) {
        if let Some(mut g) = keep_pool {
            // Return the writer's string index, rolled back to the committed pool, unless another
            // writer already took over the latch (then this transaction's index is stale).
            if self.shared.latch.holds(&self.ticket)
                && let Some(mut idx) = g.pool.detach_index()
            {
                g.pool.forget_from(self.base_pool, &mut idx);
                *self
                    .shared
                    .writer_index
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(idx);
            }
        }
        self.shared.latch.release(&self.ticket);
        self.state = TxState::Done;
    }

    /// Discards everything the transaction did.
    pub(crate) fn rollback(&mut self) {
        if self.state == TxState::Done {
            return;
        }
        let g = self.graph.take();
        self.release(g);
    }

    /// Publishes the transaction. On error nothing was published.
    pub(crate) fn commit(&mut self) -> Result<CommitInfo> {
        match self.state {
            TxState::Done => {
                return Err(Error::tx(TxErrorKind::Closed, "the transaction is closed"));
            }
            TxState::Failed => {
                return Err(Error::tx(
                    TxErrorKind::Failed,
                    "an earlier statement failed; the transaction can only be rolled back",
                ));
            }
            TxState::Active => {}
        }
        let shared = self.shared.clone();
        let commit_started = Instant::now();
        if shared.dropped.load(Ordering::SeqCst) {
            // The graph was dropped while this transaction was open: committing would append to a
            // log that is being deleted and report a durability that does not exist.
            self.state = TxState::Failed;
            return Err(Error::tx(
                TxErrorKind::Unavailable,
                "this graph was dropped; the transaction cannot commit",
            ));
        }
        if let Some(max) = shared.config.tx_max_duration
            && self.started.elapsed() > max
        {
            self.state = TxState::Failed;
            return Err(Error::tx(
                TxErrorKind::MaxDurationExceeded,
                format!("the transaction exceeded its maximum duration of {max:?}"),
            ));
        }
        if self.ticket.is_evicted() || !shared.latch.begin_commit(&self.ticket) {
            self.state = TxState::Failed;
            return Err(self.eviction_error());
        }
        let graph = self.graph.take().expect("graph present");
        enum Staged {
            /// The transaction changed nothing.
            Nothing(Graph),
            /// Its record is in the log (or the engine is in-memory) and it is ready to publish.
            Ready(Graph, u64, Option<u64>),
        }
        let outcome = (|| -> Result<Staged> {
            let mut graph = graph;
            // Constraints are checked at the end of every statement; this catches changes made
            // outside the statement path (bulk loaders).
            graph.verify_constraints()?;
            graph.prepare()?;
            let muts = graph.take_log();
            if muts.is_empty() {
                return Ok(Staged::Nothing(graph));
            }
            if shared.failed.load(Ordering::SeqCst) {
                // An earlier commit's log write or fsync failed after this transaction forked a
                // version that includes it: nothing built on it may be logged.
                return Err(Error::tx(
                    TxErrorKind::Unavailable,
                    "the database stopped accepting writes after a log failure; reopen it",
                ));
            }
            let payload = encode_mutations(&muts);
            let (lsn, to_sync) = match &shared.durable {
                Some(d) => {
                    // A failed append may leave a torn frame at the end of the log; appending after
                    // it would hide later commits behind it, so the engine stops taking writes.
                    let lsn = d.wal.append(&payload).inspect_err(|_| {
                        shared.failed.store(true, Ordering::SeqCst);
                    })?;
                    (lsn, Some(lsn))
                }
                None => (graph.lsn + 1, None),
            };
            if failpoint::hit("commit.after_append") {
                // The record is in the log but the version was never published: exactly what a
                // crash between the two steps leaves behind. The engine is now "dead".
                shared.failed.store(true, Ordering::SeqCst);
                return Err(failpoint::crash("commit.after_append"));
            }
            graph.lsn = lsn;
            Ok(Staged::Ready(graph, lsn, to_sync))
        })();
        let (mut graph, lsn, to_sync) = match outcome {
            Ok(Staged::Ready(g, lsn, to_sync)) => (g, lsn, to_sync),
            Ok(Staged::Nothing(g)) => {
                self.release(Some(g));
                return Ok(CommitInfo { lsn: 0 });
            }
            Err(e) => {
                // The working copy was consumed; the next writer rebuilds the string index.
                shared.latch.release(&self.ticket);
                self.state = TxState::Done;
                return Err(e);
            }
        };
        let index = graph.pool.detach_index();
        *shared
            .writer_index
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = index;
        let version = Arc::new(graph);
        *shared.latest.lock().unwrap_or_else(|e| e.into_inner()) = version.clone();
        // With `Always`, a commit is visible and acknowledged only once its record is durable;
        // with `Interval`/`Never` (and in memory) there is no fsync to wait for.
        let wait_for_fsync = to_sync.is_some() && shared.config.fsync == FsyncPolicy::Always;
        if wait_for_fsync {
            shared.versions.stage(lsn, version);
        } else {
            shared.versions.publish_now(version);
        }
        // Let the next writer start (and append its own record) while this one waits for the
        // shared fsync: that is what makes group commit work.
        shared.latch.release(&self.ticket);
        self.state = TxState::Done;
        if wait_for_fsync && let Some(d) = &shared.durable {
            // Group commit tuning: when other writers are already queued, the sync leader may
            // wait a moment so their records join its fsync (`group_commit_delay`).
            let delay = shared
                .config
                .group_commit_delay
                .filter(|_| shared.latch.queue_len() >= shared.config.group_commit_min_queued);
            if let Err(e) = d.wal.sync_to_with(lsn, delay) {
                shared.failed.store(true, Ordering::SeqCst);
                shared.versions.unstage(lsn);
                return Err(e);
            }
            shared.versions.publish_staged(lsn);
        }
        shared.commits.fetch_add(1, Ordering::Relaxed);
        shared.write_stats.commit_ns.fetch_add(
            commit_started.elapsed().as_nanos() as u64,
            Ordering::Relaxed,
        );
        shared.maybe_auto_checkpoint();
        Ok(CommitInfo { lsn })
    }
}

impl Drop for WriteTx {
    fn drop(&mut self) {
        self.rollback();
    }
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn is<T: Send + Sync>() {}
    is::<Shared>();
    fn send<T: Send>() {}
    send::<WriteTx>();
}

#[allow(dead_code)]
const _: Duration = Duration::from_secs(0);
