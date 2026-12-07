//! The `traversal` suite: Graph500-style BFS and k-hop queries on an R-MAT power-law graph.
//!
//! Every workload is verified against a plain-Rust reference before it is timed. Three layers are
//! measured separately so that a regression can be attributed:
//!
//! * `bfs/matrix-levels`: level-synchronous BFS with one `mxm` per level (the kernel layer);
//! * `engine/khop-distinct`: `count(DISTINCT x)` over a fixed-length chain pattern (the batched
//!   expand operator through the planner and executor);
//! * `engine/shortest-path`: `shortestPath` between random pairs (the tuple-at-a-time BFS).

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::Write as _;
use std::time::Instant;

use cactusdb_graph::{Config, Database, Params, Value};
use cactusdb_matrix::{Matrix, Semiring, mxm};

use crate::graphgen::{Rng, rmat_edges};
use crate::report::{Measurement, header, time};

pub(crate) struct Options {
    pub scale: u32,
    pub edge_factor: u64,
    pub sources: usize,
    pub iters: usize,
    pub warmup: usize,
    pub json: Option<String>,
}

impl Options {
    pub(crate) fn parse(args: &[String]) -> Result<Self, String> {
        let mut o = Options {
            scale: 16,
            edge_factor: 16,
            sources: 16,
            iters: 5,
            warmup: 1,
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
                    o.scale = 13;
                    o.sources = 6;
                    o.iters = 3;
                }
                "--scale" => {
                    o.scale = value("--scale")?
                        .parse()
                        .map_err(|e| format!("--scale: {e}"))?
                }
                "--edge-factor" => {
                    o.edge_factor = value("--edge-factor")?
                        .parse()
                        .map_err(|e| format!("--edge-factor: {e}"))?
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
                        "unknown option {other:?}; supported: --smoke --scale --edge-factor --sources --iters --json"
                    ));
                }
            }
        }
        if !(4..=26).contains(&o.scale) || o.iters == 0 || o.sources == 0 {
            return Err("--scale must be 4..=26 and --iters/--sources at least 1".into());
        }
        Ok(o)
    }
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// Reference BFS levels (`u32::MAX` = unreached).
fn bfs_reference(adj: &[Vec<u64>], source: u64) -> Vec<u32> {
    let mut level = vec![u32::MAX; adj.len()];
    level[source as usize] = 0;
    let mut q = VecDeque::from([source]);
    while let Some(u) = q.pop_front() {
        for &v in &adj[u as usize] {
            if level[v as usize] == u32::MAX {
                level[v as usize] = level[u as usize] + 1;
                q.push_back(v);
            }
        }
    }
    level
}

/// One BFS with a `mxm` per level; returns the level of every node.
fn bfs_matrix(a: &Matrix, n: u64, source: u64) -> Result<Vec<u32>, String> {
    let mut level = vec![u32::MAX; n as usize];
    level[source as usize] = 0;
    let mut frontier = vec![source];
    let mut depth = 0u32;
    while !frontier.is_empty() {
        depth += 1;
        let pairs: Vec<(u64, u64)> = frontier.iter().map(|&v| (0, v)).collect();
        let f = Matrix::from_pairs_bool(1, n, &pairs).map_err(err)?;
        let next = mxm(&f, a, Semiring::AnyPair).map_err(err)?;
        frontier = Vec::new();
        for (_, v) in next.pairs_bool().map_err(err)? {
            if level[v as usize] == u32::MAX {
                level[v as usize] = depth;
                frontier.push(v);
            }
        }
    }
    Ok(level)
}

/// Distinct end nodes of trails (edge-distinct walks) with exactly `k` edges.
fn trail_ends(by_src: &[Vec<(u64, usize)>], s: u64, k: usize) -> BTreeSet<u64> {
    fn go(
        by_src: &[Vec<(u64, usize)>],
        at: u64,
        left: usize,
        used: &mut Vec<usize>,
        out: &mut BTreeSet<u64>,
    ) {
        if left == 0 {
            out.insert(at);
            return;
        }
        for &(dst, id) in &by_src[at as usize] {
            if !used.contains(&id) {
                used.push(id);
                go(by_src, dst, left - 1, used, out);
                used.pop();
            }
        }
    }
    let mut out = BTreeSet::new();
    go(by_src, s, k, &mut Vec::new(), &mut out);
    out
}

pub(crate) fn run(o: &Options) -> Result<(), String> {
    let mut results: Vec<Measurement> = Vec::new();
    eprintln!("== CactusDB traversal benchmarks (R-MAT) ==");
    let hw = crate::hw::detect();
    eprintln!(
        "machine: {} / {} ({} logical CPUs)",
        hw.os, hw.cpu_model, hw.logical_cpus
    );
    let compact = cactusdb_matrix::COMPACT_KERNELS;
    eprintln!(
        "scale={} edge_factor={} sources={} iters={} graphblas_build={}",
        o.scale,
        o.edge_factor,
        o.sources,
        o.iters,
        if compact {
            "compact (smoke test only, never publish)"
        } else {
            "full"
        }
    );
    eprintln!("{}", header());

    let (n, edges) = rmat_edges(o.scale, o.edge_factor, 0x5EED);
    let mut adj: Vec<Vec<u64>> = vec![Vec::new(); n as usize];
    let mut by_src: Vec<Vec<(u64, usize)>> = vec![Vec::new(); n as usize];
    for (id, &(s, d)) in edges.iter().enumerate() {
        adj[s as usize].push(d);
        by_src[s as usize].push((d, id));
    }
    // Sources must have outgoing edges (Graph500 rule: skip isolated roots).
    let mut rng = Rng::new(99);
    let mut sources = Vec::new();
    while sources.len() < o.sources {
        let s = rng.next_u64() % n;
        if !adj[s as usize].is_empty() {
            sources.push(s);
        }
    }

    let a = Matrix::from_pairs_bool(n, n, &edges).map_err(err)?;
    let mut traversed = 0u64;
    for &s in &sources {
        let want = bfs_reference(&adj, s);
        if bfs_matrix(&a, n, s)? != want {
            return Err(format!("matrix BFS from {s} differs from the reference"));
        }
        traversed += want
            .iter()
            .enumerate()
            .filter(|(_, l)| **l != u32::MAX)
            .map(|(v, _)| adj[v].len() as u64)
            .sum::<u64>();
    }
    let m = time(
        "bfs/matrix-levels",
        &format!("{} BFS traversals (one mxm per level)", sources.len()),
        traversed,
        o.warmup,
        o.iters,
        || {
            for &s in &sources {
                std::hint::black_box(bfs_matrix(&a, n, s)?);
            }
            Ok(())
        },
    )?
    .note("verified_traversed_edges", traversed)
    .note("unit_of_throughput", "traversed edges (TEPS)");
    emit(&mut results, m);

    let mut db = Database::with_config(Config::default()).map_err(err)?;
    let t = Instant::now();
    db.create_nodes(Some("N"), n).map_err(err)?;
    db.create_relationships("E", &edges).map_err(err)?;
    eprintln!(
        "(loaded {} nodes and {} relationships in {:.1} ms)",
        db.node_count(),
        db.relationship_count(),
        t.elapsed().as_secs_f64() * 1e3
    );
    let param = |s: u64| {
        let mut p = Params::new();
        p.insert("s".into(), Value::Int(s as i64));
        p
    };
    let count = |db: &mut Database, q: &str, p: &Params| -> Result<i64, String> {
        match db
            .execute_with_params(q, p)
            .map_err(err)?
            .rows()
            .first()
            .and_then(|r| r.first())
        {
            Some(Value::Int(i)) => Ok(*i),
            other => Err(format!("unexpected result {other:?}")),
        }
    };
    let khops = [
        (
            1usize,
            "MATCH (a)-[:E]->(x) WHERE id(a) = $s RETURN count(DISTINCT x)",
        ),
        (
            2,
            "MATCH (a)-[:E]->(b)-[:E]->(x) WHERE id(a) = $s RETURN count(DISTINCT x)",
        ),
        (
            3,
            "MATCH (a)-[:E]->(b)-[:E]->(c)-[:E]->(x) WHERE id(a) = $s RETURN count(DISTINCT x)",
        ),
    ];
    for (k, q) in khops {
        // Exhaustive trail enumeration is only affordable for the first seeds of larger graphs.
        let verified: Vec<u64> = sources
            .iter()
            .copied()
            .take(if k == 3 { 2 } else { 4 })
            .collect();
        let mut total = 0usize;
        for &s in &verified {
            let want = trail_ends(&by_src, s, k).len();
            let got = count(&mut db, q, &param(s))?;
            if got as usize != want {
                return Err(format!(
                    "{k}-hop distinct from {s}: engine {got}, reference {want}"
                ));
            }
            total += want;
        }
        let params: Vec<Params> = sources.iter().map(|&s| param(s)).collect();
        let m = time(
            &format!("engine/khop-{k}-distinct"),
            &format!("{} queries, one seed each", sources.len()),
            sources.len() as u64,
            o.warmup,
            o.iters,
            || {
                for p in &params {
                    count(&mut db, q, p)?;
                }
                Ok(())
            },
        )?
        .note("verified_seeds", verified.len())
        .note("verified_distinct_nodes", total);
        emit(&mut results, m);
    }

    // Shortest paths between random connected pairs.
    let mut pairs = Vec::new();
    let mut level_cache: HashMap<u64, Vec<u32>> = HashMap::new();
    'outer: for &s in &sources {
        let lv = bfs_reference(&adj, s);
        let reach: Vec<u64> = lv
            .iter()
            .enumerate()
            .filter(|(v, l)| **l != u32::MAX && **l >= 2 && *v as u64 != s)
            .map(|(v, _)| v as u64)
            .collect();
        if let Some(&t) = reach.get((rng.next_u64() % reach.len().max(1) as u64) as usize) {
            pairs.push((s, t, lv[t as usize]));
        }
        level_cache.insert(s, lv);
        if pairs.len() >= 8 {
            break 'outer;
        }
    }
    let q = "MATCH (a), (b) WHERE id(a) = $s AND id(b) = $t MATCH p = shortestPath((a)-[:E*]->(b)) RETURN length(p)";
    let pp = |s: u64, t: u64| {
        let mut p = param(s);
        p.insert("t".into(), Value::Int(t as i64));
        p
    };
    for &(s, t, d) in &pairs {
        let got = count(&mut db, q, &pp(s, t))?;
        if got != i64::from(d) {
            return Err(format!(
                "shortest path {s}->{t}: engine {got}, reference {d}"
            ));
        }
    }
    let params: Vec<Params> = pairs.iter().map(|&(s, t, _)| pp(s, t)).collect();
    let m = time(
        "engine/shortest-path",
        &format!("{} shortestPath queries", pairs.len()),
        pairs.len() as u64,
        o.warmup,
        o.iters,
        || {
            for p in &params {
                count(&mut db, q, p)?;
            }
            Ok(())
        },
    )?
    .note("verified_pairs", pairs.len());
    emit(&mut results, m);

    let meta = vec![
        ("os".to_string(), hw.os),
        ("cpu_model".to_string(), hw.cpu_model),
        ("logical_cpus".to_string(), hw.logical_cpus),
        ("physical_cores".to_string(), hw.physical_cores),
        ("scale".to_string(), o.scale.to_string()),
        ("edge_factor".to_string(), o.edge_factor.to_string()),
        (
            "graphblas_build".to_string(),
            if compact { "compact" } else { "full" }.to_string(),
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
        }
        None => {
            for l in &lines {
                println!("{l}");
            }
        }
    }
    Ok(())
}

fn emit(results: &mut Vec<Measurement>, m: Measurement) {
    eprintln!("{}", m.row());
    results.push(m);
}
