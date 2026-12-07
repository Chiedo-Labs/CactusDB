# Transactions and durability

CactusDB runs one writer at a time and any number of readers. Readers never wait for a writer: a
read sees the newest *committed* version of the graph, and that version never changes under it.

## Single statements

```rust,no_run
use cactusdb_graph::Database;

# fn main() -> Result<(), cactusdb_graph::Error> {
let db = Database::open_in_memory()?;          // or Database::open("path/to/dir")?
db.execute("CREATE (:Counter {n: 0})")?;       // a statement that writes is its own transaction
db.execute("MATCH (c:Counter) SET c.n = c.n + 1")?;
let r = db.execute("MATCH (c:Counter) RETURN c.n")?;   // a read: runs on a snapshot
# let _ = r;
# Ok(())
# }
```

A statement is atomic. If it fails part-way (an error, a timeout, a cancellation, the memory
limit), it changes nothing.

`Database` is a cheap handle: clone it to use the same database from several threads.

## Write transactions

```rust,no_run
# use cactusdb_graph::Database;
# fn main() -> Result<(), cactusdb_graph::Error> {
# let db = Database::open_in_memory()?;
let mut tx = db.begin_write()?;                // waits its turn
tx.execute("CREATE (:Account {id: 1, balance: 100})")?;
tx.execute("MATCH (a:Account {id: 1}) SET a.balance = a.balance - 30")?;
// Nobody else sees any of this yet; the transaction sees its own writes.
tx.commit()?;                                  // now it is the newest version
# Ok(())
# }
```

* `commit` publishes the transaction atomically. `rollback`, or just dropping the transaction,
  discards it.
* A statement that fails *inside* a transaction poisons it: further statements and `commit`
  return a `TransactionFailed` error and only `rollback` is possible (this is how Bolt behaves
  too). A statement that does not even parse does not poison it.
* Waiting for the write latch is first come, first served. If too many writers are already
  waiting (`Config::max_queued_writers`) you get `WriteQueueFull` immediately; if the wait exceeds
  `Config::write_acquire_timeout` you get `WriteLockTimeout`. Both are *transient*:
  `error.is_transient()` is `true` and retrying the same work may succeed.
* A transaction that sits idle for `Config::tx_idle_timeout` while another writer is waiting loses
  the latch (the next call on it fails with `TransactionIdleTimeout`, also transient). One that
  runs longer than `Config::tx_max_duration` fails its next statement or `commit` with
  `TransactionTimeout`.

## Read transactions

```rust,no_run
# use cactusdb_graph::Database;
# fn main() -> Result<(), cactusdb_graph::Error> {
# let db = Database::open_in_memory()?;
let snapshot = db.begin_read();
let a = snapshot.execute("MATCH (n) RETURN count(n)")?;
db.execute("CREATE (:Late)")?;                 // commits while the snapshot is open
let b = snapshot.execute("MATCH (n) RETURN count(n)")?;   // exactly the same answer as `a`
# let _ = (a, b);
# Ok(())
# }
```

A read transaction pins one version for as many statements as you like. Holding one open costs
memory only for the parts of the graph the writer changes in the meantime (it keeps the old copies
of those chunks alive), not for the whole graph. Statements that write fail in a read transaction.

## Durability

`Database::open(dir)` makes the database durable. Every committed write transaction is appended to
a checksummed write-ahead log in `dir/wal`; opening the directory again recovers exactly the
committed state, even after a crash, by loading the newest snapshot and replaying the log.

| `Config::fsync` | A commit is acknowledged | A crash can lose |
|---|---|---|
| `Always` (default) | after its log record is on stable storage (concurrent commits share one `fsync`) | nothing acknowledged |
| `Interval(d)` | immediately; a background thread flushes every `d` | up to `d` of acknowledged commits |
| `Never` | immediately; the OS decides when to write | recent commits if the *machine* crashes (a process crash loses nothing) |

With `Always`, a commit is also **visible to readers only once it is durable**: a reader never sees
a commit that a crash could still take back. While a commit waits for its `fsync`, the next writer
may already start and builds on it (so writes keep their order, and concurrent commits still share
one `fsync`), but readers keep seeing the last durable version until the `fsync` returns. With
`Interval` and `Never` nothing waits for an `fsync`, so a commit is visible when it is acknowledged.

`db.checkpoint()` writes a snapshot of the current version (readers and writers keep running) and
lets the log drop everything the snapshot covers; it also happens automatically in the background
once `Config::checkpoint_wal_bytes` of log have accumulated. A directory can be opened by one
database at a time.

If writing or flushing the log ever fails, the database stops accepting writes (they fail with
`DatabaseUnavailable`) rather than risk an inconsistent log; the commit that hit the failure was
never visible. Reopen it to recover; reads keep working. `db.stats()` reports the sequence number of the last commit, the log size, queue length,
and how many bytes of a torn log tail recovery discarded.

## How much change is kept aside before it is merged

Each relationship type keeps recent changes in a small *delta* next to its main matrix and merges
them in from time to time. A merge costs time proportional to the whole matrix; every commit costs
time proportional to the delta. `Config` controls the trade:

| Option | Default | Meaning |
|---|---|---|
| `delta_merge_threshold` | 10,000 | Baseline: a delta this small is never merged, however small the matrix |
| `delta_merge_ratio` | 0.05 | Merge once the delta exceeds this fraction of the main matrix's entries (so big graphs merge proportionally less often); `0.0` turns it off |
| `delta_merge_max` | 30,000 | Ceiling: a delta above this is always merged, because every commit pays for the whole delta (about 0.25 µs per entry) |

The effective threshold is `max(delta_merge_threshold, min(ratio * main entries, delta_merge_max))`.
The defaults suit most workloads; they do not change what queries return, only when work happens.

## Importing and exporting CSV

```rust,no_run
# use cactusdb_graph::{Database, NodeCsv, RelCsv, CsvOptions};
# fn main() -> Result<(), cactusdb_graph::Error> {
# let db = Database::open_in_memory()?;
let people = "id:int,name,age:int\n1,Ann,30\n2,Bob,41\n";
db.import_nodes_csv(people.as_bytes(), &NodeCsv { labels: vec!["Person".into()], ..Default::default() })?;

let knows = "from,to,since:int\n1,2,2015\n";
db.import_relationships_csv(knows.as_bytes(), &RelCsv {
    rel_type: "KNOWS".into(),
    from_label: "Person".into(), from_property: "id".into(), from_column: "from".into(),
    to_label: "Person".into(), to_property: "id".into(), to_column: "to".into(),
    options: CsvOptions::default(),
})?;

let mut out = Vec::new();
db.export_nodes_csv(Some("Person"), &mut out, b',')?;
# Ok(())
# }
```

A header cell is a property name, optionally typed (`age:int`, `score:float`, `ok:bool`,
`name:string`, `tags:string[]` with `;` between items). Untyped columns infer their type per
cell; an empty cell means no property. Imports commit in batches (`CsvOptions::batch_size`), so a
failure reports the row and keeps the batches committed before it.
