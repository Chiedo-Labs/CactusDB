//! The `concurrency` suite: how the single writer per graph scales, and whether readers stay
//! steady while it works.
//!
//! * `commit-scaling`: durable auto-commit writers (`fsync = always`), 1 to 8 threads, with and
//!   without the group-commit delay: commits per second, `fsync`s, commits per `fsync`, latency.
//! * `batch-size`: one writer, `Database::execute_batch` with 1 to 1000 statements per commit:
//!   statements per second (the lever for bulk writes through a single writer).
//! * `graphs-scaling`: one writer per graph on 1, 2 and 4 graphs: total commits per second.
//!   Graphs have independent latches, so this is the only way writes scale past one writer.
//! * `read-under-write`: point reads with no writer, with one in-memory writer and with one
//!   durable writer: reads per second and latency, and the ratio to the idle baseline.
//!
//! Every phase checks what it did (rows created == statements issued) before it reports. The
//! hardware line matters: on a machine with one logical CPU the thread counts show contention,
//! not parallel speedup.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cactusdb_graph::{Config, Database, FsyncPolicy, Graphs, GraphsConfig, Params, Value};

pub(crate) struct Options {
    pub smoke: bool,
    pub secs: f64,
    pub json: Option<String>,
}

impl Options {
    pub(crate) fn parse(args: &[String]) -> Result<Self, String> {
        let mut o = Options {
            smoke: false,
            secs: 3.0,
            json: None,
        };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--smoke" => {
                    o.smoke = true;
                    o.secs = 0.6;
                }
                "--secs" => {
                    o.secs = it
                        .next()
                        .and_then(|v| v.parse().ok())
                        .ok_or("--secs needs a number")?;
                }
                "--json" => o.json = Some(it.next().ok_or("--json needs a path")?.clone()),
                other => {
                    return Err(format!(
                        "unknown option {other:?}; supported: --smoke --secs --json"
                    ));
                }
            }
        }
        Ok(o)
    }
}

struct Row {
    suite: &'static str,
    case: String,
    per_sec: f64,
    unit: &'static str,
    p50_ms: f64,
    p99_ms: f64,
    extra: Vec<(&'static str, String)>,
}

fn pct(sorted: &[Duration], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() as f64 - 1.0) * q).round() as usize;
    sorted[i].as_secs_f64() * 1e3
}

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("cactusdb-bench-conc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("temp dir");
    p
}

fn e<T: std::fmt::Display>(x: T) -> String {
    x.to_string()
}

fn durable(dir: &PathBuf, delay: Option<Duration>) -> Config {
    let _ = dir;
    Config {
        fsync: FsyncPolicy::Always,
        group_commit_delay: delay,
        ..Config::default()
    }
}

/// Runs `writers` threads against databases chosen by `pick`, each doing `work(i)` until the
/// deadline; returns (operations, sorted latencies, elapsed).
fn drive<F>(secs: f64, writers: usize, work: F) -> Result<(u64, Vec<Duration>, Duration), String>
where
    F: Fn(usize, u64) -> Result<(), String> + Sync,
{
    let stop = AtomicBool::new(false);
    let ops = AtomicU64::new(0);
    let start = Instant::now();
    let mut all: Vec<Duration> = Vec::new();
    let err = std::sync::Mutex::new(None::<String>);
    std::thread::scope(|s| {
        let mut hs = Vec::new();
        for w in 0..writers {
            let (stop, ops, work, err) = (&stop, &ops, &work, &err);
            hs.push(s.spawn(move || {
                let mut lat = Vec::new();
                let mut i = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let t = Instant::now();
                    if let Err(x) = work(w, i) {
                        *err.lock().unwrap() = Some(x);
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                    lat.push(t.elapsed());
                    ops.fetch_add(1, Ordering::Relaxed);
                    i += 1;
                }
                lat
            }));
        }
        std::thread::sleep(Duration::from_secs_f64(secs));
        stop.store(true, Ordering::Relaxed);
        for h in hs {
            all.extend(h.join().unwrap());
        }
    });
    if let Some(x) = err.into_inner().unwrap() {
        return Err(x);
    }
    all.sort();
    Ok((ops.load(Ordering::Relaxed), all, start.elapsed()))
}

fn count(db: &Database, label: &str) -> Result<i64, String> {
    db.execute(&format!("MATCH (n:{label}) RETURN count(n)"))
        .map_err(e)?
        .rows()[0][0]
        .as_i64()
        .ok_or_else(|| "count was not an integer".to_string())
}

fn commit_scaling(o: &Options, rows: &mut Vec<Row>) -> Result<(), String> {
    for delay in [None, Some(Duration::from_micros(200))] {
        for writers in [1usize, 2, 4, 8] {
            let dir = tmp("commit");
            let db = Database::open_with_config(&dir, durable(&dir, delay)).map_err(e)?;
            let (ops, lat, took) = drive(o.secs, writers, |_, _| {
                db.execute("CREATE (:W)").map(|_| ()).map_err(e)
            })?;
            if count(&db, "W")? != ops as i64 {
                return Err("commit-scaling verification failed".into());
            }
            let s = db.stats();
            rows.push(Row {
                suite: "commit-scaling",
                case: format!(
                    "{writers} writers, group-commit delay {}",
                    delay.map_or("off".into(), |d| format!("{} us", d.as_micros()))
                ),
                per_sec: ops as f64 / took.as_secs_f64(),
                unit: "commits/s",
                p50_ms: pct(&lat, 0.5),
                p99_ms: pct(&lat, 0.99),
                extra: vec![
                    ("fsyncs", s.fsyncs.to_string()),
                    (
                        "commits_per_fsync",
                        format!("{:.2}", ops as f64 / s.fsyncs.max(1) as f64),
                    ),
                    (
                        "writer_wait_ms_per_commit",
                        format!(
                            "{:.3}",
                            s.write_wait_total.as_secs_f64() * 1e3 / ops.max(1) as f64
                        ),
                    ),
                ],
            });
            drop(db);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    Ok(())
}

fn batch_size(o: &Options, rows: &mut Vec<Row>) -> Result<(), String> {
    for size in [1usize, 10, 100, 1000] {
        let dir = tmp("batch");
        let db = Database::open_with_config(&dir, durable(&dir, None)).map_err(e)?;
        let stmts: Vec<(&str, Params)> = (0..size)
            .map(|i| {
                let mut p = Params::new();
                p.insert("i".into(), Value::Int(i as i64));
                ("CREATE (:B {i: $i})", p)
            })
            .collect();
        let (batches, lat, took) = drive(o.secs, 1, |_, _| {
            db.execute_batch(&stmts).map(|_| ()).map_err(e)
        })?;
        if count(&db, "B")? != (batches as i64) * size as i64 {
            return Err("batch-size verification failed".into());
        }
        rows.push(Row {
            suite: "batch-size",
            case: format!("{size} statements per commit"),
            per_sec: (batches * size as u64) as f64 / took.as_secs_f64(),
            unit: "statements/s",
            p50_ms: pct(&lat, 0.5),
            p99_ms: pct(&lat, 0.99),
            extra: vec![(
                "commits_per_s",
                format!("{:.1}", batches as f64 / took.as_secs_f64()),
            )],
        });
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
    Ok(())
}

fn graphs_scaling(o: &Options, rows: &mut Vec<Row>) -> Result<(), String> {
    for n in [1usize, 2, 4] {
        let dir = tmp("graphs");
        let graphs = Graphs::open(&dir, durable(&dir, None), GraphsConfig::default()).map_err(e)?;
        let dbs: Vec<Database> = (0..n)
            .map(|i| graphs.create(&format!("g{i}")))
            .collect::<Result<_, _>>()
            .map_err(e)?;
        let (ops, lat, took) = drive(o.secs, n, |w, _| {
            dbs[w].execute("CREATE (:W)").map(|_| ()).map_err(e)
        })?;
        let total: i64 = dbs.iter().map(|d| count(d, "W")).sum::<Result<_, _>>()?;
        if total != ops as i64 {
            return Err("graphs-scaling verification failed".into());
        }
        rows.push(Row {
            suite: "graphs-scaling",
            case: format!("{n} graphs, one writer each"),
            per_sec: ops as f64 / took.as_secs_f64(),
            unit: "commits/s (total)",
            p50_ms: pct(&lat, 0.5),
            p99_ms: pct(&lat, 0.99),
            extra: vec![],
        });
        drop(dbs);
        drop(graphs);
        let _ = std::fs::remove_dir_all(&dir);
    }
    Ok(())
}

fn read_under_write(o: &Options, rows: &mut Vec<Row>) -> Result<(), String> {
    let nodes: i64 = if o.smoke { 2_000 } else { 20_000 };
    let mut baseline = 0.0;
    for (case, writer) in [
        ("no writer", None),
        ("one in-memory writer", Some(false)),
        ("one durable writer (fsync always)", Some(true)),
    ] {
        let dir = tmp("rw");
        let cfg = if writer == Some(true) {
            durable(&dir, None)
        } else {
            Config::default()
        };
        let db = if writer == Some(true) {
            Database::open_with_config(&dir, cfg).map_err(e)?
        } else {
            Database::with_config(cfg).map_err(e)?
        };
        db.create_nodes(Some("N"), nodes as u64).map_err(e)?;
        let db = Arc::new(db);
        let stop = Arc::new(AtomicBool::new(false));
        let wrote = Arc::new(AtomicU64::new(0));
        let wh = writer.map(|_| {
            let (db, stop, wrote) = (db.clone(), stop.clone(), wrote.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    db.execute("CREATE (:W)").expect("write");
                    wrote.fetch_add(1, Ordering::Relaxed);
                }
            })
        });
        let readers = 2;
        let (ops, lat, took) = drive(o.secs, readers, |r, i| {
            let id = ((i * 7919 + r as u64 * 104_729) % nodes as u64) as i64;
            let mut p = Params::new();
            p.insert("id".into(), Value::Int(id));
            let q = db
                .begin_read()
                .execute_with_params("MATCH (n:N) WHERE id(n) = $id RETURN id(n)", &p)
                .map_err(e)?;
            if q.rows().len() != 1 {
                return Err("point read returned no row".into());
            }
            Ok(())
        })?;
        stop.store(true, Ordering::Relaxed);
        if let Some(h) = wh {
            h.join().unwrap();
        }
        if count(&db, "W")? != wrote.load(Ordering::Relaxed) as i64 {
            return Err("read-under-write verification failed".into());
        }
        let rate = ops as f64 / took.as_secs_f64();
        if writer.is_none() {
            baseline = rate;
        }
        rows.push(Row {
            suite: "read-under-write",
            case: format!("{readers} readers, {case}"),
            per_sec: rate,
            unit: "reads/s",
            p50_ms: pct(&lat, 0.5),
            p99_ms: pct(&lat, 0.99),
            extra: vec![
                ("ratio_to_idle", format!("{:.2}", rate / baseline.max(1e-9))),
                (
                    "writer_commits_per_s",
                    format!(
                        "{:.0}",
                        wrote.load(Ordering::Relaxed) as f64 / took.as_secs_f64()
                    ),
                ),
            ],
        });
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
    Ok(())
}

pub(crate) fn run(o: &Options) -> Result<(), String> {
    let hw = crate::hw::detect();
    eprintln!(
        "concurrency | {} | {} | {} logical cpus | compact GraphBLAS builds are for smoke tests only",
        hw.os, hw.cpu_model, hw.logical_cpus
    );
    let mut rows = Vec::new();
    commit_scaling(o, &mut rows)?;
    batch_size(o, &mut rows)?;
    graphs_scaling(o, &mut rows)?;
    read_under_write(o, &mut rows)?;

    eprintln!(
        "\n{:<18} {:<46} {:>14} {:>10} {:>10}  notes",
        "suite", "case", "rate", "p50 ms", "p99 ms"
    );
    let mut out = String::new();
    for r in &rows {
        let notes: Vec<String> = r.extra.iter().map(|(k, v)| format!("{k}={v}")).collect();
        eprintln!(
            "{:<18} {:<46} {:>9.0} {:<5} {:>10.3} {:>10.3}  {}",
            r.suite,
            r.case,
            r.per_sec,
            r.unit.split(' ').next().unwrap_or(""),
            r.p50_ms,
            r.p99_ms,
            notes.join(" ")
        );
        let extra: Vec<String> = r
            .extra
            .iter()
            .map(|(k, v)| format!("\"{k}\":\"{v}\""))
            .collect();
        out.push_str(&format!(
            "{{\"suite\":\"{}\",\"case\":\"{}\",\"rate\":{:.1},\"unit\":\"{}\",\"p50_ms\":{:.4},\"p99_ms\":{:.4},{},\"os\":\"{}\",\"cpu\":\"{}\",\"logical_cpus\":\"{}\"}}\n",
            r.suite,
            r.case,
            r.per_sec,
            r.unit,
            r.p50_ms,
            r.p99_ms,
            extra.join(","),
            hw.os,
            hw.cpu_model,
            hw.logical_cpus
        ));
    }
    match &o.json {
        Some(path) => std::fs::write(path, out).map_err(|x| format!("{path}: {x}"))?,
        None => std::io::stdout().write_all(out.as_bytes()).map_err(e)?,
    }
    Ok(())
}
