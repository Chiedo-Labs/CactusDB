# cactusdb-cypher

The openCypher front end of [CactusDB](https://github.com/Chiedo-Labs/CactusDB): lexer, parser, AST,
pretty-printer and semantic analysis. Pure Rust, **no runtime dependencies**, independent of any storage
engine, so it can be used on its own for tools, linters and other engines.

```rust
use cactusdb_cypher::{analyze, parse, AnalyzeOptions};

let query = parse("MATCH (a:Person)-[:KNOWS]->(b) WHERE b.age > 30 RETURN b.name AS name")?;
let info = analyze(&query, &AnalyzeOptions::default())?;
assert_eq!(info.columns, ["name"]);

// Errors are located and classified, with suggestions.
let err = analyze(&parse("RETURN missing")?, &AnalyzeOptions::default()).unwrap_err();
assert_eq!(err.class.tck_name(), "UndefinedVariable");
# Ok::<(), cactusdb_cypher::ParseError>(())
```

## What it covers

- **The whole openCypher 9 grammar**: `MATCH`/`OPTIONAL MATCH`, `UNWIND`, `CREATE`, `MERGE` (with
  `ON CREATE`/`ON MATCH`), `SET`, `REMOVE`, `DELETE`/`DETACH DELETE`, `WITH`, `RETURN`, `CALL ... YIELD`,
  `UNION [ALL]`; variable-length and named paths, `shortestPath`; `CASE`, list and pattern
  comprehensions, `all/any/none/single`, `reduce`, slices, map and list literals, pattern predicates,
  `EXISTS { }` subqueries, chained comparisons.
- **`parse`** returns a span-annotated AST. **`to_cypher`** prints it back (minimal parentheses; the round
  trip is tested). **`analyze`** checks scoping, clause composition, types (with `null` handled as in
  three-valued logic), aggregation validity, parameters and procedure calls.
- **Errors** are `ParseError`s with a stable `ErrorClass` (the openCypher TCK's compile-time error names),
  a span, `render()` for caret-annotated output, and "did you mean" help.
- **Hardened**: nesting, chain length and stack use are bounded; hostile input gives an error, never a
  crash. Fuzzed (`fuzz/`) and property-tested.

Conformance: all 4,834 queries of the pinned openCypher TCK parse and round-trip, and all 600 scenarios
that expect a compile-time error produce exactly the expected error class (`cactusdb-tck frontend`).
See the repository's `docs/cypher-front-end.md` for the grammar coverage table, error classes, limits and
extension points (custom functions and procedures).

## Stability

`0.x`. The AST is shaped to grow (GQL later): enums and growing structs are `#[non_exhaustive]`. Error
*messages* are not API; `ErrorClass` values are.

*"Cypher" is a registered trademark of Neo4j, Inc. This crate targets the openCypher specification and
is not approved or certified by the openCypher Implementers Group.*

Licensed under either of MIT or Apache-2.0, at your option.
