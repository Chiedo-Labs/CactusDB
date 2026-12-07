//! `cactusdb-tck` command line: list scenarios, run them, and enforce the allow-list ratchet.

use std::path::PathBuf;
use std::process::ExitCode;

use cactusdb_tck::frontend::{Problem, check_frontend, export_corpus, extract_all};
use cactusdb_tck::{NullEngine, check_ratchet, discover, read_allowlist, run_all, write_allowlist};

struct Args {
    command: String,
    features: PathBuf,
    allowlist: PathBuf,
    update: bool,
    exceptions: PathBuf,
    /// Positional argument after the command (the corpus directory for `export-corpus`).
    target: Option<PathBuf>,
    graphs: PathBuf,
    report: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let command = it.next().ok_or(
        "usage: cactusdb-tck <list|run|frontend|export-corpus DIR> [--features DIR] [--allowlist FILE] \
         [--update-allowlist] [--exceptions FILE]",
    )?;
    let mut args = Args {
        command,
        features: PathBuf::from("tck/features"),
        allowlist: PathBuf::from("tck/allowlist.txt"),
        update: false,
        exceptions: PathBuf::from("tck/frontend-exceptions.txt"),
        target: None,
        graphs: PathBuf::from("third_party/openCypher/tck/graphs"),
        report: None,
    };
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--features" => args.features = it.next().ok_or("--features needs a value")?.into(),
            "--allowlist" => args.allowlist = it.next().ok_or("--allowlist needs a value")?.into(),
            "--update-allowlist" => args.update = true,
            "--graphs" => args.graphs = it.next().ok_or("--graphs needs a value")?.into(),
            "--report" => args.report = Some(it.next().ok_or("--report needs a value")?.into()),
            "--exceptions" => {
                args.exceptions = it.next().ok_or("--exceptions needs a value")?.into()
            }
            other if !other.starts_with("--") && args.target.is_none() => {
                args.target = Some(other.into());
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if args.command == "engine" && args.allowlist == *"tck/allowlist.txt" {
        args.allowlist = PathBuf::from("tck/engine-allowlist.txt");
    }
    Ok(args)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    if !args.features.is_dir() {
        eprintln!(
            "{} not found. Run scripts/fetch-tck.sh first (the TCK is not vendored).",
            args.features.display()
        );
        return ExitCode::from(2);
    }
    if args.command == "frontend" || args.command == "export-corpus" {
        return frontend_command(&args);
    }
    let discovery = match discover(&args.features) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    for f in &discovery.fallback_features {
        eprintln!("note: {f} was not accepted by the Gherkin parser; scenarios found lexically");
    }
    let scenarios = discovery.scenarios;
    let feature_files: std::collections::BTreeSet<&str> =
        scenarios.iter().map(|s| s.feature.as_str()).collect();

    match args.command.as_str() {
        "list" => {
            println!("feature files: {}", feature_files.len());
            println!("scenarios (outline rows expanded): {}", scenarios.len());
            ExitCode::SUCCESS
        }
        "run" | "engine" => {
            #[cfg(feature = "engine")]
            let mut real = if args.command == "engine" {
                match cactusdb_tck::engine::CactusEngine::load(&args.features, &args.graphs) {
                    Ok(e) => Some(e),
                    Err(e) => {
                        eprintln!("{e}");
                        return ExitCode::from(2);
                    }
                }
            } else {
                None
            };
            #[cfg(not(feature = "engine"))]
            if args.command == "engine" {
                eprintln!("built without the `engine` feature (use scripts/tck-engine.sh)");
                return ExitCode::from(2);
            }
            let started = std::time::Instant::now();
            #[cfg(feature = "engine")]
            let report = match real.as_mut() {
                Some(e) => run_all(e, &scenarios),
                None => run_all(&mut NullEngine, &scenarios),
            };
            #[cfg(not(feature = "engine"))]
            let report = run_all(&mut NullEngine, &scenarios);
            println!("elapsed:   {:.1}s", started.elapsed().as_secs_f64());
            if let Some(path) = &args.report {
                let mut out = String::new();
                for (id, why) in &report.failed {
                    out.push_str(&format!("FAIL\t{id}\t{}\n", why.replace('\n', " ")));
                }
                for id in &report.passed {
                    out.push_str(&format!("PASS\t{id}\n"));
                }
                for (id, why) in &report.unsupported_list {
                    out.push_str(&format!("UNSUP\t{id}\t{}\n", why.replace('\n', " ")));
                }
                let _ = std::fs::write(path, out);
            }
            let allow = match read_allowlist(&args.allowlist) {
                Ok(a) => a,
                Err(e) => {
                    eprintln!("cannot read allow-list: {e}");
                    return ExitCode::from(2);
                }
            };
            let pct = if report.total == 0 {
                0.0
            } else {
                100.0 * report.passed.len() as f64 / report.total as f64
            };
            println!("scenarios: {}", report.total);
            println!("passed:    {} ({pct:.1}%)", report.passed.len());
            println!("failed:    {}", report.failed.len());
            println!(
                "unsupported (counted as not passing): {}",
                report.unsupported
            );
            println!("allow-list entries: {}", allow.len());

            if args.update {
                let mut grown = allow.clone();
                grown.extend(report.passed.iter().cloned());
                if let Err(e) = write_allowlist(&args.allowlist, &grown) {
                    eprintln!("cannot write allow-list: {e}");
                    return ExitCode::from(2);
                }
                println!(
                    "allow-list updated: {} entries (was {})",
                    grown.len(),
                    allow.len()
                );
            }

            let v = check_ratchet(&allow, &report, &scenarios);
            for id in &v.regressed {
                eprintln!("RATCHET: no longer passing: {id}");
            }
            for id in &v.missing {
                eprintln!("RATCHET: scenario no longer exists: {id}");
            }
            if v.regressed.is_empty() && v.missing.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        other => {
            eprintln!("unknown command {other:?}; use list or run");
            ExitCode::from(2)
        }
    }
}

/// `frontend`: parse and analyze every TCK query; `export-corpus DIR`: write them as fuzz seeds.
fn frontend_command(args: &Args) -> ExitCode {
    let cases = match extract_all(&args.features) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    if args.command == "export-corpus" {
        let Some(dir) = &args.target else {
            eprintln!("usage: cactusdb-tck export-corpus DIR");
            return ExitCode::from(2);
        };
        return match export_corpus(&cases, dir) {
            Ok(n) => {
                println!("wrote {n} distinct queries to {}", dir.display());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("cannot write corpus: {e}");
                ExitCode::from(2)
            }
        };
    }
    // Documented exceptions: scenario ids (any problem) that may deviate. Expected to stay empty.
    let exceptions = read_allowlist(&args.exceptions).unwrap_or_default();
    let report = check_frontend(&cases);
    println!("queries checked:               {}", report.queries);
    println!("parsed:                        {}", report.parsed);
    println!(
        "compile-time errors expected:  {} (exact class: {})",
        report.expected_errors, report.correct_errors
    );
    let mut bad = 0;
    for (id, query, problem) in &report.problems {
        if exceptions.contains(id) {
            continue;
        }
        bad += 1;
        let kind = match problem {
            Problem::ParseFailure(m) => format!("parse failure: {m}"),
            Problem::RoundTrip(m) => format!("round trip: {m}"),
            Problem::MissedError(want) => format!("expected {want}, but the query was accepted"),
            Problem::WrongClass { want, got } => format!("expected {want}, got {got}"),
            Problem::FalsePositive(m) => format!("valid query rejected: {m}"),
        };
        eprintln!("FRONTEND: {id}\n  {}\n  {kind}", query.replace('\n', " "));
    }
    println!(
        "problems:                      {bad} ({} excepted)",
        report.problems.len() - bad
    );
    if bad == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
