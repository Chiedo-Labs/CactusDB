//! Writes (`SET`, `REMOVE`, `DELETE`, `MERGE`), transactions, snapshot isolation and writer
//! contention, end to end through the embedded API.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use cactusdb_graph::{
    CancelToken, Config, Database, Error, Params, QueryOptions, QueryResult, TxErrorKind, Value,
};

fn db() -> Database {
    Database::open_in_memory().expect("database")
}

fn count(db: &Database, q: &str) -> i64 {
    db.execute(q).unwrap().rows()[0][0].as_i64().unwrap()
}

fn col_i64(r: &QueryResult, c: usize) -> Vec<i64> {
    r.rows()
        .iter()
        .map(|row| row[c].as_i64().unwrap())
        .collect()
}

fn col_str(r: &QueryResult, c: usize) -> Vec<String> {
    r.rows()
        .iter()
        .map(|row| row[c].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn set_property_map_and_labels() {
    let db = db();
    db.execute("CREATE (:P {name: 'Ann', age: 30}), (:P {name: 'Bob'})")
        .unwrap();
    let r = db
        .execute("MATCH (p:P {name: 'Bob'}) SET p.age = 25, p:Admin:Staff RETURN p.age")
        .unwrap();
    assert_eq!(col_i64(&r, 0), vec![25]);
    assert_eq!(r.stats().properties_set, 1);
    assert_eq!(r.stats().labels_added, 2);
    assert_eq!(count(&db, "MATCH (p:Admin:Staff) RETURN count(p)"), 1);

    // `+=` merges, `=` replaces; null values remove.
    db.execute("MATCH (p:P {name: 'Ann'}) SET p += {city: 'Oslo', age: null}")
        .unwrap();
    let r = db.execute("MATCH (p:P {name: 'Ann'}) RETURN p").unwrap();
    let Value::Node(n) = &r.rows()[0][0] else {
        panic!()
    };
    assert_eq!(n.properties.len(), 2, "{:?}", n.properties);
    assert!(n.properties.contains_key("city") && !n.properties.contains_key("age"));
    db.execute("MATCH (p:P {name: 'Ann'}) SET p = {only: 1}")
        .unwrap();
    let r = db.execute("MATCH (p:P {only: 1}) RETURN keys(p)").unwrap();
    assert_eq!(
        format!("{}", r.rows()[0][0]),
        "['only']",
        "replace dropped every other property"
    );

    // Copy all properties from another node.
    db.execute("MATCH (a:P {name: 'Bob'}), (b:P {only: 1}) SET b = a")
        .unwrap();
    assert_eq!(
        count(&db, "MATCH (p:P) WHERE p.age = 25 RETURN count(p)"),
        2
    );
}

#[test]
fn set_items_apply_in_order_and_swap_values() {
    let db = db();
    db.execute("CREATE (:S {a: 1, b: 2})").unwrap();
    db.execute("MATCH (n:S) SET n.a = n.b, n.b = n.a").unwrap();
    let r = db.execute("MATCH (n:S) RETURN n.a, n.b").unwrap();
    assert_eq!((col_i64(&r, 0), col_i64(&r, 1)), (vec![2], vec![2]));
}

#[test]
fn set_on_a_relationship_and_on_null_is_fine() {
    let db = db();
    db.execute("CREATE (:A)-[:R {w: 1}]->(:B)").unwrap();
    db.execute("MATCH ()-[r:R]->() SET r.w = r.w + 41, r.tag = 'x'")
        .unwrap();
    let r = db.execute("MATCH ()-[r:R]->() RETURN r.w, r.tag").unwrap();
    assert_eq!(col_i64(&r, 0), vec![42]);
    // OPTIONAL MATCH yields null: SET and REMOVE are no-ops.
    let r = db
        .execute("MATCH (a:A) OPTIONAL MATCH (a)-[:NOPE]->(x) SET x.p = 1 REMOVE x.q, x:L RETURN a")
        .unwrap();
    assert_eq!(r.len(), 1);
    assert!(r.stats().is_empty());
}

#[test]
fn setting_an_invalid_property_value_fails_and_changes_nothing() {
    let db = db();
    db.execute("CREATE (:T {x: 1})").unwrap();
    let err = db
        .execute("MATCH (n:T) SET n.x = 2, n.bad = {a: 1}")
        .unwrap_err();
    assert_eq!(err.detail(), Some("InvalidPropertyType"), "{err:?}");
    assert_eq!(
        count(&db, "MATCH (n:T) RETURN n.x"),
        1,
        "the statement rolled back"
    );
}

#[test]
fn remove_properties_and_labels() {
    let db = db();
    db.execute("CREATE (:A:B:C {x: 1, y: 2})").unwrap();
    let r = db
        .execute("MATCH (n:A) REMOVE n.x, n:B:C, n.missing, n:Missing")
        .unwrap();
    assert_eq!(r.stats().properties_removed, 1);
    assert_eq!(r.stats().labels_removed, 2);
    let r = db.execute("MATCH (n:A) RETURN labels(n), keys(n)").unwrap();
    assert_eq!(format!("{}", r.rows()[0][0]), "['A']");
    assert_eq!(format!("{}", r.rows()[0][1]), "['y']");
    assert_eq!(count(&db, "MATCH (n:B) RETURN count(n)"), 0);
}

#[test]
fn delete_requires_detach_for_connected_nodes() {
    let db = db();
    db.execute("CREATE (:A {v: 1})-[:R]->(:B)").unwrap();
    let err = db.execute("MATCH (a:A) DELETE a").unwrap_err();
    assert_eq!(err.detail(), Some("DeleteConnectedNode"), "{err:?}");
    assert_eq!(db.node_count(), 2, "failed delete changed nothing");
    // Deleting the relationship in the same clause is fine.
    let r = db.execute("MATCH (a:A)-[r]->() DELETE r, a").unwrap();
    assert_eq!(
        (r.stats().nodes_deleted, r.stats().relationships_deleted),
        (1, 1)
    );
    assert_eq!(r.stats().properties_removed, 1);
    assert_eq!((db.node_count(), db.relationship_count()), (1, 0));
}

#[test]
fn detach_delete_removes_all_incident_relationships_including_self_loops() {
    let db = db();
    db.execute(
        "CREATE (a:Hub {id: 0}), (b:Leaf), (c:Leaf), (a)-[:R]->(b), (c)-[:R]->(a), \
         (a)-[:R]->(a), (a)-[:S]->(b), (a)-[:R]->(b)",
    )
    .unwrap();
    let r = db.execute("MATCH (h:Hub) DETACH DELETE h").unwrap();
    assert_eq!(r.stats().nodes_deleted, 1);
    assert_eq!(r.stats().relationships_deleted, 5);
    assert_eq!((db.node_count(), db.relationship_count()), (2, 0));
    assert_eq!(count(&db, "MATCH (a)-[r]-(b) RETURN count(r)"), 0);
}

#[test]
fn delete_a_path_and_everything_matching() {
    let db = db();
    db.execute("CREATE (:N {i: 1})-[:R]->(:N {i: 2})-[:R]->(:N {i: 3})")
        .unwrap();
    db.execute("MATCH p = (:N {i: 1})-[:R*2]->(:N {i: 3}) DELETE p")
        .unwrap();
    assert_eq!((db.node_count(), db.relationship_count()), (0, 0));
    db.execute("UNWIND range(1, 50) AS i CREATE (:M {i: i})")
        .unwrap();
    db.execute("MATCH (m:M) DELETE m").unwrap();
    assert_eq!(db.node_count(), 0);
}

#[test]
fn accessing_a_deleted_entity_in_the_same_statement_is_an_error() {
    let db = db();
    db.execute("CREATE (:X {v: 1})").unwrap();
    let err = db.execute("MATCH (n:X) DELETE n RETURN n.v").unwrap_err();
    assert_eq!(err.detail(), Some("DeletedEntityAccess"), "{err:?}");
    assert_eq!(db.node_count(), 1, "and the statement rolled back");
}

#[test]
fn ids_are_reused_after_deletion_and_readers_keep_their_old_ids() {
    let db = db();
    db.execute("UNWIND range(0, 4) AS i CREATE (:Q {i: i})")
        .unwrap();
    let old = db.begin_read();
    db.execute("MATCH (q:Q) WHERE q.i IN [1, 3] DETACH DELETE q")
        .unwrap();
    db.execute("CREATE (:Q {i: 100}), (:Q {i: 101})").unwrap();
    let r = db
        .execute("MATCH (q:Q) RETURN id(q) AS id, q.i AS i ORDER BY id")
        .unwrap();
    assert_eq!(
        col_i64(&r, 0),
        vec![0, 1, 2, 3, 4],
        "freed ids 1 and 3 were reused"
    );
    assert_eq!(col_i64(&r, 1), vec![0, 100, 2, 101, 4]);
    // The old snapshot still sees the original nodes under the original ids.
    let r = old
        .execute("MATCH (q:Q) RETURN id(q), q.i ORDER BY id(q)")
        .unwrap();
    assert_eq!(col_i64(&r, 1), vec![0, 1, 2, 3, 4]);
}

#[test]
fn merge_creates_once_and_sees_its_own_earlier_rows() {
    let db = db();
    let r = db
        .execute("UNWIND [1, 1, 2, 2, 2, 3] AS x MERGE (n:K {v: x}) RETURN count(n)")
        .unwrap();
    assert_eq!(col_i64(&r, 0), vec![6], "one output row per input row");
    assert_eq!(r.stats().nodes_created, 3);
    assert_eq!(count(&db, "MATCH (n:K) RETURN count(n)"), 3);
    let r = db.execute("UNWIND [2, 4] AS x MERGE (n:K {v: x})").unwrap();
    assert_eq!(r.stats().nodes_created, 1);
}

#[test]
fn merge_on_create_and_on_match() {
    let db = db();
    let q = "MERGE (c:Counter {name: 'hits'}) \
             ON CREATE SET c.n = 1 ON MATCH SET c.n = c.n + 1 RETURN c.n";
    for expect in 1..=4 {
        assert_eq!(col_i64(&db.execute(q).unwrap(), 0), vec![expect]);
    }
    assert_eq!(db.node_count(), 1);
}

#[test]
fn merge_relationships_between_bound_nodes_and_whole_patterns() {
    let db = db();
    db.execute("CREATE (:U {id: 1}), (:U {id: 2}), (:U {id: 3})")
        .unwrap();
    for _ in 0..3 {
        db.execute(
            "MATCH (a:U), (b:U) WHERE a.id < b.id MERGE (a)-[r:KNOWS]->(b) ON CREATE SET r.n = 1",
        )
        .unwrap();
    }
    assert_eq!(db.relationship_count(), 3);
    assert_eq!(count(&db, "MATCH ()-[r:KNOWS]->() RETURN sum(r.n)"), 3);
    // A pattern with unbound parts is matched or created as a whole.
    // (`a` is not bound beforehand, so no existing :U {id: 1} satisfies the whole pattern.)
    let r = db
        .execute("MERGE (a:U {id: 1})-[:LIVES_IN]->(c:City {name: 'Oslo'})")
        .unwrap();
    assert_eq!(
        (r.stats().nodes_created, r.stats().relationships_created),
        (2, 1)
    );
    let r = db
        .execute("MERGE (a:U {id: 1})-[:LIVES_IN]->(c:City {name: 'Oslo'})")
        .unwrap();
    assert!(r.stats().is_empty(), "{:?}", r.stats());
    // Undirected MERGE matches either direction and creates left to right.
    let r = db
        .execute("MATCH (a:U {id: 3}), (b:U {id: 2}) MERGE (a)-[:KNOWS]-(b)")
        .unwrap();
    assert!(r.stats().is_empty(), "2-[:KNOWS]->3 already exists");
    let r = db
        .execute("MATCH (a:City), (b:U {id: 3}) MERGE (a)-[:NEAR]-(b)")
        .unwrap();
    assert_eq!(
        r.stats().relationships_created,
        1,
        "none exists in either direction"
    );
}

#[test]
fn merge_binds_a_path_and_rejects_null_properties() {
    let db = db();
    let r = db
        .execute("MERGE p = (:A {k: 1})-[:R]->(:B) RETURN length(p)")
        .unwrap();
    assert_eq!(col_i64(&r, 0), vec![1]);
    let r = db
        .execute("MERGE p = (:A {k: 1})-[:R]->(:B) RETURN length(p)")
        .unwrap();
    assert_eq!((col_i64(&r, 0), r.stats().is_empty()), (vec![1], true));
    let err = db.execute("MERGE (n:A {k: null})").unwrap_err();
    assert_eq!(err.detail(), Some("MergeReadOwnWrites"), "{err:?}");
}

#[test]
fn a_failing_statement_changes_nothing() {
    let db = db();
    db.execute("CREATE (:Keep)").unwrap();
    let err = db
        .execute("CREATE (:Atomic) WITH 1 AS one UNWIND [1, 0] AS d CREATE (:Atomic {v: 1 / d})")
        .unwrap_err();
    assert!(
        matches!(err, Error::Runtime { .. } | Error::Classified { .. }),
        "{err:?}"
    );
    assert_eq!(count(&db, "MATCH (n:Atomic) RETURN count(n)"), 0);
    assert_eq!(db.node_count(), 1);
    // Cancellation and timeouts are failures like any other.
    let token = CancelToken::new();
    token.cancel();
    let opts = QueryOptions {
        cancel: Some(token),
        ..QueryOptions::default()
    };
    let err = db
        .execute_with_options(
            "UNWIND range(1, 100000) AS i CREATE (:Big {i: i})",
            &Params::new(),
            &opts,
        )
        .unwrap_err();
    assert!(matches!(err, Error::Cancelled), "{err:?}");
    assert_eq!(db.node_count(), 1);
}

#[test]
fn statistics_are_net_changes() {
    let db = db();
    let r = db
        .execute("CREATE (n:T {a: 1}) SET n.a = 2, n.b = 3 DELETE n")
        .unwrap();
    assert!(r.stats().is_empty(), "created and deleted: {:?}", r.stats());
    db.execute("CREATE (:T {a: 1})").unwrap();
    let r = db.execute("MATCH (n:T) SET n.a = 2, n.a = 3").unwrap();
    assert_eq!(
        (r.stats().properties_set, r.stats().properties_removed),
        (1, 1)
    );
    let r = db.execute("MATCH (n:T) SET n.a = 3").unwrap();
    assert!(r.stats().is_empty(), "same value: {:?}", r.stats());
    let r = db.execute("MATCH (n:T) REMOVE n:T").unwrap();
    assert_eq!(r.stats().labels_removed, 1, "T no longer exists anywhere");
    let r = db.execute("CREATE (:T), (:T)").unwrap();
    assert_eq!(r.stats().labels_added, 1, "T is new again, once");
}

#[test]
fn a_write_transaction_is_private_until_commit() {
    let db = db();
    let mut tx = db.begin_write().unwrap();
    tx.execute("CREATE (:Tx {v: 1})").unwrap();
    tx.execute("MATCH (n:Tx) SET n.v = n.v + 1").unwrap();
    let r = tx.execute("MATCH (n:Tx) RETURN n.v").unwrap();
    assert_eq!(col_i64(&r, 0), vec![2], "a transaction sees its own writes");
    assert_eq!(db.node_count(), 0, "others do not");
    let info = tx.commit().unwrap();
    assert_eq!(info.lsn, 1);
    assert_eq!(count(&db, "MATCH (n:Tx) RETURN n.v"), 2);
}

#[test]
fn rollback_and_drop_discard_everything() {
    let db = db();
    db.execute("CREATE (:Base)").unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("CREATE (:Gone)").unwrap();
    tx.rollback();
    {
        let mut tx = db.begin_write().unwrap();
        tx.execute("MATCH (b:Base) SET b.x = 1").unwrap();
    } // dropped
    assert_eq!(db.node_count(), 1);
    assert_eq!(count(&db, "MATCH (b:Base) RETURN count(b.x)"), 0);
    // The latch was released both times, and strings from the abandoned work do not linger.
    db.execute("CREATE (:Fresh {s: 'again'})").unwrap();
    assert_eq!(db.node_count(), 2);
}

#[test]
fn a_failed_statement_poisons_the_transaction() {
    let db = db();
    let mut tx = db.begin_write().unwrap();
    tx.execute("CREATE (:A)").unwrap();
    assert!(tx.execute("RETURN 1 / 0").is_err());
    let err = tx.execute("CREATE (:B)").unwrap_err();
    assert!(
        matches!(
            err,
            Error::Transaction {
                kind: TxErrorKind::Failed,
                ..
            }
        ),
        "{err:?}"
    );
    let err = tx.commit().unwrap_err();
    assert!(
        matches!(
            err,
            Error::Transaction {
                kind: TxErrorKind::Failed,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(db.node_count(), 0);
    // A statement that does not compile does not poison it.
    let mut tx = db.begin_write().unwrap();
    assert!(tx.execute("MATCH (a RETURN a").is_err());
    tx.execute("CREATE (:Ok)").unwrap();
    tx.commit().unwrap();
    assert_eq!(db.node_count(), 1);
}

#[test]
fn a_read_transaction_is_a_stable_snapshot_and_read_only() {
    let db = db();
    db.execute("CREATE (:S {v: 1})").unwrap();
    let snap = db.begin_read();
    db.execute("MATCH (s:S) SET s.v = 2").unwrap();
    db.execute("CREATE (:S {v: 3})").unwrap();
    let r = snap.execute("MATCH (s:S) RETURN s.v").unwrap();
    assert_eq!(col_i64(&r, 0), vec![1]);
    assert_eq!(snap.node_count(), 1);
    assert_eq!(count(&db, "MATCH (s:S) RETURN count(s)"), 2);
    let err = snap.execute("CREATE (:No)").unwrap_err();
    assert!(
        matches!(
            err,
            Error::Transaction {
                kind: TxErrorKind::ReadOnly,
                ..
            }
        ),
        "{err:?}"
    );
}

#[test]
fn readers_are_not_blocked_by_an_open_write_transaction() {
    let db = db();
    db.execute("CREATE (:R {v: 1})").unwrap();
    let mut tx = db.begin_write().unwrap(); // holds the latch
    tx.execute("MATCH (r:R) SET r.v = 99").unwrap();
    let start = Instant::now();
    for _ in 0..200 {
        assert_eq!(count(&db, "MATCH (r:R) RETURN r.v"), 1);
    }
    assert!(start.elapsed() < Duration::from_secs(5));
    tx.commit().unwrap();
    assert_eq!(count(&db, "MATCH (r:R) RETURN r.v"), 99);
}

#[test]
fn writers_queue_fifo_and_backpressure_is_retryable() {
    let db = Database::with_config(Config {
        max_queued_writers: 1,
        write_acquire_timeout: Some(Duration::from_millis(300)),
        ..Config::default()
    })
    .unwrap();
    let held = db.begin_write().unwrap();
    let db2 = db.clone();
    let waiter = std::thread::spawn(move || db2.begin_write().map(|_| ()));
    while db.stats().queued_writers < 1 {
        std::thread::sleep(Duration::from_millis(1));
    }
    let err = db.begin_write().unwrap_err();
    assert!(
        matches!(
            err,
            Error::Transaction {
                kind: TxErrorKind::WriteQueueFull,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(err.is_transient());
    let err = waiter.join().unwrap().unwrap_err();
    assert!(
        matches!(
            err,
            Error::Transaction {
                kind: TxErrorKind::WriteLockTimeout,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(err.is_transient());
    drop(held);
    db.execute("CREATE (:AfterwardsFine)").unwrap();
}

#[test]
fn an_idle_transaction_is_evicted_when_another_writer_waits() {
    let db = Database::with_config(Config {
        tx_idle_timeout: Some(Duration::from_millis(80)),
        ..Config::default()
    })
    .unwrap();
    let mut slow = db.begin_write().unwrap();
    slow.execute("CREATE (:Slow)").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    // Another writer arrives, takes over, and commits.
    db.execute("CREATE (:Fast)").unwrap();
    assert_eq!(db.stats().evictions, 1);
    let err = slow.execute("CREATE (:Slow2)").unwrap_err();
    assert!(
        matches!(
            err,
            Error::Transaction {
                kind: TxErrorKind::IdleTimeout,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(err.is_transient());
    assert!(slow.commit().is_err());
    assert_eq!(
        count(&db, "MATCH (n) RETURN count(n)"),
        1,
        "only :Fast exists"
    );
    // The new holder's index and the committed state are intact.
    db.execute("CREATE (:Fast {s: 'text'})").unwrap();
    assert_eq!(db.node_count(), 2);
}

#[test]
fn a_transaction_over_its_maximum_duration_fails() {
    let db = Database::with_config(Config {
        tx_max_duration: Some(Duration::from_millis(50)),
        ..Config::default()
    })
    .unwrap();
    let mut tx = db.begin_write().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let err = tx.execute("CREATE (:Late)").unwrap_err();
    assert!(
        matches!(
            err,
            Error::Transaction {
                kind: TxErrorKind::MaxDurationExceeded,
                ..
            }
        ),
        "{err:?}"
    );
    drop(tx);
    db.execute("CREATE (:OnTime)").unwrap();
    assert_eq!(db.node_count(), 1);
}

/// Writers move value between accounts (each transfer is one atomic transaction); readers
/// continuously check that every snapshot they see conserves the total.
#[test]
fn concurrent_readers_see_only_consistent_snapshots() {
    let db = db();
    const ACCOUNTS: i64 = 20;
    const EACH: i64 = 1000;
    db.execute_with_params(
        "UNWIND range(0, $n - 1) AS i CREATE (:Acct {id: i, bal: $each})",
        &Params::from([
            ("n".to_string(), Value::Int(ACCOUNTS)),
            ("each".to_string(), Value::Int(EACH)),
        ]),
    )
    .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let mut readers = Vec::new();
    for t in 0..4 {
        let (db, stop, reads) = (db.clone(), stop.clone(), reads.clone());
        readers.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                // Both auto-commit reads and pinned read transactions.
                let total = if t % 2 == 0 {
                    count(&db, "MATCH (a:Acct) RETURN sum(a.bal)")
                } else {
                    let snap = db.begin_read();
                    let first = snap
                        .execute("MATCH (a:Acct) RETURN sum(a.bal)")
                        .unwrap()
                        .rows()[0][0]
                        .as_i64()
                        .unwrap();
                    let again = snap
                        .execute("MATCH (a:Acct) RETURN sum(a.bal), count(a)")
                        .unwrap();
                    assert_eq!(
                        first,
                        again.rows()[0][0].as_i64().unwrap(),
                        "repeatable read"
                    );
                    first
                };
                assert_eq!(
                    total,
                    ACCOUNTS * EACH,
                    "a reader saw a half-applied transfer"
                );
                reads.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    let barrier = Arc::new(Barrier::new(3));
    let writers: Vec<_> = (0..3)
        .map(|w| {
            let (db, barrier) = (db.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                for i in 0..60 {
                    let (from, to) = ((w * 7 + i) % ACCOUNTS, (w * 3 + i * 5 + 1) % ACCOUNTS);
                    let mut tx = db.begin_write().unwrap();
                    let p = Params::from([
                        ("a".to_string(), Value::Int(from)),
                        ("b".to_string(), Value::Int(to)),
                    ]);
                    tx.execute_with_params(
                        "MATCH (a:Acct {id: $a}), (b:Acct {id: $b}) SET a.bal = a.bal - 10",
                        &p,
                    )
                    .unwrap();
                    // Between the two halves the transaction is invisible to readers.
                    tx.execute_with_params(
                        "MATCH (a:Acct {id: $a}), (b:Acct {id: $b}) WHERE a.id <> b.id SET b.bal = b.bal + 10 \
                         RETURN 1",
                        &p,
                    )
                    .unwrap();
                    if from == to {
                        // Not a real transfer: undo the debit.
                        tx.execute_with_params("MATCH (a:Acct {id: $a}) SET a.bal = a.bal + 10", &p).unwrap();
                    }
                    tx.commit().unwrap();
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
    assert!(reads.load(Ordering::Relaxed) > 0);
    assert_eq!(
        count(&db, "MATCH (a:Acct) RETURN sum(a.bal)"),
        ACCOUNTS * EACH
    );
    assert_eq!(db.stats().commits, 1 + 180);
}

/// Many auto-commit writers creating nodes and relationships at once: every statement is applied
/// exactly once, in some serial order, and the topology matches the nodes.
#[test]
fn concurrent_autocommit_writers_lose_nothing() {
    let db = Database::with_config(Config {
        delta_merge_threshold: 50, // force merges during the run
        node_capacity_block: 64,
        ..Config::default()
    })
    .unwrap();
    let threads = 6;
    let per = 40;
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let db = db.clone();
            std::thread::spawn(move || {
                for i in 0..per {
                    db.execute(&format!(
                        "CREATE (a:W {{t: {t}, i: {i}}})-[:NEXT]->(b:W {{t: {t}, i: {}}})",
                        i + 1000
                    ))
                    .unwrap();
                    // Interleave reads of the growing graph.
                    let n = count(&db, "MATCH (:W)-[:NEXT]->(:W) RETURN count(*)");
                    assert!(n >= 1);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(db.node_count(), (threads * per * 2) as u64);
    assert_eq!(db.relationship_count(), (threads * per) as u64);
    assert_eq!(
        count(
            &db,
            "MATCH (a:W)-[:NEXT]->(b:W) WHERE a.t = b.t AND b.i = a.i + 1000 RETURN count(*)"
        ),
        (threads * per) as i64
    );
    let r = db
        .execute("MATCH (w:W) RETURN w.t AS t, count(*) AS c ORDER BY t")
        .unwrap();
    assert_eq!(col_i64(&r, 1), vec![(per * 2) as i64; threads]);
}

#[test]
fn large_transactions_and_merges_across_capacity_blocks() {
    let db = Database::with_config(Config {
        node_capacity_block: 128,
        delta_merge_threshold: 100,
        ..Config::default()
    })
    .unwrap();
    db.execute("UNWIND range(0, 999) AS i CREATE (:N {i: i})")
        .unwrap();
    db.execute("MATCH (a:N), (b:N) WHERE b.i = (a.i + 1) % 1000 CREATE (a)-[:NEXT]->(b)")
        .unwrap();
    assert_eq!(db.relationship_count(), 1000);
    let r = db
        .execute("MATCH (a:N {i: 0})-[:NEXT*10]->(b) RETURN b.i")
        .unwrap();
    assert_eq!(col_i64(&r, 0), vec![10]);
    // Delete every tenth node, with DETACH, then walk again.
    db.execute("MATCH (n:N) WHERE n.i % 10 = 0 DETACH DELETE n")
        .unwrap();
    assert_eq!(db.node_count(), 900);
    assert_eq!(db.relationship_count(), 800);
    let r = db
        .execute("MATCH (a:N {i: 1})-[:NEXT*3]->(b) RETURN b.i")
        .unwrap();
    assert_eq!(col_i64(&r, 0), vec![4]);
    assert_eq!(
        count(&db, "MATCH (a:N {i: 9})-[:NEXT]->(b) RETURN count(b)"),
        0
    );
    assert!(db.stats().delta_entries <= 100 + 400, "{:?}", db.stats());
    let names = db
        .execute("MATCH (n:N) WHERE n.i < 4 RETURN n.i ORDER BY n.i")
        .unwrap();
    assert_eq!(col_i64(&names, 0), vec![1, 2, 3]);
    let _ = col_str;
}

/// The concurrency exit criterion: race one writer against many readers and check that each
/// read is *exactly* the state of the snapshot it pinned.
///
/// Commit `k` (the `k`-th write transaction after setup) sets `v = k` on every node, adds node
/// `1000 + k` with `v = k`, and links node 0 to it. So a snapshot at commit `k` must show exactly
/// `50 + k` nodes, all with `v == k`, and `k` relationships out of node 0, however many commits
/// happen while the reader works. Tiny capacity blocks and merge thresholds make main matrices be
/// replaced and resized under the readers' feet.
#[test]
fn every_read_is_exactly_the_snapshot_it_pinned() {
    let db = Database::with_config(Config {
        node_capacity_block: 16,
        delta_merge_threshold: 7,
        ..Config::default()
    })
    .unwrap();
    db.execute("UNWIND range(0, 49) AS i CREATE (:V {i: i, v: 0})")
        .unwrap();
    assert_eq!(db.stats().lsn, 1);
    const COMMITS: i64 = 120;
    let done = Arc::new(AtomicBool::new(false));
    let checked = Arc::new(AtomicUsize::new(0));
    let readers: Vec<_> = (0..6)
        .map(|_| {
            let (db, done, checked) = (db.clone(), done.clone(), checked.clone());
            std::thread::spawn(move || {
                let mut seen_lsns = std::collections::BTreeSet::new();
                while !done.load(Ordering::Relaxed) {
                    let snap = db.begin_read();
                    let k = snap.lsn() as i64 - 1;
                    seen_lsns.insert(k);
                    for _pass in 0..2 {
                        // The same snapshot answers identically no matter how long we take.
                        let r = snap
                            .execute("MATCH (n:V) RETURN count(n), min(n.v), max(n.v)")
                            .unwrap();
                        let row = &r.rows()[0];
                        assert_eq!(row[0].as_i64(), Some(50 + k), "node count at commit {k}");
                        assert_eq!(row[1].as_i64(), Some(k), "min v at commit {k}");
                        assert_eq!(row[2].as_i64(), Some(k), "max v at commit {k}");
                        let r = snap.execute("MATCH ()-[r:L]->() RETURN count(r)").unwrap();
                        assert_eq!(
                            r.rows()[0][0].as_i64(),
                            Some(k),
                            "relationships at commit {k}"
                        );
                        let r = snap
                            .execute(
                                "MATCH (:V {i: 0})-[:L]->(b) RETURN count(b), min(b.v), max(b.v)",
                            )
                            .unwrap();
                        let row = &r.rows()[0];
                        assert_eq!(row[0].as_i64(), Some(k));
                        if k > 0 {
                            assert_eq!((row[1].as_i64(), row[2].as_i64()), (Some(k), Some(k)));
                        }
                        assert_eq!(snap.node_count(), (50 + k) as u64);
                        assert_eq!(snap.relationship_count(), k as u64);
                    }
                    checked.fetch_add(1, Ordering::Relaxed);
                }
                seen_lsns.len()
            })
        })
        .collect();
    for k in 1..=COMMITS {
        let mut tx = db.begin_write().unwrap();
        let p = Params::from([("k".to_string(), Value::Int(k))]);
        tx.execute_with_params("MATCH (n:V) SET n.v = $k", &p)
            .unwrap();
        tx.execute_with_params("CREATE (:V {i: 1000 + $k, v: $k})", &p)
            .unwrap();
        tx.execute_with_params(
            "MATCH (a:V {i: 0}), (b:V {i: 1000 + $k}) CREATE (a)-[:L]->(b)",
            &p,
        )
        .unwrap();
        assert_eq!(tx.commit().unwrap().lsn, 1 + k as u64);
        if k % 10 == 0 {
            std::thread::sleep(Duration::from_millis(2)); // let readers pin intermediate versions
        }
    }
    done.store(true, Ordering::Relaxed);
    let distinct: usize = readers.into_iter().map(|h| h.join().unwrap()).sum();
    assert!(checked.load(Ordering::Relaxed) > 0);
    assert!(
        distinct > 6,
        "readers should have pinned many different versions ({distinct})"
    );
    assert_eq!(db.stats().lsn, 1 + COMMITS as u64);
}

#[test]
fn committing_after_the_maximum_duration_fails_and_publishes_nothing() {
    let db = Database::with_config(Config {
        tx_max_duration: Some(Duration::from_millis(60)),
        ..Config::default()
    })
    .unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("CREATE (:TooSlow)").unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let err = tx.commit().unwrap_err();
    assert!(
        matches!(
            err,
            Error::Transaction {
                kind: TxErrorKind::MaxDurationExceeded,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(db.node_count(), 0);
    db.execute("CREATE (:Fine)").unwrap();
}

/// Adds `edges` one commit at a time and reports (largest delta seen after a commit, merges seen:
/// commits after which the delta shrank).
fn add_edges_one_by_one(db: &Database, edges: &[(u64, u64)]) -> (usize, usize) {
    let (mut max, mut merges, mut prev) = (0, 0, db.stats().delta_entries);
    for e in edges {
        db.create_relationships("E", &[*e]).unwrap();
        let d = db.stats().delta_entries;
        max = max.max(d);
        merges += usize::from(d < prev);
        prev = d;
    }
    (max, merges)
}

fn policy_db(baseline: usize, ratio: f64, max: usize) -> Database {
    let db = Database::with_config(Config {
        delta_merge_threshold: baseline,
        delta_merge_ratio: ratio,
        delta_merge_max: max,
        node_capacity_block: 1024,
        ..Config::default()
    })
    .unwrap();
    db.create_nodes(Some("N"), 600).unwrap();
    db
}

#[test]
fn a_small_main_keeps_its_delta_until_the_baseline() {
    let db = policy_db(20, 0.5, 1000);
    db.create_relationships("E", &(0..5).map(|i| (i, i + 1)).collect::<Vec<_>>())
        .unwrap();
    // 5 entries is below the baseline of 20, so nothing merges even though 5 > 0.5 * 0.
    assert_eq!(db.stats().delta_entries, 5);
    let edges: Vec<(u64, u64)> = (10..25).map(|i| (i, i + 100)).collect();
    let (max, merges) = add_edges_one_by_one(&db, &edges);
    assert_eq!((max, merges), (20, 0), "exactly the baseline, no merge yet");
    db.create_relationships("E", &[(300, 301)]).unwrap();
    assert_eq!(
        db.stats().delta_entries,
        0,
        "the 21st entry exceeds the baseline and merges"
    );
}

#[test]
fn a_bigger_main_tolerates_a_proportionally_bigger_delta() {
    let db = policy_db(20, 0.5, 1000);
    let main: Vec<(u64, u64)> = (0..400).map(|i| (i, i + 1)).collect();
    db.create_relationships("E", &main).unwrap();
    assert_eq!(
        db.stats().delta_entries,
        0,
        "a bulk load far above the threshold merges"
    );
    // main has 400 entries, so the threshold is max(20, min(0.5 * 400, 1000)) = 200
    let edges: Vec<(u64, u64)> = (0..250).map(|i| (i, 599 - i)).collect();
    let (max, merges) = add_edges_one_by_one(&db, &edges);
    assert_eq!(
        max, 200,
        "the delta grew to the relative threshold, not the 20 baseline"
    );
    assert_eq!(merges, 1, "and was merged once, at the 201st entry");
    assert_eq!(db.relationship_count(), 650);
}

#[test]
fn the_ceiling_caps_the_relative_threshold() {
    let db = policy_db(10, 1.0, 50);
    let main: Vec<(u64, u64)> = (0..500).map(|i| (i, i + 1)).collect();
    db.create_relationships("E", &main).unwrap();
    // ratio * 500 = 500, but the ceiling is 50
    let edges: Vec<(u64, u64)> = (0..100).map(|i| (i, 599 - i)).collect();
    let (max, merges) = add_edges_one_by_one(&db, &edges);
    assert_eq!((max, merges), (50, 1));
}

#[test]
fn a_zero_ratio_is_the_old_absolute_threshold() {
    let db = policy_db(30, 0.0, 1000);
    let main: Vec<(u64, u64)> = (0..500).map(|i| (i, i + 1)).collect();
    db.create_relationships("E", &main).unwrap();
    let edges: Vec<(u64, u64)> = (0..100).map(|i| (i, 599 - i)).collect();
    let (max, merges) = add_edges_one_by_one(&db, &edges);
    assert_eq!(
        (max, merges),
        (30, 3),
        "merges every 31 entries however big main is"
    );
}

#[test]
fn queries_see_the_same_graph_whichever_merge_policy_is_in_force() {
    let run = |cfg: Config| {
        let db = Database::with_config(cfg).unwrap();
        db.execute("UNWIND range(0, 199) AS i CREATE (:P {i: i})")
            .unwrap();
        for k in 0..60 {
            db.execute_with_params(
                "MATCH (a:P), (b:P) WHERE a.i = $a AND b.i = $b CREATE (a)-[:R {k: $k}]->(b)",
                &Params::from([
                    ("a".to_string(), Value::Int((k * 7) % 200)),
                    ("b".to_string(), Value::Int((k * 13 + 5) % 200)),
                    ("k".to_string(), Value::Int(k)),
                ]),
            )
            .unwrap();
            if k % 9 == 0 {
                db.execute_with_params(
                    "MATCH ()-[r:R]->() WHERE r.k = $k DELETE r",
                    &Params::from([("k".to_string(), Value::Int(k / 2))]),
                )
                .unwrap();
            }
        }
        db.execute("MATCH (a:P)-[r:R]->(b:P) RETURN a.i, b.i, r.k ORDER BY r.k")
            .unwrap()
            .to_string()
    };
    let absolute = run(Config {
        delta_merge_threshold: 4,
        delta_merge_ratio: 0.0,
        ..Config::default()
    });
    let relative = run(Config {
        delta_merge_threshold: 4,
        delta_merge_ratio: 0.5,
        delta_merge_max: 40,
        ..Config::default()
    });
    let never = run(Config {
        delta_merge_threshold: 1_000_000,
        ..Config::default()
    });
    assert_eq!(absolute, relative);
    assert_eq!(absolute, never);
}
