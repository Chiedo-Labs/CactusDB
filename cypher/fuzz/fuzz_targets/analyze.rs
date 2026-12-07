//! Property: semantic analysis never panics on anything the parser accepts, with and without a
//! parameter set and a procedure registry.

#![no_main]

use std::collections::BTreeSet;

use cactusdb_cypher::{
    AnalyzeOptions, ProcedureSig, StaticType, analyze, analyze_with_source, parse,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(src) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(query) = parse(src) else {
        return;
    };
    let mut options = AnalyzeOptions::default();
    let _ = analyze(&query, &options);
    let _ = analyze_with_source(&query, src, &options);
    options.parameters = Some(BTreeSet::from(["p".to_string()]));
    options.procedures.push(ProcedureSig::new(
        "db.labels",
        Vec::new(),
        vec![("label".to_string(), StaticType::String)],
    ));
    if let Err(e) = analyze_with_source(&query, src, &options) {
        let _ = e.render(src);
    }
});
