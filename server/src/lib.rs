//! The CactusDB server: the Bolt protocol, TLS, authentication, coarse roles, metrics and the
//! `cactusdb` binary around the `cactusdb-graph` engine.
//!
//! The library is split so each piece can be tested alone:
//!
//! * [`packstream`] and [`convert`]: the wire encoding and the mapping to engine values;
//! * [`bolt`]: the session state machine and status mapping (the wire pieces live in
//!   `cactusdb-protocol`);
//! * [`graph_cmd`]: `CREATE GRAPH`, `DROP GRAPH`, `SHOW GRAPHS`;
//! * [`auth`], [`tls`], [`config`], [`metrics`]: security, certificates, settings and monitoring;
//! * [`server`] and [`ops`]: the listener, shutdown and reload, and the health/metrics/admin endpoint;
//! * [`client`]: a small client for tests and the shell;
//! * [`repl`]: the interactive shell.

#![deny(missing_docs)]

pub mod auth;
pub mod bolt;
pub mod bootstrap;
pub mod client;
pub mod config;
pub mod convert;
pub mod graph_cmd;
pub mod metrics;
pub mod ops;
pub mod repl;
pub mod server;
pub mod tls;

/// PackStream, re-exported from the shared protocol crate.
pub use cactusdb_protocol::packstream;

pub use config::Config;
pub use server::{ServerHandle, start, start_with_graphs};
