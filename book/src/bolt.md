# Connecting with Bolt drivers

CactusDB speaks the Bolt protocol, the same protocol the Neo4j drivers use. Start a server
(see [Operations](operations.md)) and point any Neo4j driver at it:

### Python

```python
from neo4j import GraphDatabase

with GraphDatabase.driver("bolt://localhost:7687", auth=("admin", "your-password")) as driver:
    driver.execute_query("CREATE (:Person {name: $name})", name="Ada")
    records, summary, keys = driver.execute_query("MATCH (p:Person) RETURN p.name AS name")
    print([r["name"] for r in records])
```

### JavaScript

```javascript
import neo4j from "neo4j-driver";

const driver = neo4j.driver("bolt://localhost:7687", neo4j.auth.basic("admin", "your-password"));
const { records } = await driver.executeQuery("MATCH (p:Person) RETURN p.name AS name");
console.log(records.map((r) => r.get("name")));
await driver.close();
```

Use `bolt://` for a single server and `bolt+s://` (or `bolt+ssc://` for a self-signed certificate)
when TLS is on. `neo4j://` also works: the server answers routing requests with a one-server table.

## The Rust client library

Rust programs can use CactusDB's own client, the crate `cactusdb` (`cargo add cactusdb`; its own
repository, `cactusdb-rs`). It speaks Bolt 5.4 to 5.8 directly, has a blocking API and, with
`--features tokio`, an async one, and takes the same connection strings as the shell
(`cactus://`, `cactus+ssc://`, `cactus+s://...?fingerprint=...`; the `bolt` and `neo4j` spellings
work too).
The Neo4j drivers themselves do not accept the `cactus://` scheme; with them use `bolt://`,
`bolt+s://` or `bolt+ssc://`.

For the container images: `cactus://localhost:7687` for `cactusdb/cactusdb:dev`; for the default
image (TLS and authentication on) use `cactus+ssc://localhost:7687` or pin the logged fingerprint,
with the user name and the logged password given to the client.

## Supported versions

| Release | Bolt versions |
|---|---|
| v0.1.0 (planned release) | 5.4 to 5.8 |
| later releases (planned) | adds 6.0 (native vector type) |

Drivers negotiate the highest version both sides support, so you normally do nothing. Bolt 4.x and earlier are not supported.

## What has been verified

Every release is checked against the official drivers: **Python 6.4** and **JavaScript 5.28** are
run in this repository's tests (`scripts/driver-tests.sh`) over plain Bolt and TLS: connectivity,
autocommit queries, managed and explicit transactions, streaming with small fetch sizes, nodes,
relationships, paths, dates, date-times (with offsets and named zones), durations, points, 64-bit
integers, concurrent use of a connection pool, error classification, and role enforcement. The
**Java** and **Go** drivers have checks in `server/tests/drivers/`, run by continuous integration.
**Rust** will be tested using the client library.

## What is supported, and what is not

| | |
|---|---|
| Messages | `HELLO`, `LOGON`, `LOGOFF`, `TELEMETRY`, `ROUTE`, `RUN`, `PULL`, `DISCARD`, `BEGIN`, `COMMIT`, `ROLLBACK`, `RESET`, `GOODBYE` |
| Authentication | `basic` (user name and password). `bearer`/`kerberos` tokens are refused |
| Access mode | honoured: `mode: "r"` sessions and transactions are read-only |
| Graphs | many named graphs per server; Bolt's `db` field selects one (see below) |
| Not supported | impersonation, bookmarks that wait for another server (bookmarks are returned but not needed: there is one server), server-side routing to replicas (arrives with replication) |
| Interrupting a running statement | `RESET` is handled after the statement finishes. Use `tx_timeout` (a driver option) or the server's `limits.query_timeout_secs` |

## Named graphs

A server holds any number of independent graphs. The `db` field of `RUN` and `BEGIN` (the `database`
option of a Neo4j driver session) selects the graph; a request that names none uses the default graph
(`server.database_name`, `cactusdb`). Names are case-insensitive.

```cypher
CREATE GRAPH social;          // needs the admin role; IF NOT EXISTS is accepted
SHOW GRAPHS;                  // name, default, nodes, relationships, lsn
DROP GRAPH social;            // admin; deletes the graph's data. IF EXISTS is accepted
```

`DATABASE` and `DATABASES` are accepted for `GRAPH` and `GRAPHS`. These run only as auto-commit
statements. A transaction belongs to one graph; there are no cross-graph transactions or queries.
Naming a graph that does not exist is `Neo.ClientError.Database.DatabaseNotFound`, unless the server
runs with `graphs.auto_create` (or in development mode), in which case a **read-write** client that
names it creates it. Writers on different graphs never wait for each other.

Results are computed in full when `RUN` arrives and streamed to you by `PULL` in the batch sizes the
driver asks for. An autocommit write is therefore committed at `RUN`.

## Errors

Drivers decide whether to retry based on the error *classification* (client, transient, or database error). CactusDB promises correct classification and a documented subset of Neo4j-style status codes ([status code reference](https://github.com/Chiedo-Labs/CactusDB/blob/main/docs/bolt-status-codes.md)). Message text may change between releases. From Bolt 5.7 errors also carry GQL status fields.

* A syntax error is a client error and is not retried.
* A write that could not get the write lock in time (queue full or wait timeout) is a **transient** error: managed transactions retry it.
* A transaction that ran too long, or sat idle while others waited, is a client error: it was rolled back.
* A read transaction that held its snapshot too long (`engine.read_snapshot_max_age_secs`, one hour by default) is killed with a **transient** error; managed transactions retry it on a fresh snapshot.
* A failed logon closes the connection; after repeated failures a name is locked out for a while.

## Transactions and writes

Reads run against a consistent snapshot and never block. Writes are serialized per graph, so an
explicit transaction that writes holds the write lock from `BEGIN` until it commits or rolls back (or
the connection ends). Keep write transactions short: a waiting limit, an idle timeout, and a maximum
duration protect the server. A driver's `execute_read` / `session(default_access_mode=READ)` opens
read-only transactions, which never take the lock; use them for reads.
