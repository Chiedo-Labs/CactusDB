//! The `optimizer` suite: what the optimizer and the indexes buy.
//!
//! Every workload runs the same query twice, on identical graphs, in two configurations, and
//! reports the *ratio* of their medians. Ratios survive noisy and differently sized CI machines
//! where absolute times do not, so `scripts/bench-check.py` gates on them
//! (`bench/baselines/optimizer.json`), while the absolute numbers go into the archived JSON for
//! trend charts.
//!
//! * `naive`: the optimizer off: the plan is a literal left-to-right translation of the query.
//! * `optimized`: the default: statistics, pattern re-planning, index seeks.
//!
//! As everywhere in this harness, both configurations must return the same rows before any time
//! is recorded.

use std::fmt::Write as _;
use std::io::Write as _;
use std::time::{Duration, Instant};

use cactusdb_graph::{Config, Database, OptConfig, Params, Value};

use crate::graphgen::{Rng, skewed_edges};

pub(crate) struct Options {
    pub people: u64,
    pub iters: usize,
    pub json: Option<String>,
}

impl Options {
    pub(crate) fn parse(args: &[String]) -> Result<Self, String> {
        let mut o = Options {
            people: 100_000,
            iters: 60,
            json: None,
        };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let mut value = |name: &str| -> Result<String, String> {
                it.next()
                    .cloned()
                    .ok_or_else(|| format!("{name} needs a value"))
            };
            match a.as_str() {
                "--smoke" => {
                    o.people = 20_000;
                    o.iters = 25;
                }
                "--people" => {
                    o.people = value("--people")?
                        .parse()
                        .map_err(|e| format!("--people: {e}"))?
                }
                "--iters" => {
                    o.iters = value("--iters")?
                        .parse()
                        .map_err(|e| format!("--iters: {e}"))?
                }
                "--json" => o.json = Some(value("--json")?),
                other => {
                    return Err(format!(
                        "unknown option {other:?}; supported: --smoke --people --iters --json"
                    ));
                }
            }
        }
        Ok(o)
    }
}

fn e<T: std::fmt::Display>(x: T) -> String {
    x.to_string()
}

const CITIES: u64 = 100;

/// `people` persons (id, age, name, city), 100 cities, a LIVES_IN edge per person and about three
/// skewed KNOWS edges per person.
fn build(people: u64, cfg: Config) -> Result<Database, String> {
    let db = Database::with_config(cfg).map_err(e)?;
    db.create_nodes(Some("Person"), people).map_err(e)?;
    db.create_nodes(Some("City"), CITIES).map_err(e)?;
    // Node ids are dense: persons first, then cities. `id(n) = i` is an O(1) lookup in every
    // configuration, so loading does not depend on what is being measured.
    db.execute(&format!(
        "UNWIND range(0, {}) AS i MATCH (n) WHERE id(n) = i \
         SET n.id = i, n.age = i % 80, n.name = 'p' + toString(i), n.city = i % {CITIES}",
        people - 1
    ))
    .map_err(e)?;
    db.execute(&format!(
        "UNWIND range(0, {}) AS i MATCH (n) WHERE id(n) = {people} + i \
         SET n.id = i, n.name = 'c' + toString(i)",
        CITIES - 1
    ))
    .map_err(e)?;
    let lives: Vec<(u64, u64)> = (0..people).map(|p| (p, people + p % CITIES)).collect();
    db.create_relationships("LIVES_IN", &lives).map_err(e)?;
    db.create_relationships("KNOWS", &skewed_edges(people, 3, 11))
        .map_err(e)?;
    if db.node_count() != people + CITIES || db.relationship_count() != people * 4 {
        return Err("graph build verification failed".into());
    }
    for ddl in [
        "CREATE INDEX FOR (n:Person) ON (n.id)",
        "CREATE INDEX FOR (n:City) ON (n.name)",
    ] {
        db.execute(ddl).map_err(e)?;
    }
    Ok(db)
}

fn cfg(optimized: bool) -> Config {
    Config {
        optimizer: OptConfig {
            enabled: optimized,
            ..OptConfig::default()
        },
        ..Config::default()
    }
}

fn p(pairs: &[(&str, Value)]) -> Params {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

struct Workload<'a> {
    name: &'a str,
    what: &'a str,
    query: &'a str,
    /// Parameter sets, cycled through; the same sequence runs in both configurations.
    params: Vec<Params>,
}

struct Outcome {
    name: String,
    what: String,
    naive_ms: f64,
    optimized_ms: f64,
    rows: usize,
}

fn median(mut v: Vec<Duration>) -> f64 {
    v.sort();
    v[v.len() / 2].as_secs_f64() * 1e3
}

fn run_one(db: &Database, w: &Workload<'_>, iters: usize) -> Result<(f64, Vec<String>), String> {
    // Verification pass: the rows of every parameter set, as strings.
    let mut seen = Vec::new();
    for ps in &w.params {
        let r = db.execute_with_params(w.query, ps).map_err(e)?;
        let mut rows: Vec<String> = r.rows().iter().map(|r| format!("{r:?}")).collect();
        rows.sort();
        seen.push(rows.join("|"));
    }
    for i in 0..3 {
        db.execute_with_params(w.query, &w.params[i % w.params.len()])
            .map_err(e)?;
    }
    let mut times = Vec::with_capacity(iters);
    for i in 0..iters {
        let t = Instant::now();
        db.execute_with_params(w.query, &w.params[i % w.params.len()])
            .map_err(e)?;
        times.push(t.elapsed());
    }
    Ok((median(times), seen))
}

fn compare(
    naive: &Database,
    opt: &Database,
    w: &Workload<'_>,
    iters: usize,
) -> Result<Outcome, String> {
    let (naive_ms, a) = run_one(naive, w, iters.max(5) / 5)?; // the slow side gets fewer reps
    let (optimized_ms, b) = run_one(opt, w, iters)?;
    if a != b {
        return Err(format!(
            "{}: the configurations disagree\n  naive:     {a:?}\n  optimized: {b:?}",
            w.name
        ));
    }
    let rows = a.iter().map(|s| s.split('|').count()).sum();
    Ok(Outcome {
        name: w.name.into(),
        what: w.what.into(),
        naive_ms,
        optimized_ms,
        rows,
    })
}

pub(crate) fn run(o: &Options) -> Result<(), String> {
    let hw = crate::hw::detect();
    eprintln!(
        "optimizer | {} | {} | {} logical cpus | {} people | compact GraphBLAS builds are for smoke tests only",
        hw.os, hw.cpu_model, hw.logical_cpus, o.people
    );
    let n = o.people;
    let t = Instant::now();
    let naive = build(n, cfg(false))?;
    let opt = build(n, cfg(true))?;
    eprintln!("built two graphs in {:.1}s", t.elapsed().as_secs_f64());

    let mut rng = Rng::new(5);
    let ids: Vec<i64> = (0..16).map(|_| (rng.next_u64() % n) as i64).collect();
    let int_params = |name: &'static str| -> Vec<Params> {
        ids.iter().map(|&i| p(&[(name, Value::Int(i))])).collect()
    };
    let range_params: Vec<Params> = ids
        .iter()
        .map(|&i| p(&[("lo", Value::Int(i)), ("hi", Value::Int(i + 50))]))
        .collect();
    let city_params: Vec<Params> = (0..8)
        .map(|c| {
            p(&[(
                "name",
                Value::String(format!("c{}", c * 11 % CITIES as i64)),
            )])
        })
        .collect();

    let workloads = vec![
        Workload {
            name: "point_lookup",
            what: "equality lookup of one person by an indexed id",
            query: "MATCH (p:Person) WHERE p.id = $id RETURN p.name",
            params: int_params("id"),
        },
        Workload {
            name: "range_lookup",
            what: "50 consecutive ids by an indexed range",
            query: "MATCH (p:Person) WHERE p.id >= $lo AND p.id < $hi RETURN count(p) AS c",
            params: range_params,
        },
        Workload {
            name: "start_node",
            what: "people of one city: start from the indexed city, walk the edge backwards",
            query: "MATCH (p:Person)-[:LIVES_IN]->(c:City {name: $name}) RETURN count(p) AS c",
            params: city_params,
        },
        Workload {
            name: "reversed_start",
            what: "who knows one indexed person: seek the target, expand backwards",
            query: "MATCH (a:Person)-[:KNOWS]->(b:Person {id: $id}) RETURN count(a) AS c",
            params: int_params("id"),
        },
        Workload {
            name: "join_on_selective_end",
            what: "two hops ending at one indexed person",
            query: "MATCH (a:Person)-[:KNOWS]->(m)-[:KNOWS]->(z:Person {id: $id}) RETURN count(a) AS c",
            params: int_params("id"),
        },
    ];
    let mut outcomes = Vec::new();
    for w in &workloads {
        outcomes.push(compare(&naive, &opt, w, o.iters)?);
    }

    // Expansion mode: the same optimized plan with and without the row-by-row small-frontier
    // path.
    let batch_only = build(
        n,
        Config {
            optimizer: OptConfig {
                expand_mode: false,
                ..OptConfig::default()
            },
            ..Config::default()
        },
    )?;
    let w = Workload {
        name: "small_frontier_expand",
        what: "3 hops from one indexed person: row by row vs matrix products",
        query: "MATCH (a:Person {id: $id})-[:KNOWS]->(b)-[:KNOWS]->(c)-[:KNOWS]->(d) RETURN count(d) AS c",
        params: int_params("id"),
    };
    outcomes.push(compare(&batch_only, &opt, &w, o.iters)?);
    drop(batch_only);

    // The plan cache: a trivial query, so planning dominates.
    let uncached = Database::with_config(Config {
        plan_cache_size: 0,
        parameterize_literals: false,
        ..Config::default()
    })
    .map_err(e)?;
    uncached.create_nodes(Some("Person"), 10).map_err(e)?;
    uncached
        .execute("MATCH (n:Person) WHERE id(n) < 10 SET n.id = id(n)")
        .map_err(e)?;
    let cached = Database::open_in_memory().map_err(e)?;
    cached.create_nodes(Some("Person"), 10).map_err(e)?;
    cached
        .execute("MATCH (n:Person) WHERE id(n) < 10 SET n.id = id(n)")
        .map_err(e)?;
    let w = Workload {
        name: "plan_cache",
        what: "a small query, with and without the plan cache (planning dominates)",
        query: "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.id = $id AND b.id > 3 RETURN count(b) AS c",
        params: (0..8).map(|i| p(&[("id", Value::Int(i))])).collect(),
    };
    outcomes.push(compare(&uncached, &cached, &w, o.iters * 20)?);

    // Index maintenance: bulk load with and without an index on the loaded property.
    let load = |indexed: bool| -> Result<f64, String> {
        let db = Database::open_in_memory().map_err(e)?;
        if indexed {
            db.execute("CREATE INDEX FOR (n:Tmp) ON (n.k)").map_err(e)?;
        }
        let t = Instant::now();
        db.execute("UNWIND range(1, 20000) AS i CREATE (:Tmp {k: i, s: 'x'})")
            .map_err(e)?;
        let ms = t.elapsed().as_secs_f64() * 1e3;
        if db.node_count() != 20_000 {
            return Err("load verification failed".into());
        }
        Ok(ms)
    };
    let (mut plain, mut indexed) = (Vec::new(), Vec::new());
    for _ in 0..5 {
        plain.push(load(false)?);
        indexed.push(load(true)?);
    }
    plain.sort_by(f64::total_cmp);
    indexed.sort_by(f64::total_cmp);
    let maintenance = (plain[2], indexed[2]);

    let mut json = String::new();
    eprintln!(
        "\n{:<24} {:>12} {:>14} {:>9}  what",
        "workload", "naive ms", "optimized ms", "speedup"
    );
    for r in &outcomes {
        let speedup = r.naive_ms / r.optimized_ms.max(1e-6);
        eprintln!(
            "{:<24} {:>12.3} {:>14.3} {:>8.1}x  {}",
            r.name, r.naive_ms, r.optimized_ms, speedup, r.what
        );
        let _ = writeln!(
            json,
            "{{\"suite\":\"optimizer\",\"name\":\"{}\",\"people\":{},\"naive_ms\":{:.4},\"optimized_ms\":{:.4},\"speedup\":{:.2},\"verified_rows\":{}}}",
            r.name, n, r.naive_ms, r.optimized_ms, speedup, r.rows
        );
    }
    let overhead = maintenance.1 / maintenance.0.max(1e-6);
    eprintln!(
        "{:<24} {:>12.3} {:>14.3} {:>8.2}x  bulk-loading 20000 nodes: without and with an index",
        "index_maintenance", maintenance.0, maintenance.1, overhead
    );
    let _ = writeln!(
        json,
        "{{\"suite\":\"optimizer\",\"name\":\"index_maintenance\",\"plain_ms\":{:.4},\"indexed_ms\":{:.4},\"overhead\":{:.3}}}",
        maintenance.0, maintenance.1, overhead
    );
    match &o.json {
        Some(path) => std::fs::File::create(path)
            .and_then(|mut f| f.write_all(json.as_bytes()))
            .map_err(e)?,
        None => print!("{json}"),
    }
    Ok(())
}
