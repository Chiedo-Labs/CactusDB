//! The CactusDB graph engine.
//!
//! **Host independence.** This crate must never depend on protocol, TLS, clustering, or process
//! management code. The dependency direction is one way: hosts (the server, the CLI, tests,
//! embedding applications) call the engine; the engine never calls up into a host.
//!
//! # Writes, transactions and durability
//!
//! Query text goes through the front end ([`cactusdb_cypher`]: parser and semantic analysis), a
//! planner, and a columnar batch executor over an in-memory store: chunked typed property columns
//! with interned strings, and topology in sparse matrices ([`cactusdb_matrix`]). The embedded API
//! is [`Database`], a cloneable handle shared between threads.
//!
//! The store is versioned: the newest committed version is immutable and
//! shared, a read never waits for a writer, and a write transaction works on a private
//! copy-on-write fork that becomes the new version when it commits. One writer runs at a time,
//! first come first served, with a bounded queue and timeouts. Opened on a directory
//! ([`Database::open`]) commits go to a write-ahead log and the database recovers its committed
//! state after a crash; [`Database::checkpoint`] bounds the log with a snapshot.
//!
//! ```no_run
//! use cactusdb_graph::Database;
//!
//! # fn main() -> Result<(), cactusdb_graph::Error> {
//! let db = Database::open("/var/lib/cactusdb")?; // or Database::open_in_memory()
//! db.execute("CREATE (:Person {name: 'Ann'})-[:KNOWS]->(:Person {name: 'Bob'})")?;
//!
//! // A write transaction: private until `commit`, rolled back if dropped.
//! let mut tx = db.begin_write()?;
//! tx.execute("MERGE (p:Person {name: 'Cy'}) ON CREATE SET p.age = 41")?;
//! tx.execute("MATCH (a:Person {name: 'Ann'}), (c:Person {name: 'Cy'}) MERGE (a)-[:KNOWS]->(c)")?;
//! tx.commit()?;
//!
//! // A read transaction pins one version: every statement sees exactly the same graph.
//! let snapshot = db.begin_read();
//! let result = snapshot.execute(
//!     "MATCH (a:Person) OPTIONAL MATCH (a)-[:KNOWS]->(b) \
//!      RETURN a.name, count(b) AS friends ORDER BY a.name",
//! )?;
//! for row in &result {
//!     println!("{} has {} friends", row.get(0).unwrap(), row.get(1).unwrap());
//! }
//! # Ok(())
//! # }
//! ```
//!
//! Linking a binary or test that uses this crate needs SuiteSparse:GraphBLAS: enable the
//! `vendored` or `system` feature (see `docs/howto/building-graphblas.md`).

mod codec;
mod cow;
mod csv;
mod db;
mod engine;
mod error;
mod exec;
mod failpoint;
mod graphs;
mod latch;
mod opt;
mod pins;
mod plancache;
mod publish;
mod schema_cmd;
mod store;
mod temporal;
mod value;
mod wal;

pub use csv::{CsvOptions, ImportSummary, NodeCsv, RelCsv};
pub use db::{
    CancelToken, CheckpointInfo, CommitInfo, Config, Database, DbStats, FsyncPolicy, Params,
    QueryOptions, QueryResult, ReadTransaction, Row, WriteTransaction,
};
pub use error::{Error, Result, TxErrorKind};
pub use exec::ops::QueryStats;
#[doc(hidden)]
pub use failpoint::{
    arm as failpoint_arm, arm_delay as failpoint_arm_delay, disarm_all as failpoint_disarm_all,
};
pub use graphs::{GraphInfo, Graphs, GraphsConfig, MAX_GRAPH_NAME, canonical_graph_name};
pub use opt::{OptConfig, PlanNode};
pub use plancache::PlanCacheStats;
pub use value::{Duration, Node, Path, Point, Relationship, Temporal, Value};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_displays_reason() {
        assert_eq!(
            Error::Unsupported("MATCH").to_string(),
            "unsupported: MATCH"
        );
    }
}
