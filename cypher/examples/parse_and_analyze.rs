//! Parse, analyze and pretty-print queries, and show what errors look like.
//!
//! `cargo run -p cactusdb-cypher --example parse_and_analyze`

use std::collections::BTreeSet;

use cactusdb_cypher::{
    AnalyzeOptions, FunctionSig, ProcedureSig, StaticType, analyze_with_source, parse, to_cypher,
};

fn main() {
    // Embedders can register their own functions and procedures, and the parameter names they
    // will bind, so that mistakes are reported before execution.
    let mut options = AnalyzeOptions::default();
    options.parameters = Some(BTreeSet::from(["min_age".to_string()]));
    options.functions.push(FunctionSig::scalar(
        "geo.distance",
        2,
        Some(2),
        StaticType::Any,
        StaticType::Float,
    ));
    options.procedures.push(ProcedureSig::new(
        "db.labels",
        vec![],
        vec![("label".to_string(), StaticType::String)],
    ));

    let queries = [
        "MATCH (p:Person)-[:LIVES_IN]->(c:City) WHERE p.age >= $min_age \
         RETURN c.name AS city, count(*) AS people ORDER BY people DESC LIMIT 5",
        "CALL db.labels() YIELD label RETURN label",
        "MATCH (p:Person) RETURN geo.distance(p.home, p.work) AS commute",
        // Mistakes:
        "MATCH (person:Person) RETURN persn.name",
        "MATCH (n) WHERE n.age > $max_age RETURN n",
        "MATCH (n) RETURN n.name, n.age + count(*)",
        "MATCH (n) RETURN toLowr(n.name)",
        "MATCH (n) WHRE n.age > 3 RETURN n",
        "RETURN NOT 1",
    ];

    for src in queries {
        println!("--- {src}");
        let query = match parse(src) {
            Ok(q) => q,
            Err(e) => {
                println!("{}\n", e.render(src));
                continue;
            }
        };
        match analyze_with_source(&query, src, &options) {
            Ok(info) => {
                println!(
                    "ok: columns {:?}, read-only: {}",
                    info.columns, info.read_only
                );
                println!("{}\n", to_cypher(&query));
            }
            Err(e) => println!("{}\n", e.render(src)),
        }
    }
}
