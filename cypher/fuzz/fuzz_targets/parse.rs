//! Property: the lexer and parser never panic or overflow the stack, whatever the bytes are, and
//! every error can be rendered.

#![no_main]

use cactusdb_cypher::{parse, parse_expression};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(src) = std::str::from_utf8(data) else {
        return;
    };
    if let Err(e) = parse(src) {
        let _ = e.render(src);
    }
    let _ = parse_expression(src);
});
