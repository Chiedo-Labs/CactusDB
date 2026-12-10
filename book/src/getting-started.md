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
