# Cypher support

> Status: **the front end covers all of openCypher 9 and the embedded engine executes nearly all of it, reads and writes: `CREATE`, `MERGE`, `SET`, `REMOVE`, `DELETE`, `DETACH DELETE`.** `CALL` procedures and `EXISTS { }` subqueries are not executed yet.

CactusDB *targets* the openCypher specification and measures itself against the openCypher Technology Compatibility Kit (TCK).

| Measure | Value |
|---|---|
| TCK scenarios (each Scenario Outline example row counted separately) | 3,897 |
| Passing today (engine) | 3,775 (96.9%) |
| Target at 1.0 | 99% or more, with a documented list of exceptions |

## Extensions beyond openCypher 9

openCypher 9 has no schema commands or plan inspection. CactusDB adds, following Neo4j 5's syntax where one exists (see [Indexes, constraints and query plans](indexes-and-plans.md)): `EXPLAIN` and `PROFILE` prefixes; `CREATE [RANGE|HASH] INDEX`, `CREATE CONSTRAINT ... REQUIRE ... IS UNIQUE | IS NOT NULL`, `DROP INDEX`, `DROP CONSTRAINT`, `SHOW INDEXES`, `SHOW CONSTRAINTS`. They are accepted by `parse_statement`; `parse` stays pure openCypher 9.

## What the front end accepts

All of openCypher 9: every clause (`MATCH`, `OPTIONAL MATCH`, `UNWIND`, `CREATE`, `MERGE`, `SET`, `REMOVE`, `DELETE`, `WITH`, `RETURN`, `CALL ... YIELD`, `UNION`), variable-length and named paths, `shortestPath`, `CASE`, list and pattern comprehensions, quantifiers, `reduce`, slicing, maps, pattern predicates, `EXISTS { }`, and chained comparisons. Semantic checks (scoping, types, aggregation, parameters) report the same error classes the TCK expects at compile time. Against the pinned TCK: all 4,834 queries parse and round-trip, and all 600 compile-time-error scenarios give exactly the expected class. See [Parsing and checking Cypher from Rust](cypher-frontend.md).
