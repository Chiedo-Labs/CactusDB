# Benchmark methodology

Published numbers must be reproducible and fair. The rules (from the milestone plan):

- Identical hardware and datasets; documented scale factors; cold and warm runs reported separately.
- Report p50, p95, p99 latency, throughput, load time, and memory footprint, not only averages.
- Publish the harness, configurations, raw data, and exact versions.
- Let maintainers of other systems review their configuration before publication; include results where CactusDB loses.
- Verify result correctness against a reference before timing counts.
- **Never publish numbers from a `compact` GraphBLAS build** (generic kernels).
- Run a small suite nightly and the full suite for each tagged release.

`cactusdb-bench` (`cactusdb-bench --list`) lists the planned suites and when each starts.

## The `micro` suite

Parser throughput, batched k-hop on the matrix backend (`mxm` over `ANY.PAIR`), and 1-, 2- and 3-hop Cypher queries on a deterministic skewed synthetic multigraph (parallel edges and self loops included). Every workload is checked against a plain-Rust reference before it is timed; the harness exits non-zero on any mismatch.

```text
scripts/fetch-graphblas.sh
export CACTUSDB_GRAPHBLAS_SRC=$PWD/third_party/GraphBLAS
export CACTUSDB_GRAPHBLAS_BUILD_DIR=$PWD/.native-build/graphblas
# smoke run (compact kernels; for correctness only):
cargo run --release -p cactusdb-bench --features "vendored compact openmp" -- micro --smoke
# measurement run: full kernels, explicit sizes, raw JSON lines:
cargo run --release -p cactusdb-bench --features "vendored openmp" -- micro --n 1000000 --degree 8 --sources 256 --json micro.json
python3 scripts/bench-summary.py micro.json
```

CI runs the smoke configuration on every push and pull request and archives the JSON as an artifact. Shared runners and compact kernels make those timings useful for spotting gross regressions and broken workloads only, so there is no timing threshold yet. Each result records the GraphBLAS build kind and `OMP_NUM_THREADS`.

## Where to run what

Decision: dedicated benchmark hardware and a full-kernel CI build are deferred; the likely route is a powerful cloud instance later. Until then:

| Purpose | Dev machine (for example the 2017 dual-core Intel MacBook) | CI runner | Dedicated hardware (later) |
|---|---|---|---|
| Correctness of every workload | Yes | Yes | Yes |
| Spotting your own regressions (before/after on the same machine, same build) | Yes, if plugged in, idle, and the build kind is the same | Gross regressions only (shared, noisy) | Yes |
| Design experiments such as spike B | Yes, within its limits | No | Yes |
| Scaling beyond the machine's physical cores | No | No | Yes |
| Numbers you publish or compare with other databases | **No** | **No** | Yes, with the rules above |

What the laptop measured about itself: repeats of one configuration agreed within about 1% on throughput, so a before/after difference of 5% or more is meaningful there; tail latencies (p99) were far noisier, especially when oversubscribed. It has two physical cores and four hardware threads, so anything it says about parallel scaling stops at two cores plus roughly 55% from hyperthreading.

Every `cactusdb-bench` result records the OS, CPU model, logical and physical CPU counts, `OMP_NUM_THREADS`, `OMP_WAIT_POLICY`, and whether GraphBLAS was a compact build, so a result file says which of the columns above it belongs to. When publishing becomes a goal, choose a dedicated (not burstable) instance, pin the CPU frequency policy, and state the instance type in the results.

## The Cypher front end

`cargo bench -p cactusdb-cypher --bench parse` measures parsing, parse-plus-analysis and pretty-printing
on small, medium and large queries and, if `CACTUSDB_BENCH_CORPUS` points at a corpus (a directory from
`cactusdb-tck export-corpus`), on every TCK query. `--json` prints one JSON object per line; the `cypher-bench` CI job archives it. The benchmark has no dependencies, and no timing
threshold yet, for the same reasons as the micro suite. Numbers recorded on a shared single-core
sandbox while other jobs ran are in the M2 report; treat them as a floor, not a result.

## The `traversal` suite

`cactusdb-bench traversal [--smoke] [--scale S] [--edge-factor F] [--sources N] [--iters I] [--json FILE]`
generates a Graph500-style R-MAT graph (`a=0.57, b=0.19, c=0.19, d=0.05`, permuted ids, parallel
edges and self loops kept) and measures, after verifying each against a plain-Rust reference:

| Workload | What it measures |
|---|---|
| `bfs/matrix-levels` | level-synchronous BFS, one `mxm` per level, reported as traversed edges per second |
| `engine/khop-{1,2,3}-distinct` | `count(DISTINCT x)` over a fixed-length chain from one seed (id seek, batched expand, planner and executor) |
| `engine/shortest-path` | `shortestPath` between random connected pairs (tuple-at-a-time BFS) |

The rules above apply: smoke runs use compact GraphBLAS kernels on a small graph and their timings
must never be published; publishable numbers need the full kernels, a real multi-core machine and
the hardware description the harness records.

## The `write-path` suite

`cactusdb-bench write-path [--smoke] [--sizes N1,N2,..] [--iters I] [--degree D] [--json FILE]`
builds a graph of each size (bulk-loaded nodes, a skewed random edge set, default degree 4),
verifies its counts, and measures:

| Workload | What it measures |
|---|---|
| `create-edge`, `set-property`, `create-node` (auto-commit) | latency (p50/p90/p99/max) of one statement that is its own transaction, per graph size |
| `create+detach-delete tx` | an explicit transaction of two statements and one commit, touching the delta |
| `bulk create` | nodes per second when a transaction carries 1,000 creates |
| `merge: commit that merges` | the cost of the one commit that pushes a delta over its threshold (an `O(nnz)` spike), against an ordinary commit, per graph size |
| `create-edge, delta of ~N entries` | commit latency as the unmerged delta grows (it is linear: every commit rebuilds the delta's matrices), which is what bounds the merge policy's ceiling |
| `1-hop read, no writer` / `writer committing` | read latency on a snapshot with and without a writer committing continuously |
| `durable commits, N writers, fsync=...` | commits per second on a durable database with 1, 4 and 16 writers, with `fsync` on every commit and with it off (group commit should make more writers cheaper per commit; the `never` rows isolate the engine from the disk) |
| `pinned reader after N commits` | how many chunks a reader pinned at the start keeps alive that the newest version no longer shares, after 10 to 10,000 single-property commits (the copy-on-write memory cost) |

Every workload checks the resulting state before a number is recorded. The rules above apply:
smoke runs use compact GraphBLAS kernels on a small graph and must never be published, and
`fsync` timings depend entirely on the storage the temporary directory lives on.

## The `optimizer` suite

`cactusdb-bench optimizer [--smoke] [--people N] [--iters I] [--json FILE]` builds two identical
graphs (people, cities, `LIVES_IN` and skewed `KNOWS` relationships), one with the optimizer off and
one with it on (both with the same two indexes), and for each workload verifies that both return the
same rows before timing them. It also compares the optimized engine with and without the
small-frontier expansion path, with and without the plan cache, and bulk-loading with and without an
index.

It reports **ratios** (naive median over optimized median). `scripts/bench-check.py` compares them
with the floors in `bench/baselines/optimizer.json` and fails CI when one drops, because ratios
measured on the same machine in the same run survive noisy shared runners. Absolute times are
archived in the per-commit artifact `bench-optimizer.json` for trend inspection and never gate.
Raise a floor when the optimizer improves; a failure means a plan got worse.
