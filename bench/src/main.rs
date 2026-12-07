//! Benchmark harness (the `micro` suite).
//!
//! The harness follows the rules in `docs/benchmarks.md`: every workload is **verified against a
//! plain-Rust reference before any timing is recorded**, warm-up runs are discarded, and raw
//! results are emitted as JSON lines so CI can archive them.
//!
//! ```text
//! cactusdb-bench --list
//! cactusdb-bench micro [--smoke] [--n NODES] [--degree D] [--sources S] [--iters I] [--json FILE]
//! cactusdb-bench traversal [--smoke] [--scale S] [--edge-factor F] [--sources N] [--iters I] [--json FILE]
//! cactusdb-bench write-path [--smoke] [--sizes N1,N2,..] [--iters I] [--degree D] [--json FILE]
//! cactusdb-bench optimizer [--smoke] [--people N] [--iters I] [--json FILE]
//! cactusdb-bench concurrency [--smoke] [--secs S] [--json FILE]
//! ```

mod concurrency;
mod graphgen;
mod hw;
mod micro;
mod optimizer;
mod report;
mod traversal;
mod writepath;

/// A named benchmark suite and the milestone that introduces it.
struct Suite {
    name: &'static str,
    description: &'static str,
    starts: &'static str,
}

const SUITES: &[Suite] = &[
    Suite {
        name: "micro",
        description: "parser, matrix k-hop kernels, engine 1/2/3-hop queries (M1: available)",
        starts: "M1",
    },
    Suite {
        name: "traversal",
        description: "Graph500-style BFS, k-hop and shortest paths on R-MAT power-law graphs (M3: available)",
        starts: "M3",
    },
    Suite {
        name: "write-path",
        description: "write latency vs graph size, bulk and durable commit rates, readers under a writer (M4: available)",
        starts: "M4",
    },
    Suite {
        name: "optimizer",
        description: "what the optimizer and indexes buy: index seeks, start-node choice, expansion mode, plan cache (M6: available)",
        starts: "M6",
    },
    Suite {
        name: "concurrency",
        description: "durable commit scaling and group commit, batch size, one writer per graph, readers under a writer (M7: available)",
        starts: "M7",
    },
    Suite {
        name: "ldbc-snb-interactive",
        description: "LDBC SNB Interactive over Bolt",
        starts: "M5-M6",
    },
    Suite {
        name: "ldbc-finbench",
        description: "LDBC FinBench (fraud-detection workload)",
        starts: "M5-M6",
    },
    Suite {
        name: "ldbc-graphalytics",
        description: "algorithm correctness and speed",
        starts: "M8",
    },
    Suite {
        name: "vector",
        description: "ANN recall/latency and hybrid retrieval",
        starts: "M9",
    },
    Suite {
        name: "cluster",
        description: "failover time, follower-read staleness",
        starts: "M11",
    },
];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str).unwrap_or("--list") {
        "--list" => {
            println!("{:<24} {:<8} description", "suite", "starts");
            for s in SUITES {
                println!("{:<24} {:<8} {}", s.name, s.starts, s.description);
            }
        }
        "micro" => match micro::Options::parse(&args[1..]) {
            Ok(opts) => {
                if let Err(e) = micro::run(&opts) {
                    eprintln!("benchmark failed: {e}");
                    std::process::exit(1);
                }
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        },
        "traversal" => match traversal::Options::parse(&args[1..]) {
            Ok(opts) => {
                if let Err(e) = traversal::run(&opts) {
                    eprintln!("benchmark failed: {e}");
                    std::process::exit(1);
                }
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        },
        "write-path" => match writepath::Options::parse(&args[1..]) {
            Ok(opts) => {
                if let Err(e) = writepath::run(&opts) {
                    eprintln!("benchmark failed: {e}");
                    std::process::exit(1);
                }
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        },
        "optimizer" => match optimizer::Options::parse(&args[1..]) {
            Ok(opts) => {
                if let Err(e) = optimizer::run(&opts) {
                    eprintln!("benchmark failed: {e}");
                    std::process::exit(1);
                }
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        },
        "concurrency" => match concurrency::Options::parse(&args[1..]) {
            Ok(opts) => {
                if let Err(e) = concurrency::run(&opts) {
                    eprintln!("benchmark failed: {e}");
                    std::process::exit(1);
                }
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        },
        other => {
            eprintln!(
                "unknown argument {other:?}; supported: --list, micro, traversal, write-path, optimizer, concurrency"
            );
            std::process::exit(2);
        }
    }
}
