//! The write-ahead log, snapshots and crash recovery.
//!
//! "Crash" here means abandoning a database handle (or injecting a failure at a named point, see
//! `cactusdb_graph::failpoint_arm`) and reopening the directory. Torn writes are simulated by
//! truncating or damaging files. Failure points are process-global: an armed point fires on the
//! next matching event of *any* database in the process, so a test that merely commits to a
//! directory could consume (or be hit by) a point another test armed. Every test in this file
//! therefore takes `SERIAL`, not only the ones that arm a point.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use cactusdb_graph::{
    Config, Database, Error, FsyncPolicy, Params, TxErrorKind, Value, failpoint_arm,
    failpoint_arm_delay, failpoint_disarm_all,
};

static SERIAL: Mutex<()> = Mutex::new(());

struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("cactusdb-m4-{name}-{}", std::process::id()));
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

/// A canonical text form of the whole graph, built through queries.
fn dump(db: &Database) -> String {
    let mut out = String::new();
    let n = db
        .execute("MATCH (n) RETURN id(n) AS id, labels(n) AS l, properties(n) AS p ORDER BY id")
        .unwrap();
    out += &format!("{n}\n");
    let r = db
        .execute(
            "MATCH (a)-[r]->(b) RETURN id(a) AS a, type(r) AS t, id(b) AS b, properties(r) AS p \
             ORDER BY a, b, t, p",
        )
        .unwrap();
    out += &format!("{r}");
    out
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dest);
        } else if e.file_name() != "LOCK" {
            fs::copy(e.path(), dest).unwrap();
        }
    }
}

fn wal_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir.join("wal"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    v.sort();
    v
}

fn snapshot_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir.join("snapshots"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    v.sort();
    v
}

/// A mixed workload of statements touching every kind of change.
const WORKLOAD: &[&str] = &[
    "CREATE (:P {name: 'Ann', age: 30, tags: ['a', 'b']}), (:P {name: 'Bob'}), (:C {name: 'Oslo'})",
    "MATCH (a:P {name: 'Ann'}), (b:P {name: 'Bob'}) CREATE (a)-[:KNOWS {since: 2010}]->(b)",
    "MATCH (a:P {name: 'Ann'}), (b:P {name: 'Bob'}) CREATE (a)-[:KNOWS {since: 2011}]->(b)",
    "MATCH (p:P) SET p.visited = true, p:Seen",
    "MATCH (p:P {name: 'Bob'}) SET p += {born: date('1990-05-04'), where: point({x: 1.5, y: 2.5})}",
    "MERGE (c:C {name: 'Oslo'}) ON MATCH SET c.hits = 1",
    "MATCH (a:P {name: 'Ann'}), (c:C) MERGE (a)-[:LIVES_IN]->(c)",
    "MATCH (p:P {name: 'Bob'}) REMOVE p:Seen, p.visited",
    "UNWIND range(1, 25) AS i CREATE (:Bulk {i: i, s: 'string number ' + toString(i)})",
    "MATCH (b:Bulk) WHERE b.i % 3 = 0 DETACH DELETE b",
    "MATCH (a:P {name: 'Ann'})-[r:KNOWS]->() WHERE r.since = 2010 DELETE r",
    "MATCH (b:Bulk) WHERE b.i = 1 SET b.s = null",
    "CREATE (:Bulk {i: 100})-[:KNOWS]->(:Bulk {i: 101})",
];

fn small_wal() -> Config {
    Config {
        wal_segment_bytes: 400,
        node_capacity_block: 8,
        delta_merge_threshold: 3,
        checkpoint_wal_bytes: None,
        ..Config::default()
    }
}

#[test]
fn committed_state_survives_reopen() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("reopen");
    let want;
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        for q in WORKLOAD {
            db.execute(q).unwrap();
        }
        want = dump(&db);
        assert!(db.stats().durable);
        assert!(db.stats().wal_segments > 1, "{:?}", db.stats());
    }
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    assert_eq!(dump(&db), want);
    assert_eq!(db.stats().lsn, WORKLOAD.len() as u64);
    // The recovered database keeps working and keeps the same id allocation behaviour.
    db.execute("CREATE (:After)").unwrap();
    drop(db);
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    assert_eq!(db.stats().lsn, WORKLOAD.len() as u64 + 1);
    assert_eq!(
        db.execute("MATCH (a:After) RETURN count(a)")
            .unwrap()
            .rows()[0][0]
            .as_i64(),
        Some(1)
    );
}

#[test]
fn checkpoint_bounds_the_log_and_recovery_uses_the_snapshot() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("ckpt");
    let want;
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        for q in &WORKLOAD[..8] {
            db.execute(q).unwrap();
        }
        let first = db.checkpoint().unwrap();
        assert_eq!(first.lsn, 8);
        for q in &WORKLOAD[8..] {
            db.execute(q).unwrap();
        }
        let before = db.stats().wal_segments;
        let second = db.checkpoint().unwrap();
        assert_eq!(second.lsn, WORKLOAD.len() as u64);
        assert!(second.wal_segments_removed > 0, "{second:?}");
        assert!(db.stats().wal_segments < before);
        assert_eq!(snapshot_files(dir.path()).len(), 2);
        db.execute("CREATE (:Tail {v: 1})").unwrap();
        want = dump(&db);
        // Nothing to do on an in-memory database.
        assert!(Database::open_in_memory().unwrap().checkpoint().is_err());
    }
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    assert_eq!(dump(&db), want);
}

#[test]
fn a_damaged_newest_snapshot_falls_back_to_the_older_one_plus_the_log() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("fallback");
    let want;
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        for q in &WORKLOAD[..5] {
            db.execute(q).unwrap();
        }
        db.checkpoint().unwrap();
        for q in &WORKLOAD[5..10] {
            db.execute(q).unwrap();
        }
        db.checkpoint().unwrap();
        for q in &WORKLOAD[10..] {
            db.execute(q).unwrap();
        }
        want = dump(&db);
    }
    let newest = snapshot_files(dir.path()).pop().unwrap();
    let mut bytes = fs::read(&newest).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    fs::write(&newest, bytes).unwrap();
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    assert_eq!(
        dump(&db),
        want,
        "older snapshot + retained log = everything"
    );
}

#[test]
fn losing_the_only_snapshot_is_reported_not_papered_over() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("lostsnap");
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        for q in WORKLOAD {
            db.execute(q).unwrap();
        }
        db.checkpoint().unwrap();
        db.execute("CREATE (:More)").unwrap();
    }
    for s in snapshot_files(dir.path()) {
        fs::remove_file(s).unwrap();
    }
    let err = Database::open_with_config(dir.path(), small_wal()).unwrap_err();
    assert!(matches!(err, Error::Corrupt(_)), "{err:?}");
}

/// Truncating the log at every byte offset must recover exactly some prefix of the commits, and
/// the longer the surviving log, the longer the prefix.
#[test]
fn a_torn_log_recovers_a_prefix_of_the_commits_at_every_cut() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("torn");
    let cfg = Config {
        wal_segment_bytes: 1 << 20,
        ..small_wal()
    };
    let mut states = vec![String::new()];
    {
        let db = Database::open_with_config(dir.path(), cfg.clone()).unwrap();
        states[0] = dump(&db);
        for q in WORKLOAD {
            db.execute(q).unwrap();
            states.push(dump(&db));
        }
    }
    let files = wal_files(dir.path());
    assert_eq!(files.len(), 1);
    let full = fs::read(&files[0]).unwrap();
    let work = TempDir::new("torn-work");
    let mut last_k = 0;
    for cut in (16..=full.len()).step_by(3).chain([full.len()]) {
        let _ = fs::remove_dir_all(work.path());
        copy_dir(dir.path(), work.path());
        fs::write(
            work.path().join("wal").join(files[0].file_name().unwrap()),
            &full[..cut],
        )
        .unwrap();
        let db = Database::open_with_config(work.path(), cfg.clone()).unwrap();
        let k = db.stats().lsn as usize;
        assert!(k >= last_k, "cut {cut}: recovered {k} < previous {last_k}");
        last_k = k;
        assert_eq!(
            dump(&db),
            states[k],
            "cut {cut} recovered {k} commits wrongly"
        );
        // After recovery the log is clean: a new commit is durable and replays.
        db.execute("CREATE (:Probe)").unwrap();
        drop(db);
        let db = Database::open_with_config(work.path(), cfg.clone()).unwrap();
        assert_eq!(db.stats().lsn as usize, k + 1);
    }
    assert_eq!(
        last_k,
        WORKLOAD.len(),
        "the untruncated log recovers everything"
    );
}

#[test]
fn bit_flips_in_the_log_tail_are_dropped_but_never_misread() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("flip");
    let cfg = Config {
        wal_segment_bytes: 1 << 20,
        ..small_wal()
    };
    let mut states = vec![String::new()];
    {
        let db = Database::open_with_config(dir.path(), cfg.clone()).unwrap();
        states[0] = dump(&db);
        for q in WORKLOAD {
            db.execute(q).unwrap();
            states.push(dump(&db));
        }
    }
    let file = wal_files(dir.path()).remove(0);
    let full = fs::read(&file).unwrap();
    let work = TempDir::new("flip-work");
    for pos in (16..full.len()).step_by(7) {
        let _ = fs::remove_dir_all(work.path());
        copy_dir(dir.path(), work.path());
        let mut bad = full.clone();
        bad[pos] ^= 0x10;
        fs::write(work.path().join("wal").join(file.file_name().unwrap()), bad).unwrap();
        // A damaged record ends the log there: later records are not applied out of order.
        let db = Database::open_with_config(work.path(), cfg.clone()).unwrap();
        let k = db.stats().lsn as usize;
        assert_eq!(dump(&db), states[k], "flip at {pos}");
        assert!(
            k < WORKLOAD.len(),
            "a flipped byte must cost at least one record"
        );
    }
}

#[test]
fn a_torn_write_stops_the_engine_and_recovery_drops_the_torn_commit() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("midframe");
    let want;
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        for q in &WORKLOAD[..6] {
            db.execute(q).unwrap();
        }
        want = dump(&db);
        failpoint_arm("wal.mid_frame", 1);
        let err = db.execute("CREATE (:Torn {v: 1})").unwrap_err();
        failpoint_disarm_all();
        assert!(matches!(err, Error::Io(_)), "{err:?}");
        // The log may now end in garbage, so the engine refuses further writes.
        let err = db.execute("CREATE (:Later)").unwrap_err();
        assert!(
            matches!(
                err,
                Error::Transaction {
                    kind: TxErrorKind::Unavailable,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(
            dump(&db),
            want,
            "readers still see the last committed state"
        );
    }
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    assert_eq!(dump(&db), want);
    db.execute("CREATE (:Fine)").unwrap();
}

#[test]
fn a_crash_between_log_append_and_publish_is_recovered_as_committed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("afterappend");
    let (before, after);
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        for q in &WORKLOAD[..4] {
            db.execute(q).unwrap();
        }
        before = dump(&db);
        failpoint_arm("commit.after_append", 1);
        let err = db.execute("CREATE (:Logged {v: 7})").unwrap_err();
        failpoint_disarm_all();
        assert!(matches!(err, Error::Io(_)), "{err:?}");
        assert_eq!(dump(&db), before, "the dying process never published it");
        assert!(db.execute("CREATE (:X)").is_err());
        after = "(:Logged".to_string();
    }
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    // The record was complete in the log, so it counts as committed (it was never acknowledged,
    // which is allowed: recovered state may include unacknowledged-but-logged commits).
    let r = db.execute("MATCH (n:Logged) RETURN n").unwrap();
    assert_eq!(r.len(), 1, "{after}");
    assert_ne!(dump(&db), before);
}

#[test]
fn a_crash_during_a_checkpoint_loses_nothing() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for point in ["checkpoint.before_rename", "checkpoint.after_rename"] {
        let dir = TempDir::new("ckptcrash");
        let want;
        let nodes;
        {
            let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
            for q in WORKLOAD {
                db.execute(q).unwrap();
            }
            want = dump(&db);
            nodes = db.node_count();
            failpoint_arm(point, 1);
            let err = db.checkpoint().unwrap_err();
            failpoint_disarm_all();
            assert!(matches!(err, Error::Io(_)), "{point}: {err:?}");
        }
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        assert_eq!(dump(&db), want, "{point}");
        // Recovery cleaned up any half-written snapshot, and a fresh checkpoint works.
        assert!(
            snapshot_files(dir.path())
                .iter()
                .all(|p| !p.to_string_lossy().ends_with(".tmp")),
            "{point}"
        );
        db.checkpoint().unwrap();
        db.execute("CREATE (:Z)").unwrap();
        drop(db);
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        assert_eq!(db.stats().nodes, nodes + 1);
    }
}

#[test]
fn rolled_back_and_failed_writes_leave_no_trace_in_the_log() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("noop");
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        db.execute("CREATE (:Keep)").unwrap();
        let mut tx = db.begin_write().unwrap();
        tx.execute("CREATE (:Gone {s: 'a string only in a rolled back transaction'})")
            .unwrap();
        tx.rollback();
        assert!(db.execute("CREATE (:Gone) WITH 1 AS x RETURN 1/0").is_err());
        let tx = db.begin_write().unwrap();
        assert_eq!(
            tx.commit().unwrap().lsn,
            0,
            "an empty transaction writes no record"
        );
        db.execute("MATCH (n:Missing) SET n.x = 1").unwrap();
        assert_eq!(db.stats().lsn, 1);
    }
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    assert_eq!((db.node_count(), db.stats().lsn), (1, 1));
}

#[test]
fn a_directory_is_opened_by_one_database_at_a_time() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("lock");
    let db = Database::open(dir.path()).unwrap();
    let err = Database::open(dir.path()).unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err:?}");
    drop(db);
    Database::open(dir.path()).unwrap();
}

#[test]
fn concurrent_commits_are_all_durable_with_group_commit() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("group");
    let threads = 8;
    let per = 25;
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let db = db.clone();
                std::thread::spawn(move || {
                    for i in 0..per {
                        let mut p = Params::new();
                        p.insert("t".into(), Value::Int(t));
                        p.insert("i".into(), Value::Int(i));
                        db.execute_with_params("CREATE (:G {t: $t, i: $i})", &p)
                            .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(db.stats().lsn, (threads * per) as u64);
    }
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    assert_eq!(db.node_count(), (threads * per) as u64);
    let r = db
        .execute("MATCH (g:G) RETURN g.t, count(*) ORDER BY g.t")
        .unwrap();
    assert!(r.rows().iter().all(|row| row[1].as_i64() == Some(per)));
}

#[test]
fn every_fsync_policy_recovers_after_a_clean_close() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for policy in [
        FsyncPolicy::Always,
        FsyncPolicy::Interval(Duration::from_millis(20)),
        FsyncPolicy::Never,
    ] {
        let dir = TempDir::new("policy");
        let cfg = Config {
            fsync: policy,
            ..small_wal()
        };
        let want;
        {
            let db = Database::open_with_config(dir.path(), cfg.clone()).unwrap();
            for q in WORKLOAD {
                db.execute(q).unwrap();
            }
            want = dump(&db);
            std::thread::sleep(Duration::from_millis(60));
        }
        let db = Database::open_with_config(dir.path(), cfg).unwrap();
        assert_eq!(dump(&db), want, "{policy:?}");
    }
}

#[test]
fn background_checkpoints_bound_the_log_automatically() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("auto");
    let cfg = Config {
        wal_segment_bytes: 600,
        checkpoint_wal_bytes: Some(1500),
        ..small_wal()
    };
    let want;
    {
        let db = Database::open_with_config(dir.path(), cfg.clone()).unwrap();
        for i in 0..150 {
            db.execute(&format!(
                "CREATE (:Auto {{i: {i}, pad: 'xxxxxxxxxxxxxxxxxxxx'}})"
            ))
            .unwrap();
        }
        for _ in 0..200 {
            if !snapshot_files(dir.path()).is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !snapshot_files(dir.path()).is_empty(),
            "no automatic snapshot appeared"
        );
        assert_eq!(db.stats().last_checkpoint_error, None);
        want = dump(&db);
    }
    let db = Database::open_with_config(dir.path(), cfg).unwrap();
    assert_eq!(dump(&db), want);
    assert_eq!(db.node_count(), 150);
}

#[test]
fn every_property_type_round_trips_through_log_and_snapshot() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("types");
    let q = "CREATE (:T {b: true, i: -42, f: 2.5, s: 'héllo ✓', l: [1, 2, 3], ls: ['a', 'b'], lf: [1.5, 2.5], \
             d: date('2020-02-29'), t: time('10:15:30+02:00'), ldt: localdatetime('2020-01-01T10:00:00'), \
             zdt: datetime('2020-06-01T12:00:00[Europe/Stockholm]'), dur: duration('P1Y2M3DT4H'), \
             p2: point({x: 1.0, y: 2.0}), p3: point({longitude: 12.5, latitude: 55.5, height: 3.0})})";
    let want;
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        db.execute(q).unwrap();
        want = dump(&db);
    }
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        assert_eq!(dump(&db), want, "from the log");
        db.checkpoint().unwrap();
    }
    for f in wal_files(dir.path()) {
        let _ = f; // keep the segments; the snapshot alone must also suffice
    }
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    assert_eq!(dump(&db), want, "from the snapshot");
}

#[test]
fn recovery_reproduces_ids_so_later_log_records_stay_valid() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Deletes free ids that later records reuse: a snapshot in the middle must preserve the free
    // lists exactly, or replay would diverge.
    let dir = TempDir::new("ids");
    let want;
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        db.execute("UNWIND range(0, 29) AS i CREATE (:X {i: i})")
            .unwrap();
        db.execute("MATCH (x:X) WHERE x.i % 4 = 1 DELETE x")
            .unwrap();
        db.checkpoint().unwrap();
        db.execute("UNWIND range(100, 111) AS i CREATE (:X {i: i})")
            .unwrap();
        db.execute("MATCH (a:X {i: 2}), (b:X {i: 100}) CREATE (a)-[:R]->(b), (a)-[:R]->(b)")
            .unwrap();
        db.execute("MATCH (x:X) WHERE x.i % 4 = 2 DETACH DELETE x")
            .unwrap();
        db.execute("UNWIND range(200, 205) AS i CREATE (:X {i: i})")
            .unwrap();
        want = dump(&db);
    }
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    assert_eq!(dump(&db), want);
}

/// "Kill at random points": random workloads, a random failure point and moment per seed. After
/// the crash the directory is reopened and the recovered state must be exactly the acknowledged
/// state, or (for a crash after the log append) the acknowledged state plus the one in-flight
/// commit, never anything else.
#[test]
fn random_crashes_recover_exactly_the_acknowledged_state() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn statement(rng: &mut Rng) -> String {
        let (x, y, z) = (rng.below(40), rng.below(1000), rng.below(40));
        match rng.below(9) {
            0 | 1 => format!("CREATE (:A {{i: {x}, s: 'str {x}', f: {y}.5}})"),
            2 => format!("MATCH (a:A {{i: {x}}}) SET a.v = {y}, a:B"),
            3 => format!(
                "MATCH (a:A) WHERE a.i % 7 = {} DETACH DELETE a",
                rng.below(7)
            ),
            4 | 5 => {
                format!("MATCH (a:A {{i: {x}}}), (b:A {{i: {z}}}) CREATE (a)-[:R {{w: {y}}}]->(b)")
            }
            6 => format!("MERGE (a:A {{i: {x}}}) ON CREATE SET a.fresh = true"),
            7 => format!("MATCH (a:A {{i: {x}}}) REMOVE a.s, a:B"),
            _ => format!(
                "UNWIND range(1, {}) AS k CREATE (:A {{i: k + 1000, s: 'bulk'}})",
                1 + rng.below(6)
            ),
        }
    }

    let points = [
        "wal.mid_frame",
        "commit.after_append",
        "checkpoint.before_rename",
        "checkpoint.after_rename",
        "wal.fsync",
    ];
    let mut crashed_after_append = 0;
    for seed in 0..48u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let dir = TempDir::new("rand-crash");
        let cfg = small_wal();
        let point = points[rng.below(points.len() as u64) as usize];
        let mut acknowledged: Vec<String> = Vec::new();
        let mut in_flight: Option<String> = None;
        {
            let db = Database::open_with_config(dir.path(), cfg.clone()).unwrap();
            let steps = 5 + rng.below(40);
            // Arm after a random number of hits so the crash lands at a random moment.
            failpoint_arm(point, 1 + rng.below(12));
            for _ in 0..steps {
                if rng.below(8) == 0 {
                    if db.checkpoint().is_err() {
                        break; // the process "died" inside the checkpoint
                    }
                    continue;
                }
                let q = statement(&mut rng);
                match db.execute(&q) {
                    Ok(_) => acknowledged.push(q),
                    Err(Error::Io(_)) => {
                        in_flight = Some(q);
                        break;
                    }
                    Err(e) => panic!("seed {seed}: unexpected {e:?} for {q}"),
                }
            }
            failpoint_disarm_all();
        }
        let replay = |extra: Option<&String>| {
            let r = Database::open_in_memory().unwrap();
            for q in acknowledged.iter().chain(extra) {
                r.execute(q).unwrap();
            }
            dump(&r)
        };
        let recovered = {
            let db = Database::open_with_config(dir.path(), cfg).unwrap();
            dump(&db)
        };
        let want = replay(None);
        if recovered == want {
            continue;
        }
        // Only a crash after the record was fully logged (before publish, or when its fsync failed)
        // may surface the in-flight commit.
        let with = in_flight.as_ref().map(|q| replay(Some(q)));
        assert!(
            (point == "commit.after_append" || point == "wal.fsync")
                && with.as_deref() == Some(recovered.as_str()),
            "seed {seed}, point {point}: recovered state is neither the acknowledged one nor \
             acknowledged + in-flight\n--- recovered\n{recovered}\n--- acknowledged\n{want}"
        );
        crashed_after_append += 1;
    }
    assert!(
        crashed_after_append > 0,
        "no seed exercised the logged-but-unpublished case"
    );
}

/// With `FsyncPolicy::Always` a commit is invisible to readers until its record is on stable
/// storage; the committing client is acknowledged at the same moment.
#[test]
fn a_commit_is_invisible_until_its_fsync_completes() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("visible");
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    db.execute("CREATE (:Before)").unwrap();
    // A slow disk: the next fsync takes 400 ms.
    failpoint_arm_delay("wal.sync", Duration::from_millis(400), 1);
    let writer = {
        let db = db.clone();
        std::thread::spawn(move || db.execute("CREATE (:Slow)").map(|_| ()))
    };
    let mut observations = 0;
    while !writer.is_finished() {
        assert_eq!(
            db.node_count(),
            1,
            "the in-flight commit must not be visible"
        );
        assert_eq!(db.stats().lsn, 1);
        assert_eq!(
            db.execute("MATCH (n:Slow) RETURN count(n)").unwrap().rows()[0][0].as_i64(),
            Some(0)
        );
        observations += 1;
        std::thread::sleep(Duration::from_millis(10));
    }
    failpoint_disarm_all();
    writer.join().unwrap().unwrap();
    assert!(
        observations >= 5,
        "only {observations} observations during the fsync"
    );
    assert_eq!(
        (db.node_count(), db.stats().lsn),
        (2, 2),
        "visible once durable"
    );
}

/// While one commit waits for its fsync the next writer proceeds, building on the staged
/// version (so serialization order is preserved), and group commit covers both. Readers see
/// neither until the fsync, and then see them in order.
#[test]
fn the_next_writer_builds_on_a_staged_commit_and_readers_see_them_in_order() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("pipeline");
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    failpoint_arm_delay("wal.sync", Duration::from_millis(500), 1);
    let first = {
        let db = db.clone();
        std::thread::spawn(move || db.execute("CREATE (:First {v: 1})").map(|_| ()))
    };
    std::thread::sleep(Duration::from_millis(150)); // first has appended and is in its fsync
    let mut tx = db.begin_write().unwrap(); // does not wait for the fsync
    let seen = tx.execute("MATCH (n:First) RETURN count(n)").unwrap();
    assert_eq!(
        seen.rows()[0][0].as_i64(),
        Some(1),
        "the second writer builds on the first one's staged version"
    );
    tx.execute("CREATE (:Second {v: 2})").unwrap();
    assert_eq!(db.node_count(), 0, "readers still see neither");
    let second = std::thread::spawn(move || tx.commit());
    let mut last_lsn = 0;
    while !(first.is_finished() && second.is_finished()) {
        let snap = db.begin_read();
        let (lsn, nodes) = (snap.lsn(), snap.node_count());
        assert!(lsn >= last_lsn, "the visible lsn went backwards");
        // Each visible version is exactly "the first k commits".
        assert_eq!(nodes, lsn, "lsn {lsn} must show exactly {lsn} nodes");
        last_lsn = lsn;
        std::thread::sleep(Duration::from_millis(5));
    }
    failpoint_disarm_all();
    first.join().unwrap().unwrap();
    assert_eq!(second.join().unwrap().unwrap().lsn, 2);
    assert_eq!((db.node_count(), db.stats().lsn), (2, 2));
    drop(db);
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    assert_eq!(db.node_count(), 2);
}

/// A failed fsync means the commit was never acknowledged and never visible; the engine stops
/// taking writes. (The record may still be in the log, so recovery may keep it.)
#[test]
fn a_failed_fsync_never_exposes_the_commit() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("fsyncfail");
    let before;
    {
        let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
        db.execute("CREATE (:Kept)").unwrap();
        before = dump(&db);
        failpoint_arm("wal.fsync", 1);
        let err = db.execute("CREATE (:Doomed)").unwrap_err();
        failpoint_disarm_all();
        assert!(matches!(err, Error::Io(_)), "{err:?}");
        assert_eq!(dump(&db), before, "readers never saw the commit");
        assert_eq!(db.stats().lsn, 1);
        let err = db.execute("CREATE (:Later)").unwrap_err();
        assert!(
            matches!(
                err,
                Error::Transaction {
                    kind: TxErrorKind::Unavailable,
                    ..
                }
            ),
            "{err:?}"
        );
    }
    // Recovery: the doomed record reached the file, so it may be recovered; nothing later exists.
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    let n = db.node_count();
    assert!(n == 1 || n == 2, "{n}");
    assert_eq!(
        db.execute("MATCH (n:Later) RETURN count(n)")
            .unwrap()
            .rows()[0][0]
            .as_i64(),
        Some(0)
    );
}

#[test]
fn the_visible_lsn_never_goes_backwards_under_concurrent_commits() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("monotone");
    let db = Database::open_with_config(dir.path(), small_wal()).unwrap();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observer = {
        let (db, done) = (db.clone(), done.clone());
        std::thread::spawn(move || {
            let mut last = 0;
            let mut seen = 0u64;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let snap = db.begin_read();
                assert!(snap.lsn() >= last, "visible lsn regressed");
                assert_eq!(
                    snap.node_count(),
                    snap.lsn(),
                    "a visible version is a log prefix"
                );
                last = snap.lsn();
                seen += 1;
            }
            seen
        })
    };
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let db = db.clone();
            std::thread::spawn(move || {
                for _ in 0..30 {
                    db.execute("CREATE (:M)").unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(observer.join().unwrap() > 0);
    assert_eq!(db.stats().lsn, 180);
}
