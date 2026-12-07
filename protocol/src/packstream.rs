//! PackStream v1: the binary serialization Bolt messages and values use.
//!
//! The decoder is written for hostile input: every declared length is checked against the bytes
//! that are actually left before anything is allocated, nesting is bounded, strings must be valid
//! UTF-8, maps may not repeat a key, and unknown markers are errors. It never panics (the
//! robustness tests and the fuzz targets in `server/fuzz` exercise that claim).

use std::fmt;

/// How deeply values may nest when decoding.
pub const MAX_DEPTH: usize = 128;

/// A decoded PackStream value.
#[derive(Debug, Clone, PartialEq)]
pub enum Pack {
    /// `null`
    Null,
    /// `true` / `false`
    Bool(bool),
    /// 64-bit signed integer.
    Int(i64),
    /// 64-bit float.
    Float(f64),
    /// Byte array.
    Bytes(Vec<u8>),
    /// UTF-8 string.
    String(String),
    /// List.
    List(Vec<Pack>),
    /// Map; insertion order is kept and keys are unique.
    Map(Vec<(String, Pack)>),
    /// Structure: a tag byte and up to 15 fields.
    Struct(Structure),
}

/// A PackStream structure (a Bolt message or a Bolt value such as a node or a date).
#[derive(Debug, Clone, PartialEq)]
pub struct Structure {
    /// Signature byte.
    pub tag: u8,
    /// Fields in order.
    pub fields: Vec<Pack>,
}

impl Pack {
    /// A string value.
    pub fn str(s: impl Into<String>) -> Pack {
        Pack::String(s.into())
    }

    /// A map built from `(key, value)` pairs.
    pub fn map<K: Into<String>>(pairs: impl IntoIterator<Item = (K, Pack)>) -> Pack {
        Pack::Map(pairs.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    /// The map entry for `key`, if this is a map that has it.
    pub fn get(&self, key: &str) -> Option<&Pack> {
        match self {
            Pack::Map(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The string, if this is one.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Pack::String(s) => Some(s),
            _ => None,
        }
    }

    /// The integer, if this is one.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Pack::Int(i) => Some(*i),
            _ => None,
        }
    }

    /// The list, if this is one.
    pub fn as_list(&self) -> Option<&[Pack]> {
        match self {
            Pack::List(l) => Some(l),
            _ => None,
        }
    }

    /// The map entries, if this is a map.
    pub fn as_map(&self) -> Option<&[(String, Pack)]> {
        match self {
            Pack::Map(m) => Some(m),
            _ => None,
        }
    }

    /// Appends the encoding of this value to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut w = Writer::new(out);
        self.write(&mut w);
    }

    /// The encoding of this value.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        self.encode(&mut v);
        v
    }

    fn write(&self, w: &mut Writer<'_>) {
        match self {
            Pack::Null => w.null(),
            Pack::Bool(b) => w.bool(*b),
            Pack::Int(i) => w.int(*i),
            Pack::Float(f) => w.float(*f),
            Pack::Bytes(b) => w.bytes(b),
            Pack::String(s) => w.string(s),
            Pack::List(l) => {
                w.list_header(l.len());
                l.iter().for_each(|v| v.write(w));
            }
            Pack::Map(m) => {
                w.map_header(m.len());
                for (k, v) in m {
                    w.string(k);
                    v.write(w);
                }
            }
            Pack::Struct(s) => {
                w.struct_header(s.tag, s.fields.len());
                s.fields.iter().for_each(|v| v.write(w));
            }
        }
    }
}

/// Appends PackStream primitives to a byte buffer. Callers that already hold typed data (the result
/// path) write through this directly instead of building a [`Pack`] tree first.
#[derive(Debug)]
pub struct Writer<'a> {
    out: &'a mut Vec<u8>,
}

impl<'a> Writer<'a> {
    /// Writes into `out`.
    pub fn new(out: &'a mut Vec<u8>) -> Self {
        Self { out }
    }

    /// `null`
    pub fn null(&mut self) {
        self.out.push(0xC0);
    }

    /// A boolean.
    pub fn bool(&mut self, b: bool) {
        self.out.push(if b { 0xC3 } else { 0xC2 });
    }

    /// An integer in its shortest encoding.
    pub fn int(&mut self, i: i64) {
        match i {
            -16..=127 => self.out.push(i as i8 as u8),
            -128..=-17 => self.out.extend([0xC8, i as i8 as u8]),
            -32_768..=32_767 => {
                self.out.push(0xC9);
                self.out.extend((i as i16).to_be_bytes());
            }
            -2_147_483_648..=2_147_483_647 => {
                self.out.push(0xCA);
                self.out.extend((i as i32).to_be_bytes());
            }
            _ => {
                self.out.push(0xCB);
                self.out.extend(i.to_be_bytes());
            }
        }
    }

    /// A 64-bit float.
    pub fn float(&mut self, f: f64) {
        self.out.push(0xC1);
        self.out.extend(f.to_bits().to_be_bytes());
    }

    /// A byte array.
    pub fn bytes(&mut self, b: &[u8]) {
        let n = b.len();
        if n < 256 {
            self.out.extend([0xCC, n as u8]);
        } else if n < 65_536 {
            self.out.push(0xCD);
            self.out.extend((n as u16).to_be_bytes());
        } else {
            self.out.push(0xCE);
            self.out.extend((n as u32).to_be_bytes());
        }
        self.out.extend_from_slice(b);
    }

    fn sized(&mut self, tiny: u8, base: u8, n: usize) {
        if n < 16 {
            self.out.push(tiny | n as u8);
        } else if n < 256 {
            self.out.extend([base, n as u8]);
        } else if n < 65_536 {
            self.out.push(base + 1);
            self.out.extend((n as u16).to_be_bytes());
        } else {
            self.out.push(base + 2);
            self.out.extend((n as u32).to_be_bytes());
        }
    }

    /// A string.
    pub fn string(&mut self, s: &str) {
        self.sized(0x80, 0xD0, s.len());
        self.out.extend_from_slice(s.as_bytes());
    }

    /// The header of a list of `n` values (the caller writes the values).
    pub fn list_header(&mut self, n: usize) {
        self.sized(0x90, 0xD4, n);
    }

    /// The header of a map of `n` entries (the caller writes key, value, key, value, ...).
    pub fn map_header(&mut self, n: usize) {
        self.sized(0xA0, 0xD8, n);
    }

    /// The header of a structure with `fields` fields (at most 15).
    pub fn struct_header(&mut self, tag: u8, fields: usize) {
        debug_assert!(fields < 16, "Bolt structures have at most 15 fields");
        self.out.push(0xB0 | (fields as u8 & 0x0F));
        self.out.push(tag);
    }
}

/// Why a buffer is not valid PackStream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The buffer ended inside a value.
    Truncated,
    /// A marker byte that PackStream v1 does not define.
    BadMarker(u8),
    /// A string that is not UTF-8.
    BadUtf8,
    /// A map with a repeated key, or a key that is not a string.
    BadMap,
    /// A declared length larger than the data that is left.
    LengthExceedsInput,
    /// Values nest deeper than [`MAX_DEPTH`].
    TooDeep,
    /// Bytes remain after the value.
    TrailingBytes,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Truncated => write!(f, "truncated PackStream value"),
            DecodeError::BadMarker(m) => write!(f, "invalid PackStream marker 0x{m:02X}"),
            DecodeError::BadUtf8 => write!(f, "string is not valid UTF-8"),
            DecodeError::BadMap => write!(f, "map has a repeated or non-string key"),
            DecodeError::LengthExceedsInput => write!(f, "declared length exceeds the message"),
            DecodeError::TooDeep => write!(f, "values nest too deeply"),
            DecodeError::TrailingBytes => write!(f, "bytes left after the value"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Decodes one value that must span the whole buffer.
pub fn decode(buf: &[u8]) -> Result<Pack, DecodeError> {
    let mut d = Decoder { buf, pos: 0 };
    let v = d.value(0)?;
    if d.pos != buf.len() {
        return Err(DecodeError::TrailingBytes);
    }
    Ok(v)
}

struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn left(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if n > self.left() {
            return Err(DecodeError::Truncated);
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<usize, DecodeError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]) as usize)
    }

    fn u32(&mut self) -> Result<usize, DecodeError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }

    /// A declared element count: each element takes at least one byte, so a count above the bytes
    /// left is a lie and nothing is allocated for it.
    fn count(&self, n: usize) -> Result<usize, DecodeError> {
        if n > self.left() {
            Err(DecodeError::LengthExceedsInput)
        } else {
            Ok(n)
        }
    }

    fn string(&mut self, n: usize) -> Result<String, DecodeError> {
        let n = self.count(n)?;
        let b = self.take(n)?;
        std::str::from_utf8(b)
            .map(str::to_owned)
            .map_err(|_| DecodeError::BadUtf8)
    }

    fn list(&mut self, n: usize, depth: usize) -> Result<Pack, DecodeError> {
        let n = self.count(n)?;
        let mut v = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            v.push(self.value(depth + 1)?);
        }
        Ok(Pack::List(v))
    }

    fn map(&mut self, n: usize, depth: usize) -> Result<Pack, DecodeError> {
        // a map entry takes at least two bytes
        if n > self.left() / 2 {
            return Err(DecodeError::LengthExceedsInput);
        }
        let mut m: Vec<(String, Pack)> = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            let key = match self.value(depth + 1)? {
                Pack::String(s) => s,
                _ => return Err(DecodeError::BadMap),
            };
            if m.iter().any(|(k, _)| *k == key) {
                return Err(DecodeError::BadMap);
            }
            m.push((key, self.value(depth + 1)?));
        }
        Ok(Pack::Map(m))
    }

    fn value(&mut self, depth: usize) -> Result<Pack, DecodeError> {
        if depth > MAX_DEPTH {
            return Err(DecodeError::TooDeep);
        }
        let marker = self.u8()?;
        Ok(match marker {
            0x00..=0x7F => Pack::Int(i64::from(marker)),
            0xF0..=0xFF => Pack::Int(i64::from(marker as i8)),
            0x80..=0x8F => Pack::String(self.string((marker & 0x0F) as usize)?),
            0x90..=0x9F => self.list((marker & 0x0F) as usize, depth)?,
            0xA0..=0xAF => self.map((marker & 0x0F) as usize, depth)?,
            0xB0..=0xBF => {
                let n = (marker & 0x0F) as usize;
                let tag = self.u8()?;
                let n = self.count(n)?;
                let mut fields = Vec::with_capacity(n);
                for _ in 0..n {
                    fields.push(self.value(depth + 1)?);
                }
                Pack::Struct(Structure { tag, fields })
            }
            0xC0 => Pack::Null,
            0xC1 => {
                let b = self.take(8)?;
                Pack::Float(f64::from_bits(u64::from_be_bytes(b.try_into().expect("8"))))
            }
            0xC2 => Pack::Bool(false),
            0xC3 => Pack::Bool(true),
            0xC8 => Pack::Int(i64::from(self.u8()? as i8)),
            0xC9 => {
                let b = self.take(2)?;
                Pack::Int(i64::from(i16::from_be_bytes([b[0], b[1]])))
            }
            0xCA => {
                let b = self.take(4)?;
                Pack::Int(i64::from(i32::from_be_bytes([b[0], b[1], b[2], b[3]])))
            }
            0xCB => {
                let b = self.take(8)?;
                Pack::Int(i64::from_be_bytes(b.try_into().expect("8")))
            }
            0xCC..=0xCE => {
                let n = match marker {
                    0xCC => self.u8()? as usize,
                    0xCD => self.u16()?,
                    _ => self.u32()?,
                };
                let n = self.count(n)?;
                Pack::Bytes(self.take(n)?.to_vec())
            }
            0xD0 => {
                let n = self.u8()? as usize;
                Pack::String(self.string(n)?)
            }
            0xD1 => {
                let n = self.u16()?;
                Pack::String(self.string(n)?)
            }
            0xD2 => {
                let n = self.u32()?;
                Pack::String(self.string(n)?)
            }
            0xD4 => {
                let n = self.u8()? as usize;
                self.list(n, depth)?
            }
            0xD5 => {
                let n = self.u16()?;
                self.list(n, depth)?
            }
            0xD6 => {
                let n = self.u32()?;
                self.list(n, depth)?
            }
            0xD8 => {
                let n = self.u8()? as usize;
                self.map(n, depth)?
            }
            0xD9 => {
                let n = self.u16()?;
                self.map(n, depth)?
            }
            0xDA => {
                let n = self.u32()?;
                self.map(n, depth)?
            }
            other => return Err(DecodeError::BadMarker(other)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(v: Pack) {
        let bytes = v.to_bytes();
        assert_eq!(decode(&bytes).unwrap(), v, "{bytes:02X?}");
    }

    #[test]
    fn scalars_round_trip_at_every_width_boundary() {
        for i in [
            0,
            1,
            -1,
            -16,
            -17,
            127,
            128,
            -128,
            -129,
            32_767,
            32_768,
            -32_768,
            -32_769,
            2_147_483_647,
            2_147_483_648,
            -2_147_483_648,
            -2_147_483_649,
            i64::MAX,
            i64::MIN,
        ] {
            round(Pack::Int(i));
        }
        round(Pack::Null);
        round(Pack::Bool(true));
        round(Pack::Bool(false));
        for f in [0.0, -0.0, 1.5, f64::MAX, f64::MIN_POSITIVE, f64::INFINITY] {
            round(Pack::Float(f));
        }
        match decode(&Pack::Float(f64::NAN).to_bytes()).unwrap() {
            Pack::Float(f) => assert!(f.is_nan()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn strings_bytes_lists_maps_and_structs_round_trip_across_size_classes() {
        for n in [0, 1, 15, 16, 255, 256, 65_535, 65_536, 70_000] {
            round(Pack::String(
                "é".repeat(n / 2).to_string() + &"x".repeat(n % 2),
            ));
            round(Pack::Bytes(vec![7; n]));
        }
        for n in [0, 1, 15, 16, 255, 256, 300] {
            round(Pack::List((0..n).map(|i| Pack::Int(i as i64)).collect()));
            round(Pack::Map(
                (0..n)
                    .map(|i| (format!("k{i}"), Pack::Int(i as i64)))
                    .collect(),
            ));
        }
        round(Pack::Struct(Structure {
            tag: 0x4E,
            fields: vec![
                Pack::Int(1),
                Pack::List(vec![Pack::str("L")]),
                Pack::map([("a", Pack::Null)]),
                Pack::str("1"),
            ],
        }));
    }

    #[test]
    fn invalid_input_is_an_error_not_a_panic() {
        assert_eq!(decode(&[]), Err(DecodeError::Truncated));
        assert_eq!(decode(&[0xC1, 0, 0]), Err(DecodeError::Truncated));
        assert_eq!(decode(&[0xC4]), Err(DecodeError::BadMarker(0xC4)));
        assert_eq!(decode(&[0xD7]), Err(DecodeError::BadMarker(0xD7)));
        assert_eq!(decode(&[0x01, 0x02]), Err(DecodeError::TrailingBytes));
        assert_eq!(decode(&[0x82, 0xC3, 0x28]), Err(DecodeError::BadUtf8));
        // a list that claims 4 billion elements in a 5 byte buffer
        assert_eq!(
            decode(&[0xD6, 0xFF, 0xFF, 0xFF, 0xFF]),
            Err(DecodeError::LengthExceedsInput)
        );
        assert_eq!(
            decode(&[0xD2, 0xFF, 0xFF, 0xFF, 0xFF]),
            Err(DecodeError::LengthExceedsInput)
        );
        assert_eq!(
            decode(&[0xDA, 0x7F, 0xFF, 0xFF, 0xFF, 0x80]),
            Err(DecodeError::LengthExceedsInput)
        );
        // duplicate keys and non-string keys
        assert_eq!(
            decode(&[0xA2, 0x81, b'a', 0x01, 0x81, b'a', 0x02]),
            Err(DecodeError::BadMap)
        );
        assert_eq!(decode(&[0xA1, 0x01, 0x01]), Err(DecodeError::BadMap));
        // structures with more fields than bytes
        assert_eq!(decode(&[0xBF, 0x01]), Err(DecodeError::LengthExceedsInput));
    }

    #[test]
    fn nesting_is_bounded() {
        let ok: Vec<u8> = std::iter::repeat_n(0x91u8, MAX_DEPTH)
            .chain([0xC0])
            .collect();
        assert!(decode(&ok).is_ok());
        let deep: Vec<u8> = std::iter::repeat_n(0x91u8, 100_000).chain([0xC0]).collect();
        assert_eq!(decode(&deep), Err(DecodeError::TooDeep));
    }
}
