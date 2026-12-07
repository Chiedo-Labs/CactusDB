#![no_main]
//! The chunk reassembler and the handshake never panic on arbitrary bytes, however they arrive.
use std::io::{Cursor, Read, Write};

use cactusdb_server::bolt::framing::MessageReader;
use cactusdb_server::bolt::handshake::server_handshake;
use libfuzzer_sys::fuzz_target;

struct Duplex(Cursor<Vec<u8>>);
impl Read for Duplex {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(b)
    }
}
impl Write for Duplex {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fuzz_target!(|data: &[u8]| {
    // the first byte picks a piece size so chunk boundaries move around
    let Some((&k, rest)) = data.split_first() else { return };
    let step = 1 + (k as usize % 16);
    let mut r = MessageReader::new();
    for piece in rest.chunks(step) {
        let mut p = piece;
        while let Ok(Some(_)) = r.read(&mut p, 1 << 16) {}
    }
    let _ = server_handshake(&mut Duplex(Cursor::new(rest.to_vec())), 4, 8);
});
