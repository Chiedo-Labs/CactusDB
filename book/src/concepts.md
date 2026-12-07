# Concepts

## Graph as sparse matrices

Each relationship type is a sparse matrix whose rows and columns are node IDs. Following a relationship for many nodes at once becomes a matrix multiplication over a semiring, which suits bulk traversals such as fraud-ring detection and multi-hop retrieval. Queries that return paths, or that depend on relationship uniqueness, use ordinary tuple-at-a-time operators; the planner chooses.

## Snapshots and a single writer

A read starts from an immutable version of the graph and keeps seeing it, no matter what commits meanwhile. One writer per graph builds the next version by copy-on-write and publishes it atomically. Readers never wait for writers.

## In-memory with durability

The graph lives in memory. A write-ahead log and periodic snapshots make committed data durable and recoverable. Graphs larger than memory are not supported in v0.1.0.
