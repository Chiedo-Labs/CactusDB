//! Named graphs. Many independent databases in one registry: separate data, separate write
//! latches (so writers on different graphs run in parallel), durable layout, migration of the
//! single-database layout, and dropping a graph that is in use.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cactusdb_graph::{Config, Database, Error, Graphs, GraphsConfig, TxErrorKind};

struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("cactusdb-m7g-{name}-{}", std::process::id()));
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

fn mem() -> Graphs {
    Graphs::open_in_memory(Config::default(), GraphsConfig::default()).unwrap()
}

fn count(db: &Database) -> i64 {
    db.execute("MATCH (n) RETURN count(n)").unwrap().rows()[0][0]
        .as_i64()
        .unwrap()
}

fn class(e: &Error) -> Option<&'static str> {
    e.class()
}

#[test]
fn the_default_graph_exists_and_graphs_are_independent() {
    let g = mem();
    assert_eq!(g.default_name(), "cactusdb");
    assert_eq!(g.len(), 1);
    let social = g.create("social").unwrap();
    let roads = g.create("Roads").unwrap(); // names are case-insensitive
    social.execute("CREATE (:P {name: 'Ann'})").unwrap();
    social.execute("CREATE (:P {name: 'Bob'})").unwrap();
    roads.execute("CREATE (:Junction)").unwrap();
    assert_eq!(count(&social), 2);
    assert_eq!(count(&g.get("ROADS").unwrap()), 1);
    assert_eq!(count(&g.default_graph()), 0);
    let names: Vec<String> = g.list().into_iter().map(|i| i.name).collect();
    assert_eq!(names, ["cactusdb", "roads", "social"]);
    assert!(
        g.list()
            .iter()
            .find(|i| i.name == "cactusdb")
            .unwrap()
            .is_default
    );
    assert_eq!(
        g.list()
            .iter()
            .find(|i| i.name == "social")
            .unwrap()
            .stats
            .nodes,
        2
    );
}

#[test]
fn creating_and_dropping_have_clear_errors() {
    let g = mem();
    g.create("a").unwrap();
    assert_eq!(class(&g.create("A").unwrap_err()), Some("GraphExists"));
    assert!(g.create("bad name").is_err());
    assert!(g.create("system").is_err());
    assert_eq!(
        class(&g.drop_graph("nope").unwrap_err()),
        Some("GraphNotFound")
    );
    assert!(
        g.drop_graph("cactusdb").is_err(),
        "the default graph cannot be dropped"
    );
    g.drop_graph("a").unwrap();
    assert!(g.get("a").is_none());
    // get_or_create is idempotent
    let x = g.get_or_create("x").unwrap();
    x.execute("CREATE (:N)").unwrap();
    assert_eq!(count(&g.get_or_create("X").unwrap()), 1);
}

#[test]
fn the_number_of_graphs_is_limited() {
    let g = Graphs::open_in_memory(
        Config::default(),
        GraphsConfig {
            max_graphs: 3,
            ..GraphsConfig::default()
        },
    )
    .unwrap();
    g.create("one").unwrap();
    g.create("two").unwrap();
    assert_eq!(class(&g.create("three").unwrap_err()), Some("GraphLimit"));
    g.drop_graph("one").unwrap();
    g.create("three").unwrap();
}

#[test]
fn graphs_survive_a_restart_and_the_directory_layout_is_per_graph() {
    let dir = TempDir::new("durable");
    {
        let g = Graphs::open(dir.path(), Config::default(), GraphsConfig::default()).unwrap();
        g.create("social")
            .unwrap()
            .execute("CREATE (:P {name: 'Ann'})")
            .unwrap();
        g.default_graph().execute("CREATE (:D)").unwrap();
        g.create("scratch").unwrap().execute("CREATE (:S)").unwrap();
        g.drop_graph("scratch").unwrap();
        assert!(!dir.path().join("graphs/scratch").exists());
    }
    assert!(dir.path().join("graphs/social/wal").is_dir());
    assert!(dir.path().join("graphs/cactusdb/wal").is_dir());
    let g = Graphs::open(dir.path(), Config::default(), GraphsConfig::default()).unwrap();
    let names: Vec<String> = g.list().into_iter().map(|i| i.name).collect();
    assert_eq!(names, ["cactusdb", "social"]);
    assert_eq!(count(&g.get("social").unwrap()), 1);
    assert_eq!(count(&g.default_graph()), 1);
}

#[test]
fn a_directory_is_opened_by_one_registry_at_a_time() {
    let dir = TempDir::new("lock");
    let _g = Graphs::open(dir.path(), Config::default(), GraphsConfig::default()).unwrap();
    assert!(Graphs::open(dir.path(), Config::default(), GraphsConfig::default()).is_err());
}

#[test]
fn a_single_database_directory_is_migrated_into_the_default_graph() {
    let dir = TempDir::new("migrate");
    {
        // one database straight in the data directory
        let db = Database::open(dir.path()).unwrap();
        db.execute("CREATE (:Old {v: 1}), (:Old {v: 2})").unwrap();
        db.checkpoint().unwrap();
        db.execute("CREATE (:Old {v: 3})").unwrap();
    }
    assert!(dir.path().join("wal").is_dir());
    let g = Graphs::open(dir.path(), Config::default(), GraphsConfig::default()).unwrap();
    assert_eq!(
        count(&g.default_graph()),
        3,
        "snapshot and log tail both migrated"
    );
    assert!(!dir.path().join("wal").exists());
    assert!(!dir.path().join("snapshots").exists());
    assert!(dir.path().join("graphs/cactusdb/wal").is_dir());
    drop(g);
    // idempotent
    let g = Graphs::open(dir.path(), Config::default(), GraphsConfig::default()).unwrap();
    assert_eq!(count(&g.default_graph()), 3);
}

#[test]
fn an_interrupted_migration_is_finished_by_the_next_open() {
    let dir = TempDir::new("migrate-partial");
    {
        let db = Database::open(dir.path()).unwrap();
        db.execute("CREATE (:Old)").unwrap();
        db.checkpoint().unwrap();
    }
    // simulate a crash after `wal` moved but before `snapshots` did
    fs::create_dir_all(dir.path().join("graphs/cactusdb")).unwrap();
    fs::rename(
        dir.path().join("wal"),
        dir.path().join("graphs/cactusdb/wal"),
    )
    .unwrap();
    let g = Graphs::open(dir.path(), Config::default(), GraphsConfig::default()).unwrap();
    assert_eq!(count(&g.default_graph()), 1);
    assert!(!dir.path().join("snapshots").exists());
}

#[test]
fn writers_on_different_graphs_do_not_wait_for_each_other() {
    let g = mem();
    let a = g.create("a").unwrap();
    let b = g.create("b").unwrap();
    let mut held = a.begin_write().unwrap(); // graph a's write latch is held from here
    held.execute("CREATE (:Held)").unwrap();

    // a writer on graph b is not delayed
    let t = Instant::now();
    b.execute("CREATE (:Free)").unwrap();
    assert!(t.elapsed() < Duration::from_secs(2));

    // a second writer on graph a waits for the first
    let (tx, rx) = mpsc::channel();
    let a2 = a.clone();
    let waiter = std::thread::spawn(move || {
        a2.execute("CREATE (:Waiting)").unwrap();
        tx.send(()).unwrap();
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "must still be waiting"
    );
    held.commit().unwrap();
    rx.recv_timeout(Duration::from_secs(10))
        .expect("proceeds after the holder commits");
    waiter.join().unwrap();
    assert_eq!(count(&a), 2);
    assert_eq!(count(&b), 1);
}

#[test]
fn a_dropped_graph_stops_taking_writes_but_readers_finish() {
    let dir = TempDir::new("drop-in-use");
    let g = Graphs::open(dir.path(), Config::default(), GraphsConfig::default()).unwrap();
    let doomed = g.create("doomed").unwrap();
    doomed.execute("CREATE (:N), (:N)").unwrap();
    let reader = doomed.begin_read();
    g.drop_graph("doomed").unwrap();
    assert!(!dir.path().join("graphs/doomed").exists());
    assert_eq!(
        reader.execute("MATCH (n) RETURN count(n)").unwrap().rows()[0][0].as_i64(),
        Some(2)
    );
    match doomed.execute("CREATE (:Late)") {
        Err(Error::Transaction {
            kind: TxErrorKind::Unavailable,
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
    // the name is free again, and the new graph is empty
    let again = g.create("doomed").unwrap();
    assert_eq!(count(&again), 0);
}

#[test]
fn leftover_tombstones_are_swept_at_open() {
    let dir = TempDir::new("tombstone");
    {
        let g = Graphs::open(dir.path(), Config::default(), GraphsConfig::default()).unwrap();
        drop(g);
    }
    fs::create_dir_all(dir.path().join("graphs/.dropped-x-1/wal")).unwrap();
    let g = Graphs::open(dir.path(), Config::default(), GraphsConfig::default()).unwrap();
    assert_eq!(g.len(), 1);
    assert!(!dir.path().join("graphs/.dropped-x-1").exists());
}

#[test]
fn a_custom_default_graph_name_is_used() {
    let g = Graphs::open_in_memory(
        Config::default(),
        GraphsConfig {
            default_graph: "Main".into(),
            ..GraphsConfig::default()
        },
    )
    .unwrap();
    assert_eq!(g.default_name(), "main");
    assert!(g.get("main").is_some());
}

#[test]
fn checkpoint_all_and_snapshot_policy_cover_every_graph() {
    let dir = TempDir::new("all");
    let g = Graphs::open(dir.path(), Config::default(), GraphsConfig::default()).unwrap();
    g.create("a").unwrap().execute("CREATE (:N)").unwrap();
    g.create("b").unwrap().execute("CREATE (:N)").unwrap();
    assert!(g.checkpoint_all().is_empty());
    assert_eq!(g.reap_snapshots(), 0);
    assert!(
        fs::read_dir(dir.path().join("graphs/a/snapshots"))
            .unwrap()
            .count()
            >= 1
    );
}
