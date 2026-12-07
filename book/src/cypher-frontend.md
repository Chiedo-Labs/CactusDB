# Parsing and checking Cypher from Rust

The Cypher front end is a standalone crate, `cactusdb-cypher`, with no runtime dependencies and no link to the
database engine. Use it to validate queries before sending them, to build editor tooling or linters, or
as the front end of another engine.

> Status: complete for openCypher 9 specification.

## Parse and check a query

```rust
use cactusdb_cypher::{analyze_with_source, parse, to_cypher, AnalyzeOptions};

fn main() {
    let src = "MATCH (p:Person)-[:KNOWS*1..3]->(f) WHERE f.age > 30 \
               RETURN f.name AS name, count(*) AS paths ORDER BY paths DESC";

    // 1. Parse: grammar and clause structure. Spans point into `src`.
    let query = match parse(src) {
        Ok(q) => q,
        Err(e) => {
            eprintln!("{}", e.render(src)); // caret-annotated, with suggestions
            return;
        }
    };

    // 2. Analyze: scoping, types, aggregation, parameters.
    match analyze_with_source(&query, src, &AnalyzeOptions::default()) {
        Ok(info) => println!("columns: {:?}, read-only: {}", info.columns, info.read_only),
        Err(e) => eprintln!("{}", e.render(src)),
    }

    // 3. Print it back in a canonical layout.
    println!("{}", to_cypher(&query));
}
```

## Reading errors

Every error is a `ParseError`. Branch on the stable `class`, show `render(source)` to people.

```rust
use cactusdb_cypher::{analyze, parse, AnalyzeOptions, ErrorClass};

let query = parse("MATCH (person:Person) RETURN persn.name").unwrap();
let err = analyze(&query, &AnalyzeOptions::default()).unwrap_err();

assert_eq!(err.class, ErrorClass::UndefinedVariable);
println!("{}", err.render("MATCH (person:Person) RETURN persn.name"));
// semantic error [UndefinedVariable] at line 1, column 30: variable `persn` is not defined
//   MATCH (person:Person) RETURN persn.name
//                                ^^^^^
//   help: did you mean `person`?
```

`err.kind` tells *invalid* (`Syntax`, `Semantic`) from *valid but not implemented by this engine*
(`Unsupported`). `err.class.tck_name()` gives the openCypher TCK's name for the error.

## Telling the checker about your environment

```rust
use std::collections::BTreeSet;
use cactusdb_cypher::{AnalyzeOptions, FunctionSig, ProcedureSig, StaticType};

let mut options = AnalyzeOptions::default();
// Report `$param` references that will not be bound:
options.parameters = Some(BTreeSet::from(["min_age".to_string()]));
// Your own functions and procedures:
options.functions.push(FunctionSig::scalar(
    "geo.distance", 2, Some(2), StaticType::Any, StaticType::Float,
));
options.procedures.push(ProcedureSig::new(
    "db.labels",
    vec![],
    vec![("label".to_string(), StaticType::String)],
));
```

Calls to functions and procedures that are not registered are reported (`UnknownFunction`,
`ProcedureNotFound`) with a suggestion when a registered name is close.

## Limits

Input is untrusted, so nesting (64 levels), operator-chain length (500 operands) and stack use are
bounded; exceeding a limit is an ordinary `UnexpectedSyntax` error.

The repository's `cypher/examples/parse_and_analyze.rs` runs a larger set of good and bad queries;
`docs/cypher-front-end.md` is the full reference.
