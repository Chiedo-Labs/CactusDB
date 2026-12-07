//! Dependency-free parser benchmarks: `cargo bench -p cactusdb-cypher --bench parse`.
//!
//! Measures lexing+parsing, parsing+analysis and pretty-printing on a fixed set of representative
//! queries (small, medium and large), and on a corpus file if `CACTUSDB_BENCH_CORPUS` points at
//! one (a directory from `cactusdb-tck export-corpus`, or a file with `@@@` separators). Pass `--json` to print one
//! JSON object per line, for tracking in CI.

use std::hint::black_box;
use std::time::{Duration, Instant};

use cactusdb_cypher::{AnalyzeOptions, analyze_with_source, parse, to_cypher};

const SMALL: &str = "MATCH (n:Person {name: 'Alice'}) RETURN n.age";
const MEDIUM: &str = "MATCH (a:Person)-[r:KNOWS*1..3]->(b:Person) \
    WHERE a.age > 30 AND b.name STARTS WITH 'A' AND NOT (b)-[:BLOCKED]->(a) \
    WITH a, count(DISTINCT b) AS friends, collect(b.name)[..5] AS sample \
    ORDER BY friends DESC SKIP 10 LIMIT 20 \
    RETURN a.name AS name, friends, sample, \
    CASE WHEN friends > 100 THEN 'hub' WHEN friends > 10 THEN 'regular' ELSE 'quiet' END AS kind";

fn large() -> String {
    let mut q = String::from("UNWIND range(1, 100) AS i\n");
    for k in 0..60 {
        q.push_str(&format!(
            "MERGE (n{k}:Node {{id: i * {k} + 1, label: 'node-{k}', tags: ['a', 'b', 'c'], \
             weight: {k}.5}}) ON CREATE SET n{k}.created = timestamp() ON MATCH SET n{k}.seen = coalesce(n{k}.seen, 0) + 1\n"
        ));
    }
    q.push_str("RETURN count(*)");
    q
}

/// One benchmark stage: a name and the work it repeats.
type Stage<'a> = (&'a str, Box<dyn FnMut() + 'a>);

struct Case {
    name: String,
    queries: Vec<String>,
}

/// Loads queries from a directory of files (as written by `cactusdb-tck export-corpus`) or from
/// one file whose queries are separated by `@@@` lines. Only queries that parse are kept.
fn load_corpus(path: &str) -> Vec<String> {
    let p = std::path::Path::new(path);
    let mut raw: Vec<String> = Vec::new();
    if p.is_dir() {
        let mut files: Vec<_> = std::fs::read_dir(p)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        files.sort();
        raw.extend(files.iter().filter_map(|f| std::fs::read_to_string(f).ok()));
    } else if let Ok(text) = std::fs::read_to_string(p) {
        raw.extend(text.split("\n@@@\n").map(String::from));
    }
    raw.into_iter()
        .map(|q| q.trim().to_string())
        .filter(|q| !q.is_empty() && parse(q).is_ok())
        .collect()
}

fn measure(mut f: impl FnMut(), bytes: usize) -> (f64, f64) {
    // Warm up, then run for about half a second.
    for _ in 0..5 {
        f();
    }
    let mut iters = 0u64;
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(500) {
        f();
        iters += 1;
    }
    let ns = start.elapsed().as_nanos() as f64 / iters as f64;
    let mb_s = bytes as f64 / ns * 1000.0;
    (ns, mb_s)
}

fn main() {
    let json = std::env::args().any(|a| a == "--json");
    let mut cases = vec![
        Case {
            name: "small".into(),
            queries: vec![SMALL.into()],
        },
        Case {
            name: "medium".into(),
            queries: vec![MEDIUM.into()],
        },
        Case {
            name: "large".into(),
            queries: vec![large()],
        },
    ];
    if let Ok(path) = std::env::var("CACTUSDB_BENCH_CORPUS") {
        let queries = load_corpus(&path);
        if !queries.is_empty() {
            cases.push(Case {
                name: format!("corpus ({} queries)", queries.len()),
                queries,
            });
        }
    }
    if !json {
        println!(
            "{:<28} {:>10} {:>12} {:>10}",
            "case / stage", "bytes", "ns/iter", "MB/s"
        );
    }
    let opts = AnalyzeOptions::default();
    for case in &cases {
        let bytes: usize = case.queries.iter().map(String::len).sum();
        let asts: Vec<_> = case
            .queries
            .iter()
            .map(|q| parse(q).expect("benchmark query parses"))
            .collect();
        let stages: [Stage<'_>; 3] = [
            (
                "parse",
                Box::new(|| {
                    for q in &case.queries {
                        black_box(parse(black_box(q)).ok());
                    }
                }),
            ),
            (
                "analyze",
                Box::new(|| {
                    for (q, a) in case.queries.iter().zip(&asts) {
                        black_box(analyze_with_source(a, q, &opts).ok());
                    }
                }),
            ),
            (
                "print",
                Box::new(|| {
                    for a in &asts {
                        black_box(to_cypher(black_box(a)));
                    }
                }),
            ),
        ];
        for (stage, f) in stages {
            let (ns, mb) = measure(f, bytes);
            if json {
                println!(
                    "{{\"bench\":\"cypher/{}/{}\",\"bytes\":{bytes},\"ns_per_iter\":{ns:.0},\"mb_per_s\":{mb:.1}}}",
                    case.name, stage
                );
            } else {
                println!(
                    "{:<28} {bytes:>10} {ns:>12.0} {mb:>10.1}",
                    format!("{} / {stage}", case.name)
                );
            }
        }
    }
}
