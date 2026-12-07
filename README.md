# CactusDB

CactusDB is an *experimental* Rust-based property graph database built around [SuiteSparse:GraphBLAS](https://github.com/DrTimothyAldenDavis/GraphBLAS), with an openCypher-oriented query engine, Bolt connectivity, snapshot transactions and a cost-based query optimizer. It is available as an early alpha for evaluation and community feedback. **Production-critical use is not yet recommended**.

Clients connect with the Bolt protocol (so existing Neo4j drivers work).

The graph engine currently passes **3775/3897** TCK scenarios (**96.9%**).

Target use cases: fraud detection and analysis, knowledge graphs for AI/LLM applications, and agent memory / GraphRAG.

## Goals for v0.1.0

openCypher-targeting query language · high-performance traversal on sparse matrices · property indexes · transactions (snapshot reads, serialized writers) · Bolt server with TLS and coarse role-based access control · in-memory storage with a write-ahead log and snapshots · query optimization · reproducible benchmarks.

Not in v0.1.0: replication, analytics, larger-than-memory storage, Windows support, per-label or per-property permissions.

## Repository layout

| Path | Crate | Purpose |
|---|---|---|
| `cypher/` | `cactusdb-cypher` | Lexer, parser, AST |
| `graph/` | `cactusdb-graph` | The engine: store, planner, executor, embedded `Database` API |
| `protocol/` | `cactusdb-protocol` | The Bolt wire protocol without I/O or an engine (PackStream, framing, handshake, messages, status types), shared by the server and the Rust client library (tags and layouts of Bolt structures, certificate fingerprints, connection strings) |
| `matrix/` | `cactusdb-matrix` | Internal safe sparse-matrix backend over GraphBLAS |
| `sys/` | `cactusdb-sys` | FFI and build script for SuiteSparse:GraphBLAS |
| `tck/` | `cactusdb-tck` | openCypher TCK runner with a grow-only allow-list |
| `bench/` | `cactusdb-bench` | Benchmark harness |
| `docs/` | | ADRs, how-tos |
| `book/` | | mdBook for users and client developers |
| `site/` | | GitHub Pages landing page |

The Rust client library (`cargo add cactusdb`) lives in its own repository, `cactusdb-rs`.

## Quick start

```text
cargo test                                # parser, FFI crate, TCK runner: no C toolchain needed
scripts/test-native.sh                    # engine, matrix backend, benchmarks: builds GraphBLAS once
scripts/fetch-tck.sh                      # fetch the pinned openCypher TCK
cargo run -p cactusdb-tck -- run          # conformance baseline and ratchet check
```

Try the engine (needs CMake and a C compiler; the first run builds GraphBLAS, several minutes):

```text
scripts/fetch-graphblas.sh
export CACTUSDB_GRAPHBLAS_SRC=$PWD/third_party/GraphBLAS
cargo run -p cactusdb-graph --example embedded --features "vendored compact openmp"
```

Details: [docs/howto/building-graphblas.md](docs/howto/building-graphblas.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option. Third-party notices are in [NOTICE](NOTICE).

Contributions are accepted under the same terms and require a DCO sign-off; see [CONTRIBUTING.md](CONTRIBUTING.md).

"Cypher" is a registered trademark of Neo4j, Inc. CactusDB targets the openCypher specification and is not approved or certified by the openCypher Implementers Group or Neo4j.
