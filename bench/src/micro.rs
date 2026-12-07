//! The `micro` suite: parser, matrix kernels, and engine traversals.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::time::Instant;

use cactusdb_graph::{Config, Database, Params, Value};
use cactusdb_matrix::{Matrix, Semiring, mxm};

use crate::graphgen::{Rng, adjacency, skewed_edges};
use crate::report::{Measurement, header, time};

pub(crate) struct Options {
    pub n: u64,
    pub degree: u64,
    pub sources: usize,
    pub iters: usize,
    pub warmup: usize,
    pub json: Option<String>,
}

impl Options {
    pub(crate) fn parse(args: &[String]) -> Result<Self, String> {
        let mut o = Options {
            n: 100_000,
            degree: 8,
            sources: 64,
            iters: 7,
            warmup: 2,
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
                    o.n = 20_000;
                    o.sources = 16;
                    o.iters = 3;
                    o.warmup = 1;
                }
                "--n" => o.n = value("--n")?.parse().map_err(|e| format!("--n: {e}"))?,
                "--degree" => {
                    o.degree = value("--degree")?
                        .parse()
                        .map_err(|e| format!("--degree: {e}"))?
                }
                "--sources" => {
                    o.sources = value("--sources")?
                        .parse()
                        .map_err(|e| format!("--sources: {e}"))?
                }
                "--iters" => {
                    o.iters = value("--iters")?
                        .parse()
                        .map_err(|e| format!("--iters: {e}"))?
                }
                "--json" => o.json = Some(value("--json")?),
                other => {
                    return Err(format!(
                        "unknown option {other:?}; supported: --smoke --n --degree --sources --iters --json"
                    ));
                }
            }
        }
        if o.n < 2 || o.iters == 0 || o.sources == 0 {
            return Err("--n must be at least 2 and --iters/--sources at least 1".into());
        }
        Ok(o)
    }
}

fn graphblas_build() -> &'static str {
    if cactusdb_matrix::COMPACT_KERNELS {
        "compact (generic kernels; smoke test only, never publish)"
    } else {
        "full"
    }
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// Reference: set of nodes reachable by walks of exactly `k` edges from each source.
fn reach_reference(adj: &[Vec<u64>], sources: &[u64], k: usize) -> Vec<BTreeSet<u64>> {
    sources
        .iter()
        .map(|&s| {
            let mut cur: BTreeSet<u64> = BTreeSet::from([s]);
            for _ in 0..k {
                let mut next = BTreeSet::new();
                for &u in &cur {
                    next.extend(adj[u as usize].iter().copied());
                }
                cur = next;
            }
            cur
        })
        .collect()
}

/// Reference: number of trails (paths whose edges are pairwise distinct) of length `k` from `s`.
fn trail_count(edges_by_src: &[Vec<(u64, usize)>], s: u64, k: usize) -> u64 {
    fn go(by_src: &[Vec<(u64, usize)>], at: u64, left: usize, used: &mut Vec<usize>) -> u64 {
        if left == 0 {
            return 1;
        }
        let mut total = 0;
        for &(dst, id) in &by_src[at as usize] {
            if !used.contains(&id) {
                used.push(id);
                total += go(by_src, dst, left - 1, used);
                used.pop();
            }
        }
        total
    }
    go(edges_by_src, s, k, &mut Vec::new())
}

pub(crate) fn run(o: &Options) -> Result<(), String> {
    let mut results: Vec<Measurement> = Vec::new();
    eprintln!("== CactusDB micro benchmarks ==");
    {
        let hw = crate::hw::detect();
        eprintln!(
            "machine: {} / {} ({} logical CPUs, {} physical cores)",
            hw.os, hw.cpu_model, hw.logical_cpus, hw.physical_cores
        );
    }
    eprintln!(
        "nodes={} degree={} sources={} iters={} warmup={} graphblas_build={}",
        o.n,
        o.degree,
        o.sources,
        o.iters,
        o.warmup,
        graphblas_build()
    );
    eprintln!("{}", header());

    let queries = [
        "MATCH (a:Person {name: 'Ann'})-[r:KNOWS]->(b) WHERE b.age >= 21 AND b.name STARTS WITH 'B' RETURN b.name, r.since ORDER BY b.name LIMIT 10",
        "MATCH (a)-[:E]->(b)-[:E]->(c)-[:E]->(d) WHERE id(a) = $s RETURN count(DISTINCT d)",
    ];
    let reps = 2_000u64;
    let m = time(
        "parse/two-queries",
        "parse of 2 queries x 2000",
        reps * 2,
        o.warmup,
        o.iters,
        || {
            for _ in 0..reps {
                for q in &queries {
                    std::hint::black_box(cactusdb_cypher::parse(q).map_err(err)?);
                }
            }
            Ok(())
        },
    )?;
    emit(&mut results, m);

    let edges = skewed_edges(o.n, o.degree, 0x00C0_FFEE);
    let adj = adjacency(o.n, &edges);
    let mut by_src: Vec<Vec<(u64, usize)>> = vec![Vec::new(); o.n as usize];
    for (id, &(s, d)) in edges.iter().enumerate() {
        by_src[s as usize].push((d, id));
    }
    let mut rng = Rng::new(42);
    let sources: Vec<u64> = (0..o.sources).map(|_| rng.next_u64() % o.n).collect();

    let a = Matrix::from_pairs_bool(o.n, o.n, &edges).map_err(err)?;
    for k in 1..=3usize {
        let frontier_pairs: Vec<(u64, u64)> = sources
            .iter()
            .enumerate()
            .map(|(i, &s)| (i as u64, s))
            .collect();
        let step = |a: &Matrix| -> Result<Matrix, String> {
            let mut f =
                Matrix::from_pairs_bool(sources.len() as u64, o.n, &frontier_pairs).map_err(err)?;
            for _ in 0..k {
                f = mxm(&f, a, Semiring::AnyPair).map_err(err)?;
            }
            Ok(f)
        };
        let got = step(&a)?.pairs_bool().map_err(err)?;
        let want: Vec<(u64, u64)> = reach_reference(&adj, &sources, k)
            .into_iter()
            .enumerate()
            .flat_map(|(i, set)| set.into_iter().map(move |d| (i as u64, d)))
            .collect();
        if got != want {
            return Err(format!("matrix {k}-hop result differs from the reference"));
        }
        let reached = want.len();
        let m = time(
            &format!("matrix/khop-{k}-batch{}", sources.len()),
            &format!("{k} mxm steps for {} sources", sources.len()),
            sources.len() as u64,
            o.warmup,
            o.iters,
            || step(&a).map(|r| drop(std::hint::black_box(r))),
        )?
        .note("verified_reached_pairs", reached);
        emit(&mut results, m);
    }

    let mut db = Database::with_config(Config::default()).map_err(err)?;
    let t = Instant::now();
    db.create_nodes(Some("N"), o.n).map_err(err)?;
    db.create_relationships("E", &edges).map_err(err)?;
    let load = t.elapsed();
    eprintln!(
        "(loaded {} nodes and {} relationships in {:.1} ms)",
        db.node_count(),
        db.relationship_count(),
        load.as_secs_f64() * 1e3
    );

    // Engine: full 1-hop scan; every edge becomes one row.
    let q = "MATCH (a:N)-[:E]->(b) RETURN count(*)";
    let run_count = |db: &mut Database, q: &str, p: &Params| -> Result<i64, String> {
        let r = db.execute_with_params(q, p).map_err(err)?;
        match r.rows().first().and_then(|r| r.first()) {
            Some(Value::Int(i)) => Ok(*i),
            other => Err(format!("unexpected result {other:?}")),
        }
    };
    let none = Params::new();
    if run_count(&mut db, q, &none)? != edges.len() as i64 {
        return Err("full scan 1-hop count differs from the edge count".into());
    }
    let m = time(
        "engine/scan-1hop-count",
        "count(*) over all edges",
        edges.len() as u64,
        o.warmup,
        o.iters,
        || run_count(&mut db, q, &none).map(drop),
    )?
    .note("verified_rows", edges.len());
    emit(&mut results, m);

    // Engine: k-hop from single seeds (id seek), exact trail counts verified per source.
    let hops = [
        (
            1usize,
            "MATCH (a)-[:E]->(x) WHERE id(a) = $s RETURN count(*)",
        ),
        (
            2,
            "MATCH (a)-[:E]->(b)-[:E]->(x) WHERE id(a) = $s RETURN count(*)",
        ),
        (
            3,
            "MATCH (a)-[:E]->(b)-[:E]->(c)-[:E]->(x) WHERE id(a) = $s RETURN count(*)",
        ),
    ];
    for (k, q) in hops {
        let param = |s: u64| {
            let mut p = Params::new();
            p.insert("s".into(), Value::Int(s as i64));
            p
        };
        let mut total = 0u64;
        for &s in &sources {
            let want = trail_count(&by_src, s, k);
            let got = run_count(&mut db, q, &param(s))?;
            if got as u64 != want {
                return Err(format!(
                    "{k}-hop from node {s}: engine says {got}, reference says {want}"
                ));
            }
            total += want;
        }
        let params: Vec<Params> = sources.iter().map(|&s| param(s)).collect();
        let m = time(
            &format!("engine/seed-{k}hop-count"),
            &format!("{} queries, one seed each", sources.len()),
            sources.len() as u64,
            o.warmup,
            o.iters,
            || {
                for p in &params {
                    run_count(&mut db, q, p)?;
                }
                Ok(())
            },
        )?
        .note("verified_paths", total);
        emit(&mut results, m);
    }

    let hw = crate::hw::detect();
    let meta = vec![
        ("os".to_string(), hw.os),
        ("cpu_model".to_string(), hw.cpu_model),
        ("logical_cpus".to_string(), hw.logical_cpus),
        ("physical_cores".to_string(), hw.physical_cores),
        (
            "omp_wait_policy".to_string(),
            std::env::var("OMP_WAIT_POLICY").unwrap_or_else(|_| "unset".into()),
        ),
        ("nodes".to_string(), o.n.to_string()),
        ("degree".to_string(), o.degree.to_string()),
        ("graphblas_build".to_string(), graphblas_build().to_string()),
        (
            "omp_num_threads".to_string(),
            std::env::var("OMP_NUM_THREADS").unwrap_or_else(|_| "unset".into()),
        ),
        ("backend".to_string(), cactusdb_matrix::BACKEND.to_string()),
    ];
    let lines: Vec<String> = results.iter().map(|m| m.json(&meta)).collect();
    match &o.json {
        Some(path) => {
            let mut f = std::fs::File::create(path).map_err(|e| format!("{path}: {e}"))?;
            for l in &lines {
                writeln!(f, "{l}").map_err(err)?;
            }
            eprintln!("wrote {} results to {path}", lines.len());
        }
        None => {
            for l in &lines {
                println!("{l}");
            }
        }
    }
    eprintln!("all workloads verified against the plain-Rust reference");
    Ok(())
}

fn emit(results: &mut Vec<Measurement>, m: Measurement) {
    eprintln!("{}", m.row());
    results.push(m);
}
