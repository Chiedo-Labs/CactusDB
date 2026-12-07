# ADR 0001: Dense node identifiers

- **Status:** Accepted
- **Area:** Graph
- **Date:** 2026-10-10

## Context

Node identifiers index matrix rows and columns, so they must be dense: gaps waste memory in vectors and bitmaps and make hypersparse formats necessary everywhere. Nodes are created and deleted over time. Snapshots mean old versions may still reference a deleted node's ID.

## Decision

- Internal node IDs are dense `u64` indices into the matrix dimension (`NodeId`).
- Allocation uses a free list. A deleted ID is recycled only by a *later* graph version; older snapshots keep their own matrices and are unaffected, so reuse never makes an old snapshot inconsistent.
- Matrix dimensions grow in blocks (a configurable creation buffer) to avoid resizing on every insert.
- Externally visible element IDs are opaque strings or integers that are not promised to be stable across delete-and-recreate. Document that clients must not rely on `id()` stability.

## Consequences

IDs can be reused after deletion, as in other matrix-based engines. Applications needing stable identity should use a unique indexed property.

## Alternatives considered

Monotonic never-reused IDs (rejected: unbounded matrix dimension growth); hash-based IDs (rejected: not dense).
