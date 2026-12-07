//! End-to-end tests for a vertical slice: query text in, rows out, through the parser,
//! planner, executor, property store, and the sparse-matrix topology.
//!
//! These link GraphBLAS, so run them with the `vendored` (or `system`) feature; see
//! `scripts/test-native.sh`.

use cactusdb_graph::{Config, Database, Error, Params, Value};

fn db() -> Database {
    Database::open_in_memory().unwrap()
}

fn run(db: &mut Database, q: &str) -> Vec<Vec<Value>> {
    db.execute(q)
        .unwrap_or_else(|e| panic!("{q}\n{e}"))
        .into_rows()
}

fn int(v: i64) -> Value {
    Value::Int(v)
}

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

/// A small social graph used by several tests:
/// Ann -KNOWS-> Bob -KNOWS-> Cy -KNOWS-> Ann, Ann -LIKES-> Cy, Dee (isolated)
fn social() -> Database {
    let db = db();
    db.execute(
        "CREATE (a:Person {name: 'Ann', age: 30}), (b:Person {name: 'Bob', age: 25}),
                (c:Person:Admin {name: 'Cy', age: 41}), (d:Person {name: 'Dee'}),
                (a)-[:KNOWS {since: 2015}]->(b), (b)-[:KNOWS {since: 2018}]->(c),
                (c)-[:KNOWS {since: 2020}]->(a), (a)-[:LIKES]->(c)",
    )
    .unwrap();
    db
}

#[test]
fn create_reports_stats_and_match_reads_it_back() {
    let mut db = db();
    let r = db
        .execute("CREATE (a:Person {name: 'Ann'})-[:KNOWS {since: 2015}]->(b:Person {name: 'Bob'})")
        .unwrap();
    let st = r.stats();
    assert_eq!(
        (
            st.nodes_created,
            st.relationships_created,
            st.properties_set,
            st.labels_added
        ),
        // `Person` is the only label created (two nodes use it): `labels_added` counts new
        // labels, as the TCK's `+labels` does.
        (2, 1, 3, 1)
    );
    assert!(r.columns().is_empty() && r.is_empty());
    assert_eq!((db.node_count(), db.relationship_count()), (2, 1));

    let rows = run(
        &mut db,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) RETURN a.name, r.since, b.name",
    );
    assert_eq!(rows, vec![vec![s("Ann"), int(2015), s("Bob")]]);
}

#[test]
fn filtering_with_where_and_property_maps() {
    let mut db = social();
    let q = |db: &mut Database, text: &str| run(db, text);
    assert_eq!(
        q(
            &mut db,
            "MATCH (p:Person) WHERE p.age >= 30 RETURN p.name ORDER BY p.name"
        ),
        vec![vec![s("Ann")], vec![s("Cy")]]
    );
    assert_eq!(
        q(&mut db, "MATCH (p:Person {name: 'Bob'}) RETURN p.age"),
        vec![vec![int(25)]]
    );
    // Dee has no age: comparisons with null are not true, IS NULL is.
    assert_eq!(
        q(
            &mut db,
            "MATCH (p:Person) WHERE p.age < 100 RETURN count(*)"
        ),
        vec![vec![int(3)]]
    );
    assert_eq!(
        q(
            &mut db,
            "MATCH (p:Person) WHERE p.age IS NULL RETURN p.name"
        ),
        vec![vec![s("Dee")]]
    );
    assert_eq!(
        q(
            &mut db,
            "MATCH (p) WHERE p.name STARTS WITH 'B' OR p.name CONTAINS 'e' RETURN p.name ORDER BY p.name"
        ),
        vec![vec![s("Bob")], vec![s("Dee")]]
    );
    assert_eq!(
        q(
            &mut db,
            "MATCH (p:Person) WHERE p.name IN ['Ann', 'Dee', 'Zed'] AND NOT p.age IS NULL RETURN p.name"
        ),
        vec![vec![s("Ann")]]
    );
    assert_eq!(
        q(&mut db, "MATCH (p:Admin) RETURN p.name"),
        vec![vec![s("Cy")]]
    );
    assert_eq!(
        q(&mut db, "MATCH (p:Person:Admin) RETURN count(*)"),
        vec![vec![int(1)]]
    );
}

#[test]
fn directions_types_and_relationship_properties() {
    let mut db = social();
    assert_eq!(
        run(
            &mut db,
            "MATCH (a {name: 'Ann'})-[:KNOWS]->(b) RETURN b.name"
        ),
        vec![vec![s("Bob")]]
    );
    assert_eq!(
        run(
            &mut db,
            "MATCH (a {name: 'Ann'})<-[:KNOWS]-(b) RETURN b.name"
        ),
        vec![vec![s("Cy")]]
    );
    assert_eq!(
        run(
            &mut db,
            "MATCH (a {name: 'Ann'})-[:KNOWS]-(b) RETURN b.name ORDER BY b.name"
        ),
        vec![vec![s("Bob")], vec![s("Cy")]]
    );
    assert_eq!(
        run(
            &mut db,
            "MATCH ({name: 'Ann'})-[r:KNOWS|LIKES]->(b) RETURN type(r), b.name ORDER BY type(r)"
        ),
        vec![vec![s("KNOWS"), s("Bob")], vec![s("LIKES"), s("Cy")]]
    );
    assert_eq!(
        run(
            &mut db,
            "MATCH (a)-[r:KNOWS {since: 2018}]->(b) RETURN a.name, b.name"
        ),
        vec![vec![s("Bob"), s("Cy")]]
    );
    assert_eq!(
        run(&mut db, "MATCH (a)-[r]->(b) RETURN count(*)"),
        vec![vec![int(4)]]
    );
}

#[test]
fn one_and_two_hop_traversals() {
    let mut db = social();
    assert_eq!(
        run(
            &mut db,
            "MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c) RETURN a.name, c.name ORDER BY a.name"
        ),
        vec![
            vec![s("Ann"), s("Cy")],
            vec![s("Bob"), s("Ann")],
            vec![s("Cy"), s("Bob")],
        ]
    );
    // Cycle closing through a bound variable.
    assert_eq!(
        run(
            &mut db,
            "MATCH (a)-[:KNOWS]->(b)-[:KNOWS]->(c)-[:KNOWS]->(a) RETURN count(*)"
        ),
        vec![vec![int(3)]]
    );
    // Two patterns sharing a variable.
    assert_eq!(
        run(
            &mut db,
            "MATCH (a)-[:KNOWS]->(b), (a)-[:LIKES]->(c) RETURN a.name, b.name, c.name"
        ),
        vec![vec![s("Ann"), s("Bob"), s("Cy")]]
    );
}

#[test]
fn id_seek_is_planned_and_works() {
    let mut db = social();
    let plan = db
        .explain("MATCH (a)-[:KNOWS]->(b) WHERE id(a) = 0 RETURN b.name")
        .unwrap();
    assert!(plan.contains("NodeByIdSeek"), "{plan}");
    let plan = db
        .explain("MATCH (a)-[:KNOWS]->(b) WHERE a.name = 'Ann' RETURN b.name")
        .unwrap();
    assert!(
        plan.contains("NodeScan") && !plan.contains("Seek"),
        "{plan}"
    );

    assert_eq!(
        run(
            &mut db,
            "MATCH (a)-[:KNOWS]->(b) WHERE id(a) = 0 RETURN b.name"
        ),
        vec![vec![s("Bob")]]
    );
    assert_eq!(
        run(&mut db, "MATCH (a) WHERE id(a) = 99 RETURN a"),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        run(&mut db, "MATCH (a:Admin) WHERE id(a) = 0 RETURN a"),
        Vec::<Vec<Value>>::new()
    );
    let mut p = Params::new();
    p.insert("id".into(), int(2));
    let r = db
        .execute_with_params("MATCH (a) WHERE id(a) = $id RETURN a.name", &p)
        .unwrap();
    assert_eq!(r.rows(), &[vec![s("Cy")]]);
}

#[test]
fn aggregation_grouping_and_distinct() {
    let mut db = social();
    assert_eq!(
        run(
            &mut db,
            "MATCH (p:Person) RETURN count(*), count(p.age), sum(p.age), min(p.age), max(p.age), avg(p.age)"
        ),
        vec![vec![
            int(4),
            int(3),
            int(96),
            int(25),
            int(41),
            Value::Float(32.0)
        ]]
    );
    assert_eq!(
        run(
            &mut db,
            "MATCH (a)-[r]->(b) RETURN type(r) AS t, count(*) AS n ORDER BY n DESC"
        ),
        vec![vec![s("KNOWS"), int(3)], vec![s("LIKES"), int(1)]]
    );
    assert_eq!(
        run(
            &mut db,
            "MATCH (a)-[:KNOWS|LIKES]->(b) RETURN count(DISTINCT b.name), count(b.name)"
        ),
        vec![vec![int(3), int(4)]]
    );
    // Aggregate over no rows: one row for a global aggregate, none when grouping.
    assert_eq!(
        run(&mut db, "MATCH (n:Nope) RETURN count(*), sum(n.x)"),
        vec![vec![int(0), int(0)]]
    );
    assert_eq!(
        run(&mut db, "MATCH (n:Nope) RETURN n.x, count(*)"),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        run(&mut db, "MATCH (p:Person) RETURN count(*) * 2 AS doubled"),
        vec![vec![int(8)]]
    );
}

#[test]
fn ordering_paging_and_distinct() {
    let mut db = social();
    let names = |db: &mut Database, q: &str| -> Vec<String> {
        run(db, q)
            .into_iter()
            .map(|r| r[0].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        names(
            &mut db,
            "MATCH (p:Person) RETURN p.name ORDER BY p.age DESC, p.name"
        ),
        ["Dee", "Cy", "Ann", "Bob"],
        "null sorts first when descending"
    );
    assert_eq!(
        names(&mut db, "MATCH (p:Person) RETURN p.name ORDER BY p.age"),
        ["Bob", "Ann", "Cy", "Dee"]
    );
    assert_eq!(
        names(
            &mut db,
            "MATCH (p:Person) RETURN p.name ORDER BY p.name SKIP 1 LIMIT 2"
        ),
        ["Bob", "Cy"]
    );
    assert_eq!(
        names(&mut db, "MATCH (p:Person) RETURN p.name LIMIT 0"),
        Vec::<String>::new()
    );
    assert_eq!(
        run(
            &mut db,
            "MATCH (a)-[:KNOWS|LIKES]->(b) RETURN DISTINCT b.name ORDER BY b.name"
        ),
        vec![vec![s("Ann")], vec![s("Bob")], vec![s("Cy")]]
    );
    // ORDER BY on an expression that is not in RETURN (hidden sort column).
    assert_eq!(
        names(
            &mut db,
            "MATCH (p:Person) WHERE p.age IS NOT NULL RETURN p.name ORDER BY -p.age"
        ),
        ["Cy", "Ann", "Bob"]
    );
}

#[test]
fn entities_and_functions_in_results() {
    let mut db = social();
    let rows = run(
        &mut db,
        "MATCH (a:Person {name: 'Cy'})-[r:KNOWS]->(b) RETURN a, r, b.name",
    );
    let a = rows[0][0].as_node().unwrap();
    assert_eq!(a.labels, ["Person", "Admin"]);
    assert_eq!(a.properties["name"], s("Cy"));
    assert_eq!(a.properties["age"], int(41));
    let r = rows[0][1].as_relationship().unwrap();
    assert_eq!((r.rel_type.as_str(), r.start, r.end), ("KNOWS", a.id, 0));
    assert_eq!(r.properties["since"], int(2020));

    assert_eq!(
        run(
            &mut db,
            "MATCH (p {name: 'Cy'}) RETURN labels(p), id(p), size(p.name), toUpper(p.name), coalesce(p.nope, 'none')"
        ),
        vec![vec![
            Value::List(vec![s("Person"), s("Admin")]),
            int(2),
            int(2),
            s("CY"),
            s("none")
        ]]
    );
    assert_eq!(
        run(
            &mut db,
            "RETURN 1 + 2 * 3, 7 / 2, 7 % 4, 2 ^ 10, 'a' + 'b', 'n=' + 5, 1 = 1.0, null = null, [1, 2] + [3]"
        ),
        vec![vec![
            int(7),
            int(3),
            int(3),
            Value::Float(1024.0),
            s("ab"),
            s("n=5"),
            Value::Bool(true),
            Value::Null,
            Value::List(vec![int(1), int(2), int(3)])
        ]]
    );
    assert_eq!(
        run(
            &mut db,
            "RETURN true AND null, false AND null, true OR null, null XOR true, 1 < 'a', toInteger('42'), abs(-3)"
        ),
        vec![vec![
            Value::Null,
            Value::Bool(false),
            Value::Bool(true),
            Value::Null,
            Value::Null,
            int(42),
            int(3)
        ]]
    );
}

#[test]
fn parameters() {
    let mut db = social();
    let mut p = Params::new();
    p.insert("min".into(), int(26));
    p.insert("names".into(), Value::from(vec!["Ann", "Cy"]));
    p.insert("limit".into(), int(1));
    let r = db
        .execute_with_params(
            "MATCH (p:Person) WHERE p.age > $min AND p.name IN $names RETURN p.name ORDER BY p.name LIMIT $limit",
            &p,
        )
        .unwrap();
    assert_eq!(r.rows(), &[vec![s("Ann")]]);
    // Parameters in CREATE properties.
    p.insert("nm".into(), s("Eve"));
    db.execute_with_params("CREATE (:Person {name: $nm, age: $min})", &p)
        .unwrap();
    assert_eq!(
        run(&mut db, "MATCH (p {name: 'Eve'}) RETURN p.age"),
        vec![vec![int(26)]]
    );
    let err = db
        .execute("MATCH (p) WHERE p.age > $missing RETURN p")
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Semantic {
                detail: "MissingParameter",
                ..
            }
        ),
        "{err:?}"
    );
}

#[test]
fn parallel_edges_self_loops_and_relationship_uniqueness() {
    let mut db = db();
    db.execute("CREATE (a:N {k: 'a'}), (b:N {k: 'b'}), (a)-[:R {w: 1}]->(b)")
        .unwrap();
    // One edge cannot be used twice within one MATCH.
    assert_eq!(
        run(&mut db, "MATCH (a)-[r1:R]->(b)<-[r2:R]-(c) RETURN count(*)"),
        vec![vec![int(0)]]
    );
    db.execute("MATCH (a {k: 'a'}), (b {k: 'b'}) CREATE (a)-[:R {w: 2}]->(b)")
        .unwrap();
    assert_eq!(
        run(&mut db, "MATCH (a)-[r:R]->(b) RETURN r.w ORDER BY r.w"),
        vec![vec![int(1)], vec![int(2)]]
    );
    assert_eq!(
        run(&mut db, "MATCH (a)-[r1:R]->(b)<-[r2:R]-(c) RETURN count(*)"),
        vec![vec![int(2)]]
    );
    // Self loop: once when undirected, and in both directed forms.
    db.execute("MATCH (a {k: 'a'}) CREATE (a)-[:L]->(a)")
        .unwrap();
    assert_eq!(
        run(&mut db, "MATCH (a)-[:L]-(b) RETURN count(*)"),
        vec![vec![int(1)]]
    );
    assert_eq!(
        run(&mut db, "MATCH (a)-[:L]->(b) RETURN count(*)"),
        vec![vec![int(1)]]
    );
    assert_eq!(
        run(&mut db, "MATCH (a)<-[:L]-(b) RETURN count(*)"),
        vec![vec![int(1)]]
    );
    // Undirected over a normal edge: seen from both ends.
    assert_eq!(
        run(&mut db, "MATCH (a)-[:R]-(b) RETURN count(*)"),
        vec![vec![int(4)]]
    );
}

#[test]
fn match_then_create_is_eager_and_cartesian_products_work() {
    let mut db = db();
    db.execute("CREATE (:P {i: 1}), (:P {i: 2}), (:Q {j: 10}), (:Q {j: 20}), (:Q {j: 30})")
        .unwrap();
    // Would never terminate if the scan observed its own writes.
    let r = db
        .execute("MATCH (p:P) CREATE (p)-[:HAS]->(:Child {of: p.i})")
        .unwrap();
    assert_eq!(
        (r.stats().nodes_created, r.stats().relationships_created),
        (2, 2)
    );
    assert_eq!(
        run(
            &mut db,
            "MATCH (p:P)-[:HAS]->(c:Child) RETURN p.i, c.of ORDER BY p.i"
        ),
        vec![vec![int(1), int(1)], vec![int(2), int(2)]]
    );
    assert_eq!(
        run(&mut db, "MATCH (p:P), (q:Q) RETURN count(*)"),
        vec![vec![int(6)]]
    );
    assert_eq!(
        run(
            &mut db,
            "MATCH (p:P) MATCH (q:Q) WHERE q.j > 10 RETURN count(*)"
        ),
        vec![vec![int(4)]]
    );
    // CREATE ... RETURN
    let rows = run(&mut db, "CREATE (n:Tmp {v: 7}) RETURN n.v, labels(n)");
    assert_eq!(rows, vec![vec![int(7), Value::List(vec![s("Tmp")])]]);
    // Create relationships between matched nodes.
    db.execute("MATCH (p:P {i: 1}), (q:Q) CREATE (p)-[:SEES]->(q)")
        .unwrap();
    assert_eq!(
        run(&mut db, "MATCH (:P {i: 1})-[:SEES]->(q) RETURN count(*)"),
        vec![vec![int(3)]]
    );
}

#[test]
fn unknown_labels_types_and_properties_match_nothing() {
    let mut db = social();
    assert!(run(&mut db, "MATCH (a:Nope) RETURN a").is_empty());
    assert!(run(&mut db, "MATCH (a)-[:NOPE]->(b) RETURN a").is_empty());
    assert!(run(&mut db, "MATCH (a:Person)-[:KNOWS]->(b:Nope) RETURN a").is_empty());
    assert!(run(&mut db, "MATCH (a {nope: 1}) RETURN a").is_empty());
    assert_eq!(
        run(&mut db, "MATCH (a:Person {name: 'Ann'}) RETURN a.nope"),
        vec![vec![Value::Null]]
    );
}

#[test]
fn mixed_property_types_and_null_properties() {
    let mut db = db();
    db.execute(
        "CREATE (:T {v: 1}), (:T {v: 'x'}), (:T {v: 2.5}), (:T {v: true}), (:T {v: null}), (:T)",
    )
    .unwrap();
    assert_eq!(
        run(&mut db, "MATCH (t:T) WHERE t.v IS NOT NULL RETURN count(*)"),
        vec![vec![int(4)]]
    );
    assert_eq!(
        run(&mut db, "MATCH (t:T) RETURN t.v ORDER BY t.v"),
        vec![
            vec![s("x")],
            vec![Value::Bool(true)],
            vec![int(1)],
            vec![Value::Float(2.5)],
            vec![Value::Null],
            vec![Value::Null]
        ]
    );
    assert_eq!(
        run(&mut db, "MATCH (t:T) WHERE t.v > 1 RETURN t.v"),
        vec![vec![Value::Float(2.5)]]
    );
}

#[test]
fn parsed_but_unexecuted_constructs_are_unsupported_not_malformed() {
    let db = social();
    for q in [
        "MATCH (a) WHERE a.name =~ 'A.*' RETURN a",
        "CREATE (n $props)",
    ] {
        let mut p = Params::new();
        p.insert("props".into(), Value::Map(Default::default()));
        let err = db.execute_with_params(q, &p).unwrap_err();
        assert!(
            matches!(err, Error::UnsupportedSyntax { .. }),
            "{q}: {err:?}"
        );
    }
}

#[test]
fn errors_are_classified_and_located() {
    let db = social();
    let err = db.execute("MATCH (a RETURN a").unwrap_err();
    let Error::Syntax { rendered, .. } = &err else {
        panic!("{err:?}")
    };
    assert!(
        rendered.contains("line 1, column 10") && rendered.contains('^'),
        "{rendered}"
    );

    assert!(matches!(
        db.execute("MATCH (a) WHERE a.name =~ 'A.*' RETURN a")
            .unwrap_err(),
        Error::UnsupportedSyntax { .. }
    ));

    for (q, needle) in [
        ("MATCH (a) RETURN b", "variable `b` is not defined"),
        ("MATCH (a) WHERE count(*) > 1 RETURN a", "aggregate"),
        ("MATCH (a) RETURN a.x, a.x", "defined more than once"),
        (
            "MATCH (a)-[r]->(b) RETURN a, r AS a",
            "defined more than once",
        ),
        (
            "CREATE (a) MATCH (b) RETURN b",
            "MATCH cannot follow CREATE",
        ),
        ("MATCH (a) CREATE (a:L)", "already defined"),
        (
            "CREATE (a)-[:R|S]->(b)",
            "a created relationship cannot have several types",
        ),
        (
            "CREATE (a)-[:R]-(b)",
            "a created relationship must have a direction",
        ),
        ("MATCH (a) RETURN foo(a)", "unknown function"),
        (
            "MATCH (a) RETURN DISTINCT a.name ORDER BY a.age",
            "variable `a` is not defined",
        ),
        (
            "MATCH (a) RETURN count(a.x) + a.y",
            "an expression with an aggregate may only use variables that ",
        ),
        ("MATCH (a) RETURN sum(count(*))", "nested"),
    ] {
        let err = db.execute(q).unwrap_err();
        assert!(matches!(err, Error::Semantic { .. }), "{q}: {err:?}");
        assert!(
            err.to_string().contains(needle),
            "{q}: expected {needle:?} in {err}"
        );
    }
    assert!(
        db.execute("MATCH (a) RETURN b")
            .unwrap_err()
            .to_string()
            .contains("line 1, column 18")
    );

    for (q, class, needle) in [
        ("RETURN 1 / 0", "ArithmeticError", "by zero"),
        (
            "RETURN 9223372036854775807 + 1",
            "ArithmeticError",
            "overflow",
        ),
        (
            "MATCH (a:Person) RETURN a.name - 1",
            "TypeError",
            "cannot apply -",
        ),
        (
            "MATCH (a:Person) RETURN a.name.x",
            "TypeError",
            "accessing .x",
        ),
        (
            "CREATE (:T {v: {a: 1}})",
            "TypeError",
            "property values can only",
        ),
        (
            "MATCH (a:Person) WHERE a.name RETURN a",
            "TypeError",
            "expected Boolean",
        ),
    ] {
        let err = db.execute(q).unwrap_err();
        assert_eq!(err.class(), Some(class), "{q}: {err:?}");
        assert!(
            err.to_string()
                .to_lowercase()
                .contains(&needle.to_lowercase()),
            "{q}: expected {needle:?} in {err}"
        );
    }
    // A literal negative LIMIT is rejected before execution.
    assert_eq!(
        db.execute("MATCH (a) RETURN a LIMIT -1")
            .unwrap_err()
            .detail(),
        Some("NegativeIntegerArgument")
    );
}

#[test]
fn results_render_as_a_table_and_rows_are_addressable_by_name() {
    let db = social();
    let r = db
        .execute(
            "MATCH (p:Person) WHERE p.age IS NOT NULL RETURN p.name AS who, p.age ORDER BY p.age",
        )
        .unwrap();
    let first = r.iter().next().unwrap();
    assert_eq!(first.get_by_name("who"), Some(&s("Bob")));
    assert_eq!(first.get_by_name("p.age"), Some(&int(25)));
    assert_eq!(first.get(5), None);
    let text = r.to_string();
    assert!(
        text.contains("| who") && text.contains("'Bob'") && text.ends_with("(3 rows)"),
        "{text}"
    );
    assert_eq!(r.len(), 3);
}

#[test]
fn more_than_one_batch_and_several_capacity_blocks() {
    // 5,000 nodes with a 1,024-node capacity block: the matrices are resized several times, and
    // the frontier is larger than one executor batch (1,024 rows).
    let mut db = Database::with_config(Config {
        node_capacity_block: 1024,
        ..Config::default()
    })
    .unwrap();
    let n = 5_000u64;
    db.create_nodes(Some("N"), n).unwrap();
    let edges: Vec<(u64, u64)> = (0..n)
        .flat_map(|i| [(i, (i + 1) % n), (i, (i * 7 + 3) % n)])
        .collect();
    db.create_relationships("E", &edges).unwrap();
    assert_eq!(db.relationship_count(), 2 * n);
    assert_eq!(
        run(&mut db, "MATCH (a:N)-[:E]->(b) RETURN count(*)"),
        vec![vec![int(2 * n as i64)]]
    );
    assert_eq!(
        run(&mut db, "MATCH (a:N)-[:E]->(b)-[:E]->(c) RETURN count(*)"),
        vec![vec![int(4 * n as i64)]]
    );
    assert_eq!(
        run(
            &mut db,
            "MATCH (a)-[:E]->(b) WHERE id(a) = 4999 RETURN id(b) ORDER BY id(b)"
        ),
        vec![vec![int(0)], vec![int(((4999u64 * 7 + 3) % n) as i64)]]
            .into_iter()
            .collect::<Vec<_>>()
    );
    // Creating more nodes later must keep older topology intact.
    db.execute("CREATE (:N)").unwrap();
    db.execute("MATCH (a:N), (b:N) WHERE id(a) = 5000 AND id(b) = 0 CREATE (a)-[:E]->(b)")
        .unwrap();
    assert_eq!(
        run(
            &mut db,
            "MATCH (a)-[:E]->(b) WHERE id(a) = 5000 RETURN id(b)"
        ),
        vec![vec![int(0)]]
    );
    assert_eq!(
        run(&mut db, "MATCH (a:N)-[:E]->(b) RETURN count(*)"),
        vec![vec![int(2 * n as i64 + 1)]]
    );
    assert!(db.create_relationships("E", &[(0, 99_999)]).is_err());
}

#[test]
fn explain_shows_the_operator_chain() {
    let db = social();
    let plan = db
        .explain("MATCH (a:Person)-[:KNOWS]->(b) RETURN b.name")
        .unwrap();
    let lines: Vec<&str> = plan.lines().map(str::trim).collect();
    assert!(lines[0].starts_with("Project"));
    assert!(lines[1].starts_with("ExpandAll"), "{plan}");
    assert!(lines[2].starts_with("LabelScan"), "{plan}");
    assert!(lines[3].starts_with("Unit"));
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Compares query results with brute-force enumeration on random multigraphs that include
/// parallel edges and self loops.
#[test]
fn matches_a_brute_force_oracle_on_random_multigraphs() {
    for seed in 1..=6u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let n = 25 + (rng.next() % 30);
        let mut db = Database::with_config(Config {
            node_capacity_block: 16,
            ..Config::default()
        })
        .unwrap();
        let a_nodes: Vec<bool> = (0..n).map(|_| rng.next().is_multiple_of(2)).collect();
        // Label nodes via CREATE so labels and ids line up (ids are creation order).
        for &is_a in &a_nodes {
            db.execute(if is_a { "CREATE (:A)" } else { "CREATE (:B)" })
                .unwrap();
        }
        let m = 60 + (rng.next() % 100) as usize;
        let mut r_edges = Vec::new();
        let mut s_edges = Vec::new();
        for _ in 0..m {
            let (u, v) = (
                rng.next() % n,
                if rng.next().is_multiple_of(9) {
                    0
                } else {
                    rng.next() % n
                },
            );
            let (u, v) = if rng.next().is_multiple_of(13) {
                (u, u)
            } else {
                (u, v)
            };
            if rng.next().is_multiple_of(3) {
                s_edges.push((u, v));
            } else {
                r_edges.push((u, v));
            }
        }
        db.create_relationships("R", &r_edges).unwrap();
        db.create_relationships("S", &s_edges).unwrap();

        let count = |db: &mut Database, q: &str| -> i64 { run(db, q)[0][0].as_i64().unwrap() };
        let pairs = |db: &mut Database, q: &str| -> Vec<(u64, u64)> {
            let mut v: Vec<(u64, u64)> = run(db, q)
                .iter()
                .map(|r| (r[0].as_node().unwrap().id, r[1].as_node().unwrap().id))
                .collect();
            v.sort_unstable();
            v
        };

        // One hop, with a label filter on the source.
        let mut want: Vec<(u64, u64)> = r_edges
            .iter()
            .copied()
            .filter(|e| a_nodes[e.0 as usize])
            .collect();
        want.sort_unstable();
        assert_eq!(
            pairs(&mut db, "MATCH (a:A)-[:R]->(b) RETURN a, b"),
            want,
            "seed {seed}"
        );
        // Incoming.
        let mut want: Vec<(u64, u64)> = r_edges.iter().map(|e| (e.1, e.0)).collect();
        want.sort_unstable();
        assert_eq!(
            pairs(&mut db, "MATCH (a)<-[:R]-(b) RETURN a, b"),
            want,
            "seed {seed}"
        );
        // Label filter on the destination, type alternatives.
        let want = r_edges
            .iter()
            .chain(&s_edges)
            .filter(|e| !a_nodes[e.1 as usize])
            .count() as i64;
        assert_eq!(
            count(&mut db, "MATCH (a)-[:R|S]->(b:B) RETURN count(*)"),
            want,
            "seed {seed}"
        );
        // Undirected: each non-loop edge is seen from both ends, a loop once.
        let loops = r_edges.iter().filter(|e| e.0 == e.1).count();
        let want = (2 * (r_edges.len() - loops) + loops) as i64;
        assert_eq!(
            count(&mut db, "MATCH (a)-[:R]-(b) RETURN count(*)"),
            want,
            "seed {seed}"
        );
        // Two hops: ordered pairs of *distinct* edges that chain.
        let mut want = 0;
        for (i, e1) in r_edges.iter().enumerate() {
            for (j, e2) in r_edges.iter().enumerate() {
                if i != j && e1.1 == e2.0 {
                    want += 1;
                }
            }
        }
        assert_eq!(
            count(&mut db, "MATCH (a)-[:R]->(b)-[:R]->(c) RETURN count(*)"),
            want,
            "seed {seed}"
        );
        // Mixed types and directions.
        let mut want = 0;
        for e1 in &r_edges {
            for e2 in &s_edges {
                if e1.1 == e2.1 {
                    want += 1; // (a)-[:R]->(b)<-[:S]-(c)
                }
            }
        }
        assert_eq!(
            count(&mut db, "MATCH (a)-[:R]->(b)<-[:S]-(c) RETURN count(*)"),
            want,
            "seed {seed}"
        );
        // Three hops from one source, distinct end nodes, edges pairwise distinct.
        let src = rng.next() % n;
        let mut ends = std::collections::BTreeSet::new();
        let mut stack = vec![(src, Vec::<usize>::new())];
        while let Some((at, used)) = stack.pop() {
            if used.len() == 3 {
                ends.insert(at);
                continue;
            }
            for (i, e) in r_edges.iter().enumerate() {
                if e.0 == at && !used.contains(&i) {
                    let mut u = used.clone();
                    u.push(i);
                    stack.push((e.1, u));
                }
            }
        }
        let q = format!(
            "MATCH (a)-[:R]->()-[:R]->()-[:R]->(d) WHERE id(a) = {src} RETURN count(DISTINCT d)"
        );
        assert_eq!(count(&mut db, &q), ends.len() as i64, "seed {seed}");
    }
}
