//! The Bolt handshake: a 4-byte preamble, four version proposals, and the server's choice.
//!
//! Both proposal forms are supported: the legacy list of up to four `(reserved, range,
//! minor, major)` entries, and the *manifest* form that newer drivers lead with (`00 00 01 FF`),
//! where the server lists what it supports and the client picks one.
//!
//! The server side is written against `Read + Write`; the client side is sans-I/O
//! ([`ClientHandshake`]) so a blocking and an async client can share it.

use std::io::{self, Read, Write};

/// The preamble every Bolt connection starts with.
pub const MAGIC: [u8; 4] = [0x60, 0x60, 0xB0, 0x17];
/// The only major version supported.
pub const MAJOR: u8 = 5;
/// The first manifest proposal.
const MANIFEST_V1: [u8; 4] = [0x00, 0x00, 0x01, 0xFF];

/// The outcome of a handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Negotiation {
    /// Bolt `5.minor` was agreed.
    Accepted {
        /// The negotiated minor version.
        minor: u8,
        /// What the client proposed, for logging.
        offered: Vec<[u8; 4]>,
    },
    /// No overlap; the server answered `0.0` and the connection ends.
    NoCommonVersion {
        /// What the client proposed, for logging.
        offered: Vec<[u8; 4]>,
    },
}

/// The highest supported minor a legacy proposal list reaches, if any.
pub fn negotiate(proposals: &[[u8; 4]], min: u8, max: u8) -> Option<u8> {
    let mut best: Option<u8> = None;
    for p in proposals {
        let (range, minor, major) = (p[1], p[2], p[3]);
        if major != MAJOR {
            continue;
        }
        let lo = minor.saturating_sub(range).max(min);
        let hi = minor.min(max);
        if lo <= hi {
            best = Some(best.map_or(hi, |b| b.max(hi)));
        }
    }
    best
}

fn read_varint<R: Read>(r: &mut R) -> io::Result<u64> {
    let (mut value, mut shift) = (0u64, 0u32);
    loop {
        let mut b = [0u8; 1];
        r.read_exact(&mut b)?;
        if shift >= 63 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "varint too long",
            ));
        }
        value |= u64::from(b[0] & 0x7F) << shift;
        if b[0] & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

/// Runs the server side of the handshake on a fresh connection. The caller bounds the time with a
/// socket timeout.
pub fn server_handshake<S: Read + Write>(s: &mut S, min: u8, max: u8) -> io::Result<Negotiation> {
    let mut head = [0u8; 20];
    s.read_exact(&mut head)?;
    if head[..4] != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a Bolt client (bad preamble)",
        ));
    }
    let offered: Vec<[u8; 4]> = head[4..].as_chunks::<4>().0.to_vec();

    if offered[0] == MANIFEST_V1 {
        // marker, varint(1 entry), entry, varint(capability mask 0)
        let mut reply = vec![0x00, 0x00, 0x01, 0xFF, 0x01];
        reply.extend([0x00, max - min, max, MAJOR]);
        reply.push(0x00);
        s.write_all(&reply)?;
        s.flush()?;
        let mut chosen = [0u8; 4];
        s.read_exact(&mut chosen)?;
        let _capabilities = read_varint(s)?;
        let (minor, major) = (chosen[2], chosen[3]);
        if major == MAJOR && (min..=max).contains(&minor) {
            return Ok(Negotiation::Accepted { minor, offered });
        }
        return Ok(Negotiation::NoCommonVersion { offered });
    }

    match negotiate(&offered, min, max) {
        Some(minor) => {
            s.write_all(&[0, 0, minor, MAJOR])?;
            s.flush()?;
            Ok(Negotiation::Accepted { minor, offered })
        }
        None => {
            s.write_all(&[0, 0, 0, 0])?;
            s.flush()?;
            Ok(Negotiation::NoCommonVersion { offered })
        }
    }
}

/// The bytes a client sends first: the preamble and four proposals. With `manifest` the first
/// proposal is the manifest marker, then Bolt 5 down to 5.0, Bolt 4.4 down to 4.2 and 3.0.
pub fn client_proposals(max_minor: u8, manifest: bool) -> Vec<u8> {
    let mut v = MAGIC.to_vec();
    let five = [0x00, max_minor, max_minor, MAJOR];
    let four = [0x00, 0x02, 0x04, 0x04];
    let three = [0x00, 0x00, 0x00, 0x03];
    if manifest {
        v.extend(MANIFEST_V1);
        v.extend(five);
        v.extend(four);
        v.extend(three);
    } else {
        v.extend(five);
        v.extend(four);
        v.extend(three);
        v.extend([0, 0, 0, 0]);
    }
    v
}

/// What the client does after feeding the server's handshake bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientStep {
    /// Not enough bytes yet.
    NeedMore,
    /// Send these bytes (the manifest choice); the connection then speaks Bolt `5.minor`.
    SendAndDone {
        /// The bytes to send.
        bytes: Vec<u8>,
        /// The agreed minor version.
        minor: u8,
    },
    /// The handshake is complete; Bolt `5.minor` was agreed.
    Done {
        /// The agreed minor version.
        minor: u8,
    },
}

/// The server offered nothing this client speaks, or sent garbage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeError(pub String);

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HandshakeError {}

impl From<HandshakeError> for io::Error {
    fn from(e: HandshakeError) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, e.0)
    }
}

/// Reads a varint from `buf`; `None` if the bytes end first. Returns the value and its length.
fn parse_varint(buf: &[u8]) -> Result<Option<(u64, usize)>, HandshakeError> {
    let (mut value, mut shift) = (0u64, 0u32);
    for (i, b) in buf.iter().enumerate() {
        if shift >= 63 {
            return Err(HandshakeError("varint too long".into()));
        }
        value |= u64::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return Ok(Some((value, i + 1)));
        }
        shift += 7;
    }
    Ok(None)
}

/// The client side of the handshake as a state machine over bytes: send [`client_proposals`],
/// then [`ClientHandshake::feed`] whatever arrives until it says `Done`.
#[derive(Debug, Clone)]
pub struct ClientHandshake {
    max_minor: u8,
    manifest: bool,
    buf: Vec<u8>,
}

impl ClientHandshake {
    /// A handshake offering Bolt 5 up to `5.max_minor`.
    pub fn new(max_minor: u8, manifest: bool) -> Self {
        Self {
            max_minor,
            manifest,
            buf: Vec::new(),
        }
    }

    /// The bytes to send first.
    pub fn request(&self) -> Vec<u8> {
        client_proposals(self.max_minor, self.manifest)
    }

    /// Feeds bytes received from the server.
    ///
    /// # Errors
    /// [`HandshakeError`] when the server speaks no version this client offered.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<ClientStep, HandshakeError> {
        self.buf.extend_from_slice(bytes);
        if self.buf.len() < 4 {
            return Ok(ClientStep::NeedMore);
        }
        let head = [self.buf[0], self.buf[1], self.buf[2], self.buf[3]];
        if self.manifest && head == MANIFEST_V1 {
            let Some((count, n)) = parse_varint(&self.buf[4..])? else {
                return Ok(ClientStep::NeedMore);
            };
            let entries_at = 4 + n;
            let end = entries_at + (count as usize).saturating_mul(4);
            if count > 64 {
                return Err(HandshakeError("manifest lists too many versions".into()));
            }
            if self.buf.len() < end {
                return Ok(ClientStep::NeedMore);
            }
            let Some((_caps, _)) = parse_varint(&self.buf[end..])? else {
                return Ok(ClientStep::NeedMore);
            };
            let mut best = 0u8;
            // for e in self.buf[entries_at..end].chunks_exact(4) {
            //     // entry: reserved, range, minor, major
            //     if e[3] == MAJOR {
            //         let lo = e[2].saturating_sub(e[1]);
            //         let hi = e[2].min(self.max_minor);
            //         if lo <= hi {
            //             best = best.max(hi);
            //         }
            //     }
            // }
            for e in self.buf[entries_at..end].as_chunks::<4>().0 {
                // entry: reserved, range, minor, major
                if e[3] == MAJOR {
                    let lo = e[2].saturating_sub(e[1]);
                    let hi = e[2].min(self.max_minor);
                    if lo <= hi {
                        best = best.max(hi);
                    }
                }
            }
            if best == 0 {
                return Err(HandshakeError("no common Bolt version".into()));
            }
            return Ok(ClientStep::SendAndDone {
                bytes: vec![0, 0, best, MAJOR, 0],
                minor: best,
            });
        }
        if head[0] == 0x15 && head[1] == 0x03 {
            // A TLS alert record: the server speaks TLS and was sent plain Bolt.
            return Err(HandshakeError(
                "the server requires TLS but this connection is plain text: use a +s or +ssc \
                 scheme (cactus+ssc://host:7687 accepts a self-signed certificate)"
                    .into(),
            ));
        }
        if head[3] == MAJOR {
            Ok(ClientStep::Done { minor: head[2] })
        } else {
            Err(HandshakeError("no common Bolt version".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation_prefers_the_highest_supported_minor() {
        assert_eq!(negotiate(&[[0, 4, 8, 5], [0, 0, 4, 4]], 4, 8), Some(8));
        assert_eq!(negotiate(&[[0, 2, 6, 5]], 4, 8), Some(6));
        assert_eq!(negotiate(&[[0, 3, 3, 5]], 4, 8), None, "5.3 and below");
        assert_eq!(negotiate(&[[0, 2, 4, 4]], 4, 8), None, "Bolt 4 only");
        assert_eq!(negotiate(&[[0, 0, 0, 0]], 4, 8), None);
        assert_eq!(negotiate(&[[0, 8, 8, 5]], 4, 6), Some(6), "server ceiling");
        assert_eq!(negotiate(&[[0, 0, 9, 5]], 4, 8), None, "5.9 only");
    }

    /// A duplex made of a canned input and a captured output.
    struct Pipe {
        input: io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }
    impl Read for Pipe {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.input.read(b)
        }
    }
    impl Write for Pipe {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn run(input: Vec<u8>) -> (io::Result<Negotiation>, Vec<u8>) {
        let mut p = Pipe {
            input: io::Cursor::new(input),
            output: Vec::new(),
        };
        let r = server_handshake(&mut p, 4, 8);
        (r, p.output)
    }

    #[test]
    fn legacy_and_manifest_handshakes_both_agree_on_5_8() {
        let mut legacy = MAGIC.to_vec();
        legacy.extend([0, 4, 8, 5, 0, 0, 4, 4, 0, 0, 0, 0, 0, 0, 0, 0]);
        let (r, out) = run(legacy);
        assert!(matches!(r.unwrap(), Negotiation::Accepted { minor: 8, .. }));
        assert_eq!(out, [0, 0, 8, 5]);

        let mut manifest = MAGIC.to_vec();
        manifest.extend([0, 0, 1, 0xFF, 0, 8, 8, 5, 0, 2, 4, 4, 0, 0, 0, 3]);
        manifest.extend([0, 0, 8, 5, 0]); // the client's choice and capability mask
        let (r, out) = run(manifest);
        assert!(matches!(r.unwrap(), Negotiation::Accepted { minor: 8, .. }));
        assert_eq!(out, [0, 0, 1, 0xFF, 1, 0, 4, 8, 5, 0]);
    }

    #[test]
    fn bad_preamble_and_unsupported_versions_are_refused() {
        let mut bad = vec![0x47, 0x45, 0x54, 0x20];
        bad.extend([0u8; 16]);
        assert_eq!(run(bad).0.unwrap_err().kind(), io::ErrorKind::InvalidData);

        let mut bolt4 = MAGIC.to_vec();
        bolt4.extend([0, 2, 4, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let (r, out) = run(bolt4);
        assert!(matches!(r.unwrap(), Negotiation::NoCommonVersion { .. }));
        assert_eq!(out, [0, 0, 0, 0]);

        let mut cut = MAGIC.to_vec();
        cut.extend([0, 4, 8]);
        assert!(run(cut).0.is_err(), "truncated proposals");
    }

    #[test]
    fn a_manifest_choice_outside_the_range_is_refused() {
        let mut m = MAGIC.to_vec();
        m.extend([0, 0, 1, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        m.extend([0, 0, 3, 5, 0]);
        assert!(matches!(
            run(m).0.unwrap(),
            Negotiation::NoCommonVersion { .. }
        ));
    }

    #[test]
    fn the_client_state_machine_talks_to_the_server_function() {
        for manifest in [false, true] {
            let mut c = ClientHandshake::new(8, manifest);
            let mut pipe = Pipe {
                input: io::Cursor::new({
                    let mut v = c.request();
                    if manifest {
                        v.extend([0, 0, 8, 5, 0]); // the choice the client will make
                    }
                    v
                }),
                output: Vec::new(),
            };
            let neg = server_handshake(&mut pipe, 4, 8).unwrap();
            assert!(matches!(neg, Negotiation::Accepted { minor: 8, .. }));
            // feed the reply a byte at a time
            let mut last = ClientStep::NeedMore;
            for b in &pipe.output {
                last = c.feed(&[*b]).unwrap();
            }
            match last {
                ClientStep::Done { minor } | ClientStep::SendAndDone { minor, .. } => {
                    assert_eq!(minor, 8, "manifest = {manifest}");
                }
                ClientStep::NeedMore => panic!("did not finish"),
            }
        }
    }

    #[test]
    fn a_tls_alert_is_explained_as_a_missing_tls_scheme() {
        let mut c = ClientHandshake::new(8, false);
        let e = c
            .feed(&[0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x0a])
            .unwrap_err();
        assert!(
            e.0.contains("requires TLS") && e.0.contains("cactus+ssc"),
            "{e}"
        );
    }

    #[test]
    fn the_client_refuses_a_server_with_no_common_version() {
        let mut c = ClientHandshake::new(8, false);
        assert!(c.feed(&[0, 0, 0, 0]).is_err());
    }
}
