# cactusdb-graph

The CactusDB engine: catalog, columnar property store, sparse-matrix topology, planner, executor, and the embedded `Database` API.

```rust,no_run
use cactusdb_graph::Database;

let db = Database::open_in_memory()?;
db.execute("CREATE (:Person {name: 'Ann'})-[:KNOWS]->(:Person {name: 'Bob'})")?;
for row in &db.execute("MATCH (a)-[:KNOWS]->(b) RETURN a.name, b.name")? {
    println!("{:?}", row.values());
}
# Ok::<(), cactusdb_graph::Error>(())
```

**Linking needs GraphBLAS.** Enable the `vendored` (build the pinned source) or `system` feature, or run `scripts/test-native.sh` from the repository root. See `docs/howto/building-graphblas.md`.
