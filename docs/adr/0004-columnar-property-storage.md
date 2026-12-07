# ADR 0004: Columnar property storage

- **Status:** Accepted
- **Area:** Graph
- **Date:** 2026-10-16

## Context

Fraud, analytics, and GraphRAG workloads scan and filter property values across many nodes; vectorized execution wants contiguous typed data. Snapshot concurrency needs cheap copy-on-write granularity.

## Decision

- Properties are stored per label (nodes) and per relationship type (edges) as typed columns, with null bitmaps.
- Columns are divided into fixed-size chunks that are the copy-on-write unit.
- Strings are interned or dictionary-encoded where it pays off; large values (long strings, vectors) live in separate arenas referenced from the column.
- The executor is columnar: operators pass batches of typed columns with selection vectors.
- A heterogeneous or sparse property falls back to a generic column type.

## Consequences

Row reconstruction (returning whole nodes) costs more than in a row store; the planner should project early. Schema-free property sets need the generic fallback.

## Alternatives considered

Row-oriented storage (rejected in favor of columnar).
