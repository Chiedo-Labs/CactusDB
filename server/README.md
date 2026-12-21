# cactusdb-server

The CactusDB server as a library: the Bolt protocol (5.4 to 5.8), TLS, authentication with coarse roles, health and Prometheus endpoints, with many named graphs per server. It wraps the `cactusdb-graph` engine; the wire protocol itself is the `cactusdb-protocol` crate.

**The `cactusdb` command is not in this crate.** `serve`, `shell`, `user`, `check-config`, `build-info` and `healthcheck` are the [`cactusdb-cli`](../cli/README.md) crate, which depends on this one. To run a server, install or build that: see [Getting started](../book/src/getting-started.md), or

```sh
docker run --rm -p 7687:7687 cactuzdb/cactusdb      # secure by default; password and fingerprint are in the log
docker run --rm -p 7687:7687 cactuzdb/cactusdb:dev  # no authentication, no TLS: experiments only
```

See [Running CactusDB in Docker](../docs/howto/docker.md).

To embed the server in a Rust program, `cactusdb_server::start(config, database)` starts the listener and returns a handle (the tests do exactly that); `cactusdb_server::client` is a small Bolt client.

Configuration reference: [`config/cactusdb.example.toml`](../config/cactusdb.example.toml) and the book chapters *Security* and *Operations*.
Status codes: [`docs/bolt-status-codes.md`](../docs/bolt-status-codes.md).

## Tests

`scripts/test-native.sh` runs the unit and integration tests (real sockets, real TLS certificates
generated per test; the tests of the `cactusdb` binary itself are in `cactusdb-cli`). `scripts/driver-tests.sh` runs the official Python and JavaScript drivers against a fresh server, plain and over TLS; the Java and Go checks in `server/tests/drivers/` run in CI (`.github/workflows/drivers.yml`). Fuzz targets for the decoders are in [`fuzz/`](fuzz/README.md).
