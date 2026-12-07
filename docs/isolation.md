# Isolation guarantees

What a client of CactusDB can rely on when many clients read and write at once. Every statement
here is tested: `graph/tests/isolation.rs` (histories under stress, and the long `soak`),
`graph/tests/writes.rs` and `durability.rs` (visibility and recovery), `graph/src/publish.rs`
(loom models of the publish protocol), and `server/tests/graphs.rs` (the same over Bolt). If a
sentence here is not backed by a test it is listed under "Not promised".

The model is snapshot reads with serialized writers: each graph keeps a sequence of
immutable *versions*; readers use one version and never wait for writers; one writer at a time builds
the next version and publishes it.

## Per graph

**Reads see one committed state.** A read transaction (an explicit read transaction, or one
auto-commit read statement) runs against exactly one version, the newest published when it started.
It never sees part of a commit, and it never sees uncommitted data. Concretely:

* *Repeatable reads.* Within a read transaction, repeating a statement returns the same result,
  however many commits happen in between.
* *No torn commits.* A transaction that moves value between nodes is seen entirely or not at all:
  a reader summing balances always gets the invariant total.
* *Monotonic reads.* The versions a client sees through successive transactions never go back in
  time: a later transaction starts on a version at least as new as an earlier one on the same
  database handle.
* *One lsn, one state.* Every version has a sequence number (`lsn`, the bookmark of Bolt's
  `cactusdb:<graph>:<lsn>`); two readers at the same lsn see the same data.

**Writes are serialized.** At most one write transaction is open per graph. A write transaction sees
the effects of every transaction committed before it began, and the next one sees its effects once
committed. Therefore:

* *No lost update, no write skew.* Read-then-write inside a write transaction (`SET c.n = c.n + 1`
  after reading `c.n`) cannot interleave with another writer: the commit order is the counter order.
* *Commit order is a total order*, the order of the log, and recovery replays it.

**A commit is durable when it is acknowledged** (with `fsync = always`, the default; see ADR 0018 for
`interval` and `never`), and **visible to everyone who starts afterwards**: once `COMMIT` returns, a
transaction that begins on any connection to that graph sees it. A version becomes visible only
after the fsync that covers it (visible implies durable).

**A failed or abandoned write transaction leaves nothing behind**: no partial changes, and the write
latch is released (disconnect, `RESET`, timeout and eviction included).

**Constraints hold at commit**: a violation fails the statement or the commit, never a
later reader.

## Across graphs

Graphs are independent databases. Writers on different graphs never wait for each other. There are
**no cross-graph transactions, queries or snapshots**: each statement and each transaction belongs
to one graph, and two graphs have no common order of commits.

## Memory governance changes who can keep a snapshot

A read transaction pins its version. One that outlives `read_snapshot_max_age` (default one hour) or
falls more than `read_snapshot_max_lag` commits behind (default: no limit) is *killed*: its running
statement is cancelled and every later statement fails with `SnapshotExpired` (Bolt:
`Neo.TransientError.Transaction.Terminated`, which drivers retry). A transaction that is not killed
keeps every guarantee above for its whole life. Killing never changes what a transaction saw; it
only ends it. Dropping the transaction is what frees the memory.

## Not promised

* Serializable isolation *between a read transaction and later writers' effects*: a read
  transaction is a snapshot, so it does not see commits made after it began. That is snapshot
  isolation's usual shape, not a defect; use a write transaction to read the newest state and write
  based on it.
* A snapshot lasting forever (see the previous section).
* Visibility across a *restart of the client's idea of time*: bookmarks are advisory on a single
  server; they do not make a read wait for a given lsn.
* Anything across graphs or across servers (replication arrives at a later release, with its own guarantees).
* Fairness better than first-come-first-served per graph, and a bound on how long a writer waits
  (`write_lock_timeout`, the queue bound and eviction make it finite and visible, not small).

## What is checked, and how

| Guarantee | Check |
|---|---|
| No torn commit, repeatable reads | readers sum balances twice per transaction while writers transfer (`history_is_consistent_*`) |
| No lost update | counter incremented by read-then-write transactions on 4 threads; the history checker verifies each lsn's counter follows commit order; `autocommit_increments_lose_no_update` |
| Monotonic reads, one lsn one state | per-reader lsn sequences and an lsn-to-state map checked after the run |
| Acknowledged commit visible | every writer starts a new reader after each ack and compares lsn |
| Visible implies durable, head never regresses, nothing staged leaks | loom models of `Versions` over all interleavings (`scripts/loom.sh`) |
| Recovery reproduces the history | the on-disk run is reopened and its counter and invariant compared |
| Graph independence | `writers_on_different_graphs_do_not_wait_for_each_other`, over Bolt as well |
| Killing a runaway reader | age, lag, running statement, pin accounting for autocommit reads |

The soak (`cargo test -p cactusdb-graph --test isolation -- --ignored soak`, length from
`CACTUSDB_SOAK_SECS`) runs the same history check for as long as asked, with six writers, six
readers, frequent checkpoints, log rotation, and a restart at the end; the nightly workflow runs it.
The authoring environment had one CPU, which makes interleavings coarser than on a many-core
machine; run the soak on the hardware you care about.
