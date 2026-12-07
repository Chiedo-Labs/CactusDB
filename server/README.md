# cactusdb-server

The CactusDB server: the Bolt protocol (5.4 to 5.8), TLS, authentication with coarse roles,
health and Prometheus endpoints, structured logging, and the `cactusdb` command, with
many named graphs per server. It wraps the `cactusdb-graph` engine; the wire protocol itself is
the `cactusdb-protocol` crate.

```sh
# the quickest way: a secure server, no configuration (credentials and certificate fingerprint are in the log)
docker run --rm -p 7687:7687 cactusdb/cactusdb
# no authentication, no TLS, for experiments only:
docker run --rm -p 7687:7687 cactusdb/cactusdb:dev
```

See [Running CactusDB in Docker](../docs/howto/docker.md).

```sh
# build (needs a C toolchain and CMake the first time: the pinned GraphBLAS is built from source)
scripts/fetch-graphblas.sh
# `compact` builds GraphBLAS quickly for testing; a release build is `--features vendored,openmp`
cargo build --release -p cactusdb-server --features vendored,compact,openmp

# create the first administrator, then serve on 127.0.0.1:7687 (loopback, authentication on)
echo 'choose-a-password' | target/release/cactusdb user add admin --role admin --password-stdin --data-dir ./data
target/release/cactusdb serve --data-dir ./data

# talk to it with any Neo4j driver, or the built-in shell
target/release/cactusdb shell --uri bolt://127.0.0.1:7687 -u admin
```

| Command | Purpose |
|---|---|
| `cactusdb serve` | run the server (`--config FILE`, `--set section.key=value`, `--data-dir DIR`) |
| `cactusdb check-config` | validate a configuration and print the settings in effect |
| `cactusdb user add\|remove\|set-role\|passwd\|list` | manage users; a running server reloads the file |
| `cactusdb shell` | interactive shell: embedded (`--data-dir`, or in memory) or remote (`--uri bolt://`, `bolt+s://` with `--tls-ca` or `--tls-fingerprint`, or `bolt+ssc://`); `--graph NAME` and `:use NAME` pick the graph |
| `cactusdb build-info` | print the version, whether GraphBLAS uses its full kernels or `compact`, and whether OpenMP is on |
| `cactusdb healthcheck` | exit 0 if a server's operations endpoint is ready (container health checks) |

Configuration reference: [`config/cactusdb.example.toml`](../config/cactusdb.example.toml) and the book
chapters *Configuration*, *Security* and *Operations*.
Status codes: [`docs/bolt-status-codes.md`](../docs/bolt-status-codes.md).

## Tests

`scripts/test-native.sh` runs the unit and integration tests (real sockets, real TLS certificates
generated per test, the `cactusdb` binary under `SIGHUP`/`SIGTERM`). `scripts/driver-tests.sh` runs the
official Python and JavaScript drivers against a fresh server, plain and over TLS; the Java and Go
checks in `server/tests/drivers/` run in CI (`.github/workflows/drivers.yml`). Fuzz targets for the
decoders are in [`fuzz/`](fuzz/README.md).

This crate is not published to crates.io; the `cactusdb` binary and the container image are the
distribution.
