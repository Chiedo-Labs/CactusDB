//! Indexes, constraints, `EXPLAIN` and `PROFILE`: `cargo run -p cactusdb-graph --example optimizer --features "vendored compact openmp"`.
//!
//! Builds a small social graph, then shows how the optimizer's plan changes when an index is
//! added and when the data changes shape.

use cactusdb_graph::{Database, Error};

fn show(db: &Database, title: &str, query: &str) -> Result<(), Error> {
    println!("-- {title}\n{query}\n");
    println!("{}", db.execute(&format!("EXPLAIN {query}"))?);
    Ok(())
}

fn main() -> Result<(), Error> {
    let db = Database::open_in_memory()?;
    db.execute(
        "UNWIND range(0, 1999) AS i
         CREATE (:Person {id: i, name: 'person' + toString(i), age: 18 + i % 60})",
    )?;
    db.execute("UNWIND range(0, 19) AS i CREATE (:City {id: i, name: 'city' + toString(i)})")?;
    db.execute(
        "MATCH (p:Person), (c:City) WHERE p.id % 20 = c.id
         CREATE (p)-[:LIVES_IN]->(c)",
    )?;

    // 1. Without an index a lookup scans every person.
    let lookup = "MATCH (p:Person) WHERE p.id = 1234 RETURN p.name";
    show(&db, "no index: a label scan", lookup)?;

    // 2. With one it is a seek.
    db.execute("CREATE INDEX FOR (p:Person) ON (p.id)")?;
    show(&db, "with an index on :Person(id)", lookup)?;
    println!("{}", db.execute(&format!("PROFILE {lookup}"))?);

    // 3. The pattern is written person-first; the selective end is the city.
    db.execute("CREATE INDEX FOR (c:City) ON (c.name)")?;
    show(
        &db,
        "the optimizer starts at the selective end and walks the relationship backwards",
        "MATCH (p:Person)-[:LIVES_IN]->(c:City {name: 'city7'}) RETURN count(p) AS residents",
    )?;

    // 4. Constraints.
    db.execute("CREATE CONSTRAINT person_id FOR (p:Person) REQUIRE p.id IS UNIQUE")?;
    match db.execute("CREATE (:Person {id: 5})") {
        Err(e) => println!("-- a uniqueness constraint\n{e}\n"),
        Ok(_) => unreachable!("id 5 exists"),
    }
    println!("{}", db.execute("SHOW INDEXES")?);
    println!("{}", db.execute("SHOW CONSTRAINTS")?);

    // 5. Plans follow the data. Few cities with an index, many people: start at the city.
    // Make every city common and the relationship dense, and the estimates change.
    println!("plan cache: {:?}", db.plan_cache_stats());
    Ok(())
}
