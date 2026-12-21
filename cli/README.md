# cactusdb-cli

The `cactusdb` command: the server process, the interactive shell, user administration, configuration checks and the container health check. The package is `cactusdb-cli`; the binary it builds is called `cactusdb`.

It is a thin layer over the [`cactusdb-server`](../server/README.md) library (the Bolt server itself, TLS, authentication, metrics) and the `cactusdb-graph` engine; the shell is in this crate (`src/repl.rs`). Import and export commands will live here too.

```sh
# the quickest way: a secure server, no configuration (credentials and certificate fingerprint are in the log)
docker run --rm -p 7687:7687 cactuzdb/cactusdb
# no authentication, no TLS, for experiments only:
docker run --rm -p 7687:7687 cactuzdb/cactusdb:dev
```

See [Running CactusDB in Docker](../docs/howto/docker.md). Prebuilt binaries for Linux and macOS are attached to each GitHub release: see [Getting started](../book/src/getting-started.md).

```sh
# build (needs a C toolchain and CMake the first time: the pinned GraphBLAS is built from source)
scripts/fetch-graphblas.sh
# `compact` builds GraphBLAS quickly for testing; a release build is `--features vendored,openmp`
cargo build --release -p cactusdb-cli --features vendored,compact,openmp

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

`tests/cli.rs` runs the real binary: user management, configuration checks, the embedded shell, the shell against a served process (`cactus://` connection strings), and a served process that reloads on `SIGHUP` and stops cleanly on `SIGTERM` with its data kept. `scripts/test-native.sh` runs them with the rest; the server's own tests are in [`../server`](../server/README.md).
