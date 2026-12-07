//! Embedded use of the engine: open an in-memory database, load a small graph, query it.
//!
//! ```text
//! scripts/fetch-graphblas.sh
//! export CACTUSDB_GRAPHBLAS_SRC=$PWD/third_party/GraphBLAS
//! cargo run -p cactusdb-graph --example embedded --features "vendored compact openmp"
//! ```

use cactusdb_graph::{Database, Params, Value};

fn main() -> Result<(), cactusdb_graph::Error> {
    let db = Database::open_in_memory()?;

    let created = db.execute(
        "CREATE (ann:Person {name: 'Ann', age: 30}),
                (bob:Person {name: 'Bob', age: 25}),
                (cy:Person {name: 'Cy', age: 41}),
                (ann)-[:KNOWS {since: 2015}]->(bob),
                (bob)-[:KNOWS {since: 2018}]->(cy)",
    )?;
    println!("created: {:?}\n", created.stats());

    // One hop, with a filter and ordering.
    let r = db.execute(
        "MATCH (a:Person)-[k:KNOWS]->(b:Person)
         WHERE k.since >= 2015
         RETURN a.name AS who, b.name AS knows, k.since
         ORDER BY k.since",
    )?;
    println!("{r}\n");

    // Two hops: friends of friends. Each hop is one matrix product over a frontier of rows.
    let r = db.execute(
        "MATCH (a:Person)-[:KNOWS]->(:Person)-[:KNOWS]->(c:Person) RETURN a.name, c.name",
    )?;
    for row in &r {
        println!(
            "{} -> (someone) -> {}",
            row.get(0).unwrap(),
            row.get(1).unwrap()
        );
    }

    // Parameters and aggregation.
    let mut params = Params::new();
    params.insert("min_age".into(), Value::Int(26));
    let r = db.execute_with_params(
        "MATCH (p:Person) WHERE p.age >= $min_age RETURN count(*) AS adults, avg(p.age) AS mean_age",
        &params,
    )?;
    println!("\n{r}");

    // Errors point at the problem.
    if let Err(e) = db.execute("MATCH (p:Person RETURN p") {
        println!("\n{e}");
    }
    Ok(())
}
