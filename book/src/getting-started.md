# Getting started

> Status: **a server and a Rust library.** The `cactusdb` binary serves Bolt (see [Connecting with Bolt drivers](bolt.md), [Security](security.md) and [Operations](operations.md)); the engine can still be embedded from Rust. Release packaging (binaries, container image) is built by CI when a version is tagged; you can also build from source with `scripts/fetch-graphblas.sh` and `cargo build --release -p cactusdb-server --features vendored,compact,openmp`.

## Embedded use

The engine is a Rust library. It needs SuiteSparse:GraphBLAS at link time; the repository can build the pinned version for you (CMake and a C compiler required, several minutes the first time):

```text
git clone https://github.com/OWNER/cactusdb && cd cactusdb
scripts/fetch-graphblas.sh
export CACTUSDB_GRAPHBLAS_SRC=$PWD/third_party/GraphBLAS
cargo run -p cactusdb-graph --example embedded --features "vendored compact openmp"
```

```rust
use cactusdb_graph::Database;

let mut db = Database::open_in_memory()?;
db.execute("CREATE (:Person {name: 'Ann'})-[:KNOWS]->(:Person {name: 'Bob'})")?;
let result = db.execute("MATCH (a:Person)-[:KNOWS]->(b) RETURN a.name, b.name")?;
for row in &result {
    println!("{} knows {}", row.get(0).unwrap(), row.get(1).unwrap());
}
```

The [Cypher support](cypher-support.md) page lists what the query subset covers. Everything is in memory and single-threaded, and nothing is saved to disk.

## Bolt prototype

What you can also do today is run the Bolt prototype and connect to it with a real driver (see [Connecting with Bolt drivers](bolt.md)).
