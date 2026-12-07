#![no_main]
//! Whatever decodes must re-encode to bytes that decode to the same value, and converting a decoded
//! value into an engine value must never panic.
use cactusdb_server::convert::pack_to_value;
use cactusdb_server::packstream::decode;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(p) = decode(data) {
        let _ = pack_to_value(&p);
        let again = decode(&p.to_bytes()).expect("a decoded value re-encodes to valid PackStream");
        // NaN != NaN, so compare encodings rather than values
        assert_eq!(again.to_bytes(), p.to_bytes());
    }
});
