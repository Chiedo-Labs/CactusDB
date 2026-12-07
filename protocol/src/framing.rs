//! Bolt message framing: a message is a sequence of chunks, each a big-endian `u16` length and
//! that many bytes, ended by a zero-length chunk. A bare zero-length chunk between messages is a
//! keep-alive and is skipped.

use std::io::{self, Read};

/// The largest payload one chunk can carry.
pub const MAX_CHUNK: usize = u16::MAX as usize;

/// Incrementally reassembles messages from a stream (or from pushed bytes).
///
/// A read timeout in the middle of a message does not lose data: the bytes read so far stay in the
/// reader and the next call continues, which is what lets a connection poll for shutdown and enforce
/// per-message deadlines without risking a corrupt stream.
#[derive(Debug, Default)]
pub struct MessageReader {
    raw: Vec<u8>,
    pos: usize,
    message: Vec<u8>,
}

impl MessageReader {
    /// An empty reader.
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` if part of a message has arrived but the message is not complete.
    pub fn in_message(&self) -> bool {
        !self.message.is_empty() || self.pos < self.raw.len()
    }

    /// Adds bytes received from the peer (the sans-I/O way to feed the reader; async clients use
    /// this instead of [`MessageReader::read`]).
    pub fn push(&mut self, bytes: &[u8]) {
        self.raw.extend_from_slice(bytes);
    }

    /// Takes the next complete message out of the bytes pushed so far, if there is one.
    ///
    /// # Errors
    /// `InvalidData` when a message would exceed `max` bytes.
    pub fn next_message(&mut self, max: usize) -> io::Result<Option<Vec<u8>>> {
        self.try_parse(max)
    }

    fn try_parse(&mut self, max: usize) -> io::Result<Option<Vec<u8>>> {
        loop {
            let avail = &self.raw[self.pos..];
            if avail.len() < 2 {
                break;
            }
            let n = u16::from_be_bytes([avail[0], avail[1]]) as usize;
            if n == 0 {
                self.pos += 2;
                if self.message.is_empty() {
                    continue; // keep-alive
                }
                self.compact();
                return Ok(Some(std::mem::take(&mut self.message)));
            }
            if avail.len() < 2 + n {
                break;
            }
            if self.message.len() + n > max {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("message larger than the limit of {max} bytes"),
                ));
            }
            self.message.extend_from_slice(&avail[2..2 + n]);
            self.pos += 2 + n;
        }
        self.compact();
        Ok(None)
    }

    fn compact(&mut self) {
        if self.pos == self.raw.len() {
            self.raw.clear();
            self.pos = 0;
        } else if self.pos > 64 * 1024 {
            self.raw.drain(..self.pos);
            self.pos = 0;
        }
    }

    /// Reads until one whole message is available. `Ok(None)` is a clean end of stream between
    /// messages. A timeout surfaces as `WouldBlock`/`TimedOut` with all state kept.
    pub fn read<R: Read>(&mut self, r: &mut R, max: usize) -> io::Result<Option<Vec<u8>>> {
        let mut tmp = [0u8; 16 * 1024];
        loop {
            if let Some(m) = self.try_parse(max)? {
                return Ok(Some(m));
            }
            match r.read(&mut tmp) {
                Ok(0) => {
                    return if self.in_message() {
                        Err(io::ErrorKind::UnexpectedEof.into())
                    } else {
                        Ok(None)
                    };
                }
                Ok(n) => self.raw.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

/// Appends `payload` to `out` as one framed message.
pub fn frame(payload: &[u8], out: &mut Vec<u8>) {
    for chunk in payload.chunks(MAX_CHUNK) {
        out.extend((chunk.len() as u16).to_be_bytes());
        out.extend_from_slice(chunk);
    }
    out.extend([0, 0]);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reader that hands out one byte at a time and then times out between bytes.
    struct Trickle<'a>(&'a [u8], bool);
    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            match self.0.split_first() {
                Some((b, rest)) => {
                    buf[0] = *b;
                    self.0 = rest;
                    Ok(1)
                }
                None => Ok(0),
            }
        }
    }

    #[test]
    fn frames_and_reassembles_large_and_empty_messages() {
        for len in [1usize, 100, 65_535, 65_536, 200_000] {
            let payload: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let mut wire = Vec::new();
            frame(&payload, &mut wire);
            let mut r = MessageReader::new();
            let got = r.read(&mut &wire[..], 1 << 30).unwrap().unwrap();
            assert_eq!(got, payload);
        }
    }

    #[test]
    fn keep_alives_are_skipped_and_two_messages_can_share_one_read() {
        let mut wire = vec![0, 0, 0, 0];
        frame(b"one", &mut wire);
        wire.extend([0, 0]);
        frame(b"two", &mut wire);
        let mut r = MessageReader::new();
        let mut s = &wire[..];
        assert_eq!(r.read(&mut s, 100).unwrap().unwrap(), b"one");
        assert_eq!(r.read(&mut s, 100).unwrap().unwrap(), b"two");
        assert_eq!(r.read(&mut s, 100).unwrap(), None);
    }

    #[test]
    fn a_timeout_in_the_middle_of_a_message_loses_nothing() {
        let mut wire = Vec::new();
        frame(b"hello world", &mut wire);
        let mut src = Trickle(&wire, false);
        let mut r = MessageReader::new();
        let mut timeouts = 0;
        let msg = loop {
            match r.read(&mut src, 100) {
                Ok(Some(m)) => break m,
                Ok(None) => panic!("early eof"),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => timeouts += 1,
                Err(e) => panic!("{e}"),
            }
        };
        assert_eq!(msg, b"hello world");
        assert!(timeouts > 5);
    }

    #[test]
    fn oversized_and_truncated_messages_are_errors() {
        let mut wire = Vec::new();
        frame(&[7u8; 1000], &mut wire);
        let err = MessageReader::new().read(&mut &wire[..], 999).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let cut = &wire[..wire.len() - 5];
        let err = MessageReader::new().read(&mut &cut[..], 5000).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}

/// The same type under the name a connection loop that feeds it bytes would expect.
pub type FrameDecoder = MessageReader;

#[cfg(test)]
mod sans_io_tests {
    use super::*;

    #[test]
    fn pushed_bytes_yield_messages_without_a_reader() {
        let mut wire = Vec::new();
        frame(b"alpha", &mut wire);
        frame(b"beta", &mut wire);
        let mut d = FrameDecoder::new();
        let (a, b) = wire.split_at(4);
        d.push(a);
        assert_eq!(d.next_message(100).unwrap(), None);
        assert!(d.in_message());
        d.push(b);
        assert_eq!(d.next_message(100).unwrap().unwrap(), b"alpha");
        assert_eq!(d.next_message(100).unwrap().unwrap(), b"beta");
        assert_eq!(d.next_message(100).unwrap(), None);
        assert!(!d.in_message());
    }
}
