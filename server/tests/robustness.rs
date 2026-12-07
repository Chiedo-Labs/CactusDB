//! Randomized robustness checks for the decoders (the fuzz targets in `server/fuzz` go deeper).

use cactusdb_server::bolt::framing::MessageReader;
use cactusdb_server::bolt::handshake::server_handshake;
use cactusdb_server::bolt::message::parse;
use cactusdb_server::convert::pack_to_value;
use cactusdb_server::packstream::{Pack, Structure, decode};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn valid_messages() -> Vec<Vec<u8>> {
    let m = || Pack::Map(vec![]);
    let msg = |tag, fields| Pack::Struct(Structure { tag, fields }).to_bytes();
    vec![
        msg(0x01, vec![Pack::map([("user_agent", Pack::str("x"))])]),
        msg(
            0x6A,
            vec![Pack::map([
                ("scheme", Pack::str("basic")),
                ("principal", Pack::str("a")),
                ("credentials", Pack::str("b")),
            ])],
        ),
        msg(
            0x10,
            vec![
                Pack::str("RETURN $x"),
                Pack::map([("x", Pack::List(vec![Pack::Int(1), Pack::Float(2.0)]))]),
                m(),
            ],
        ),
        msg(
            0x11,
            vec![Pack::map([
                ("mode", Pack::str("r")),
                ("tx_timeout", Pack::Int(5)),
            ])],
        ),
        msg(
            0x3F,
            vec![Pack::map([("n", Pack::Int(100)), ("qid", Pack::Int(1))])],
        ),
        msg(0x66, vec![m(), Pack::List(vec![]), Pack::Null]),
        msg(
            0x10,
            vec![
                Pack::str("RETURN $d"),
                Pack::map([(
                    "d",
                    Pack::Struct(Structure {
                        tag: 0x49,
                        fields: vec![Pack::Int(1), Pack::Int(2), Pack::Int(3)],
                    }),
                )]),
                m(),
            ],
        ),
    ]
}

#[test]
fn random_bytes_never_panic_the_decoders() {
    let mut r = Rng(1);
    for _ in 0..20_000 {
        let n = (r.next() % 64) as usize;
        let b = r.bytes(n);
        if let Ok(p) = decode(&b) {
            let _ = pack_to_value(&p);
        }
        let _ = parse(&b);
        let _ = MessageReader::new().read(&mut &b[..], 1 << 20);
        let mut pipe = std::io::Cursor::new({
            let mut h = vec![0x60, 0x60, 0xB0, 0x17];
            h.extend(&b);
            h
        });
        let mut sink = Vec::new();
        struct Duplex<'a>(&'a mut std::io::Cursor<Vec<u8>>, &'a mut Vec<u8>);
        impl std::io::Read for Duplex<'_> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(b)
            }
        }
        impl std::io::Write for Duplex<'_> {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.1.extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let _ = server_handshake(&mut Duplex(&mut pipe, &mut sink), 4, 8);
    }
}

#[test]
fn mutated_valid_messages_never_panic_and_truncations_are_errors() {
    let mut r = Rng(7);
    for base in valid_messages() {
        assert!(parse(&base).is_ok());
        for cut in 0..base.len() {
            assert!(
                parse(&base[..cut]).is_err(),
                "truncation at {cut} must fail"
            );
        }
        for _ in 0..3000 {
            let mut m = base.clone();
            for _ in 0..=(r.next() % 3) {
                let i = (r.next() as usize) % m.len();
                match r.next() % 3 {
                    0 => m[i] = r.next() as u8,
                    1 => m[i] ^= 1 << (r.next() % 8),
                    _ => {
                        m.insert(i, r.next() as u8);
                    }
                }
            }
            let _ = parse(&m);
            if let Ok(p) = decode(&m) {
                let _ = pack_to_value(&p);
            }
        }
    }
}

#[test]
fn chunk_boundaries_do_not_matter() {
    use cactusdb_server::bolt::framing::frame;
    let mut r = Rng(3);
    for base in valid_messages() {
        let mut wire = Vec::new();
        frame(&base, &mut wire);
        frame(&base, &mut wire);
        // feed the reader in random-sized pieces
        let mut reader = MessageReader::new();
        let mut got = 0;
        let mut pos = 0;
        while pos < wire.len() {
            let n = 1 + (r.next() as usize % 7);
            let end = (pos + n).min(wire.len());
            let mut piece = &wire[pos..end];
            pos = end;
            while let Some(m) = reader.read(&mut piece, 1 << 20).ok().flatten() {
                assert_eq!(m, base);
                got += 1;
            }
        }
        assert_eq!(got, 2);
    }
}

#[test]
fn whatever_decodes_re_encodes_to_the_same_bytes() {
    let mut r = Rng(21);
    let mut decoded = 0;
    for base in valid_messages() {
        for _ in 0..5000 {
            let mut m = base.clone();
            let i = (r.next() as usize) % m.len();
            m[i] = r.next() as u8;
            if let Ok(p) = decode(&m) {
                decoded += 1;
                let again = decode(&p.to_bytes()).expect("re-encoded value decodes");
                assert_eq!(again.to_bytes(), p.to_bytes());
            }
        }
    }
    assert!(decoded > 1000, "the mutations should often still decode");
}
