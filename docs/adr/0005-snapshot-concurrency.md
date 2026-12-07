# ADR 0005: Snapshot reads with serialized writers

- **Status:** Accepted
- **Area:** Graph
- **Date:** 2026-10-17

## Context

Full MVCC with per-record versions, conflict detection, and garbage collection is expensive to build and verify (at least for now, to be revisited at a later time)

## Decision

- The database state is an immutable, reference-counted *graph version*. A read transaction clones the reference and has a stable snapshot for its whole life. Old versions are freed when the last reader drops them; there is no separate garbage collector.
- Exactly one writer per graph at a time, enforced by a write latch with a FIFO queue. The writer builds a private next version using copy-on-write; commit publishes it with a pointer swap. Write transactions never conflict.
- Copy-on-write operates at the chunk level and uses delta matrices for topology so a small write never copies a large matrix. All GraphBLAS matrices are completed (`GrB_wait`) before publication, as the library's thread-safety rules require.
- A failed query or transaction discards its private version; nothing partial is visible. Index updates are deferred until success.
- **Bolt explicit transactions** hold the write latch from their first write until commit. Protect the database with: a bounded wait queue, an acquire timeout, an idle timeout (a waiter evicts a silent holder), and an absolute maximum hold time.
- Guarantees: read-only transactions get snapshot isolation; write transactions are serialized and start from the latest committed state.

## Consequences

Write throughput is capped at one write at a time per graph. Mitigations: group commit, batched writes, parallelism across independent graphs, and a documented post-1.0 path to concurrent or partitioned writers. Merge work must be batched per chunk and kept off the commit path.

## Alternatives considered

Full MVCC with optimistic concurrency (rejected for 1.0: complexity and verification cost); global lock (rejected: blocks readers).
