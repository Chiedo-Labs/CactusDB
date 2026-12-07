//! Isolation under stress, checked from the outside.
//!
//! The guarantees documented in `docs/isolation.md` are tested here as *histories*: concurrent
//! writers and readers record what they did and saw, and a checker verifies the whole history
//! afterwards, so an anomaly fails the test even if no single thread noticed it.
//!
//! * A read transaction sees one committed state (repeatable reads, no torn commits).
//! * Writers are serialized: no lost update, no write skew on read-then-write.
//! * Versions become visible in commit order and never regress; the same lsn always shows the same
//!   state; a commit that was acknowledged is visible to everyone who starts afterwards.
//! * Memory governance: pinned snapshots are counted, aged, and killed by policy.
//!
//! `soak` is the long run (`CACTUSDB_SOAK_SECS`, default 20 s; `cargo test --test isolation
//! -- --ignored soak`); it is what the nightly workflow runs.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cactusdb_graph::{Config, Database, Error, FsyncPolicy, Params, TxErrorKind, Value};

const ACCOUNTS: i64 = 8;
const START_BALANCE: i64 = 100;

struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("cactusdb-m7-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn p(pairs: &[(&str, i64)]) -> Params {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), Value::Int(*v)))
        .collect()
}

fn seed(db: &Database) {
    db.execute_with_params(
        "UNWIND range(1, $n) AS i CREATE (:Acct {id: i, bal: $b})",
        &p(&[("n", ACCOUNTS), ("b", START_BALANCE)]),
    )
    .unwrap();
    db.execute("CREATE (:Counter {n: 0})").unwrap();
}

/// What one reader saw in one read transaction.
#[derive(Debug, Clone, Copy)]
struct Observation {
    lsn: u64,
    counter: i64,
}

#[derive(Default)]
struct History {
    /// `(lsn the commit got, counter value the transaction wrote)`
    commits: Vec<(u64, i64)>,
    observations: Vec<Observation>,
}

fn total(r: &cactusdb_graph::QueryResult) -> (i64, i64) {
    (
        r.rows()[0][0].as_i64().unwrap(),
        r.rows()[0][1].as_i64().unwrap(),
    )
}

/// Runs writers and readers until each writer did `per_writer` transactions (or `until` passes),
/// returns the recorded history.
fn run_stress(
    db: &Database,
    writers: usize,
    readers: usize,
    per_writer: usize,
    until: Option<Instant>,
) -> History {
    let history = Mutex::new(History::default());
    let done = AtomicBool::new(false);
    let live_writers = AtomicUsize::new(writers);
    std::thread::scope(|s| {
        for w in 0..writers {
            let (db, history, live) = (db.clone(), &history, &live_writers);
            let done = &done;
            s.spawn(move || {
                let mut last_lsn = 0u64;
                let mut i = 0usize;
                while until.map_or(i < per_writer, |t| Instant::now() < t) {
                    let a = 1 + ((w as i64 * 3 + i as i64) % ACCOUNTS);
                    let b = 1 + ((w as i64 * 5 + i as i64 * 7 + 1) % ACCOUNTS);
                    let amt = 1 + (i as i64 % 9);
                    let mut tx = db.begin_write().unwrap();
                    // read-then-write inside the transaction: a lost update or write skew would
                    // show up as a counter that does not add up
                    tx.execute_with_params(
                        "MATCH (x:Acct {id: $a}), (y:Acct {id: $b}) \
                         SET x.bal = x.bal - $amt, y.bal = y.bal + $amt",
                        &p(&[("a", a), ("b", b), ("amt", amt)]),
                    )
                    .unwrap();
                    let read = tx.execute("MATCH (c:Counter) RETURN c.n").unwrap();
                    let n = read.rows()[0][0].as_i64().unwrap() + 1;
                    tx.execute_with_params("MATCH (c:Counter) SET c.n = $n", &p(&[("n", n)]))
                        .unwrap();
                    let info = tx.commit().unwrap();
                    assert!(info.lsn > last_lsn, "a writer's own commits are ordered");
                    last_lsn = info.lsn;
                    // an acknowledged commit is visible to everyone who starts afterwards
                    let visible = db.begin_read().lsn();
                    assert!(
                        visible >= info.lsn,
                        "commit {} acknowledged but a new reader sees {visible}",
                        info.lsn
                    );
                    history.lock().unwrap().commits.push((info.lsn, n));
                    i += 1;
                }
                if live.fetch_sub(1, Ordering::SeqCst) == 1 {
                    done.store(true, Ordering::SeqCst);
                }
            });
        }
        for _ in 0..readers {
            let (db, history, done) = (db.clone(), &history, &done);
            s.spawn(move || {
                let mut last_lsn = 0u64;
                let mut seen = Vec::new();
                while !done.load(Ordering::SeqCst) {
                    let tx = db.begin_read();
                    let sum = "MATCH (a:Acct) RETURN sum(a.bal), count(a)";
                    let first = total(&tx.execute(sum).unwrap());
                    let counter = tx.execute("MATCH (c:Counter) RETURN c.n").unwrap().rows()[0][0]
                        .as_i64()
                        .unwrap();
                    let again = total(&tx.execute(sum).unwrap());
                    assert_eq!(
                        first,
                        (ACCOUNTS * START_BALANCE, ACCOUNTS),
                        "torn commit seen"
                    );
                    assert_eq!(first, again, "a read transaction must be repeatable");
                    assert!(
                        tx.lsn() >= last_lsn,
                        "a reader's snapshots never go back in time"
                    );
                    last_lsn = tx.lsn();
                    seen.push(Observation {
                        lsn: tx.lsn(),
                        counter,
                    });
                }
                history.lock().unwrap().observations.extend(seen);
            });
        }
    });
    history.into_inner().unwrap()
}

/// The history checker.
fn check(db: &Database, h: &History, writers: usize) {
    // every commit got its own lsn
    let mut by_lsn: BTreeMap<u64, i64> = BTreeMap::new();
    for (lsn, n) in &h.commits {
        assert!(
            by_lsn.insert(*lsn, *n).is_none(),
            "lsn {lsn} was handed out twice"
        );
    }
    // commit order is counter order: writers were serialized, no update was lost
    let mut prev = 0;
    for (lsn, n) in &by_lsn {
        assert_eq!(*n, prev + 1, "the counter jumped or repeated at lsn {lsn}");
        prev = *n;
    }
    assert_eq!(prev as usize, h.commits.len());
    // what readers saw is a state some commit produced: same lsn, same counter; and the counter
    // never goes down as the lsn goes up
    let mut seen: BTreeMap<u64, i64> = BTreeMap::new();
    for o in &h.observations {
        if let Some(prev) = seen.insert(o.lsn, o.counter) {
            assert_eq!(
                prev, o.counter,
                "the same version showed two different states"
            );
        }
        if let Some(n) = by_lsn.get(&o.lsn) {
            assert_eq!(
                *n, o.counter,
                "a reader at lsn {} saw another state than the commit wrote",
                o.lsn
            );
        }
    }
    let mut last = 0;
    for (lsn, c) in &seen {
        assert!(*c >= last, "the counter went backwards at lsn {lsn}");
        last = *c;
    }
    let final_state = db.execute("MATCH (c:Counter) RETURN c.n").unwrap();
    assert_eq!(
        final_state.rows()[0][0].as_i64().unwrap() as usize,
        h.commits.len()
    );
    let _ = writers;
}

#[test]
fn history_is_consistent_in_memory() {
    let db = Database::open_in_memory().unwrap();
    seed(&db);
    let h = run_stress(&db, 4, 4, 60, None);
    check(&db, &h, 4);
    assert!(!h.observations.is_empty());
}

#[test]
fn history_is_consistent_on_disk_with_group_commit() {
    let dir = TempDir::new("history");
    let config = Config {
        fsync: FsyncPolicy::Always,
        group_commit_delay: Some(Duration::from_micros(200)),
        ..Config::default()
    };
    let db = Database::open_with_config(dir.path(), config.clone()).unwrap();
    seed(&db);
    let h = run_stress(&db, 4, 3, 40, None);
    check(&db, &h, 4);
    let stats = db.stats();
    assert!(
        stats.fsyncs > 0 && stats.fsyncs <= stats.commits + 2,
        "{stats:?}"
    );
    assert_eq!(
        stats.staged_versions, 0,
        "nothing is left waiting for an fsync"
    );
    // and the history survives a restart exactly
    let commits = h.commits.len();
    drop(db);
    let db = Database::open_with_config(dir.path(), config).unwrap();
    let r = db.execute("MATCH (c:Counter) RETURN c.n").unwrap();
    assert_eq!(r.rows()[0][0].as_i64().unwrap() as usize, commits);
    let sum = db
        .execute("MATCH (a:Acct) RETURN sum(a.bal), count(a)")
        .unwrap();
    assert_eq!(total(&sum), (ACCOUNTS * START_BALANCE, ACCOUNTS));
}

#[test]
fn autocommit_increments_lose_no_update() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE (:Counter {n: 0})").unwrap();
    let per = 50;
    std::thread::scope(|s| {
        for _ in 0..6 {
            let db = db.clone();
            s.spawn(move || {
                for _ in 0..per {
                    db.execute("MATCH (c:Counter) SET c.n = c.n + 1").unwrap();
                }
            });
        }
    });
    let r = db.execute("MATCH (c:Counter) RETURN c.n").unwrap();
    assert_eq!(r.rows()[0][0].as_i64().unwrap(), 6 * per);
}

#[test]
fn a_batch_is_one_atomic_commit() {
    let db = Database::open_in_memory().unwrap();
    let before = db.stats();
    let stmts: Vec<(&str, Params)> = (0..20)
        .map(|i| ("CREATE (:B {i: $i})", p(&[("i", i)])))
        .collect();
    let out = db.execute_batch(&stmts).unwrap();
    assert_eq!(out.len(), 20);
    let after = db.stats();
    assert_eq!(
        after.commits,
        before.commits + 1,
        "one commit for the whole batch"
    );
    assert_eq!(after.nodes, 20);

    // a failing statement undoes the whole batch
    let bad: Vec<(&str, Params)> = vec![
        ("CREATE (:B {i: 100})", Params::new()),
        ("THIS IS NOT CYPHER", Params::new()),
    ];
    assert!(db.execute_batch(&bad).is_err());
    assert_eq!(db.stats().nodes, 20);
    // the latch was released
    db.execute("CREATE (:B {i: 101})").unwrap();
}

fn expect_expired<T: std::fmt::Debug>(r: Result<T, Error>) {
    match r {
        Err(Error::Transaction {
            kind: TxErrorKind::SnapshotExpired,
            ..
        }) => {}
        other => panic!("expected SnapshotExpired, got {other:?}"),
    }
}

#[test]
fn pinned_snapshots_are_counted_and_aged() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE (:N)").unwrap();
    assert_eq!(db.stats().pinned_snapshots, 0);
    let tx = db.begin_read();
    let clone = tx.clone();
    std::thread::sleep(Duration::from_millis(30));
    for _ in 0..3 {
        db.execute("CREATE (:N)").unwrap();
    }
    let s = db.stats();
    assert_eq!(
        s.pinned_snapshots, 1,
        "a clone shares its transaction's pin"
    );
    assert!(s.oldest_snapshot_age >= Duration::from_millis(30));
    assert_eq!(s.oldest_snapshot_lag, 3);
    drop(tx);
    assert_eq!(db.stats().pinned_snapshots, 1, "the clone still pins it");
    drop(clone);
    let s = db.stats();
    assert_eq!((s.pinned_snapshots, s.oldest_snapshot_lag), (0, 0));
}

#[test]
fn a_reader_older_than_the_limit_is_killed_and_new_ones_work() {
    let db = Database::with_config(Config {
        read_snapshot_max_age: Some(Duration::from_millis(40)),
        ..Config::default()
    })
    .unwrap();
    db.execute("CREATE (:N)").unwrap();
    let tx = db.begin_read();
    tx.execute("MATCH (n) RETURN count(n)").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !tx.is_expired() && Instant::now() < deadline {
        db.reap_snapshots();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(tx.is_expired());
    expect_expired(tx.execute("RETURN 1"));
    assert_eq!(db.stats().snapshots_killed, 1);
    drop(tx);
    assert_eq!(db.stats().pinned_snapshots, 0);
    let fresh = db.begin_read();
    assert_eq!(
        fresh.execute("MATCH (n) RETURN count(n)").unwrap().rows()[0][0].as_i64(),
        Some(1)
    );
}

#[test]
fn a_reader_too_far_behind_is_killed_by_lag() {
    let db = Database::with_config(Config {
        read_snapshot_max_age: None,
        read_snapshot_max_lag: Some(5),
        ..Config::default()
    })
    .unwrap();
    let tx = db.begin_read();
    for _ in 0..4 {
        db.execute("CREATE (:N)").unwrap();
    }
    assert_eq!(
        db.reap_snapshots(),
        0,
        "4 commits behind is within the limit"
    );
    assert!(!tx.is_expired());
    for _ in 0..4 {
        db.execute("CREATE (:N)").unwrap();
    }
    assert_eq!(db.reap_snapshots(), 1);
    expect_expired(tx.execute("RETURN 1"));
    assert_eq!(db.reap_snapshots(), 0, "a reader is killed once");
}

#[test]
fn a_running_statement_of_a_killed_reader_is_cancelled() {
    let db = Database::with_config(Config {
        read_snapshot_max_age: Some(Duration::from_millis(100)),
        ..Config::default()
    })
    .unwrap();
    db.execute("UNWIND range(1, 4000) AS i CREATE (:N {v: i})")
        .unwrap();
    let started = Instant::now();
    let tx = db.begin_read();
    // 16 million pairs: far more than 100 ms of work, producing a single row
    let r = tx.execute_with_options(
        "MATCH (a:N), (b:N) WHERE a.v + b.v = -1 RETURN count(*)",
        &Params::new(),
        &cactusdb_graph::QueryOptions {
            timeout: Some(Duration::from_secs(120)),
            ..Default::default()
        },
    );
    expect_expired(r);
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "the statement was not stopped promptly"
    );
}

#[test]
fn autocommit_reads_are_pinned_too() {
    let db = Database::open_in_memory().unwrap();
    db.execute("UNWIND range(1, 2000) AS i CREATE (:N {v: i})")
        .unwrap();
    let db2 = db.clone();
    let probe = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if db2.stats().pinned_snapshots > 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    });
    // a slow autocommit read keeps its snapshot registered while it runs
    db.execute("MATCH (a:N), (b:N) WHERE a.v + b.v = -1 RETURN count(*)")
        .unwrap();
    assert!(
        probe.join().unwrap(),
        "a running read statement was never seen as a pinned snapshot"
    );
    assert_eq!(db.stats().pinned_snapshots, 0);
}

#[test]
fn write_counters_show_contention_and_group_commit() {
    let dir = TempDir::new("counters");
    let db = Database::open_with_config(
        dir.path(),
        Config {
            fsync: FsyncPolicy::Always,
            group_commit_delay: Some(Duration::from_millis(1)),
            ..Config::default()
        },
    )
    .unwrap();
    db.execute("CREATE (:Counter {n: 0})").unwrap();
    let base = db.stats();
    let (threads, per) = (8, 10);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let db = db.clone();
            s.spawn(move || {
                for _ in 0..per {
                    db.execute("MATCH (c:Counter) SET c.n = c.n + 1").unwrap();
                }
            });
        }
    });
    let s = db.stats();
    assert_eq!(s.commits - base.commits, (threads * per) as u64);
    assert_eq!(
        s.writes_started - base.writes_started,
        (threads * per) as u64
    );
    let fsyncs = s.fsyncs - base.fsyncs;
    assert!(fsyncs >= 1 && fsyncs <= (threads * per) as u64, "{fsyncs}");
    assert!(
        s.write_wait_total > base.write_wait_total,
        "eight writers must have queued"
    );
    assert!(s.commit_time_total > Duration::ZERO);
}

#[test]
fn a_full_queue_is_counted_as_rejected() {
    let db = Database::with_config(Config {
        max_queued_writers: 1,
        ..Config::default()
    })
    .unwrap();
    let holder = db.begin_write().unwrap(); // holds the latch
    let db2 = db.clone();
    let waiter = std::thread::spawn(move || db2.execute("CREATE (:N)").map(|_| ()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while db.stats().queued_writers < 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    match db.execute("CREATE (:N)") {
        Err(Error::Transaction {
            kind: TxErrorKind::WriteQueueFull,
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(db.stats().writes_rejected, 1);
    holder.rollback();
    waiter.join().unwrap().unwrap();
}

/// A long mixed run with a restart at the end. `CACTUSDB_SOAK_SECS` sets the length.
#[test]
#[ignore = "long-running; the nightly workflow runs it"]
fn soak() {
    let secs: u64 = std::env::var("CACTUSDB_SOAK_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let dir = TempDir::new("soak");
    let config = Config {
        fsync: FsyncPolicy::Interval(Duration::from_millis(20)),
        checkpoint_wal_bytes: Some(256 << 10), // checkpoint often while everything else runs
        wal_segment_bytes: 128 << 10,
        group_commit_delay: Some(Duration::from_micros(100)),
        read_snapshot_max_age: Some(Duration::from_secs(30)),
        ..Config::default()
    };
    let db = Database::open_with_config(dir.path(), config.clone()).unwrap();
    seed(&db);
    let h = run_stress(
        &db,
        6,
        6,
        usize::MAX,
        Some(Instant::now() + Duration::from_secs(secs)),
    );
    check(&db, &h, 6);
    let s = db.stats();
    assert_eq!(s.pinned_snapshots, 0);
    assert_eq!(s.snapshots_killed, 0, "no healthy reader may be killed");
    eprintln!(
        "soak: {} commits, {} observations, {} fsyncs, {} wal segments",
        h.commits.len(),
        h.observations.len(),
        s.fsyncs,
        s.wal_segments
    );
    let commits = h.commits.len();
    drop(db);
    let db = Database::open_with_config(dir.path(), config).unwrap();
    let r = db.execute("MATCH (c:Counter) RETURN c.n").unwrap();
    assert_eq!(
        r.rows()[0][0].as_i64().unwrap() as usize,
        commits,
        "recovery lost commits"
    );
}

#[allow(dead_code)]
fn _arc_is_used(_: Arc<()>) {}
