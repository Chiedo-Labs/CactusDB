# Getting started

## Quick start

To quickly try out CactusDB, launch an instance of the development server using docker (no password required):

```bash
docker run --rm -p 7687:7687 cactuzdb/cactusdb:dev
```

### Run a Python example

Install the [Neo4j Bolt driver](https://neo4j.com/docs/api/python-driver/current/) for Python:

```bash
pip install neo4j
```

Then the code (note: this is same [example](https://neo4j.com/docs/api/python-driver/current/#quick-example) from the Python driver's docs):

```python
from neo4j import GraphDatabase, RoutingControl


URI = "bolt://localhost:7687"  # or "neo4j://localhost:7687"


def add_friend(driver, name, friend_name):
    driver.execute_query(
        "MERGE (a:Person {name: $name}) "
        "MERGE (friend:Person {name: $friend_name}) "
        "MERGE (a)-[:KNOWS]->(friend)",
        name=name, friend_name=friend_name, database_="cactusdb",
    )


def print_friends(driver, name):
    records, _, _ = driver.execute_query(
        "MATCH (a:Person)-[:KNOWS]->(friend) WHERE a.name = $name "
        "RETURN friend.name ORDER BY friend.name",
        name=name, database_="cactusdb", routing_=RoutingControl.READ,
    )
    for record in records:
        print(record["friend.name"])


with GraphDatabase.driver(URI) as driver:
    add_friend(driver, "Arthur", "Guinevere")
    add_friend(driver, "Arthur", "Lancelot")
    add_friend(driver, "Arthur", "Merlin")
    print_friends(driver, "Arthur")
```

When you run the example code above you get the following (assuming you are using `uv`):

```bash
$ uv run main.py
Guinevere
Lancelot
Merlin
```

## The Rust client library

To use the official [Rust client library](https://github.com/Chiedo-Labs/cactusdb-rs), first install it using:

```bash
cargo add cactusdb
```

With the CactusDB server running, you can connect to it using this example:

```rust
use cactusdb::Client;

fn main() -> Result<(), cactusdb::Error> {
    let client = Client::connect("cactus://127.0.0.1:7687")?;
    let graph = client.select_graph("social");

    graph
        .query("CREATE (:Person {name: $name, born: $born})")
        .param("name", "Ada")
        .param("born", 1815)
        .run()?;

    for row in graph.ro_query("MATCH (p:Person) RETURN p.name AS name").execute()? {
        let name: String = row?.get("name")?;
        println!("{name}");
    }
    Ok(())
}
```

For more about the Rust client library, check its published [crate](https://crates.io/crates/cactusdb) and [docs](https://docs.rs/cactusdb/0.1.2/cactusdb/).

## Embedded use

The graph engine is a Rust library. It needs [SuiteSparse:GraphBLAS](https://github.com/DrTimothyAldenDavis/GraphBLAS) at link time; the repository can build the pinned version for you (CMake and a C compiler required, several minutes the first time):

```text
git clone https://github.com/Chiedo-Labs/CactusDB && cd CactusDB
scripts/fetch-graphblas.sh
export CACTUSDB_GRAPHBLAS_SRC=$PWD/third_party/GraphBLAS
cargo run -p cactusdb-graph --example embedded --features "vendored compact openmp"
```

```rust
use cactusdb_graph::Database;

let mut db = Database::open_in_memory()?;
db.execute("CREATE (:Person {name: 'Ann'})-[:KNOWS]->(:Person {name: 'Bob'})")?;
let result = db.execute("MATCH (a:Person)-[:KNOWS]->(b) RETURN a.name, b.name")?;
for row in &result {
    println!("{} knows {}", row.get(0).unwrap(), row.get(1).unwrap());
}
```

The [Cypher support](cypher-support.md) page lists what the query subset covers.

## A prebuilt binary

Each GitHub release has an archive per platform, with a checksum file next to it:

| Platform | `TARGET` in the file name |
|---|---|
| Linux, x86-64 | `x86_64-unknown-linux-gnu` |
| Linux, ARM64 | `aarch64-unknown-linux-gnu` |
| macOS, Apple silicon | `aarch64-apple-darwin` |
| macOS, Intel | `x86_64-apple-darwin` |

The files are called `cactusdb-<version>-<TARGET>.tar.gz` and `cactusdb-<version>-<TARGET>.tar.gz.sha256`, for example `cactusdb-v0.1.1-aarch64-apple-darwin.tar.gz`. An archive holds a folder with the `cactusdb` binary, the licences, the README and an example configuration (`cactusdb.example.toml`). The binaries are built with the full GraphBLAS kernels and OpenMP; `cactusdb build-info` says so.

```bash
VERSION=v0.1.1                       # the release you want (see the Releases page)
TARGET=x86_64-unknown-linux-gnu      # from the table above
BASE=https://github.com/Chiedo-Labs/CactusDB/releases/download/$VERSION

curl -fsSLO "$BASE/cactusdb-$VERSION-$TARGET.tar.gz"
curl -fsSLO "$BASE/cactusdb-$VERSION-$TARGET.tar.gz.sha256"

# verify the download: prints "...: OK". (`sha256sum -c` does the same on Linux.)
shasum -a 256 -c "cactusdb-$VERSION-$TARGET.tar.gz.sha256"

tar xzf "cactusdb-$VERSION-$TARGET.tar.gz"
sudo install -m 0755 "cactusdb-$VERSION-$TARGET/cactusdb" /usr/local/bin/cactusdb

cactusdb --version
cactusdb build-info                  # graphblas_kernels: full, openmp: on
```

Without `sudo`, copy the binary to any directory on your `PATH`, for example `~/.local/bin`.

If something does not start:

* **macOS says the binary cannot be opened** (it was downloaded with a browser and is not signed or notarised): `xattr -d com.apple.quarantine cactusdb`. Downloading with `curl` as above does not set the flag.
* **A message about `libgomp.so.1` (Linux) or `libomp` (macOS)**: the server uses OpenMP. Install it: `sudo apt install libgomp1` on Debian and Ubuntu, `brew install libomp` on macOS.
* **A message about `GLIBC_2.xx` not found**: the Linux binaries are built on a recent Ubuntu, so an older distribution may be too old. Use Docker, or build from source.
* **An older macOS than the one the release was built on** may refuse to run it: use Docker, or build from source.

### Building from source

Needs CMake, a C compiler and OpenMP. The first build compiles GraphBLAS and takes a while.

```bash
git clone https://github.com/Chiedo-Labs/CactusDB && cd CactusDB
scripts/fetch-graphblas.sh
cargo build --release --locked -p cactusdb-cli --features vendored,openmp
target/release/cactusdb --version
```

The package is `cactusdb-cli`; the binary it builds is called `cactusdb`.

`--features vendored,compact,openmp` builds much faster and is meant for testing, not for benchmarks; see [Building GraphBLAS](https://github.com/OWNER/cactusdb/blob/main/docs/howto/building-graphblas.md).

## First run

With a binary, you create the first user yourself (the container images do it for you). The server listens on `127.0.0.1:7687` with authentication on:

```bash
cactusdb user add admin --role admin --data-dir ~/cactusdb-data     # asks for a password
cactusdb serve --data-dir ~/cactusdb-data
```

In another terminal, the built-in shell:

```bash
cactusdb shell --uri cactus://127.0.0.1:7687 -u admin               # asks for the password
```

Any Neo4j driver connects too; use `bolt://127.0.0.1:7687` with it ([Connecting with Bolt drivers](bolt.md)). `cactusdb shell` with no `--uri` opens an embedded, in-memory database instead, which is the quickest way to try Cypher without a server.

To listen on another address you need TLS, or an explicit opt-in to plain text: see [Security](security.md) and the commented `config/cactusdb.example.toml` in the repository (also in each release archive as `cactusdb.example.toml`). More users: `cactusdb user add|remove|set-role|passwd|list`.
