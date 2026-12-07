# Connection strings

CactusDB clients (the `cactusdb shell` and the Rust client library) accept the same connection strings, parsed by one function (`cactusdb_protocol::uri::ConnectionUri`).

```text
cactus://localhost:7687
cactus+ssc://127.0.0.1:7687
cactus+s://db.example.com:7687/social?fingerprint=AA:BB:...
cactus://alice:p%40ss@localhost/social
```

| Scheme | Encryption |
|---|---|
| `cactus`, `bolt`, `neo4j` | none (plain text) |
| `cactus+s`, `bolt+s`, `neo4j+s` | TLS; the certificate must verify (a CA file) or match a pinned fingerprint |
| `cactus+ssc`, `bolt+ssc`, `neo4j+ssc` | TLS; any certificate is accepted (encrypted, server not authenticated) |

`bolt` and `neo4j` mean the same here (there is no routing yet); `cactus` is the same as `bolt`.

* **Port** defaults to 7687. IPv6 hosts go in brackets (`cactus://[::1]:7687`).
* **Graph**: the path (`/social`) or `?graph=social` (`db` and `database` also work; the query
  option wins over the path); it is Bolt's `db` field, what `select_graph` sets. Names may be
  percent-encoded; an empty name is refused. Without one, the server's default graph is used.
* **Pinned certificate**: `?fingerprint=` with the SHA-256 fingerprint the server logs at start;
  needs a `+s` or `+ssc` scheme. It is checked when the string is parsed, so a typo fails at once
  and not at the first connection. Accepted spellings: 64 hexadecimal digits in either case, with
  or without colons, optionally prefixed `sha256:` (`AB:CD:...`, `abcd...`, `sha256:AB:CD:...`).
* **Port 0** and a **`#` fragment** are refused (percent-encode a literal `#` as `%23`).
* **Credentials**: `user:password@` (percent-encode special characters). Prefer passing them
  separately; strings end up in logs and shell history. (The parsed value's `Debug` output does not
  print the password, but the original string is yours to keep out of logs.)

Which one to use with the container images: `cactus://localhost:7687` for `cactusdb/cactusdb:dev`
(plain text, no authentication); `cactus+ssc://localhost:7687` or a pinned `cactus+s://...` for
`cactusdb/cactusdb` (TLS with a generated certificate, authentication on).

From Rust, see [Running CactusDB in Docker](howto/docker.md#connecting-from-rust) for the quick-start with
both images.

**Official Neo4j drivers do not accept `cactus://`.** They check the scheme themselves and refuse
anything but `bolt`, `neo4j` and their `+s`/`+ssc` forms, so with those use `bolt://` or
`neo4j://`. The `cactus` scheme is for CactusDB's own clients (a Python or other client library
that wraps a driver can accept it and translate it to `bolt`).
