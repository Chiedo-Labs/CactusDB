//! The optimizer must never change a query's result.
//!
//! Random multigraphs (parallel edges, self loops, missing properties, mixed value types) and
//! randomly generated patterns run twice: with the optimizer and indexes, and with the optimizer
//! off. Results are compared as multisets.

use cactusdb_graph::{Config, Database, OptConfig};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len() as u64) as usize]
    }
}

const LABELS: [&str; 3] = ["A", "B", "C"];
const TYPES: [&str; 3] = ["R", "S", "T"];
const WORDS: [&str; 5] = ["ant", "apple", "bee", "cat", "cow"];

fn build(optimized: bool) -> Database {
    let cfg = Config {
        optimizer: OptConfig {
            enabled: optimized,
            ..OptConfig::default()
        },
        // The baseline also runs without literal parameterization and without a plan cache.
        parameterize_literals: optimized,
        plan_cache_size: if optimized { 512 } else { 0 },
        ..Config::default()
    };
    Database::with_config(cfg).unwrap()
}

fn populate(dbs: &[&Database], seed: u64) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let n = 40 + rng.below(40);
    let mut stmts: Vec<String> = Vec::new();
    for i in 0..n {
        let mut labels = String::new();
        for l in LABELS {
            if rng.chance(45) {
                labels.push(':');
                labels.push_str(l);
            }
        }
        let mut props = vec![format!("id: {i}")];
        if rng.chance(85) {
            props.push(format!("x: {}", rng.below(10)));
        }
        if rng.chance(70) {
            props.push(format!("s: '{}'", rng.pick(&WORDS)));
        }
        if rng.chance(10) {
            props.push(format!("x2: {}.5", rng.below(5)));
        }
        stmts.push(format!("CREATE ({labels} {{{}}})", props.join(", ")));
    }
    let edges = n * 2 + rng.below(n);
    for _ in 0..edges {
        let (a, b) = (rng.below(n), rng.below(n));
        let t = rng.pick(&TYPES);
        let w = if rng.chance(30) {
            format!(" {{w: {}}}", rng.below(5))
        } else {
            String::new()
        };
        stmts.push(format!(
            "MATCH (a {{id: {a}}}), (b {{id: {b}}}) CREATE (a)-[:{t}{w}]->(b)"
        ));
    }
    for db in dbs {
        for s in &stmts {
            db.execute(s).unwrap();
        }
        db.execute("CREATE INDEX FOR (n:A) ON (n.x)").unwrap();
        db.execute("CREATE INDEX FOR (n:B) ON (n.s)").unwrap();
        db.execute("CREATE INDEX FOR (n:A) ON (n.x, n.s)").unwrap();
        db.execute("CREATE HASH INDEX FOR (n:C) ON (n.x)").unwrap();
        db.execute("CREATE INDEX FOR (n:C) ON (n.id)").unwrap();
    }
}

fn node_pat(rng: &mut Rng, var: &str, with_props: bool) -> String {
    let mut s = format!("({var}");
    if rng.chance(55) {
        s.push(':');
        // s.push_str(*rng.pick(&LABELS[..]));
        s.push_str(rng.pick::<&str>(&LABELS[..]));
    }
    if with_props && rng.chance(25) {
        match rng.below(3) {
            0 => s.push_str(&format!(" {{x: {}}}", rng.below(10))),
            1 => s.push_str(&format!(" {{s: '{}'}}", rng.pick(&WORDS))),
            _ => s.push_str(&format!(" {{id: {}}}", rng.below(60))),
        }
    }
    s.push(')');
    s
}

fn rel_pat(rng: &mut Rng, var: &str, allow_var: bool) -> (String, bool) {
    let mut inner = var.to_string();
    if rng.chance(70) {
        inner.push(':');
        inner.push_str(rng.pick::<&str>(&TYPES[..]));
        if rng.chance(20) {
            inner.push('|');
            inner.push_str(rng.pick::<&str>(&TYPES[..]));
        }
    }
    let is_var = allow_var && rng.chance(12);
    if is_var {
        inner.push_str(&format!("*{}..{}", rng.below(2), 1 + rng.below(2)));
    }
    (
        match rng.below(3) {
            0 => format!("-[{inner}]->"),
            1 => format!("<-[{inner}]-"),
            _ => format!("-[{inner}]-"),
        },
        is_var,
    )
}

fn predicate(rng: &mut Rng, vars: &[String]) -> String {
    let v = rng.pick(vars).clone();
    let w = rng.pick(vars).clone();
    match rng.below(12) {
        0 => format!("{v}.x = {}", rng.below(10)),
        1 => format!("{v}.x > {}", rng.below(10)),
        2 => format!(
            "{v}.x <= {} AND {v}.x >= {}",
            3 + rng.below(6),
            rng.below(4)
        ),
        3 => format!(
            "{v}.s STARTS WITH '{}'",
            ["a", "b", "c", "ap"][rng.below(4) as usize]
        ),
        4 => format!(
            "{v}.x IN [{}, {}, {}]",
            rng.below(10),
            rng.below(10),
            rng.below(10)
        ),
        5 => format!("{v}.x IS NOT NULL"),
        6 => format!("{v}.s = '{}'", rng.pick(&WORDS)),
        7 => format!("{v}.x = {w}.x"),
        8 => format!("NOT ({v}.x = {})", rng.below(10)),
        9 => format!("({v}.x = {} OR {w}.x = {})", rng.below(10), rng.below(10)),
        10 => format!("id({v}) < {}", rng.below(80)),
        _ => format!("{v}.x2 > {}.0 OR {v}.x < 3", rng.below(5)),
    }
}

fn gen_query(rng: &mut Rng) -> String {
    let hops = 1 + rng.below(4) as usize;
    let mut node_vars: Vec<String> = (0..=hops).map(|i| format!("n{i}")).collect();
    let mut rel_vars: Vec<String> = Vec::new();
    let mut path = String::new();
    let mut returns: Vec<String> = Vec::new();
    // Optionally close a cycle by reusing the first variable at the end.
    let cycle = hops >= 2 && rng.chance(20);
    if cycle {
        node_vars[hops] = node_vars[0].clone();
    }
    // Optionally split the pattern in two parts sharing a node.
    let split = if hops >= 2 && rng.chance(30) {
        Some(1 + rng.below(hops as u64 - 1) as usize)
    } else {
        None
    };
    let mut parts: Vec<String> = vec![String::new()];
    let mut declared: Vec<String> = Vec::new();
    for (i, var) in node_vars.iter().enumerate() {
        let first_mention = !declared.contains(var);
        let np = if first_mention {
            node_pat(rng, var, true)
        } else {
            format!("({var})")
        };
        declared.push(var.clone());
        if split == Some(i) && i > 0 {
            // end the first part at node i, start the second at the same node
            parts.last_mut().unwrap().push_str(&np);
            parts.push(format!("({var})"));
        } else {
            parts.last_mut().unwrap().push_str(&np);
        }
        if i < hops {
            let rv = format!("r{i}");
            let (rp, is_var) = rel_pat(rng, &rv, true);
            parts.last_mut().unwrap().push_str(&rp);
            if !is_var {
                rel_vars.push(rv);
            } else {
                returns.push(format!("size({rv})"));
            }
        }
    }
    let named = rng.chance(20) && parts.len() == 1;
    if named {
        path = "p = ".to_string();
        returns.push("length(p)".into());
    }
    let two_clauses = parts.len() == 2 && rng.chance(50);
    let mut q = String::new();
    if two_clauses {
        q.push_str(&format!("MATCH {}{} MATCH {}", path, parts[0], parts[1]));
    } else {
        q.push_str(&format!("MATCH {}{}", path, parts.join(", ")));
    }
    let mut uniq_vars = node_vars.clone();
    uniq_vars.sort();
    uniq_vars.dedup();
    if rng.chance(75) {
        let k = 1 + rng.below(3);
        let preds: Vec<String> = (0..k).map(|_| predicate(rng, &uniq_vars)).collect();
        q.push_str(&format!(" WHERE {}", preds.join(" AND ")));
    }
    if rng.chance(15) {
        let v = rng.pick(&uniq_vars).clone();
        q.push_str(&format!(
            " OPTIONAL MATCH ({v})-[o:{}]->(z) ",
            rng.pick(&TYPES)
        ));
        returns.push("id(z)".into());
    }
    let mut cols: Vec<String> = uniq_vars.iter().map(|v| format!("id({v})")).collect();
    cols.extend(rel_vars.iter().map(|r| format!("id({r})")));
    cols.extend(returns);
    let shape = rng.below(5);
    match shape {
        0 => q.push_str(" RETURN count(*) AS c"),
        1 => q.push_str(&format!(
            " RETURN DISTINCT {}",
            cols[..cols.len().min(2)].join(", ")
        )),
        2 => q.push_str(&format!(" RETURN {}, count(*) AS c", cols[0])),
        3 => q.push_str(&format!(
            " WITH {} AS a, {} AS b RETURN a, b",
            cols[0],
            cols.last().unwrap()
        )),
        _ => q.push_str(&format!(" RETURN {}", cols.join(", "))),
    }
    q
}

fn rows(db: &Database, q: &str) -> Result<Vec<String>, String> {
    match db.execute(q) {
        Ok(r) => {
            let mut v: Vec<String> = r.rows().iter().map(|row| format!("{row:?}")).collect();
            v.sort();
            Ok(v)
        }
        Err(e) => Err(e.class().unwrap_or("error").to_string()),
    }
}

#[test]
fn optimized_and_unoptimized_plans_agree_on_random_patterns() {
    let mut checked = 0;
    let mut replanned = 0;
    let mut non_empty = 0;
    let mut errors = 0;
    for seed in 1..=4u64 {
        let mut rng = Rng(seed * 7919 + 13);
        let on = build(true);
        let off = build(false);
        populate(&[&on, &off], seed);
        for _ in 0..180 {
            let q = gen_query(&mut rng);
            let (a, b) = (rows(&on, &q), rows(&off, &q));
            assert_eq!(
                a,
                b,
                "seed {seed}\n{q}\n{}",
                on.explain(&q).unwrap_or_default()
            );
            checked += 1;
            match &a {
                Ok(v) if v.iter().any(|r| r != "[Int(0)]") && !v.is_empty() => non_empty += 1,
                Err(_) => errors += 1,
                _ => {}
            }
            if on
                .optimizer_trace(&q)
                .map(|t| {
                    t.iter()
                        .any(|l| l.starts_with("re-planned") || l.starts_with("index seek"))
                })
                .unwrap_or(false)
            {
                replanned += 1;
            }
        }
    }
    assert!(checked >= 700);
    assert!(
        non_empty * 100 >= checked * 40,
        "too few queries returned rows to be a meaningful check: {non_empty}/{checked}"
    );
    assert!(
        errors * 100 <= checked * 5,
        "too many errors: {errors}/{checked}"
    );
    eprintln!(
        "differential: {checked} queries, {non_empty} with rows, {errors} errors, {replanned} re-planned"
    );
    assert!(
        replanned > 50,
        "the optimizer should have changed plans for a good share of queries, changed {replanned}/{checked}"
    );
}

#[test]
fn writes_and_merges_with_indexes_match_the_unoptimized_engine() {
    let on = build(true);
    let off = build(false);
    populate(&[&on, &off], 77);
    let stmts = [
        "MATCH (n:A) WHERE n.x = 3 SET n.hit = true",
        "MATCH (n:A {x: 4}) SET n.x = 5",
        "MATCH (n:B) WHERE n.s STARTS WITH 'a' REMOVE n.s",
        "MERGE (n:A {x: 99, s: 'new'}) ON CREATE SET n.made = 1 ON MATCH SET n.found = 1",
        "MERGE (n:A {x: 99, s: 'new'}) ON CREATE SET n.made = 1 ON MATCH SET n.found = 1",
        "MATCH (n:C) WHERE n.id < 5 DETACH DELETE n",
        "MATCH (a:A)-[:R]->(b:B) WHERE a.x = b.x MERGE (a)-[:LINK]->(b)",
        "MATCH (n:A) WHERE n.x IN [1, 2] SET n:B",
        "MATCH (n:B) WHERE n.x > 7 REMOVE n:B",
    ];
    for s in stmts {
        let (a, b) = (
            on.execute(s).map(|r| r.stats()),
            off.execute(s).map(|r| r.stats()),
        );
        assert_eq!(
            a.as_ref().map_err(|e| e.class()),
            b.as_ref().map_err(|e| e.class()),
            "{s}"
        );
        if let (Ok(a), Ok(b)) = (a, b) {
            assert_eq!(
                (
                    a.nodes_created,
                    a.relationships_created,
                    a.properties_set,
                    a.nodes_deleted,
                    a.labels_added
                ),
                (
                    b.nodes_created,
                    b.relationships_created,
                    b.properties_set,
                    b.nodes_deleted,
                    b.labels_added
                ),
                "{s}"
            );
        }
    }
    let check = [
        "MATCH (n) RETURN count(n)",
        "MATCH (n:A) WHERE n.x = 3 RETURN count(n)",
        "MATCH (n:A) WHERE n.x = 5 RETURN count(n)",
        "MATCH (n:B) RETURN count(n), count(n.s)",
        "MATCH ()-[r:LINK]->() RETURN count(r)",
        "MATCH (n:A) WHERE n.x = 99 RETURN n.made, n.found",
        "MATCH (n:B) WHERE n.x IN [1, 2] RETURN count(n)",
    ];
    for q in check {
        assert_eq!(rows(&on, q), rows(&off, q), "{q}");
    }
}
