//! Property: if a text parses, printing it and parsing the result gives the same tree, and
//! printing again gives the same text.

#![no_main]

use cactusdb_cypher::{parse, structural_debug, to_cypher};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(src) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(first) = parse(src) else {
        return;
    };
    let printed = to_cypher(&first);
    let second = parse(&printed).expect("printed query must parse");
    assert_eq!(structural_debug(&first), structural_debug(&second), "{src:?} => {printed:?}");
    assert_eq!(printed, to_cypher(&second));
});
