# Running CactusDB in Docker

```bash
docker run --rm -p 7687:7687 cactuzdb/cactusdb
```

That is the whole command. It starts a server that is **encrypted and authenticated from the first
second**, with no configuration:

* **TLS is required.** A self-signed certificate is generated on first start and kept in `/data/tls`.
  Its SHA-256 fingerprint is printed in the log.
* **Authentication is on.** On the first start an `admin` user is created with a random password,
  printed once in the log, in a box that looks like this:

  ```text
  Created the administrator `admin` with the generated password:

      bL8r2nVWeDjNdc7MHr3AbDct
  ```
* Graphs are created on purpose (`CREATE GRAPH social`), not by naming them.

Because the certificate is self-signed, a client has to be told to trust it. Either pin the
fingerprint from the log (verifies the server) or accept any certificate with the `bolt+ssc://`
scheme (encrypts, does not verify the server):

```bash
# inside the container, with the fingerprint from the log pinned (prompts for the password)
docker exec -it <container> cactusdb shell --uri bolt+s://127.0.0.1:7687 \
    --tls-fingerprint 'B2:9F:90:...:B6:7D' -u admin
# or accept the certificate unchecked (encrypts, does not verify the server)
docker exec -it <container> cactusdb shell --uri bolt+ssc://127.0.0.1:7687 -u admin
```

Connection strings: `cactus://host:7687` is plain Bolt (it works against the `:dev` image), `cactus+ssc://host:7687` accepts the generated certificate without checking it, and `cactus+s://host:7687?fingerprint=AA:BB:...` trusts exactly the logged fingerprint (`bolt`/`neo4j` spellings work the same). See [Connection strings](../connection-strings.md). Neo4j drivers spell "accept a self-signed certificate" as the `bolt+ssc://` scheme too. (The
driver checks in `scripts/driver-tests.sh` exercise CA-verified TLS; they have not been run against
a self-signed server.)

## Connecting from Rust

Start with the development server, which needs no password and no certificate settings:

```bash
docker run --rm -p 7687:7687 cactuzdb/cactusdb:dev
```

Install the Rust client library crate:

```bash
cargo add cactusdb                      # blocking API; add `--features tokio` for the async API
```

Connect to the server:

```rust
use cactusdb::Client;

let client = Client::connect("cactus://localhost:7687")?;
let graph = client.select_graph("social");   // created on first use in the dev image
graph.query("CREATE (:Person {name: $name})").param("name", "Ada").execute()?;
```

Then move to the production server (`cactuzdb/cactusdb`, TLS and authentication on). The client
needs the password from the log and one of the two ways to trust the generated certificate:

| Connection string | Trusts |
|---|---|
| `cactus+ssc://localhost:7687` | any certificate (encrypted, server not verified) |
| `cactus+s://localhost:7687?fingerprint=B2:9F:...:7D` | exactly the certificate whose SHA-256 fingerprint the server logged |

The user name and password (`admin` and the logged password) are given to the client separately
from the string. Connecting with plain `cactus://` to this image fails with an error that says the
server requires TLS, and a wrong password fails as an authentication error.

## Is it running? What is the password?

`docker run -p 7687:7687 cactuzdb/cactusdb` stays in the foreground, prints the log, and stops with
Ctrl+C (it checkpoints every graph first). The log ends with a block that says the server is ready,
where it listens, how it is secured, and the connection string to use.

With `-d` (detached) Docker prints only the container id and returns. That is how Docker behaves,
not a sign that the server stopped. Then:

```bash
docker ps                          # STATUS shows "(healthy)" once it is up
docker logs -f cactusdb            # the log, including the ready block (Ctrl+C stops following, not the server)
docker logs cactusdb 2>&1 | grep -A3 'Created the administrator'    # the generated password
docker logs cactusdb 2>&1 | grep -A2 'SHA-256 fingerprint'          # the certificate fingerprint
curl -s localhost:7474/healthz     # only if you published 7474 (-p 127.0.0.1:7474:7474)
```

The password is shown once, when the `admin` user is first created. Kept `/data` (a volume)?
Then a restart does not print a new one. If you lost it:

```bash
docker exec -it cactusdb cactusdb user passwd admin     # takes effect within a few seconds
```

or start fresh with a password you choose (`-e CACTUSDB_INITIAL_ADMIN_PASSWORD=...` on an empty `/data`).

Connecting with a plain-text scheme (`cactus://`) to this image fails with "the server requires TLS
but this connection is plain text": use `cactus+ssc://localhost:7687` (or pin the fingerprint). A
"unauthorized" error means the password is wrong.

## Keeping data

`--rm` with no volume discards everything at exit. Mount a volume at `/data` to keep it:

```bash
docker run -d --name cactusdb -p 7687:7687 -v cactusdb:/data cactuzdb/cactusdb
```

The users file, the generated certificate (so the fingerprint stays the same), and every graph live
there. The generated password is shown only on the first start; to change it later use
`docker exec -it cactusdb cactusdb user passwd admin`. With a bind mount, make the directory writable
by uid 10001.

## Choosing your own password, using your own certificate

```bash
docker run -d -p 7687:7687 -v cactusdb:/data \
  -e CACTUSDB_INITIAL_ADMIN_PASSWORD='choose-a-long-one' \
  cactuzdb/cactusdb
```

`CACTUSDB_INITIAL_ADMIN_PASSWORD_FILE` reads the password from a file (Docker and Kubernetes
secrets), and `CACTUSDB_INITIAL_ADMIN_USER` changes the name from `admin`. These apply only while
there are no users.

For a real certificate, mount it and switch the self-signed one off:

```bash
docker run -d -p 7687:7687 -v cactusdb:/data -v ./certs:/certs:ro \
  -e CACTUSDB_TLS__SELF_SIGNED=false \
  -e CACTUSDB_TLS__CERT_FILE=/certs/server.pem -e CACTUSDB_TLS__KEY_FILE=/certs/server.key \
  cactuzdb/cactusdb
```

Any setting can be overridden with `CACTUSDB_SECTION__KEY`, or replace the whole file by mounting
one at `/etc/cactusdb/cactusdb.toml` (see `config/cactusdb.example.toml`). For other names in the
generated certificate (a service name in a compose file, say), use a config file with
`tls.self_signed_names = ["db.internal"]`.

## The development server image

```bash
docker run --rm -p 7687:7687 cactuzdb/cactusdb:dev
```

**No authentication. No TLS.** Anyone who can reach the port can read, change and delete everything.
It exists so that experiments and tests can connect with `bolt://localhost:7687` and no credentials;
graphs are created the first time a client names them (`select_graph("social")`). It is a separate
tag so that the insecure thing is something you ask for, never what a copy-pasted command gives you:
use the default image anywhere that is not your own machine.

The server logs `DEVELOPMENT MODE` at start and reports `cactusdb_dev_mode 1` on `/metrics`. The same
binary refuses to start in this state unless `server.dev_mode = true`, which only the `:dev` image's
configuration sets.

## Tags

| Tag | What |
|---|---|
| `latest`, `X.Y.Z`, `X.Y` | production profile (pre-releases get only their own `X.Y.Z-rc.N` tag) |
| `dev`, `X.Y.Z-dev` | development profile |

Images are multi-architecture (`linux/amd64`, `linux/arm64`) and contain the **full-speed** server
(OpenMP, GraphBLAS with its complete kernel set). `docker run --rm --entrypoint cactusdb
cactuzdb/cactusdb build-info` prints what it was built with.

## Ports and health

7687 is Bolt. 7474 is the operations listener (`/healthz`, `/readyz`, `/metrics`, admin endpoints);
the image's health check uses it. `/metrics` and the health endpoints need no password, so do not
publish 7474 beyond a trusted network. The container runs as a non-root user and stops cleanly on
`SIGTERM` (a checkpoint of every graph is written).

## Building the images yourself

```bash
docker build -t cactuzdb/cactusdb .                    # production (the last stage)
docker build --target dev -t cactuzdb/cactusdb:dev .
scripts/image-smoke.sh cactuzdb/cactusdb               # what CI checks
scripts/image-smoke.sh cactuzdb/cactusdb:dev dev
```

The first build compiles GraphBLAS with all its kernels and takes a long time (tens of minutes). It
does that once: GraphBLAS has its own stage in the Dockerfile, which depends only on the two
scripts that fetch and build it, so Docker reuses it until the pinned GraphBLAS commit or the build
flags change. After that, a change to the Rust code rebuilds only Rust (and compiled dependencies
are kept in BuildKit cache mounts). The build fails if the binary is not the full-speed one.

If the first build is slower than the same `cargo build` on your machine, the likely cause is that
Docker is allowed fewer CPUs than the host has: GraphBLAS compiles with as many parallel jobs as
Docker can see. Raise the CPU and memory limits (Docker Desktop: Settings > Resources) and check with
`docker info | grep -i cpus`. On Apple Silicon, `--platform linux/arm64` builds natively; an
`amd64` image is emulated and much slower.
