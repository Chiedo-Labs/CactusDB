# ADR 0002: Representation of parallel relationships

- **Status:** Accepted
- **Area:** Graph
- **Date:** 2026-10-12

## Context

A matrix cell holds one value, but Cypher allows many relationships of the same type between the same pair of nodes. Edges also carry properties, so every edge needs an identity.

## Decision

- One matrix per relationship type, plus its transpose (maintained for reverse traversal).
- A cell stores a `u64`. With the high bit clear it is the edge ID of a single relationship. With the high bit set it is an index into a multi-edge store holding the edge IDs of all parallel relationships between that node pair.
- Edge properties live in the columnar store keyed by edge ID.
- Pure reachability and counting algorithms operate on the structure (a boolean or `ANY_PAIR` view); only operators that must enumerate edges consult the multi-edge store.
- Validate with benchmarks on graphs with many parallel edges.

## Consequences

A second level of indirection for multi-edges. The common single-edge case stays a direct lookup.

## Alternatives considered

Incidence matrices (node x edge; larger and slower for traversal); one matrix layer per multiplicity (complicates the planner); adjacency lists only (gives up the matrix model).
