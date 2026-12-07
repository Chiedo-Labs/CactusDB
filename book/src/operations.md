# Operations

## Running

```sh
cactusdb serve --config /etc/cactusdb/cactusdb.toml
```

The first time, create an administrator (`cactusdb user add admin --role admin`), or start a
container with `CACTUSDB_INITIAL_ADMIN_PASSWORD` set (used once, only while there are no users).
`SIGTERM` or `Ctrl-C` shuts down gracefully: new connections are refused, open sessions get
`server.shutdown_grace_secs` to finish, open transactions are rolled back, and a durable database is
checkpointed so the next start is quick. `SIGHUP` reloads certificates and users.

### Container

```sh
docker run --rm -p 7687:7687 cactusdb/cactusdb
```

starts a server that is encrypted (a self-signed certificate, fingerprint in the log) and
authenticated (an `admin` user with a random password, printed once in the log) with no
configuration. Add `-v cactusdb:/data` to keep the data. For a certificate of your own and a
password you choose:

```sh
docker run -p 7687:7687 -v cactusdb:/data \
  -e CACTUSDB_INITIAL_ADMIN_PASSWORD='change-me' \
  -e CACTUSDB_TLS__SELF_SIGNED=false \
  -e CACTUSDB_TLS__CERT_FILE=/certs/server.pem -e CACTUSDB_TLS__KEY_FILE=/certs/server.key \
  -v "$PWD/certs:/certs:ro" cactusdb/cactusdb
```

`cactusdb/cactusdb:dev` is the opt-in development image: **no authentication, no TLS**, graphs
created on first use. The image runs as a non-root user, keeps data in `/data`, has a health check
(`cactusdb healthcheck`) and contains the full-speed build (`cactusdb build-info`). See
[Running CactusDB in Docker](https://github.com/Chiedo-Labs/CactusDB/blob/main/docs/howto/docker.md).

## Configuration

A TOML file (see `config/cactusdb.example.toml`), overridden by `--set section.key=value` and by
environment variables `CACTUSDB_SECTION__KEY` (for example `CACTUSDB_SERVER__MAX_CONNECTIONS=200`).
`cactusdb check-config` validates a file and prints the result. Unknown keys are errors.

## Health and metrics

The operations listener (default `127.0.0.1:7474`) serves:

| Path | |
|---|---|
| `GET /healthz` | the process is alive |
| `GET /readyz` | ready to serve; `503` while shutting down |
| `GET /metrics` | Prometheus text format |
| `POST /admin/checkpoint` | write a snapshot now (admin, HTTP basic auth) |
| `POST /admin/reload` | reload certificates and users (admin) |

Metrics include connections (accepted, rejected, active), logons, messages by type, statements by
outcome with a latency histogram, transactions, bytes and records, TLS failures and reloads, and the
database's own gauges: nodes, relationships, last committed sequence number, delta size, log
segments, write-queue length, evictions, and whether the last background checkpoint failed.
Useful alerts: `cactusdb_checkpoint_failed == 1`, a rising `cactusdb_write_queue_length`,
`rate(cactusdb_auth_failure_total[5m])`, `rate(cactusdb_connections_rejected_total[5m]) > 0`.

## Graphs, snapshots and the write path

Every graph-level metric carries a `graph` label (`cactusdb_graph_nodes{graph="social"}`). Besides
size and commit counters, these tell you how the concurrency model is doing:

| Metric | Reading it |
|---|---|
| `cactusdb_oldest_snapshot_age_seconds`, `cactusdb_oldest_snapshot_lag_commits`, `cactusdb_pinned_snapshots` | A reader pins the version it started on, and with it the memory that newer commits no longer share. A growing age or lag is a forgotten or runaway reader. |
| `cactusdb_snapshots_killed_total` | Readers ended by the policy (`engine.read_snapshot_max_age_secs`, `engine.read_snapshot_max_lag`). Any increase is worth looking at: a client holds transactions open too long. |
| `cactusdb_write_queue_length`, `cactusdb_write_wait_seconds_total`, `cactusdb_write_rejected_total` | Writers queue per graph. Rising wait or rejections mean one graph's single writer is saturated: batch writes, or split the workload into graphs. |
| `cactusdb_wal_fsyncs_total` vs `cactusdb_commits_total` | Commits per fsync is the group-commit factor. Near 1 with many writers on slow storage: try `engine.group_commit_delay_us`. |
| `cactusdb_dev_mode` | 1 if the server runs in development mode (no authentication). Alert on it in production. |

`GET /admin/graphs` lists graphs with counters; `POST /admin/checkpoint?graph=NAME` checkpoints one
graph (`graph=*` all of them; default graph if omitted). A data directory is migrated
into `graphs/<default>/` at the first start.

## Logs

Logs go to standard error as text or JSON (`log.format`). Set the level with `log.level` or
`RUST_LOG`. Each connection has an id and peer address on every line; logons, failed logons (with the
reason class, never the password), slow statements (`log.slow_query_ms`), TLS failures and reloads are
logged at `info`/`warn`.

## Limits

| Setting | Protects against |
|---|---|
| `server.max_connections` | too many connections (each is a thread) |
| `server.handshake_timeout_secs` | connections that never finish the handshake or logon |
| `server.message_timeout_secs` | a client that starts a message and stalls |
| `server.idle_timeout_secs` | abandoned sessions |
| `server.write_timeout_secs` | a client that stops reading a result |
| `server.max_message_bytes` | huge requests |
| `limits.query_timeout_secs`, `limits.query_memory_limit_mb` | runaway statements |
| `limits.max_transaction_secs`, `engine.tx_*`, `engine.max_queued_writers` | write transactions that hog the write lock |

## Backup

Online backup is not provided yet. The safe procedure is to stop the server (it checkpoints on the
way out) and copy the data directory. Copying a live directory is not guaranteed to be consistent,
even after `POST /admin/checkpoint`, because the log keeps growing while you copy.
