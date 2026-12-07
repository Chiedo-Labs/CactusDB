//! Binary encoding shared by the write-ahead log and snapshots.
//!
//! Integers are LEB128 varints (signed values zig-zag encoded), floats are 8 little-endian bytes,
//! strings and byte blobs are length-prefixed. [`Reader`] bounds-checks everything and reports
//! [`Error::Corrupt`] instead of panicking: the bytes it reads come from disk.

use std::sync::Arc;

use crate::error::{Error, Result};
use crate::store::index::{ConstraintDef, ConstraintKind, IndexDef, IndexKind};
use crate::store::{Mutation, PropValue, RelRef};
use crate::temporal::{Duration, Point, Temporal};

/// Maximum list nesting accepted when decoding, so corrupt input cannot overflow the stack.
const MAX_DEPTH: usize = 64;

/// Appends encoded values to a byte buffer.
#[derive(Debug, Default)]
pub(crate) struct Writer {
    pub(crate) buf: Vec<u8>,
}

impl Writer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub(crate) fn u64(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    pub(crate) fn i64(&mut self, v: i64) {
        self.u64(((v << 1) ^ (v >> 63)) as u64);
    }

    pub(crate) fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_bits().to_le_bytes());
    }

    pub(crate) fn bytes(&mut self, b: &[u8]) {
        self.u64(b.len() as u64);
        self.buf.extend_from_slice(b);
    }

    pub(crate) fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
}

/// Reads values written by [`Writer`].
#[derive(Debug)]
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

fn corrupt(what: &str) -> Error {
    Error::Corrupt(format!("malformed record: {what}"))
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }

    pub(crate) fn u8(&mut self) -> Result<u8> {
        let b = *self.buf.get(self.pos).ok_or_else(|| corrupt("truncated"))?;
        self.pos += 1;
        Ok(b)
    }

    pub(crate) fn u64(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..70).step_by(7) {
            let b = self.u8()?;
            if shift == 63 && b > 1 {
                return Err(corrupt("varint overflow"));
            }
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(corrupt("varint too long"))
    }

    pub(crate) fn i64(&mut self) -> Result<i64> {
        let z = self.u64()?;
        Ok(((z >> 1) as i64) ^ -((z & 1) as i64))
    }

    pub(crate) fn u32(&mut self) -> Result<u32> {
        u32::try_from(self.u64()?).map_err(|_| corrupt("u32 out of range"))
    }

    pub(crate) fn f64(&mut self) -> Result<f64> {
        let end = self.pos.checked_add(8).ok_or_else(|| corrupt("length"))?;
        let b = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| corrupt("truncated"))?;
        self.pos = end;
        Ok(f64::from_bits(u64::from_le_bytes(
            b.try_into().expect("8 bytes"),
        )))
    }

    pub(crate) fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = usize::try_from(self.u64()?).map_err(|_| corrupt("length"))?;
        let end = self.pos.checked_add(n).ok_or_else(|| corrupt("length"))?;
        let b = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| corrupt("truncated"))?;
        self.pos = end;
        Ok(b)
    }

    pub(crate) fn str(&mut self) -> Result<&'a str> {
        std::str::from_utf8(self.bytes()?).map_err(|_| corrupt("invalid utf-8"))
    }

    /// A count that must be plausible for the bytes that remain (each item takes at least one).
    pub(crate) fn count(&mut self) -> Result<usize> {
        let n = usize::try_from(self.u64()?).map_err(|_| corrupt("count"))?;
        if n > self.buf.len() - self.pos.min(self.buf.len()) {
            return Err(corrupt("count exceeds remaining bytes"));
        }
        Ok(n)
    }
}

fn put_temporal(w: &mut Writer, t: &Temporal) {
    match t {
        Temporal::Date { days } => {
            w.u8(0);
            w.i64(*days);
        }
        Temporal::LocalTime { nanos } => {
            w.u8(1);
            w.i64(*nanos);
        }
        Temporal::Time { nanos, offset } => {
            w.u8(2);
            w.i64(*nanos);
            w.i64(i64::from(*offset));
        }
        Temporal::LocalDateTime { days, nanos } => {
            w.u8(3);
            w.i64(*days);
            w.i64(*nanos);
        }
        Temporal::DateTime {
            days,
            nanos,
            offset,
            zone,
        } => {
            w.u8(4);
            w.i64(*days);
            w.i64(*nanos);
            w.i64(i64::from(*offset));
            match zone {
                Some(z) => {
                    w.u8(1);
                    w.str(z);
                }
                None => w.u8(0),
            }
        }
        Temporal::Duration(d) => {
            w.u8(5);
            w.i64(d.months);
            w.i64(d.days);
            w.i64(d.seconds);
            w.i64(d.nanos);
        }
    }
}

fn get_temporal(r: &mut Reader<'_>) -> Result<Temporal> {
    let off = |r: &mut Reader<'_>| -> Result<i32> {
        i32::try_from(r.i64()?).map_err(|_| corrupt("offset"))
    };
    Ok(match r.u8()? {
        0 => Temporal::Date { days: r.i64()? },
        1 => Temporal::LocalTime { nanos: r.i64()? },
        2 => Temporal::Time {
            nanos: r.i64()?,
            offset: off(r)?,
        },
        3 => Temporal::LocalDateTime {
            days: r.i64()?,
            nanos: r.i64()?,
        },
        4 => {
            let days = r.i64()?;
            let nanos = r.i64()?;
            let offset = off(r)?;
            let zone = match r.u8()? {
                0 => None,
                1 => Some(Arc::from(r.str()?)),
                _ => return Err(corrupt("zone flag")),
            };
            Temporal::DateTime {
                days,
                nanos,
                offset,
                zone,
            }
        }
        5 => Temporal::Duration(Duration {
            months: r.i64()?,
            days: r.i64()?,
            seconds: r.i64()?,
            nanos: r.i64()?,
        }),
        _ => return Err(corrupt("temporal tag")),
    })
}

pub(crate) fn put_prop(w: &mut Writer, v: &PropValue) {
    match v {
        PropValue::Bool(b) => {
            w.u8(0);
            w.u8(u8::from(*b));
        }
        PropValue::Int(i) => {
            w.u8(1);
            w.i64(*i);
        }
        PropValue::Float(f) => {
            w.u8(2);
            w.f64(*f);
        }
        PropValue::Str(s) => {
            w.u8(3);
            w.str(s);
        }
        PropValue::List(items) => {
            w.u8(4);
            w.u64(items.len() as u64);
            for i in items.iter() {
                put_prop(w, i);
            }
        }
        PropValue::Temporal(t) => {
            w.u8(5);
            put_temporal(w, t);
        }
        PropValue::Point(p) => {
            w.u8(6);
            w.u64(u64::from(p.srid));
            w.f64(p.x);
            w.f64(p.y);
            match p.z {
                Some(z) => {
                    w.u8(1);
                    w.f64(z);
                }
                None => w.u8(0),
            }
        }
    }
}

pub(crate) fn get_prop(r: &mut Reader<'_>) -> Result<PropValue> {
    get_prop_depth(r, 0)
}

fn get_prop_depth(r: &mut Reader<'_>, depth: usize) -> Result<PropValue> {
    if depth > MAX_DEPTH {
        return Err(corrupt("list nesting too deep"));
    }
    Ok(match r.u8()? {
        0 => PropValue::Bool(r.u8()? != 0),
        1 => PropValue::Int(r.i64()?),
        2 => PropValue::Float(r.f64()?),
        3 => PropValue::Str(Arc::from(r.str()?)),
        4 => {
            let n = r.count()?;
            let mut items = Vec::with_capacity(n);
            for _ in 0..n {
                items.push(get_prop_depth(r, depth + 1)?);
            }
            PropValue::List(Arc::new(items))
        }
        5 => PropValue::Temporal(get_temporal(r)?),
        6 => {
            let srid = r.u32()?;
            let x = r.f64()?;
            let y = r.f64()?;
            let z = match r.u8()? {
                0 => None,
                1 => Some(r.f64()?),
                _ => return Err(corrupt("point flag")),
            };
            PropValue::Point(Point { srid, x, y, z })
        }
        _ => return Err(corrupt("property tag")),
    })
}

fn put_prop_ids(w: &mut Writer, ids: &[u32]) {
    w.u64(ids.len() as u64);
    for &i in ids {
        w.u64(u64::from(i));
    }
}

fn get_prop_ids(r: &mut Reader<'_>) -> Result<Vec<u32>> {
    let n = r.u64()?;
    if n == 0 || n > 64 {
        return Err(corrupt("index property count"));
    }
    (0..n).map(|_| r.u32()).collect()
}

pub(crate) fn put_index_def(w: &mut Writer, d: &IndexDef) {
    w.str(&d.name);
    w.u8(match d.kind {
        IndexKind::Range => 0,
        IndexKind::Hash => 1,
    });
    w.u64(u64::from(d.label));
    put_prop_ids(w, &d.props);
    match &d.owner {
        None => w.u8(0),
        Some(o) => {
            w.u8(1);
            w.str(o);
        }
    }
}

pub(crate) fn get_index_def(r: &mut Reader<'_>) -> Result<IndexDef> {
    let name = r.str()?.to_string();
    let kind = match r.u8()? {
        0 => IndexKind::Range,
        1 => IndexKind::Hash,
        _ => return Err(corrupt("index kind")),
    };
    let label = r.u32()?;
    let props = get_prop_ids(r)?;
    let owner = match r.u8()? {
        0 => None,
        1 => Some(r.str()?.to_string()),
        _ => return Err(corrupt("index owner")),
    };
    Ok(IndexDef {
        name,
        kind,
        label,
        props,
        owner,
    })
}

pub(crate) fn put_constraint_def(w: &mut Writer, d: &ConstraintDef) {
    w.str(&d.name);
    w.u8(match d.kind {
        ConstraintKind::Unique => 0,
        ConstraintKind::NotNull => 1,
    });
    w.u64(u64::from(d.label));
    put_prop_ids(w, &d.props);
}

pub(crate) fn get_constraint_def(r: &mut Reader<'_>) -> Result<ConstraintDef> {
    let name = r.str()?.to_string();
    let kind = match r.u8()? {
        0 => ConstraintKind::Unique,
        1 => ConstraintKind::NotNull,
        _ => return Err(corrupt("constraint kind")),
    };
    let label = r.u32()?;
    let props = get_prop_ids(r)?;
    Ok(ConstraintDef {
        name,
        kind,
        label,
        props,
    })
}

fn put_props(w: &mut Writer, props: &[(u32, PropValue)]) {
    w.u64(props.len() as u64);
    for (k, v) in props {
        w.u64(u64::from(*k));
        put_prop(w, v);
    }
}

fn get_props(r: &mut Reader<'_>) -> Result<Vec<(u32, PropValue)>> {
    let n = r.count()?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let k = r.u32()?;
        out.push((k, get_prop(r)?));
    }
    Ok(out)
}

fn put_opt_prop(w: &mut Writer, v: &Option<PropValue>) {
    match v {
        Some(v) => {
            w.u8(1);
            put_prop(w, v);
        }
        None => w.u8(0),
    }
}

fn get_opt_prop(r: &mut Reader<'_>) -> Result<Option<PropValue>> {
    match r.u8()? {
        0 => Ok(None),
        1 => Ok(Some(get_prop(r)?)),
        _ => Err(corrupt("option flag")),
    }
}

impl Mutation {
    /// Appends this mutation to `w`.
    pub(crate) fn encode(&self, w: &mut Writer) {
        match self {
            Mutation::Label(n) => {
                w.u8(1);
                w.str(n);
            }
            Mutation::RelType(n) => {
                w.u8(2);
                w.str(n);
            }
            Mutation::PropKey(n) => {
                w.u8(3);
                w.str(n);
            }
            Mutation::CreateNode { id, labels, props } => {
                w.u8(4);
                w.u64(*id);
                w.u64(labels.len() as u64);
                for l in labels {
                    w.u64(u64::from(*l));
                }
                put_props(w, props);
            }
            Mutation::CreateRel {
                ty,
                idx,
                src,
                dst,
                props,
            } => {
                w.u8(5);
                w.u64(u64::from(*ty));
                w.u64(*idx);
                w.u64(*src);
                w.u64(*dst);
                put_props(w, props);
            }
            Mutation::SetNodeProp { id, key, value } => {
                w.u8(6);
                w.u64(*id);
                w.u64(u64::from(*key));
                put_opt_prop(w, value);
            }
            Mutation::SetRelProp { rel, key, value } => {
                w.u8(7);
                w.u64(u64::from(rel.ty));
                w.u64(rel.idx);
                w.u64(u64::from(*key));
                put_opt_prop(w, value);
            }
            Mutation::AddLabel { id, label } => {
                w.u8(8);
                w.u64(*id);
                w.u64(u64::from(*label));
            }
            Mutation::RemoveLabel { id, label } => {
                w.u8(9);
                w.u64(*id);
                w.u64(u64::from(*label));
            }
            Mutation::DeleteRel { rel } => {
                w.u8(10);
                w.u64(u64::from(rel.ty));
                w.u64(rel.idx);
            }
            Mutation::DeleteNode { id } => {
                w.u8(11);
                w.u64(*id);
            }
            Mutation::CreateIndex(def) => {
                w.u8(12);
                put_index_def(w, def);
            }
            Mutation::DropIndex(name) => {
                w.u8(13);
                w.str(name);
            }
            Mutation::CreateConstraint(def) => {
                w.u8(14);
                put_constraint_def(w, def);
            }
            Mutation::DropConstraint(name) => {
                w.u8(15);
                w.str(name);
            }
        }
    }

    /// Reads one mutation.
    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Mutation> {
        Ok(match r.u8()? {
            1 => Mutation::Label(r.str()?.to_string()),
            2 => Mutation::RelType(r.str()?.to_string()),
            3 => Mutation::PropKey(r.str()?.to_string()),
            4 => {
                let id = r.u64()?;
                let n = r.count()?;
                let mut labels = Vec::with_capacity(n);
                for _ in 0..n {
                    labels.push(r.u32()?);
                }
                Mutation::CreateNode {
                    id,
                    labels,
                    props: get_props(r)?,
                }
            }
            5 => Mutation::CreateRel {
                ty: r.u32()?,
                idx: r.u64()?,
                src: r.u64()?,
                dst: r.u64()?,
                props: get_props(r)?,
            },
            6 => Mutation::SetNodeProp {
                id: r.u64()?,
                key: r.u32()?,
                value: get_opt_prop(r)?,
            },
            7 => {
                let rel = RelRef {
                    ty: r.u32()?,
                    idx: r.u64()?,
                };
                Mutation::SetRelProp {
                    rel,
                    key: r.u32()?,
                    value: get_opt_prop(r)?,
                }
            }
            8 => Mutation::AddLabel {
                id: r.u64()?,
                label: r.u32()?,
            },
            9 => Mutation::RemoveLabel {
                id: r.u64()?,
                label: r.u32()?,
            },
            10 => Mutation::DeleteRel {
                rel: RelRef {
                    ty: r.u32()?,
                    idx: r.u64()?,
                },
            },
            11 => Mutation::DeleteNode { id: r.u64()? },
            12 => Mutation::CreateIndex(get_index_def(r)?),
            13 => Mutation::DropIndex(r.str()?.to_string()),
            14 => Mutation::CreateConstraint(get_constraint_def(r)?),
            15 => Mutation::DropConstraint(r.str()?.to_string()),
            _ => return Err(corrupt("mutation tag")),
        })
    }
}

/// Encodes a transaction's mutations as one WAL payload.
pub(crate) fn encode_mutations(ms: &[Mutation]) -> Vec<u8> {
    let mut w = Writer::new();
    w.u64(ms.len() as u64);
    for m in ms {
        m.encode(&mut w);
    }
    w.buf
}

/// Decodes a payload made by [`encode_mutations`].
pub(crate) fn decode_mutations(buf: &[u8]) -> Result<Vec<Mutation>> {
    let mut r = Reader::new(buf);
    let n = r.count()?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(Mutation::decode(&mut r)?);
    }
    if !r.is_empty() {
        return Err(corrupt("trailing bytes"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_round_trip_including_extremes() {
        let mut w = Writer::new();
        let us = [0u64, 1, 127, 128, 300, u64::MAX, 1 << 63];
        let is = [0i64, -1, 1, i64::MIN, i64::MAX, -123456789];
        for &u in &us {
            w.u64(u);
        }
        for &i in &is {
            w.i64(i);
        }
        let mut r = Reader::new(&w.buf);
        for &u in &us {
            assert_eq!(r.u64().unwrap(), u);
        }
        for &i in &is {
            assert_eq!(r.i64().unwrap(), i);
        }
        assert!(r.is_empty());
    }

    pub(crate) fn sample_values() -> Vec<PropValue> {
        vec![
            PropValue::Bool(true),
            PropValue::Int(-5),
            PropValue::Float(f64::NAN.copysign(1.0).min(1.5)),
            PropValue::Float(-0.0),
            PropValue::Str("héllo ✓".into()),
            PropValue::List(Arc::new(vec![
                PropValue::Int(1),
                PropValue::List(Arc::new(vec![PropValue::Str("x".into())])),
            ])),
            PropValue::Temporal(Temporal::Date { days: -3 }),
            PropValue::Temporal(Temporal::LocalTime { nanos: 5 }),
            PropValue::Temporal(Temporal::Time {
                nanos: 7,
                offset: -3600,
            }),
            PropValue::Temporal(Temporal::LocalDateTime { days: 1, nanos: 2 }),
            PropValue::Temporal(Temporal::DateTime {
                days: 1,
                nanos: 2,
                offset: 3600,
                zone: Some("Europe/Stockholm".into()),
            }),
            PropValue::Temporal(Temporal::DateTime {
                days: 1,
                nanos: 2,
                offset: 0,
                zone: None,
            }),
            PropValue::Temporal(Temporal::Duration(Duration {
                months: 1,
                days: -2,
                seconds: 3,
                nanos: 4,
            })),
            PropValue::Point(Point {
                srid: 4979,
                x: 1.5,
                y: 2.5,
                z: Some(3.5),
            }),
            PropValue::Point(Point {
                srid: 7203,
                x: 1.0,
                y: 2.0,
                z: None,
            }),
        ]
    }

    #[test]
    fn every_property_value_kind_round_trips() {
        for v in sample_values() {
            let mut w = Writer::new();
            put_prop(&mut w, &v);
            let mut r = Reader::new(&w.buf);
            assert_eq!(get_prop(&mut r).unwrap(), v);
            assert!(r.is_empty());
        }
    }

    #[test]
    fn mutations_round_trip() {
        let ms = vec![
            Mutation::Label("Person".into()),
            Mutation::RelType("KNOWS".into()),
            Mutation::PropKey("name".into()),
            Mutation::CreateNode {
                id: 3,
                labels: vec![0, 2],
                props: vec![(0, PropValue::Str("a".into())), (1, PropValue::Int(2))],
            },
            Mutation::CreateRel {
                ty: 0,
                idx: 9,
                src: 1,
                dst: 3,
                props: vec![],
            },
            Mutation::SetNodeProp {
                id: 3,
                key: 0,
                value: None,
            },
            Mutation::SetNodeProp {
                id: 3,
                key: 0,
                value: Some(PropValue::Bool(false)),
            },
            Mutation::SetRelProp {
                rel: RelRef { ty: 0, idx: 9 },
                key: 1,
                value: Some(PropValue::Float(1.5)),
            },
            Mutation::AddLabel { id: 3, label: 1 },
            Mutation::RemoveLabel { id: 3, label: 1 },
            Mutation::DeleteRel {
                rel: RelRef { ty: 0, idx: 9 },
            },
            Mutation::DeleteNode { id: 3 },
            Mutation::CreateIndex(IndexDef {
                name: "i".into(),
                kind: IndexKind::Hash,
                label: 1,
                props: vec![0, 2],
                owner: None,
            }),
            Mutation::DropIndex("i".into()),
            Mutation::CreateConstraint(ConstraintDef {
                name: "c".into(),
                kind: ConstraintKind::Unique,
                label: 0,
                props: vec![1],
            }),
            Mutation::DropConstraint("c".into()),
        ];
        assert_eq!(decode_mutations(&encode_mutations(&ms)).unwrap(), ms);
    }

    #[test]
    fn corrupt_input_is_an_error_not_a_panic() {
        let ms = vec![Mutation::CreateNode {
            id: 1,
            labels: vec![0],
            props: vec![(0, PropValue::Str("hello".into()))],
        }];
        let good = encode_mutations(&ms);
        for cut in 0..good.len() {
            assert!(decode_mutations(&good[..cut]).is_err(), "cut at {cut}");
        }
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(decode_mutations(&trailing).is_err());
        // Flip every byte: must never panic (it may still decode to something else).
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 0xff;
            let _ = decode_mutations(&bad);
        }
        // Hostile counts must not allocate unboundedly.
        assert!(decode_mutations(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]).is_err());
        let mut deep = vec![4u8; 200];
        deep.extend([0u8, 0]);
        assert!(get_prop(&mut Reader::new(&deep)).is_err());
    }
}
