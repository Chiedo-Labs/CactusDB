//! The Bolt wire protocol, without I/O or an engine: PackStream, message framing, the version
//! handshake, request and response messages, and status codes.
//!
//! This crate is shared by the CactusDB server and the Rust client library. It depends on nothing
//! but `std`, performs no I/O of its own (the framing decoder and the client handshake work on
//! bytes pushed into them, so a blocking and an async client can both use them), and knows nothing
//! about graphs: mapping PackStream values to engine values is the server's job (`convert`), and
//! mapping them to client-side types is the client's.
//!
//! * [`packstream`]: the binary encoding of values and messages, with a decoder written for
//!   hostile input;
//! * [`framing`]: chunked messages;
//! * [`fingerprint`]: how SHA-256 certificate fingerprints are written and read;
//! * [`handshake`]: the 20-byte version handshake, legacy and manifest forms, both sides;
//! * [`message`]: parsed requests and responses, and encoders for client messages;
//! * [`metadata`]: the metadata of `SUCCESS` responses (`HELLO`, `RUN`, `PULL`, `COMMIT`) as typed
//!   values that encode and decode;
//! * [`structure`]: the tags and field layouts of nodes, relationships, paths, temporal values and
//!   points, as Bolt structures;
//! * [`status`]: the documented subset of Neo4j status codes and the `FAILURE` metadata;
//! * [`uri`]: connection strings (`cactus://`, `cactus+s://`, `cactus+ssc://`, and the `bolt`/`neo4j`
//!   spellings) for every client.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod fingerprint;
pub mod framing;
pub mod handshake;
pub mod message;
pub mod metadata;
pub mod packstream;
pub mod status;
pub mod structure;
pub mod uri;

/// The lowest Bolt 5 minor version the CactusDB server supports.
pub const MIN_MINOR: u8 = 4;
/// The highest Bolt 5 minor version the CactusDB server supports.
pub const MAX_MINOR: u8 = 8;
