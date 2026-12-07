# cactusdb-protocol

The Bolt wire protocol as CactusDB speaks it.

* `packstream`, `framing`, `handshake`, `message`, `status`: PackStream, chunked messages, the version handshake (both sides), requests and responses, status codes.
* `metadata`: the metadata of `SUCCESS` responses (`HELLO`, `RUN`, `PULL`, `COMMIT`) as typed values with an encoder and a decoder each.
* `structure`: the tags, field counts and field positions of the Bolt structures (nodes, relationships, paths, dates and times, durations, points), and the encoding of a path step.
* `fingerprint`: how SHA-256 certificate fingerprints are written and read (no cryptography here).
* `uri`: connection strings (`cactus://`, `cactus+s://`, `cactus+ssc://`, and the `bolt` / `neo4j` spellings).

Rules of the crate:

* No I/O: the frame decoder and the client handshake are fed bytes; blocking and async clients both fit.
* No engine: nothing here knows about graphs. Value mapping lives in the server (`cactusdb-server::convert`) and in the client.
* No dependencies beyond `std`.

**This is an internal crate with an unstable API.** It exists so that CactusDB's own server and client agree on the wire; it is not meant to be used on its own, and its version may change in any release. Use the `cactusdb` client crate instead.
