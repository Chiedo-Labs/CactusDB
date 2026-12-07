#![no_main]
//! Parsing a client message never panics, and every parsed message converts its parameters safely.
use cactusdb_server::bolt::message::{Request, parse};
use cactusdb_server::convert::pack_to_value;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(Request::Run { params, .. }) = parse(data) {
        let _ = pack_to_value(&params);
    }
});
