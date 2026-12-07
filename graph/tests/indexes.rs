//! Indexes, constraints, EXPLAIN / PROFILE and the plan cache.

use cactusdb_graph::{Config, Database, Error, OptConfig, Params, Value};

fn int(i: i64) -> Value {
    Value::Int(i)
}

fn s(x: &str) -> Value {
    Value::String(x.into())
}

fn col(db: &Database, q: &str) -> Vec<Value> {
    db.execute(q)
        .unwrap_or_else(|e| panic!("{q}: {e}"))
        .rows()
        .iter()
        .map(|r| r[0].clone())
        .collect()
}

fn sorted_ints(db: &Database, q: &str) -> Vec<i64> {
    let mut v: Vec<i64> = col(db, q)
        .into_iter()
        .map(|v| match v {
            Value::Int(i) => i,
            other => panic!("not an int: {other:?}"),
        })
        .collect();
    v.sort_unstable();
    v
}

fn plan_text(db: &Database, q: &str) -> String {
    db.explain(q).unwrap()
}

/// 1000 people: id 0..1000, name "p<id>", age = id % 50, city one of 10.
fn people(db: &Database) {
    db.execute(
        "UNWIND range(0, 999) AS i CREATE (:Person {id: i, name: 'p' + toString(i), age: i % 50, \
         city: 'c' + toString(i % 10)})",
    )
    .unwrap();
}

#[test]
fn an_equality_lookup_uses_the_index_and_returns_what_a_scan_returns() {
    let db = Database::open_in_memory().unwrap();
    people(&db);
    let scan = sorted_ints(&db, "MATCH (n:Person) WHERE n.age = 7 RETURN n.id");
    assert_eq!(scan.len(), 20);
    let before = plan_text(&db, "MATCH (n:Person) WHERE n.age = 7 RETURN n.id");
    assert!(before.contains("LabelScan"), "{before}");

    db.execute("CREATE INDEX FOR (n:Person) ON (n.age)")
        .unwrap();
    let after = plan_text(&db, "MATCH (n:Person) WHERE n.age = 7 RETURN n.id");
    assert!(after.contains("NodeIndexSeek"), "{after}");
    assert!(!after.contains("LabelScan"), "{after}");
    assert_eq!(
        sorted_ints(&db, "MATCH (n:Person) WHERE n.age = 7 RETURN n.id"),
        scan
    );
    // A property map in the pattern is the same predicate.
    assert_eq!(
        sorted_ints(&db, "MATCH (n:Person {age: 7}) RETURN n.id"),
        scan
    );
    // Numbers compare by value: 7.0 finds the integer 7.
    assert_eq!(
        sorted_ints(&db, "MATCH (n:Person) WHERE n.age = 7.0 RETURN n.id"),
        scan
    );
}

#[test]
fn ranges_prefixes_and_membership() {
    let db = Database::open_in_memory().unwrap();
    people(&db);
    let queries = [
        "MATCH (n:Person) WHERE n.id > 990 RETURN n.id",
        "MATCH (n:Person) WHERE n.id >= 990 AND n.id < 995 RETURN n.id",
        "MATCH (n:Person) WHERE 995 <= n.id RETURN n.id",
        "MATCH (n:Person) WHERE n.id IN [3, 5, 5, 700, 5000] RETURN n.id",
        "MATCH (n:Person) WHERE n.id IN $ids RETURN n.id",
        "MATCH (n:Person) WHERE n.name STARTS WITH 'p99' RETURN n.id",
        "MATCH (n:Person) WHERE n.id IS NOT NULL AND n.id < 3 RETURN n.id",
        "MATCH (n:Person) WHERE n.id < 'x' RETURN n.id",
        "MATCH (n:Person) WHERE n.id = null RETURN n.id",
    ];
    let mut params = Params::new();
    params.insert("ids".into(), Value::List(vec![int(1), int(2), int(1)]));
    let expected: Vec<Vec<Vec<Value>>> = queries
        .iter()
        .map(|q| {
            let mut r = db.execute_with_params(q, &params).unwrap().into_rows();
            r.sort_by_key(|row| format!("{row:?}"));
            r
        })
        .collect();
    db.execute("CREATE INDEX FOR (n:Person) ON (n.id)").unwrap();
    db.execute("CREATE INDEX FOR (n:Person) ON (n.name)")
        .unwrap();
    for (q, want) in queries.iter().zip(&expected) {
        let mut got = db.execute_with_params(q, &params).unwrap().into_rows();
        got.sort_by_key(|row| format!("{row:?}"));
        assert_eq!(&got, want, "{q}");
    }
    for q in &queries[..7] {
        let p = db.explain(q).unwrap();
        assert!(p.contains("NodeIndexSeek"), "{q}\n{p}");
    }
}

#[test]
fn composite_and_hash_indexes() {
    let db = Database::open_in_memory().unwrap();
    people(&db);
    let q_full = "MATCH (n:Person) WHERE n.city = 'c3' AND n.age = 13 RETURN n.id";
    let q_prefix = "MATCH (n:Person) WHERE n.city = 'c3' AND n.age > 40 RETURN n.id";
    let q_half = "MATCH (n:Person) WHERE n.city = 'c3' RETURN n.id";
    let want: Vec<Vec<i64>> = [q_full, q_prefix, q_half]
        .iter()
        .map(|q| sorted_ints(&db, q))
        .collect();
    db.execute("CREATE INDEX comp FOR (n:Person) ON (n.city, n.age)")
        .unwrap();
    assert!(plan_text(&db, q_full).contains("comp"));
    assert!(plan_text(&db, q_prefix).contains("comp"));
    // A predicate on the first column alone cannot use the composite index safely: nodes
    // without an age would be missing from it.
    assert!(!plan_text(&db, q_half).contains("NodeIndexSeek"));
    for (q, w) in [q_full, q_prefix, q_half].iter().zip(&want) {
        assert_eq!(&sorted_ints(&db, q), w, "{q}");
    }

    db.execute("CREATE HASH INDEX h FOR (n:Person) ON (n.id)")
        .unwrap();
    let q = "MATCH (n:Person) WHERE n.id = 321 RETURN n.name";
    assert!(plan_text(&db, q).contains("USING h"));
    assert_eq!(col(&db, q), vec![s("p321")]);
    // A hash index does not serve ranges; the scan still answers.
    let q = "MATCH (n:Person) WHERE n.id > 997 RETURN n.id";
    assert!(!plan_text(&db, q).contains("NodeIndexSeek"));
    assert_eq!(sorted_ints(&db, q), vec![998, 999]);
}

#[test]
fn nodes_without_the_property_are_not_in_the_index() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE (:T {a: 1}), (:T {a: 2}), (:T), (:T {b: 5})")
        .unwrap();
    db.execute("CREATE INDEX FOR (n:T) ON (n.a)").unwrap();
    db.execute("UNWIND range(1, 200) AS i CREATE (:T {a: 1000 + i})")
        .unwrap();
    assert_eq!(
        sorted_ints(&db, "MATCH (n:T) WHERE n.a IS NOT NULL RETURN n.a LIMIT 1").len(),
        1
    );
    assert_eq!(
        col(&db, "MATCH (n:T) WHERE n.a IS NOT NULL RETURN count(n)"),
        vec![int(202)]
    );
    assert_eq!(
        col(&db, "MATCH (n:T) WHERE n.a IS NULL RETURN count(n)"),
        vec![int(2)]
    );
}

#[test]
fn indexes_follow_every_kind_of_change() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE INDEX FOR (n:U) ON (n.k)").unwrap();
    db.execute("UNWIND range(1, 300) AS i CREATE (:U {k: i % 30, i: i})")
        .unwrap();
    let count = |k: i64| match &col(&db, &format!("MATCH (n:U) WHERE n.k = {k} RETURN count(n)"))[0]
    {
        Value::Int(i) => *i,
        v => panic!("{v:?}"),
    };
    assert_eq!(count(5), 10);
    // update
    db.execute("MATCH (n:U {i: 5}) SET n.k = 99").unwrap();
    assert_eq!((count(5), count(99)), (9, 1));
    // remove the property
    db.execute("MATCH (n:U {i: 35}) REMOVE n.k").unwrap();
    assert_eq!(count(5), 8);
    // remove and add the label
    db.execute("MATCH (n:U {i: 65}) REMOVE n:U").unwrap();
    assert_eq!(count(5), 7);
    db.execute("MATCH (n {i: 65}) SET n:U").unwrap();
    assert_eq!(count(5), 8);
    // delete
    db.execute("MATCH (n:U {i: 95}) DELETE n").unwrap();
    assert_eq!(count(5), 7);
    // a new node
    db.execute("CREATE (:U {k: 5, i: 1000})").unwrap();
    assert_eq!(count(5), 8);
    // the index agrees with a scan on every key
    for k in 0..30 {
        let via_index = count(k);
        let via_scan = match &col(
            &db,
            &format!("MATCH (n:U) WITH n WHERE n.k + 0 = {k} RETURN count(n)"),
        )[0]
        {
            Value::Int(i) => *i,
            v => panic!("{v:?}"),
        };
        assert_eq!(via_index, via_scan, "key {k}");
    }
}

#[test]
fn a_transaction_sees_its_own_index_changes_and_readers_do_not() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE INDEX FOR (n:V) ON (n.k)").unwrap();
    db.execute("UNWIND range(1, 100) AS i CREATE (:V {k: i})")
        .unwrap();
    let reader = db.begin_read();
    let mut tx = db.begin_write().unwrap();
    tx.execute("CREATE (:V {k: 500})").unwrap();
    tx.execute("MATCH (n:V {k: 1}) SET n.k = 600").unwrap();
    let r = tx
        .execute("MATCH (n:V) WHERE n.k IN [1, 500, 600] RETURN n.k ORDER BY n.k")
        .unwrap();
    assert_eq!(r.rows(), &[vec![int(500)], vec![int(600)]]);
    // Not visible outside before commit.
    let outside = db
        .execute("MATCH (n:V) WHERE n.k IN [1, 500, 600] RETURN n.k")
        .unwrap();
    assert_eq!(outside.rows(), &[vec![int(1)]]);
    tx.rollback();
    let after = db
        .execute("MATCH (n:V) WHERE n.k IN [1, 500, 600] RETURN n.k")
        .unwrap();
    assert_eq!(after.rows(), &[vec![int(1)]]);

    let mut tx = db.begin_write().unwrap();
    tx.execute("CREATE (:V {k: 500})").unwrap();
    tx.commit().unwrap();
    let old = reader
        .execute("MATCH (n:V) WHERE n.k = 500 RETURN count(n)")
        .unwrap();
    assert_eq!(
        old.rows(),
        &[vec![int(0)]],
        "a pinned reader keeps its version of the index"
    );
    assert_eq!(
        col(&db, "MATCH (n:V) WHERE n.k = 500 RETURN count(n)"),
        vec![int(1)]
    );
}

#[test]
fn uniqueness_and_existence_constraints() {
    let db = Database::open_in_memory().unwrap();
    db.execute("CREATE CONSTRAINT u FOR (n:User) REQUIRE n.id IS UNIQUE")
        .unwrap();
    db.execute("CREATE CONSTRAINT e FOR (n:User) REQUIRE n.id IS NOT NULL")
        .unwrap();
    db.execute("CREATE (:User {id: 1}), (:User {id: 2})")
        .unwrap();

    let err = db.execute("CREATE (:User {id: 1})").unwrap_err();
    assert_eq!(err.class(), Some("ConstraintValidationFailed"), "{err}");
    let err = db.execute("CREATE (:User {name: 'x'})").unwrap_err();
    assert_eq!(err.class(), Some("ConstraintValidationFailed"), "{err}");
    let err = db
        .execute("MATCH (n:User {id: 2}) SET n.id = 1")
        .unwrap_err();
    assert_eq!(err.class(), Some("ConstraintValidationFailed"), "{err}");
    let err = db
        .execute("MATCH (n:User {id: 2}) REMOVE n.id")
        .unwrap_err();
    assert_eq!(err.class(), Some("ConstraintValidationFailed"), "{err}");
    let err = db
        .execute("CREATE (:Other {name: 'n'}) WITH 1 AS x MATCH (n:Other) SET n:User")
        .unwrap_err();
    assert_eq!(err.class(), Some("ConstraintValidationFailed"), "{err}");
    // None of the failed statements left anything behind.
    assert_eq!(col(&db, "MATCH (n) RETURN count(n)"), vec![int(2)]);

    // Checked at the end of the statement: swapping two ids is fine.
    db.execute("MATCH (a:User {id: 1}), (b:User {id: 2}) SET a.id = 2, b.id = 1")
        .unwrap();
    // Two nodes created in one statement that collide with each other.
    assert!(
        db.execute("CREATE (:User {id: 10}), (:User {id: 10})")
            .is_err()
    );
    // MERGE respects the constraint and finds the existing node.
    db.execute("MERGE (n:User {id: 1}) ON MATCH SET n.seen = true")
        .unwrap();
    assert_eq!(
        col(&db, "MATCH (n:User {id: 1}) RETURN n.seen"),
        vec![Value::Bool(true)]
    );
    // A uniqueness constraint is backed by an index the planner uses.
    assert!(plan_text(&db, "MATCH (n:User {id: 1}) RETURN n").contains("USING u"));

    // Creating a constraint over data that violates it fails and changes nothing.
    db.execute("CREATE (:P {x: 1}), (:P {x: 1}), (:Q)").unwrap();
    let err = db
        .execute("CREATE CONSTRAINT FOR (n:P) REQUIRE n.x IS UNIQUE")
        .unwrap_err();
    assert_eq!(err.class(), Some("ConstraintCreationFailed"), "{err}");
    let err = db
        .execute("CREATE CONSTRAINT FOR (n:Q) REQUIRE n.y IS NOT NULL")
        .unwrap_err();
    assert_eq!(err.class(), Some("ConstraintCreationFailed"), "{err}");
    let shown = db.execute("SHOW CONSTRAINTS").unwrap();
    assert_eq!(shown.len(), 2);

    // Dropping the constraint drops its index and lifts the rule.
    db.execute("DROP CONSTRAINT u").unwrap();
    db.execute("CREATE (:User {id: 1})").unwrap();
    assert!(db.execute("DROP CONSTRAINT u").is_err());
    db.execute("DROP CONSTRAINT u IF EXISTS").unwrap();
}

#[test]
fn schema_commands_and_their_errors() {
    let db = Database::open_in_memory().unwrap();
    let r = db
        .execute("CREATE INDEX byname FOR (n:Person) ON (n.name)")
        .unwrap();
    assert!(r.is_schema_change());
    assert_eq!(r.stats().indexes_added, 1);
    let err = db
        .execute("CREATE INDEX byname FOR (n:Person) ON (n.age)")
        .unwrap_err();
    assert_eq!(err.class(), Some("IndexAlreadyExists"));
    let err = db
        .execute("CREATE INDEX other FOR (n:Person) ON (n.name)")
        .unwrap_err();
    assert_eq!(err.class(), Some("EquivalentSchemaRuleAlreadyExists"));
    db.execute("CREATE INDEX byname IF NOT EXISTS FOR (n:Person) ON (n.name)")
        .unwrap();
    db.execute("CREATE INDEX other IF NOT EXISTS FOR (n:Person) ON (n.name)")
        .unwrap();
    let shown = db.execute("SHOW INDEXES").unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown.rows()[0][0], s("byname"));
    assert_eq!(shown.rows()[0][1], s("RANGE"));
    assert!(matches!(
        db.execute("CREATE INDEX FOR ()-[r:T]-() ON (r.w)")
            .unwrap_err(),
        Error::Unsupported(_)
    ));
    // DROP
    assert_eq!(
        db.execute("DROP INDEX byname")
            .unwrap()
            .stats()
            .indexes_removed,
        1
    );
    assert_eq!(
        db.execute("DROP INDEX byname").unwrap_err().class(),
        Some("IndexNotFound")
    );
    db.execute("DROP INDEX byname IF EXISTS").unwrap();
    // Read transactions cannot change the schema but can look at it.
    let reader = db.begin_read();
    assert!(reader.execute("CREATE INDEX FOR (n:X) ON (n.y)").is_err());
    assert_eq!(reader.execute("SHOW INDEXES").unwrap().len(), 0);
    // Schema commands in a write transaction roll back with it.
    let mut tx = db.begin_write().unwrap();
    tx.execute("CREATE INDEX FOR (n:X) ON (n.y)").unwrap();
    assert_eq!(tx.execute("SHOW INDEXES").unwrap().len(), 1);
    tx.rollback();
    assert_eq!(db.execute("SHOW INDEXES").unwrap().len(), 0);
}

#[test]
fn an_unprivileged_caller_cannot_change_the_schema() {
    let db = Database::open_in_memory().unwrap();
    let opts = cactusdb_graph::QueryOptions {
        deny_schema: true,
        ..Default::default()
    };
    let p = Params::new();
    assert!(
        db.execute_with_options("CREATE INDEX FOR (n:X) ON (n.y)", &p, &opts)
            .is_err()
    );
    assert!(db.execute_with_options("SHOW INDEXES", &p, &opts).is_ok());
    assert!(db.execute_with_options("CREATE (:X)", &p, &opts).is_ok());
}

#[test]
fn indexes_and_constraints_survive_restart_replay_and_checkpoint() {
    let dir = tempfile_dir("m6-durable");
    {
        let db = Database::open(&dir).unwrap();
        db.execute("CREATE INDEX byk FOR (n:D) ON (n.k)").unwrap();
        db.execute("CREATE HASH INDEX byh FOR (n:D) ON (n.h)")
            .unwrap();
        db.execute("CREATE CONSTRAINT FOR (n:D) REQUIRE n.id IS UNIQUE")
            .unwrap();
        db.execute("UNWIND range(1, 200) AS i CREATE (:D {id: i, k: i % 20, h: i % 7})")
            .unwrap();
        db.execute("MATCH (n:D {id: 3}) SET n.k = 777").unwrap();
    }
    // Replay from the log alone.
    {
        let db = Database::open(&dir).unwrap();
        assert_eq!(db.execute("SHOW INDEXES").unwrap().len(), 3);
        assert_eq!(
            col(&db, "MATCH (n:D) WHERE n.k = 777 RETURN n.id"),
            vec![int(3)]
        );
        assert!(plan_text(&db, "MATCH (n:D) WHERE n.h = 2 RETURN n").contains("USING byh"));
        assert!(db.execute("CREATE (:D {id: 3})").is_err());
        db.checkpoint().unwrap();
        db.execute("CREATE (:D {id: 500, k: 1, h: 1})").unwrap();
    }
    // Snapshot plus the log written after it.
    {
        let db = Database::open(&dir).unwrap();
        assert_eq!(db.execute("SHOW INDEXES").unwrap().len(), 3);
        assert_eq!(
            col(&db, "MATCH (n:D) WHERE n.id = 500 RETURN n.k"),
            vec![int(1)]
        );
        assert_eq!(
            col(&db, "MATCH (n:D) WHERE n.k = 777 RETURN count(n)"),
            vec![int(1)]
        );
        assert!(db.execute("CREATE (:D {id: 500})").is_err());
        db.execute("DROP INDEX byk").unwrap();
    }
    {
        let db = Database::open(&dir).unwrap();
        assert_eq!(db.execute("SHOW INDEXES").unwrap().len(), 2);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn tempfile_dir(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("cactusdb-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn explain_returns_a_plan_and_no_rows_and_runs_nothing() {
    let db = Database::open_in_memory().unwrap();
    let r = db.execute("EXPLAIN CREATE (:Never)").unwrap();
    assert!(r.rows().is_empty());
    let plan = r.plan().expect("a plan");
    assert_eq!(plan.operator, "Create");
    assert_eq!(db.node_count(), 0, "EXPLAIN does not run the statement");
    assert!(r.to_string().contains("Operator"));
}

#[test]
fn profile_reports_rows_and_database_hits_per_operator() {
    let db = Database::open_in_memory().unwrap();
    people(&db);
    db.execute("CREATE INDEX FOR (n:Person) ON (n.id)").unwrap();
    let r = db
        .execute("PROFILE MATCH (n:Person) WHERE n.id = 42 RETURN n.name")
        .unwrap();
    assert_eq!(r.rows(), &[vec![s("p42")]]);
    let plan = r.plan().unwrap();
    assert_eq!(plan.rows, Some(1));
    fn find<'a>(n: &'a cactusdb_graph::PlanNode, op: &str) -> Option<&'a cactusdb_graph::PlanNode> {
        if n.operator == op {
            return Some(n);
        }
        n.children.iter().find_map(|c| find(c, op))
    }
    let seek = find(plan, "NodeIndexSeek").expect("an index seek");
    assert_eq!(seek.rows, Some(1));
    assert!(seek.db_hits.unwrap() <= 3, "{seek:?}");
    // Without the index the scan touches every node.
    db.execute("DROP INDEX Person_id_range").unwrap();
    let r = db
        .execute("PROFILE MATCH (n:Person) WHERE n.id = 42 RETURN n.name")
        .unwrap();
    let scan = find(r.plan().unwrap(), "LabelScan").expect("a scan");
    assert_eq!(scan.rows, Some(1000));
    assert_eq!(scan.db_hits, Some(1000));
    assert!(r.to_string().contains("DB hits"));
}

#[test]
fn the_plan_cache_serves_repeats_and_replans_when_the_schema_or_data_change() {
    let db = Database::open_in_memory().unwrap();
    people(&db);
    let q = "MATCH (n:Person) WHERE n.id = $id RETURN n.name";
    let mut p = Params::new();
    p.insert("id".into(), int(5));
    db.execute_with_params(q, &p).unwrap();
    let a = db.plan_cache_stats();
    p.insert("id".into(), int(6));
    assert_eq!(
        db.execute_with_params(q, &p).unwrap().rows(),
        &[vec![s("p6")]]
    );
    let b = db.plan_cache_stats();
    assert_eq!(b.hits, a.hits + 1);
    assert_eq!(b.misses, a.misses);
    // A new index invalidates the plan, and the new plan uses it.
    db.execute("CREATE INDEX FOR (n:Person) ON (n.id)").unwrap();
    db.execute_with_params(q, &p).unwrap();
    assert!(db.plan_cache_stats().replans > b.replans);
    assert!(
        db.explain("MATCH (n:Person) WHERE n.id = 6 RETURN n")
            .unwrap()
            .contains("NodeIndexSeek")
    );
    // Growing the data past the drift threshold replans too.
    let r0 = db.plan_cache_stats().replans;
    db.execute("UNWIND range(1000, 3000) AS i CREATE (:Person {id: i})")
        .unwrap();
    db.execute_with_params(q, &p).unwrap();
    assert!(db.plan_cache_stats().replans > r0);
}

#[test]
fn the_optimizer_can_be_switched_off() {
    let off = Database::with_config(Config {
        optimizer: OptConfig {
            enabled: false,
            ..OptConfig::default()
        },
        ..Config::default()
    })
    .unwrap();
    people(&off);
    off.execute("CREATE INDEX FOR (n:Person) ON (n.id)")
        .unwrap();
    assert!(
        !off.explain("MATCH (n:Person) WHERE n.id = 3 RETURN n")
            .unwrap()
            .contains("NodeIndexSeek")
    );
    assert_eq!(
        col(&off, "MATCH (n:Person) WHERE n.id = 3 RETURN n.name"),
        vec![s("p3")]
    );
}

#[test]
fn queries_that_differ_only_in_constants_share_a_plan() {
    let db = Database::open_in_memory().unwrap();
    people(&db);
    db.execute("CREATE INDEX FOR (n:Person) ON (n.id)").unwrap();
    let a = db.plan_cache_stats();
    let r = db
        .execute("MATCH (n:Person) WHERE n.id = 5 RETURN n.name, 1 AS one")
        .unwrap();
    assert_eq!(
        r.columns(),
        &["n.name", "one"],
        "result columns keep their written names"
    );
    assert_eq!(r.rows(), &[vec![s("p5"), int(1)]]);
    for i in [6, 7, 8] {
        let r = db
            .execute(&format!(
                "MATCH (n:Person) WHERE n.id = {i} RETURN n.name, 1 AS one"
            ))
            .unwrap();
        assert_eq!(r.rows(), &[vec![s(&format!("p{i}")), int(1)]]);
    }
    let b = db.plan_cache_stats();
    assert_eq!(b.misses, a.misses + 1, "planned once");
    assert_eq!(b.hits, a.hits + 3);
    // A different kind of constant is a different plan; strings and floats work too.
    assert_eq!(
        db.execute("MATCH (n:Person) WHERE n.id = 5.0 RETURN n.name")
            .unwrap()
            .rows(),
        &[vec![s("p5")]]
    );
    assert_eq!(
        col(&db, "MATCH (n:Person) WHERE n.name = 'p9' RETURN n.id"),
        vec![int(9)]
    );
    // Writes with constants.
    db.execute("CREATE (:Tmp {k: 1, v: 'a'})").unwrap();
    db.execute("CREATE (:Tmp {k: 2, v: 'b'})").unwrap();
    assert_eq!(
        col(&db, "MATCH (t:Tmp) WHERE t.k = 2 RETURN t.v"),
        vec![s("b")]
    );
    // The cached plan is the parameterized one: an index seek.
    assert!(
        db.explain("MATCH (n:Person) WHERE n.id = 5 RETURN n.name")
            .unwrap()
            .contains("NodeIndexSeek")
    );
    // Turned off, nothing is shared.
    let off = Database::with_config(Config {
        parameterize_literals: false,
        ..Config::default()
    })
    .unwrap();
    people(&off);
    off.execute("MATCH (n:Person) WHERE n.id = 5 RETURN n.name")
        .unwrap();
    off.execute("MATCH (n:Person) WHERE n.id = 6 RETURN n.name")
        .unwrap();
    assert_eq!(off.plan_cache_stats().hits, 0);
}

/// The leaf scan of a plan, as `(variable:Label)`.
fn leaf_scan(db: &Database, q: &str) -> String {
    let text = db.explain(q).unwrap();
    text.lines()
        .find_map(|l| {
            let l = l.trim_start();
            l.strip_prefix("LabelScan(")
                .map(|r| r.split(')').next().unwrap_or("").to_string())
        })
        .unwrap_or_else(|| panic!("no label scan in\n{text}"))
}

#[test]
fn plans_follow_the_statistics() {
    // Many A, few B, every A points at some B: start from the few B and walk backwards.
    let q = "MATCH (a:A)-[:R]->(b:B) RETURN count(*) AS c";
    let many_a = Database::open_in_memory().unwrap();
    many_a
        .execute("UNWIND range(1, 10) AS i CREATE (:B {i: i})")
        .unwrap();
    many_a
        .execute("UNWIND range(1, 1000) AS i MATCH (b:B {i: 1 + i % 10}) CREATE (:A)-[:R]->(b)")
        .unwrap();
    assert_eq!(leaf_scan(&many_a, q), "b:B");

    // Few A, many B: the written order is already the good one.
    let few_a = Database::open_in_memory().unwrap();
    few_a
        .execute("UNWIND range(1, 1000) AS i CREATE (:B {i: i})")
        .unwrap();
    few_a
        .execute("UNWIND range(1, 10) AS i MATCH (b:B {i: i}) CREATE (:A)-[:R]->(b)")
        .unwrap();
    assert_eq!(leaf_scan(&few_a, q), "a:A");
    // Both orders return the same count, whatever the plan.
    assert_eq!(col(&many_a, q), vec![int(1000)]);
    assert_eq!(col(&few_a, q), vec![int(10)]);

    // The same database changes its mind when the data moves: 100 times more A than before.
    let grow = Database::open_in_memory().unwrap();
    grow.execute("UNWIND range(1, 100) AS i CREATE (:B {i: i})")
        .unwrap();
    grow.execute("UNWIND range(1, 100) AS i MATCH (b:B {i: i}) CREATE (:A)-[:R]->(b)")
        .unwrap();
    assert_eq!(leaf_scan(&grow, q), "a:A");
    let replans = grow.plan_cache_stats().replans;
    grow.execute(q).unwrap();
    grow.execute("UNWIND range(1, 5000) AS i MATCH (b:B {i: 1 + i % 100}) CREATE (:A)-[:R]->(b)")
        .unwrap();
    assert_eq!(leaf_scan(&grow, q), "b:B");
    grow.execute(q).unwrap();
    assert!(
        grow.plan_cache_stats().replans > replans,
        "the cached plan was replaced"
    );
}
