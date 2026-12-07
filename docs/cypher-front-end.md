# The Cypher front end

Reference for `cactusdb-cypher` (directory `cypher/`).

## API

| Function | Purpose |
|---|---|
| `parse(&str) -> Result<Query, ParseError>` | Whole statement: query, `UNION` of queries, or standalone `CALL`. A single trailing `;` is allowed. |
| `parse_expression(&str)` | One expression (for tools and tests). |
| `analyze(&Query, &AnalyzeOptions) -> Result<Analysis, ParseError>` | Scoping, clause composition, types, aggregation, parameters, procedures. |
| `analyze_with_source(&Query, &str, &AnalyzeOptions)` | Same, with default column names taken from the source text. |
| `to_cypher(&Query)` / `expr_to_cypher(&Expr)` | Pretty-print with minimal parentheses; the round trip is tested. |
| `Expr::for_each_child` | A small building block for visitors. |
| `builtin_functions()` | The built-in function table (names, arity, aggregate flag). |

`Analysis` reports the result columns (and an inferred type per column), the parameters the statement
uses, whether it is read-only, and whether it aggregates. `AnalyzeOptions` carries the parameter names
that will be bound (`None` skips the missing-parameter check), extra `FunctionSig`s and the
`ProcedureSig`s callable with `CALL`. See `cypher/examples/parse_and_analyze.rs`.

## Grammar coverage (openCypher 9)

| Area | Covered |
|---|---|
| Clauses | `MATCH`, `OPTIONAL MATCH`, `UNWIND`, `CREATE`, `MERGE` (+ `ON CREATE`/`ON MATCH SET`), `SET` (property, `=`, `+=`, labels), `REMOVE`, `DELETE`, `DETACH DELETE`, `WITH`, `RETURN` (`DISTINCT`, `*`, `ORDER BY`, `SKIP`, `LIMIT`), `CALL ... YIELD` (explicit, implicit and `YIELD *`), `UNION [ALL]`, standalone `CALL` |
| Patterns | labels, properties (literal map or `$param`), relationship type alternatives (`:A\|B`, `:A\|:B`), all four arrow forms with and without detail, variable length (`*`, `*n`, `*a..b`, `*..b`, `*a..`), named paths, `shortestPath`, `allShortestPaths`, several parts |
| Expressions | literals (decimal, hex, octal, float, string with all escapes), parameters (`$name`, `$0`, `` $`odd` ``), lists, maps, property access, indexing and slicing, label tests (`n:A:B`), `NOT`/`AND`/`OR`/`XOR`, comparisons **and chains** (`a < b < c`), `IN`, `STARTS WITH`, `ENDS WITH`, `CONTAINS`, `=~`, `IS [NOT] NULL`, arithmetic with openCypher precedence (unary minus binds tighter than `^`), `CASE` (simple and searched), list comprehensions, pattern comprehensions, `all/any/none/single`, `reduce`, pattern predicates, `EXISTS { pattern \| query }`, function calls (namespaced, `DISTINCT`), `count(*)` |
| Lexical | case-insensitive keywords, quoted identifiers, `//` and `/* */` comments, Unicode whitespace and identifiers |
| Not accepted (reported as *unsupported*, not malformed) | `FOREACH`, `LOAD CSV`, `USING`, `CALL { }`, GQL `NEXT`/`FINISH`/`LET`/`FILTER`/`INSERT`/`OFFSET` |

Accepted extensions beyond openCypher 9: `=~`, `EXISTS { }` subqueries, `$param` property maps.

## Error classes

`ParseError::class` is an `ErrorClass` (non-exhaustive). `tck_name()` gives the name the TCK uses.

| Source | Classes |
|---|---|
| Lexer / parser | `UnexpectedSyntax`, `InvalidNumberLiteral`, `IntegerOverflow`, `FloatingPointOverflow`, `InvalidUnicodeLiteral`, `InvalidUnicodeCharacter`, `InvalidRelationshipPattern` |
| Scoping and binding | `UndefinedVariable`, `VariableAlreadyBound`, `VariableTypeConflict`, `RelationshipUniquenessViolation`, `ColumnNameConflict`, `NoExpressionAlias`, `NoVariablesInScope` |
| Functions and procedures | `UnknownFunction`, `InvalidNumberOfArguments`, `InvalidArgumentType`, `ProcedureNotFound`, `InvalidArgumentPassingMode`, `MissingParameter` |
| Aggregation | `InvalidAggregation`, `NestedAggregation`, `AmbiguousAggregationExpression`, `NonConstantExpression` |
| Clause composition and writes | `InvalidClauseComposition`, `DifferentColumnsInUnion`, `NoSingleRelationshipType`, `RequiresDirectedRelationship`, `CreatingVarLength`, `InvalidDelete`, `InvalidParameterUse`, `NegativeIntegerArgument` |

A `ParseError` also has `kind` (`Syntax`, `Unsupported`, `Semantic`), `span`, `help` suggestions and
`related` spans; `render(source)` formats them with the offending line and a caret.

## Typing and `null`

An expression's inferred type is the set of runtime types it may have. `null` fits every type, so
`null AND 5 > 3`, `null.prop`, `size(null)` are valid (they evaluate under three-valued logic at run
time). Unknown types (parameters, properties, `UNWIND` of unknown lists) never cause errors. Only
combinations that can never be valid are rejected: `NOT 1`, `1 AND true`, `'a' % 2`, `1 IN 2`,
`x.prop` for an integer, `labels(relationship)`, `type(path)`, a non-Boolean `WHERE`. Errors the TCK
defines as run-time (indexing a non-list, `range(true, 1)`) are not raised.

## Limits

| Limit | Value | Reported as |
|---|---|---|
| Syntactic nesting (parentheses, lists, calls, subqueries, prefix operators) | 64 (`MAX_NESTING`); fewer in unoptimized builds, which also stop at a stack budget | `UnexpectedSyntax` |
| Operands in one flat operator chain (`a + b + ...`) | 500 | `UnexpectedSyntax` |
| Depth of a finished expression tree | 600 (`MAX_EXPR_DEPTH`) | `UnexpectedSyntax` |

Long left-associative chains are analyzed and printed iteratively. Derived `Debug`, `Clone`, `PartialEq`
and `Drop` on a maximum-depth tree are safe on a 1 MiB stack.

## Conformance and robustness evidence

| Check | Command | Result at M2 |
|---|---|---|
| Every TCK query parses and survives print and re-parse | `cactusdb-tck frontend` | 4,834 of 4,834 (27 are intentionally invalid and expected to fail) |
| Compile-time error scenarios produce the exact expected class | `cactusdb-tck frontend` | 600 of 600 |
| Valid and run-time-error queries are accepted by analysis | `cactusdb-tck frontend` | 0 false positives; exceptions file empty |
| Grammar, semantics, error quality, round trip, robustness | `cargo test -p cactusdb-cypher` | see the test suites in `cypher/tests/` |
| Mutation fuzzing (deterministic, dependency-free) | `CACTUSDB_MUTATION_ITERS=5000000 cargo test --release -p cactusdb-cypher --test robustness` | no panics |
| Coverage-guided fuzzing | `scripts/fuzz-cypher.sh parse 600` (also `roundtrip`, `analyze`) | nightly in CI |
| Throughput | `cargo bench -p cactusdb-cypher --bench parse` | see [benchmarks](benchmarks.md) |

The conformance numbers come from running the checks in this repository; the nightly fuzz job has been
written but has not run on GitHub yet.

## Precedence note

From lowest to highest: `OR`, `XOR`, `AND`, `NOT`, comparisons (`=`, `<>`, `<`, `<=`, `>`, `>=`, chained), the predicates `IN`, `STARTS WITH`, `ENDS WITH`, `CONTAINS`, `=~`, `IS [NOT] NULL`, `+ -`, `* / %`, `^`, unary `+ -`, postfix (`.key`, `[i]`, `:Label`). So `a = b IS NULL` is `a = (b IS NULL)`. (M2 had the predicates at the comparison level; fixed in M3.)
