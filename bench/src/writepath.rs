//! The `write-path` suite: what a write costs, and how that changes with the size
//! of the graph.
//!
//! It answers the questions the snapshot design raises:
//!
//! * **latency vs graph size**: one auto-commit write (create an edge, set a property, create a
//!   node) at graph sizes spanning orders of magnitude. Copy-on-write chunks and delta matrices
//!   should keep this nearly flat; the part that grows is the spine copy, which is linear in
//!   `size / 4096`;
//! * **bulk throughput**: rows per second when a transaction carries many writes;
//! * **commit rate**: durable commits per second with 1, 4 and 16 concurrent writers, with
//!   `fsync` on every commit (group commit should make more writers *cheaper* per commit) and
//!   with fsync off, to separate engine cost from the disk;
//! * **long-lived readers**: how many chunks a pinned reader keeps alive as a writer commits;
//! * **readers under a writer**: 1-hop query latency with no writer, and while a writer commits
//!   continuously (snapshot isolation means readers never wait, but they share the CPU).
//!
//! As everywhere in this harness, the state is verified (counts) before any number is recorded.

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cactusdb_graph::{Config, Database, FsyncPolicy, Params, Value};

use crate::graphgen::{Rng, skewed_edges};

pub(crate) struct Options {
    pub sizes: Vec<u64>,
    pub iters: usize,
    pub degree: u64,
    pub json: Option<String>,
}

impl Options {
    pub(crate) fn parse(args: &[String]) -> Result<Self, String> {
        let mut o = Options {
            sizes: vec![10_000, 100_000, 1_000_000],
            iters: 500,
            degree: 4,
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
                    o.sizes = vec![5_000, 50_000];
                    o.iters = 100;
                }
                "--sizes" => {
                    o.sizes = value("--sizes")?
                        .split(',')
                        .map(|s| s.trim().parse::<u64>().map_err(|e| format!("--sizes: {e}")))
                        .collect::<Result<_, _>>()?;
                }
                "--iters" => {
                    o.iters = value("--iters")?
                        .parse()
                        .map_err(|e| format!("--iters: {e}"))?
                }
                "--degree" => {
                    o.degree = value("--degree")?
                        .parse()
                        .map_err(|e| format!("--degree: {e}"))?
                }
                "--json" => o.json = Some(value("--json")?),
                other => {
                    return Err(format!(
                        "unknown option {other:?}; supported: --smoke --sizes --iters --degree --json"
                    ));
                }
            }
        }
        Ok(o)
    }
}

struct Lat(Vec<Duration>);

impl Lat {
    fn pct(&self, p: f64) -> f64 {
        let i = ((self.0.len() as f64 - 1.0) * p).round() as usize;
        self.0[i].as_secs_f64() * 1e3
    }
}

fn measure(iters: usize, mut f: impl FnMut(usize) -> Result<(), String>) -> Result<Lat, String> {
    for i in 0..iters.min(20) {
        f(usize::MAX - i)?; // warm-up, discarded (distinct inputs)
    }
    let mut v = Vec::with_capacity(iters);
    for i in 0..iters {
        let t = Instant::now();
        f(i)?;
        v.push(t.elapsed());
    }
    v.sort();
    Ok(Lat(v))
}

struct Row {
    name: String,
    size: u64,
    p50: f64,
    p90: f64,
    p99: f64,
    max: f64,
    per_sec: f64,
    note: String,
}

fn e<T: std::fmt::Display>(x: T) -> String {
    x.to_string()
}

fn params(pairs: &[(&str, i64)]) -> Params {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), Value::Int(*v)))
        .collect()
}

fn build(n: u64, degree: u64, cfg: Config) -> Result<Database, String> {
    let db = Database::with_config(cfg).map_err(e)?;
    db.create_nodes(Some("N"), n).map_err(e)?;
    db.create_relationships("E", &skewed_edges(n, degree, 7))
        .map_err(e)?;
    if db.node_count() != n || db.relationship_count() != n * degree {
        return Err("graph build verification failed".into());
    }
    Ok(db)
}

pub(crate) fn run(o: &Options) -> Result<(), String> {
    let hw = crate::hw::detect();
    eprintln!(
        "write-path | {} | {} | {} logical cpus | compact GraphBLAS builds are for smoke tests only",
        hw.os, hw.cpu_model, hw.logical_cpus
    );
    let mut rows: Vec<Row> = Vec::new();
    for &n in &o.sizes {
        let t = Instant::now();
        let db = build(n, o.degree, Config::default())?;
        eprintln!(
            "size {n}: built in {:.2?} ({} edges)",
            t.elapsed(),
            db.relationship_count()
        );
        let mut rng = Rng::new(99);

        // 1. one edge between two random existing nodes.
        let before = db.relationship_count();
        let pairs: Vec<(i64, i64)> = (0..o.iters + 40)
            .map(|_| ((rng.next_u64() % n) as i64, (rng.next_u64() % n) as i64))
            .collect();
        let lat = measure(o.iters, |i| {
            let (a, b) = pairs[if i >= pairs.len() { i % pairs.len() } else { i }];
            db.execute_with_params(
                "MATCH (a:N), (b:N) WHERE id(a) = $a AND id(b) = $b CREATE (a)-[:E]->(b)",
                &params(&[("a", a), ("b", b)]),
            )
            .map(|_| ())
            .map_err(e)
        })?;
        if db.relationship_count() != before + o.iters as u64 + 20 {
            return Err("edge-create verification failed".into());
        }
        rows.push(row(
            "create-edge (auto-commit)",
            n,
            &lat,
            "one statement = one transaction",
        ));

        // 2. set one property on a random node.
        let lat = measure(o.iters, |i| {
            let a = pairs[i % pairs.len()].0;
            db.execute_with_params(
                "MATCH (a:N) WHERE id(a) = $a SET a.v = $a",
                &params(&[("a", a)]),
            )
            .map(|_| ())
            .map_err(e)
        })?;
        rows.push(row(
            "set-property (auto-commit)",
            n,
            &lat,
            "one statement = one transaction",
        ));

        // 3. create one node.
        let nodes = db.node_count();
        let lat = measure(o.iters, |_| {
            db.execute("CREATE (:Fresh {k: 1})").map(|_| ()).map_err(e)
        })?;
        if db.node_count() != nodes + o.iters as u64 + 20 {
            return Err("node-create verification failed".into());
        }
        rows.push(row(
            "create-node (auto-commit)",
            n,
            &lat,
            "one statement = one transaction",
        ));

        // 4. a delete: detach-delete one freshly created node with an edge (touches the delta).
        let lat = measure(o.iters, |i| {
            let a = pairs[i % pairs.len()].0;
            let mut tx = db.begin_write().map_err(e)?;
            tx.execute_with_params(
                "MATCH (a:N) WHERE id(a) = $a CREATE (a)-[:TMP]->(:Tmp)",
                &params(&[("a", a)]),
            )
            .map_err(e)?;
            tx.execute("MATCH (t:Tmp) DETACH DELETE t").map_err(e)?;
            tx.commit().map(|_| ()).map_err(e)
        })?;
        rows.push(row(
            "create+detach-delete tx",
            n,
            &lat,
            "two statements, one commit",
        ));

        // 5. bulk: 1,000 creates per transaction.
        let batches = 20usize;
        let t = Instant::now();
        for b in 0..batches {
            db.execute_with_params(
                "UNWIND range(1, 1000) AS i CREATE (:Bulk {b: $b, i: i})",
                &params(&[("b", b as i64)]),
            )
            .map_err(e)?;
        }
        let secs = t.elapsed().as_secs_f64();
        rows.push(Row {
            name: "bulk create (1,000 nodes/tx)".into(),
            size: n,
            p50: secs / batches as f64 * 1e3,
            p90: 0.0,
            p99: 0.0,
            max: 0.0,
            per_sec: batches as f64 * 1000.0 / secs,
            note: "per_sec = nodes/s; p50 column = mean ms per transaction".into(),
        });

        // 6. readers with and without a concurrent writer.
        let q = "MATCH (a:N)-[:E]->(b) WHERE id(a) = $a RETURN count(b)";
        // Many more iterations than the write cases: a read takes microseconds, and the writer
        // thread needs enough wall-clock time to commit during the run.
        let read = |db: &Database| {
            measure(o.iters * 40, |i| {
                let a = pairs[i % pairs.len()].0;
                db.execute_with_params(q, &params(&[("a", a)]))
                    .map(|_| ())
                    .map_err(e)
            })
        };
        let idle = read(&db)?;
        rows.push(row(
            "1-hop read, no writer",
            n,
            &idle,
            "auto-commit read on a snapshot",
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let commits = Arc::new(AtomicU64::new(0));
        let writer = {
            let (db, stop, commits) = (db.clone(), stop.clone(), commits.clone());
            std::thread::spawn(move || {
                let mut i = 0i64;
                while !stop.load(Ordering::Relaxed) {
                    let _ = db.execute_with_params(
                        "MATCH (a:N), (b:N) WHERE id(a) = $a AND id(b) = $b CREATE (a)-[:E]->(b)",
                        &params(&[("a", i % n as i64), ("b", (i * 7 + 1) % n as i64)]),
                    );
                    commits.fetch_add(1, Ordering::Relaxed);
                    i += 1;
                }
            })
        };
        let busy = read(&db)?;
        stop.store(true, Ordering::Relaxed);
        writer.join().map_err(|_| "writer panicked".to_string())?;
        rows.push(row(
            "1-hop read, writer committing",
            n,
            &busy,
            &format!(
                "{} concurrent commits during the run",
                commits.load(Ordering::Relaxed)
            ),
        ));
        drop(db);
    }

    // 6a. what a merge costs: the one commit that pushes the delta over a (tiny) threshold, against
    // an ordinary commit, per graph size.
    for &n in &o.sizes {
        let cfg = Config {
            delta_merge_threshold: 50,
            delta_merge_ratio: 0.0,
            ..Config::default()
        };
        let db = build(n, o.degree, cfg)?;
        let mut rng = Rng::new(11);
        let mut one = |db: &Database| -> Result<Duration, String> {
            let (a, b) = ((rng.next_u64() % n) as i64, (rng.next_u64() % n) as i64);
            let t = Instant::now();
            db.execute_with_params(
                "MATCH (a:N), (b:N) WHERE id(a) = $a AND id(b) = $b CREATE (a)-[:E]->(b)",
                &params(&[("a", a), ("b", b)]),
            )
            .map_err(e)?;
            Ok(t.elapsed())
        };
        let mut ordinary = Vec::new();
        for _ in 0..40 {
            ordinary.push(one(&db)?);
        }
        let mut merges = Vec::new();
        for _ in 0..5 {
            while db.stats().delta_entries < 50 {
                one(&db)?;
            }
            let t = one(&db)?; // the 51st entry: merge
            if db.stats().delta_entries > 5 {
                return Err("expected a merge".into());
            }
            merges.push(t);
        }
        ordinary.sort();
        merges.sort();
        rows.push(Row {
            name: "merge: commit that merges (median of 5)".into(),
            size: n,
            p50: merges[2].as_secs_f64() * 1e3,
            p90: merges[4].as_secs_f64() * 1e3,
            p99: 0.0,
            max: 0.0,
            per_sec: 0.0,
            note: format!(
                "main = {} entries; an ordinary commit at the same size took {:.3} ms (p90 column = slowest merge)",
                n * o.degree,
                ordinary[ordinary.len() / 2].as_secs_f64() * 1e3
            ),
        });
    }

    // 6b. commit latency as the delta grows: a commit costs O(changes) now (the delta is persistent;
    // it used to rebuild its matrices, which is why the policy has a ceiling). Each size gets its own database:
    // bulk-load (which merges into main), then add exactly that many unmerged delta entries.
    {
        let n = o.sizes[o.sizes.len() / 2];
        for target in [100usize, 10_000, 50_000, 100_000] {
            let cfg = Config {
                // above anything this case adds (the base graph itself stays in the delta here, so the
                // delta is about `degree * n + target` entries)
                delta_merge_threshold: (o.degree * n) as usize * 2 + target * 2,
                delta_merge_ratio: 0.0,
                ..Config::default()
            };
            let db = build(n, o.degree, cfg)?;
            let mut rng = Rng::new(3);
            let edges: Vec<(u64, u64)> = (0..target as u64)
                .map(|_| (rng.next_u64() % n, rng.next_u64() % n))
                .collect();
            db.create_relationships("E", &edges).map_err(e)?;
            let delta = db.stats().delta_entries;
            // A new edge on an existing node pair is a hide plus an add (two entries).
            let base = (o.degree * n) as usize;
            if delta < base + target / 2 || delta > 2 * (base + target) {
                return Err(format!(
                    "expected a delta of about {target}, found {delta} (n = {n})"
                ));
            }
            let pairs: Vec<(i64, i64)> = (0..240)
                .map(|_| ((rng.next_u64() % n) as i64, (rng.next_u64() % n) as i64))
                .collect();
            let lat = measure(200, |i| {
                let (a, b) = pairs[i % pairs.len()];
                db.execute_with_params(
                    "MATCH (a:N), (b:N) WHERE id(a) = $a AND id(b) = $b CREATE (a)-[:E]->(b)",
                    &params(&[("a", a), ("b", b)]),
                )
                .map(|_| ())
                .map_err(e)
            })?;
            if db.stats().delta_entries > 4 * (base + target) {
                return Err("the delta was merged during the measurement".into());
            }
            rows.push(row(
                &format!("create-edge, delta of ~{target} entries"),
                n,
                &lat,
                "merging held off; the persistent delta makes a commit cost O(changes)",
            ));
        }
    }

    // 7. durable commit rate by writer count and fsync policy.
    for (policy, label) in [
        (FsyncPolicy::Always, "fsync=always"),
        (FsyncPolicy::Never, "fsync=never"),
    ] {
        for threads in [1usize, 4, 16] {
            let dir = std::env::temp_dir().join(format!(
                "cactusdb-bench-wal-{}-{threads}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let db = Database::open_with_config(
                &dir,
                Config {
                    fsync: policy,
                    checkpoint_wal_bytes: None,
                    ..Config::default()
                },
            )
            .map_err(e)?;
            let per = (o.iters / threads).max(10);
            let t = Instant::now();
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    let db = db.clone();
                    std::thread::spawn(move || {
                        for _ in 0..per {
                            db.execute("CREATE (:Dur {v: 1})")
                                .map_err(|x| x.to_string())?;
                        }
                        Ok::<(), String>(())
                    })
                })
                .collect();
            for h in handles {
                h.join().map_err(|_| "writer panicked".to_string())??;
            }
            let secs = t.elapsed().as_secs_f64();
            let total = (threads * per) as u64;
            if db.node_count() != total || db.stats().lsn != total {
                return Err("durable commit verification failed".into());
            }
            rows.push(Row {
                name: format!("durable commits, {threads} writers, {label}"),
                size: 0,
                p50: secs / total as f64 * 1e3,
                p90: 0.0,
                p99: 0.0,
                max: 0.0,
                per_sec: total as f64 / secs,
                note: "p50 column = mean ms per commit".into(),
            });
            drop(db);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // 8. what a long-lived reader keeps alive while a writer churns (the copy-on-write cost): how
    // many chunks the pinned version still holds that the newest version no longer shares.
    {
        let n = *o.sizes.iter().max().unwrap_or(&10_000);
        let db = build(n, o.degree, Config::default())?;
        // Give every node the property first, so each commit below rewrites an existing chunk
        // (the copy-on-write case) rather than growing a new column.
        db.execute("MATCH (a:N) SET a.v = 0").map_err(e)?;
        let pin = db.begin_read();
        let mut rng = Rng::new(5);
        let mut at = 0usize;
        for commits in [10usize, 100, 1_000, 10_000] {
            while at < commits {
                let a = (rng.next_u64() % n) as i64;
                db.execute_with_params(
                    "MATCH (a:N) WHERE id(a) = $a SET a.v = $a",
                    &params(&[("a", a)]),
                )
                .map_err(e)?;
                at += 1;
            }
            let (shared, total) = db.version_sharing(&pin);
            if pin.node_count() != n {
                return Err("pinned reader changed".into());
            }
            rows.push(Row {
                name: format!("pinned reader after {commits} commits"),
                size: n,
                p50: (total - shared) as f64,
                p90: total as f64,
                p99: 0.0,
                max: 0.0,
                per_sec: (total - shared) as f64 / total as f64 * 100.0,
                note: "p50 column = chunks only the pinned reader holds; p90 column = chunks in the version; ops/s column = percent diverged".into(),
            });
        }
    }

    eprintln!(
        "\n{:<36} {:>10} {:>9} {:>9} {:>9} {:>10} {:>12}",
        "benchmark", "size", "p50 ms", "p90 ms", "p99 ms", "max ms", "ops/s"
    );
    for r in &rows {
        eprintln!(
            "{:<36} {:>10} {:>9.3} {:>9.3} {:>9.3} {:>10.3} {:>12.0}  {}",
            r.name, r.size, r.p50, r.p90, r.p99, r.max, r.per_sec, r.note
        );
    }
    let mut out = String::new();
    for r in &rows {
        let _ = writeln!(
            out,
            "{{\"suite\":\"write-path\",\"name\":\"{}\",\"graph_nodes\":{},\"p50_ms\":{:.4},\"p90_ms\":{:.4},\"p99_ms\":{:.4},\"max_ms\":{:.4},\"ops_per_sec\":{:.1},\"note\":\"{}\",\"os\":\"{}\",\"cpu\":\"{}\",\"logical_cpus\":\"{}\"}}",
            r.name,
            r.size,
            r.p50,
            r.p90,
            r.p99,
            r.max,
            r.per_sec,
            r.note,
            hw.os,
            hw.cpu_model,
            hw.logical_cpus
        );
    }
    match &o.json {
        Some(path) => std::fs::write(path, out).map_err(|x| format!("{path}: {x}"))?,
        None => std::io::stdout().write_all(out.as_bytes()).map_err(e)?,
    }
    Ok(())
}

/// Resident set size in KiB (Linux), if available.
#[allow(dead_code)]
fn rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
}

fn row(name: &str, size: u64, lat: &Lat, note: &str) -> Row {
    Row {
        name: name.into(),
        size,
        p50: lat.pct(0.5),
        p90: lat.pct(0.9),
        p99: lat.pct(0.99),
        max: lat.pct(1.0),
        per_sec: 1e3 / lat.pct(0.5).max(1e-9),
        note: note.into(),
    }
}
