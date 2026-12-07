# ADR 0003: Durability: in-memory with WAL and snapshots

- **Status:** Accepted
- **Area:** Graph
- **Date:** 2026-10-14

## Context

The initial release (v0.1.0) targets in-memory graphs with durability. Transactions require a log.

## Decision

- All data lives in memory. Durability comes from a logical write-ahead log (WAL) plus periodic snapshots (checkpoints).
- The WAL records committed transactions in commit order (single-writer order). It is segmented, checksummed, and supports group commit with a configurable fsync policy.
- Snapshots capture topology and property columns at a consistent version. Topology may use GraphBLAS serialization (the user guide documents serialize/deserialize with optional compression) or container load/unload. Columns use our own format.
- Recovery loads the latest snapshot and replays the WAL tail; the WAL is truncated after a successful checkpoint.
- The WAL is also the replication stream (planned for a later release).
- Larger-than-memory storage is out of scope for v0.1.0.

## Consequences

Dataset size is bounded by memory. Snapshot time and recovery time grow with graph size.

## Alternatives considered

Disk-resident storage engine (rejected for v0.1.0: far larger scope); physical page logging (rejected: logical commits are enough for an in-memory engine).
