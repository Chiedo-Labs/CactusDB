//! The columnar executor end to end: clauses, paths, storage, limits, and differential
//! checks of the matrix-based operators against plain-Rust oracles.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::Duration;

use cactusdb_graph::{CancelToken, Database, Error, Params, QueryOptions, Value};

fn db() -> Database {
    Database::open_in_memory().expect("database")
}

fn ints(r: &cactusdb_graph::QueryResult, col: usize) -> Vec<i64> {
    r.rows()
        .iter()
        .map(|row| row[col].as_i64().expect("integer"))
        .collect()
}

fn strs(r: &cactusdb_graph::QueryResult, col: usize) -> Vec<String> {
    r.rows()
        .iter()
        .map(|row| row[col].as_str().expect("string").to_string())
        .collect()
}

const FRIENDS: &str = "CREATE (a:P {name:'Ann', age: 30}), (b:P {name:'Bob', age: 25}), \
    (c:P {name:'Cy', age: 41}), (d:P {name:'Di', age: 25}), (e:P {name:'Ed'}), \
    (a)-[:KNOWS {since: 2010}]->(b), (b)-[:KNOWS {since: 2012}]->(c), \
    (c)-[:KNOWS {since: 2015}]->(d), (a)-[:KNOWS {since: 2020}]->(c), (d)-[:KNOWS]->(a)";

#[test]
fn optional_match_pads_unmatched_rows_with_null() {
    let db = db();
    db.execute(FRIENDS).unwrap();
    let r = db
        .execute(
            "MATCH (p:P) OPTIONAL MATCH (p)-[:KNOWS]->(f:P {name:'Cy'}) \
             RETURN p.name AS n, f.name AS f ORDER BY n",
        )
        .unwrap();
    let rows: Vec<(String, Option<String>)> = r
        .rows()
        .iter()
        .map(|row| {
            (
                row[0].as_str().unwrap().to_string(),
                row[1].as_str().map(str::to_string),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("Ann".into(), Some("Cy".into())),
            ("Bob".into(), Some("Cy".into())),
            ("Cy".into(), None),
            ("Di".into(), None),
            ("Ed".into(), None),
        ]
    );
    // The WHERE of an OPTIONAL MATCH filters the optional part only.
    let r = db
        .execute(
            "MATCH (p:P) OPTIONAL MATCH (p)-[k:KNOWS]->(f) WHERE k.since > 2014 \
             RETURN p.name, count(f) ORDER BY p.name",
        )
        .unwrap();
    assert_eq!(ints(&r, 1), vec![1, 0, 1, 0, 0]);
}

#[test]
fn with_aggregation_ordering_and_paging() {
    let db = db();
    db.execute(FRIENDS).unwrap();
    let r = db
        .execute(
            "MATCH (p:P)-[:KNOWS]->(f) WITH p, count(f) AS out WHERE out >= 1 \
             RETURN p.name AS n, out ORDER BY out DESC, n ASC SKIP 1 LIMIT 2",
        )
        .unwrap();
    assert_eq!(strs(&r, 0), vec!["Bob", "Cy"]);
    let r = db
        .execute(
            "MATCH (p:P) RETURN p.age AS age, count(*) AS n, collect(p.name) AS names \
             ORDER BY age",
        )
        .unwrap();
    // Null sorts last; names within a group are in scan order.
    assert_eq!(r.rows()[0][0], Value::Int(25));
    assert_eq!(r.rows()[0][1], Value::Int(2));
    assert_eq!(r.rows()[3][0], Value::Null);
    let r = db
        .execute("MATCH (p:P) RETURN count(p.age), sum(p.age), min(p.age), max(p.age), avg(p.age)")
        .unwrap();
    assert_eq!(r.rows()[0][0], Value::Int(4));
    assert_eq!(r.rows()[0][1], Value::Int(121));
    assert_eq!(r.rows()[0][4], Value::Float(30.25));
    // An aggregate over no rows still returns one row.
    let r = db
        .execute("MATCH (p:Nope) RETURN count(*), sum(p.age), collect(p)")
        .unwrap();
    assert_eq!(
        r.rows()[0],
        vec![Value::Int(0), Value::Int(0), Value::List(vec![])]
    );
    // Expressions around aggregates and grouping keys.
    let r = db
        .execute("MATCH (p:P) RETURN p.age IS NULL AS missing, count(*) * 10 AS n ORDER BY missing")
        .unwrap();
    assert_eq!(ints(&r, 1), vec![40, 10]);
    let r = db
        .execute("MATCH (p:P) WITH p.name AS n ORDER BY n DESC LIMIT 2 RETURN collect(n)")
        .unwrap();
    assert_eq!(r.rows()[0][0], Value::List(vec!["Ed".into(), "Di".into()]));
    let r = db
        .execute("MATCH (p:P) RETURN DISTINCT p.age ORDER BY p.age")
        .unwrap();
    assert_eq!(r.len(), 4);
}

#[test]
fn variable_length_paths_respect_relationship_uniqueness() {
    let db = db();
    db.execute(FRIENDS).unwrap();
    let r = db
        .execute("MATCH (a:P {name:'Ann'})-[:KNOWS*1..3]->(x) RETURN x.name AS n ORDER BY n")
        .unwrap();
    // Every walk of length 1 to 3 that does not reuse a relationship:
    // Ann-Bob, Ann-Cy, Ann-Bob-Cy, Ann-Cy-Di, Ann-Bob-Cy-Di, Ann-Cy-Di-Ann.
    let n = strs(&r, 0);
    assert_eq!(n, vec!["Ann", "Bob", "Cy", "Cy", "Di", "Di"]);
    let r = db
        .execute("MATCH (a:P {name:'Ann'})-[r:KNOWS*0..0]->(x) RETURN x.name, size(r)")
        .unwrap();
    assert_eq!(r.rows(), &[vec![Value::from("Ann"), Value::Int(0)]]);
    // Undirected, bounded, with a property predicate on every relationship.
    let r = db
        .execute(
            "MATCH (a:P {name:'Cy'})-[:KNOWS*1..2 {since: 2015}]-(x) RETURN x.name ORDER BY x.name",
        )
        .unwrap();
    assert_eq!(strs(&r, 0), vec!["Di"]);
    // Rebinding both endpoints turns it into a path-existence check.
    let r = db
        .execute(
            "MATCH (a:P {name:'Ann'}), (d:P {name:'Di'}) MATCH (a)-[:KNOWS*..3]->(d) RETURN count(*)",
        )
        .unwrap();
    assert_eq!(r.rows()[0][0], Value::Int(2));
}

#[test]
fn paths_and_shortest_paths() {
    let db = db();
    db.execute(FRIENDS).unwrap();
    let r = db
        .execute(
            "MATCH p = (a:P {name:'Ann'})-[:KNOWS]->(b)-[:KNOWS]->(c) \
             RETURN length(p), [n IN nodes(p) | n.name], size(relationships(p)) ORDER BY c.name",
        )
        .unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(r.rows()[0][0], Value::Int(2));
    assert_eq!(
        r.rows()[0][1],
        Value::List(vec!["Ann".into(), "Bob".into(), "Cy".into()])
    );
    let r = db
        .execute(
            "MATCH (a:P {name:'Ann'}), (d:P {name:'Di'}) \
             MATCH p = shortestPath((a)-[:KNOWS*]->(d)) RETURN length(p)",
        )
        .unwrap();
    assert_eq!(r.rows()[0][0], Value::Int(2));
    let r = db
        .execute(
            "MATCH (a:P {name:'Ann'}), (c:P {name:'Cy'}) \
             MATCH p = allShortestPaths((a)-[:KNOWS*]-(c)) RETURN length(p)",
        )
        .unwrap();
    assert!(r.rows().iter().all(|row| row[0] == Value::Int(1)));
    // A reversed chain (only the last node is bound) gives the same path orientation.
    let r = db
        .execute(
            "MATCH (c:P {name:'Cy'}) MATCH p = (a)-[:KNOWS]->(b)-[:KNOWS]->(c) \
             RETURN [n IN nodes(p) | n.name] ORDER BY a.name",
        )
        .unwrap();
    assert_eq!(
        r.rows()[0][0],
        Value::List(vec!["Ann".into(), "Bob".into(), "Cy".into()])
    );
    // Paths come back as values.
    let r = db
        .execute("MATCH p = (a:P {name:'Ann'})-[:KNOWS]->(b {name:'Bob'}) RETURN p")
        .unwrap();
    let path = r.rows()[0][0].as_path().expect("a path");
    assert_eq!(path.nodes.len(), 2);
    assert_eq!(path.relationships[0].rel_type, "KNOWS");
}

#[test]
fn union_unwind_and_comprehensions() {
    let db = db();
    db.execute(FRIENDS).unwrap();
    let r = db
        .execute("MATCH (p:P {age: 25}) RETURN p.name AS n UNION MATCH (p:P {age: 41}) RETURN p.name AS n")
        .unwrap();
    let mut n = strs(&r, 0);
    n.sort();
    assert_eq!(n, vec!["Bob", "Cy", "Di"]);
    let r = db.execute("RETURN 1 AS x UNION ALL RETURN 1 AS x").unwrap();
    assert_eq!(r.len(), 2);
    let r = db.execute("RETURN 1 AS x UNION RETURN 1 AS x").unwrap();
    assert_eq!(r.len(), 1);
    let r = db
        .execute(
            "UNWIND range(1, 6) AS i WITH i WHERE i % 2 = 0 \
             RETURN collect(i * i) AS sq, reduce(s = 0, x IN collect(i) | s + x) AS total, \
             [x IN collect(i) WHERE x > 2 | x] AS big",
        )
        .unwrap();
    assert_eq!(
        r.rows()[0],
        vec![
            Value::List(vec![Value::Int(4), Value::Int(16), Value::Int(36)]),
            Value::Int(12),
            Value::List(vec![Value::Int(4), Value::Int(6)]),
        ]
    );
    let r = db
        .execute(
            "MATCH (p:P) RETURN p.name, [(p)-[:KNOWS]->(f) | f.name] AS friends ORDER BY p.name",
        )
        .unwrap();
    assert_eq!(r.rows()[0][1], Value::List(vec!["Bob".into(), "Cy".into()]));
    let r = db
        .execute("MATCH (p:P) WHERE (p)-[:KNOWS]->() AND NOT (p)<-[:KNOWS]-() RETURN p.name")
        .unwrap();
    assert!(
        r.is_empty(),
        "everyone with outgoing edges also has incoming ones"
    );
    let r = db
        .execute("MATCH (p:P) WHERE size([(p)<-[:KNOWS]-(q) | q]) = 0 RETURN p.name")
        .unwrap();
    assert_eq!(strs(&r, 0), vec!["Ed"]);
}

#[test]
fn the_planner_uses_id_seeks_hash_joins_and_label_scans() {
    let db = db();
    db.execute(FRIENDS).unwrap();
    let plan = db.explain("MATCH (n) WHERE id(n) = 3 RETURN n").unwrap();
    assert!(plan.contains("NodeByIdSeek"), "{plan}");
    let plan = db
        .explain("MATCH (a:P), (b:P) WHERE a.age = b.age RETURN a.name, b.name")
        .unwrap();
    assert!(plan.contains("HashJoin"), "{plan}");
    let plan = db.explain("MATCH (a:P), (b:P) RETURN a, b").unwrap();
    assert!(plan.contains("CartesianProduct"), "{plan}");
    let plan = db
        .explain("MATCH (a:P) OPTIONAL MATCH (a)-->(b) RETURN a, b")
        .unwrap();
    assert!(plan.contains("OptionalApply"), "{plan}");
    let plan = db
        .explain("MATCH (a:P)-[:KNOWS*1..3]->(b) RETURN b")
        .unwrap();
    assert!(plan.contains("VarLengthExpand"), "{plan}");
    // The join returns the same rows as the cross product plus a filter.
    let joined = db
        .execute("MATCH (a:P), (b:P) WHERE a.age = b.age RETURN count(*)")
        .unwrap();
    let crossed = db
        .execute("MATCH (a:P), (b:P) WITH a, b WHERE a.age = b.age RETURN count(*)")
        .unwrap();
    assert_eq!(joined.rows(), crossed.rows());
    assert_eq!(
        joined.rows()[0][0],
        Value::Int(6),
        "null ages never join; 25 pairs 4 ways"
    );
}

#[test]
fn properties_hold_lists_temporal_values_points_and_mixed_types() {
    let db = db();
    db.execute(
        "CREATE (:T {xs: [1, 2, 3], names: ['a','b'], d: date('2020-02-29'), \
         t: datetime('2020-02-29T12:00:00+01:00'), dur: duration('P1DT2H'), \
         pt: point({x: 1.0, y: 2.0}), n: 1}), (:T {n: 'one'}), (:T {n: 2.5})",
    )
    .unwrap();
    let r = db
        .execute("MATCH (t:T) WHERE t.xs IS NOT NULL RETURN t.xs, t.names, toString(t.d), toString(t.t), toString(t.dur), t.pt.x, t.pt.y")
        .unwrap();
    assert_eq!(
        r.rows()[0],
        vec![
            Value::List(vec![Value::Int(1), Value::Int(2), Value::Int(3)]),
            Value::List(vec!["a".into(), "b".into()]),
            "2020-02-29".into(),
            "2020-02-29T12:00+01:00".into(),
            "P1DT2H".into(),
            Value::Float(1.0),
            Value::Float(2.0),
        ]
    );
    // One property key, three types: the chunk degrades, every value stays correct.
    let r = db
        .execute("MATCH (t:T) RETURN t.n AS n ORDER BY toString(t.n)")
        .unwrap();
    assert_eq!(r.rows()[0][0], Value::Int(1));
    assert_eq!(r.rows()[2][0], Value::from("one"));
    // Maps and nested lists are not storable.
    let err = db.execute("CREATE (:T {m: {a: 1}})").unwrap_err();
    assert_eq!(err.class(), Some("TypeError"));
    let err = db.execute("CREATE (:T {m: [[1]]})").unwrap_err();
    assert_eq!(err.class(), Some("TypeError"));
}

#[test]
fn queries_can_time_out_be_cancelled_and_are_memory_bounded() {
    let db = db();
    db.create_nodes(Some("N"), 3000).unwrap();
    let p = Params::new();
    let err = db
        .execute_with_options(
            "MATCH (a:N), (b:N), (c:N) RETURN count(*)",
            &p,
            &QueryOptions {
                timeout: Some(Duration::from_millis(50)),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::Timeout), "{err:?}");
    let token = CancelToken::new();
    token.cancel();
    let err = db
        .execute_with_options(
            "UNWIND range(1, 100000) AS i RETURN count(i)",
            &p,
            &QueryOptions {
                cancel: Some(token),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::Cancelled), "{err:?}");
    let err = db
        .execute_with_options(
            "UNWIND range(1, 2000000) AS i RETURN collect(i)",
            &p,
            &QueryOptions {
                memory_limit: Some(1 << 20),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::MemoryLimit { .. }), "{err:?}");
    let err = db
        .execute_with_options(
            "MATCH (a:N) RETURN a ORDER BY a.x",
            &p,
            &QueryOptions {
                memory_limit: Some(10_000),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::MemoryLimit { .. }), "{err:?}");
    // The database is still usable afterwards.
    assert_eq!(
        db.execute("MATCH (a:N) RETURN count(*)").unwrap().rows()[0][0],
        Value::Int(3000)
    );
    // A tuple-at-a-time path is interruptible too.
    let g = Database::open_in_memory().unwrap();
    let mut q = String::from("CREATE (n0:V)");
    for i in 1..14 {
        q.push_str(&format!(
            ", (n{i}:V), (n{}) -[:E]-> (n{i}), (n{}) -[:E]-> (n{i})",
            i - 1,
            i - 1
        ));
    }
    g.execute(&q).unwrap();
    let err = g
        .execute_with_options(
            "MATCH p = (a:V)-[:E*]-(b:V) RETURN count(p)",
            &p,
            &QueryOptions {
                timeout: Some(Duration::from_millis(100)),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Timeout | Error::MemoryLimit { .. }),
        "{err:?}"
    );
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

struct Random {
    n: usize,
    labels: Vec<&'static str>,
    out: Vec<Vec<usize>>,
    edges: Vec<(usize, usize)>,
}

fn random_graph(seed: u64, n: usize, m: usize) -> (Database, Random) {
    let mut rng = Lcg(seed);
    let db = Database::open_in_memory().unwrap();
    let labels: Vec<&'static str> = (0..n)
        .map(|_| ["A", "B", "C"][(rng.next() % 3) as usize])
        .collect();
    let mut q = String::from("CREATE ");
    for (i, l) in labels.iter().enumerate() {
        if i > 0 {
            q.push_str(", ");
        }
        q.push_str(&format!("(n{i}:{l} {{id: {i}}})"));
    }
    let mut edges = Vec::new();
    let mut out = vec![Vec::new(); n];
    for _ in 0..m {
        let (a, b) = (
            (rng.next() % n as u64) as usize,
            (rng.next() % n as u64) as usize,
        );
        edges.push((a, b));
        out[a].push(b);
        q.push_str(&format!(", (n{a})-[:R]->(n{b})"));
    }
    db.execute(&q).unwrap();
    (
        db,
        Random {
            n,
            labels,
            out,
            edges,
        },
    )
}

fn count_rows(db: &mut Database, q: &str) -> i64 {
    db.execute(q).unwrap().rows()[0][0].as_i64().unwrap()
}

#[test]
fn expansion_matches_the_edge_list_including_parallel_edges_and_loops() {
    let (mut db, g) = random_graph(7, 60, 400);
    assert_eq!(
        count_rows(&mut db, "MATCH ()-[r:R]->() RETURN count(r)"),
        g.edges.len() as i64
    );
    assert_eq!(
        count_rows(&mut db, "MATCH (a)-[:R]->(a) RETURN count(*)"),
        g.edges.iter().filter(|e| e.0 == e.1).count() as i64
    );
    // Undirected: a loop counts once, every other edge twice.
    let loops = g.edges.iter().filter(|e| e.0 == e.1).count() as i64;
    assert_eq!(
        count_rows(&mut db, "MATCH (a)-[:R]-(b) RETURN count(*)"),
        2 * (g.edges.len() as i64 - loops) + loops
    );
    // Destination label masks.
    for l in ["A", "B", "C"] {
        let want = g.edges.iter().filter(|e| g.labels[e.1] == l).count() as i64;
        assert_eq!(
            count_rows(&mut db, &format!("MATCH (:A)-[:R]->(:{l}) RETURN count(*)"))
                + count_rows(&mut db, &format!("MATCH (:B)-[:R]->(:{l}) RETURN count(*)"))
                + count_rows(&mut db, &format!("MATCH (:C)-[:R]->(:{l}) RETURN count(*)")),
            want
        );
    }
    // Two hops: relationship-distinct walks.
    let mut two = 0i64;
    for (i, &(a, b)) in g.edges.iter().enumerate() {
        for (j, &(c, _)) in g.edges.iter().enumerate() {
            if b == c && i != j {
                two += 1;
            }
        }
        let _ = a;
    }
    assert_eq!(
        count_rows(&mut db, "MATCH ()-[r1:R]->()-[r2:R]->() RETURN count(*)"),
        two
    );
}

#[test]
fn bounded_variable_length_and_shortest_paths_match_oracles() {
    let (mut db, g) = random_graph(11, 40, 90);
    // Walks without repeated edges of length 1..=3 from node 0, counted by brute force.
    fn walks(
        g: &Random,
        at: usize,
        used: &mut Vec<usize>,
        depth: usize,
        max: usize,
        count: &mut i64,
    ) {
        if depth >= max {
            return;
        }
        for (ei, &(a, b)) in g.edges.iter().enumerate() {
            if a == at && !used.contains(&ei) {
                *count += 1;
                used.push(ei);
                walks(g, b, used, depth + 1, max, count);
                used.pop();
            }
        }
    }
    let mut want = 0;
    walks(&g, 0, &mut Vec::new(), 0, 3, &mut want);
    assert_eq!(
        count_rows(&mut db, "MATCH (a {id: 0})-[:R*1..3]->(b) RETURN count(*)"),
        want
    );
    // BFS distances.
    let mut dist = vec![None; g.n];
    dist[0] = Some(0);
    let mut q = VecDeque::from([0usize]);
    while let Some(u) = q.pop_front() {
        for &v in &g.out[u] {
            if dist[v].is_none() {
                dist[v] = Some(dist[u].unwrap() + 1);
                q.push_back(v);
            }
        }
    }
    let r = db
        .execute("MATCH (a {id: 0}), (b) WHERE b.id <> 0 MATCH p = shortestPath((a)-[:R*]->(b)) RETURN b.id, length(p) ORDER BY b.id")
        .unwrap();
    let got: BTreeMap<i64, i64> = r
        .rows()
        .iter()
        .map(|row| (row[0].as_i64().unwrap(), row[1].as_i64().unwrap()))
        .collect();
    let want: BTreeMap<i64, i64> = (1..g.n)
        .filter_map(|v| dist[v].map(|d| (v as i64, d)))
        .collect();
    assert_eq!(got, want);
}

#[test]
fn grouping_and_sorting_match_a_hash_map_oracle() {
    let (db, g) = random_graph(3, 80, 300);
    let mut deg: HashMap<usize, i64> = HashMap::new();
    for &(a, _) in &g.edges {
        *deg.entry(a).or_default() += 1;
    }
    let r = db
        .execute("MATCH (a)-[:R]->() RETURN a.id AS id, count(*) AS d ORDER BY d DESC, id ASC")
        .unwrap();
    let mut want: Vec<(i64, i64)> = deg.iter().map(|(k, v)| (*k as i64, *v)).collect();
    want.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
    let got: Vec<(i64, i64)> = r
        .rows()
        .iter()
        .map(|row| (row[0].as_i64().unwrap(), row[1].as_i64().unwrap()))
        .collect();
    assert_eq!(got, want);
    // Top-k returns exactly the first k rows of the full order.
    let r = db
        .execute("MATCH (a)-[:R]->() RETURN a.id AS id, count(*) AS d ORDER BY d DESC, id ASC SKIP 2 LIMIT 5")
        .unwrap();
    let got: Vec<(i64, i64)> = r
        .rows()
        .iter()
        .map(|row| (row[0].as_i64().unwrap(), row[1].as_i64().unwrap()))
        .collect();
    assert_eq!(got, want[2..7].to_vec());
    let r = db
        .execute("MATCH (a)-[:R]->(b) RETURN DISTINCT a.id, b.id")
        .unwrap();
    let distinct: BTreeSet<(usize, usize)> = g.edges.iter().copied().collect();
    assert_eq!(r.len(), distinct.len());
}

// ---- a small LDBC SNB-shaped dataset with oracle answers --------------------------------------

struct Snb {
    persons: Vec<(String, i64)>,
    knows: Vec<(usize, usize)>,
    /// (creator, creation date, id)
    posts: Vec<(usize, i64, i64)>,
    /// (post index, tag)
    tags: Vec<(usize, usize)>,
}

fn snb(db: &mut Database) -> Snb {
    let mut rng = Lcg(2024);
    let persons: Vec<(String, i64)> = (0..50)
        .map(|i| (format!("P{}", i % 17), 1980 + (rng.next() % 30) as i64))
        .collect();
    let mut knows = BTreeSet::new();
    while knows.len() < 120 {
        let (a, b) = ((rng.next() % 50) as usize, (rng.next() % 50) as usize);
        if a != b && !knows.contains(&(b, a)) {
            knows.insert((a, b));
        }
    }
    let knows: Vec<(usize, usize)> = knows.into_iter().collect();
    let posts: Vec<(usize, i64, i64)> = (0..200)
        .map(|i| {
            (
                (rng.next() % 50) as usize,
                1_000 + (rng.next() % 5_000) as i64,
                i as i64,
            )
        })
        .collect();
    let tags: Vec<(usize, usize)> = (0..200)
        .flat_map(|p| (0..(rng.next() % 3) as usize).map(move |t| (p, (p + t * 7) % 12)))
        .collect();
    let mut q = String::from("CREATE ");
    let mut first = true;
    let mut add = |s: String| {
        if !first {
            q.push_str(", ");
        }
        first = false;
        q.push_str(&s);
    };
    for (i, (name, born)) in persons.iter().enumerate() {
        add(format!(
            "(p{i}:Person {{id: {i}, firstName: '{name}', birthYear: {born}}})"
        ));
    }
    for t in 0..12 {
        add(format!("(t{t}:Tag {{name: 'tag{t}'}})"));
    }
    for (a, b) in &knows {
        add(format!("(p{a})-[:KNOWS]->(p{b})"));
    }
    for (i, (c, date, id)) in posts.iter().enumerate() {
        add(format!(
            "(m{i}:Post:Message {{id: {id}, creationDate: {date}}})"
        ));
        add(format!("(m{i})-[:HAS_CREATOR]->(p{c})"));
    }
    for (p, t) in &tags {
        add(format!("(m{p})-[:HAS_TAG]->(t{t})"));
    }
    drop(add);
    db.execute(&q).unwrap();
    Snb {
        persons,
        knows,
        posts,
        tags,
    }
}

#[test]
fn ldbc_snb_shaped_reads_match_the_oracle() {
    let mut db = db();
    let s = snb(&mut db);
    let friends = |p: usize| -> BTreeSet<usize> {
        s.knows
            .iter()
            .filter_map(|&(a, b)| {
                if a == p {
                    Some(b)
                } else if b == p {
                    Some(a)
                } else {
                    None
                }
            })
            .collect()
    };
    // IS1: person profile.
    let r = db
        .execute("MATCH (n:Person {id: 7}) RETURN n.firstName, n.birthYear")
        .unwrap();
    assert_eq!(r.rows()[0][0], Value::from(s.persons[7].0.as_str()));
    assert_eq!(r.rows()[0][1], Value::Int(s.persons[7].1));
    // IS2: the ten most recent messages of a person (ties broken by id).
    for p in [3usize, 11, 42] {
        let r = db
            .execute(&format!(
                "MATCH (:Person {{id: {p}}})<-[:HAS_CREATOR]-(m:Message) \
                 RETURN m.id AS id, m.creationDate AS d ORDER BY d DESC, id ASC LIMIT 10"
            ))
            .unwrap();
        let mut want: Vec<(i64, i64)> = s
            .posts
            .iter()
            .filter(|x| x.0 == p)
            .map(|x| (x.2, x.1))
            .collect();
        want.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        want.truncate(10);
        let got: Vec<(i64, i64)> = r
            .rows()
            .iter()
            .map(|row| (row[0].as_i64().unwrap(), row[1].as_i64().unwrap()))
            .collect();
        assert_eq!(got, want, "person {p}");
    }
    // IS3: friends of a person.
    let r = db
        .execute("MATCH (:Person {id: 5})-[:KNOWS]-(f:Person) RETURN f.id ORDER BY f.id")
        .unwrap();
    assert_eq!(
        ints(&r, 0),
        friends(5).into_iter().map(|x| x as i64).collect::<Vec<_>>()
    );
    // IC1-like: people within three KNOWS steps with a given first name.
    let r = db
        .execute(
            "MATCH (p:Person {id: 0}), (o:Person {firstName: 'P3'}) WHERE o.id <> 0 \
             MATCH path = shortestPath((p)-[:KNOWS*1..3]-(o)) \
             RETURN o.id AS id, length(path) AS dist ORDER BY dist, id",
        )
        .unwrap();
    let mut dist: HashMap<usize, i64> = HashMap::from([(0, 0)]);
    let mut q = VecDeque::from([0usize]);
    while let Some(u) = q.pop_front() {
        if dist[&u] == 3 {
            continue;
        }
        for v in friends(u) {
            if !dist.contains_key(&v) {
                dist.insert(v, dist[&u] + 1);
                q.push_back(v);
            }
        }
    }
    let mut want: Vec<(i64, i64)> = dist
        .iter()
        .filter(|(k, _)| **k != 0 && s.persons[**k].0 == "P3")
        .map(|(&k, &d)| (k as i64, d))
        .collect();
    want.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    let got: Vec<(i64, i64)> = r
        .rows()
        .iter()
        .map(|row| (row[0].as_i64().unwrap(), row[1].as_i64().unwrap()))
        .collect();
    assert_eq!(got, want);
    // IC2-like: recent messages by friends before a date.
    let r = db
        .execute(
            "MATCH (:Person {id: 9})-[:KNOWS]-(f:Person)<-[:HAS_CREATOR]-(m:Message) \
             WHERE m.creationDate < 4000 \
             RETURN f.id AS fid, m.id AS mid, m.creationDate AS d ORDER BY d DESC, mid ASC LIMIT 20",
        )
        .unwrap();
    let fs = friends(9);
    let mut want: Vec<(i64, i64, i64)> = s
        .posts
        .iter()
        .filter(|x| fs.contains(&x.0) && x.1 < 4000)
        .map(|x| (x.0 as i64, x.2, x.1))
        .collect();
    want.sort_by(|a, b| b.2.cmp(&a.2).then(a.1.cmp(&b.1)));
    want.truncate(20);
    let got: Vec<(i64, i64, i64)> = r
        .rows()
        .iter()
        .map(|row| {
            (
                row[0].as_i64().unwrap(),
                row[1].as_i64().unwrap(),
                row[2].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(got, want);
    // IC6-like: tags co-occurring with a tag on posts of friends and friends of friends.
    let r = db
        .execute(
            "MATCH (:Person {id: 1})-[:KNOWS*1..2]-(f:Person)<-[:HAS_CREATOR]-(m:Message)-[:HAS_TAG]->(t:Tag) \
             WITH DISTINCT f, m, t RETURN t.name AS tag, count(m) AS posts ORDER BY posts DESC, tag ASC",
        )
        .unwrap();
    let mut reach: BTreeSet<usize> = friends(1);
    for f in friends(1) {
        reach.extend(friends(f));
    }
    reach.remove(&1);
    let mut want: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for &(p, t) in &s.tags {
        if reach.contains(&s.posts[p].0) {
            want.entry(t).or_default().insert(p);
        }
    }
    let mut want: Vec<(String, i64)> = want
        .into_iter()
        .map(|(t, ps)| (format!("tag{t}"), ps.len() as i64))
        .collect();
    want.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let got: Vec<(String, i64)> = r
        .rows()
        .iter()
        .map(|row| {
            (
                row[0].as_str().unwrap().to_string(),
                row[1].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(got, want);
}
