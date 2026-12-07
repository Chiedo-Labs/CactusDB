//! Engine values <-> Bolt values.
//!
//! Results go out as Bolt structures (node `N`, relationship `R`, path `P`, temporal and point
//! types) in the Bolt 5 shapes: element ids as strings next to the integer ids, and `DateTime`
//! carrying the UTC instant. Parameters come in as plain PackStream or as the temporal and point
//! structures drivers send; graph entities and byte arrays are not valid parameters.
//!
//! The shapes themselves (tags, field counts and positions, the encoding of a path step) are
//! defined once in [`cactusdb_protocol::structure`], which the Rust client uses as well; this module
//! only maps them to and from engine values.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use cactusdb_graph::{Duration, Node, Path, Point, Relationship, Temporal, Value};

use cactusdb_protocol::structure::{self, Kind, fields, point, tag};

use crate::packstream::{Pack, Structure, Writer};

const NANOS: i128 = 1_000_000_000;
const DAY_NANOS: i128 = 86_400 * NANOS;

/// Values nest at most this deep in a result before conversion fails.
const MAX_WRITE_DEPTH: usize = 256;

/// A value that cannot cross the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertError(pub String);

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConvertError {}

fn err<T>(m: impl Into<String>) -> Result<T, ConvertError> {
    Err(ConvertError(m.into()))
}

/// Writes one engine value in its Bolt form.
pub fn write_value(w: &mut Writer<'_>, v: &Value) -> Result<(), ConvertError> {
    write(w, v, 0)
}

fn write_props(
    w: &mut Writer<'_>,
    props: &BTreeMap<String, Value>,
    depth: usize,
) -> Result<(), ConvertError> {
    w.map_header(props.len());
    for (k, v) in props {
        w.string(k);
        write(w, v, depth + 1)?;
    }
    Ok(())
}

fn write_node(w: &mut Writer<'_>, n: &Node, depth: usize) -> Result<(), ConvertError> {
    w.struct_header(tag::NODE, fields::NODE);
    w.int(n.id as i64);
    w.list_header(n.labels.len());
    n.labels.iter().for_each(|l| w.string(l));
    write_props(w, &n.properties, depth)?;
    w.string(&n.id.to_string());
    Ok(())
}

fn write_rel(w: &mut Writer<'_>, r: &Relationship, depth: usize) -> Result<(), ConvertError> {
    w.struct_header(tag::REL, fields::REL);
    w.int(r.id as i64);
    w.int(r.start as i64);
    w.int(r.end as i64);
    w.string(&r.rel_type);
    write_props(w, &r.properties, depth)?;
    w.string(&r.id.to_string());
    w.string(&r.start.to_string());
    w.string(&r.end.to_string());
    Ok(())
}

fn write_unbound_rel(
    w: &mut Writer<'_>,
    r: &Relationship,
    depth: usize,
) -> Result<(), ConvertError> {
    w.struct_header(tag::UNBOUND_REL, fields::UNBOUND_REL);
    w.int(r.id as i64);
    w.string(&r.rel_type);
    write_props(w, &r.properties, depth)?;
    w.string(&r.id.to_string());
    Ok(())
}

/// A Bolt path lists each distinct node and relationship once and then the walk as
/// `(relationship index, node index)` pairs: relationship indexes are 1-based and negative when the
/// relationship was traversed against its direction.
fn write_path(w: &mut Writer<'_>, p: &Path, depth: usize) -> Result<(), ConvertError> {
    if p.nodes.len() != p.relationships.len() + 1 {
        return err("malformed path");
    }
    let mut node_ix: HashMap<u64, usize> = HashMap::new();
    let mut nodes: Vec<&Node> = Vec::new();
    for n in &p.nodes {
        node_ix.entry(n.id).or_insert_with(|| {
            nodes.push(n);
            nodes.len() - 1
        });
    }
    let mut rel_ix: HashMap<u64, usize> = HashMap::new();
    let mut rels: Vec<&Relationship> = Vec::new();
    for r in &p.relationships {
        rel_ix.entry(r.id).or_insert_with(|| {
            rels.push(r);
            rels.len() - 1
        });
    }
    w.struct_header(tag::PATH, fields::PATH);
    w.list_header(nodes.len());
    for n in &nodes {
        write_node(w, n, depth + 1)?;
    }
    w.list_header(rels.len());
    for r in &rels {
        write_unbound_rel(w, r, depth + 1)?;
    }
    w.list_header(p.relationships.len() * 2);
    for (i, r) in p.relationships.iter().enumerate() {
        let forward = r.start == p.nodes[i].id;
        w.int(structure::encode_step(rel_ix[&r.id], forward));
        w.int(node_ix[&p.nodes[i + 1].id] as i64);
    }
    Ok(())
}

fn split(total: i128) -> Result<(i64, i64), ConvertError> {
    let secs = i64::try_from(total.div_euclid(NANOS))
        .map_err(|_| ConvertError("temporal value out of range".into()))?;
    Ok((secs, total.rem_euclid(NANOS) as i64))
}

fn write_temporal(w: &mut Writer<'_>, t: &Temporal) -> Result<(), ConvertError> {
    match t {
        Temporal::Date { days } => {
            w.struct_header(tag::DATE, fields::DATE);
            w.int(*days);
        }
        Temporal::LocalTime { nanos } => {
            w.struct_header(tag::LOCAL_TIME, fields::LOCAL_TIME);
            w.int(*nanos);
        }
        Temporal::Time { nanos, offset } => {
            w.struct_header(tag::TIME, fields::TIME);
            w.int(*nanos);
            w.int(i64::from(*offset));
        }
        Temporal::LocalDateTime { days, nanos } => {
            let (secs, ns) = split(i128::from(*days) * DAY_NANOS + i128::from(*nanos))?;
            w.struct_header(tag::LOCAL_DATE_TIME, fields::LOCAL_DATE_TIME);
            w.int(secs);
            w.int(ns);
        }
        Temporal::DateTime {
            days,
            nanos,
            offset,
            zone,
        } => {
            let local = i128::from(*days) * DAY_NANOS + i128::from(*nanos);
            let (secs, ns) = split(local - i128::from(*offset) * NANOS)?;
            match zone {
                Some(z) => {
                    w.struct_header(tag::DATE_TIME_ZONE_ID, fields::DATE_TIME_ZONE_ID);
                    w.int(secs);
                    w.int(ns);
                    w.string(z);
                }
                None => {
                    w.struct_header(tag::DATE_TIME, fields::DATE_TIME);
                    w.int(secs);
                    w.int(ns);
                    w.int(i64::from(*offset));
                }
            }
        }
        Temporal::Duration(d) => {
            w.struct_header(tag::DURATION, fields::DURATION);
            w.int(d.months);
            w.int(d.days);
            w.int(d.seconds);
            w.int(d.nanos);
        }
    }
    Ok(())
}

fn write(w: &mut Writer<'_>, v: &Value, depth: usize) -> Result<(), ConvertError> {
    if depth > MAX_WRITE_DEPTH {
        return err("result value nests too deeply");
    }
    match v {
        Value::Null => w.null(),
        Value::Bool(b) => w.bool(*b),
        Value::Int(i) => w.int(*i),
        Value::Float(f) => w.float(*f),
        Value::String(s) => w.string(s),
        Value::List(l) => {
            w.list_header(l.len());
            for x in l {
                write(w, x, depth + 1)?;
            }
        }
        Value::Map(m) => write_props(w, m, depth)?,
        Value::Node(n) => write_node(w, n, depth)?,
        Value::Relationship(r) => write_rel(w, r, depth)?,
        Value::Path(p) => write_path(w, p, depth)?,
        Value::Temporal(t) => write_temporal(w, t)?,
        Value::Point(p) => match p.z {
            None => {
                w.struct_header(tag::POINT_2D, fields::POINT_2D);
                w.int(i64::from(p.srid));
                w.float(p.x);
                w.float(p.y);
            }
            Some(z) => {
                w.struct_header(tag::POINT_3D, fields::POINT_3D);
                w.int(i64::from(p.srid));
                w.float(p.x);
                w.float(p.y);
                w.float(z);
            }
        },
    }
    Ok(())
}

fn int(s: &Structure, i: usize) -> Result<i64, ConvertError> {
    match s.fields.get(i) {
        Some(Pack::Int(v)) => Ok(*v),
        _ => err(format!(
            "field {i} of structure 0x{:02X} must be an integer",
            s.tag
        )),
    }
}

fn float(s: &Structure, i: usize) -> Result<f64, ConvertError> {
    match s.fields.get(i) {
        Some(Pack::Float(v)) => Ok(*v),
        Some(Pack::Int(v)) => Ok(*v as f64),
        _ => err(format!(
            "field {i} of structure 0x{:02X} must be a float",
            s.tag
        )),
    }
}

fn arity(s: &Structure, kind: Kind) -> Result<(), ConvertError> {
    let n = kind.field_count();
    if s.fields.len() == n {
        Ok(())
    } else {
        err(format!(
            "{} needs {n} fields, got {}",
            kind.name(),
            s.fields.len()
        ))
    }
}

fn nanos_of_day(n: i64) -> Result<i64, ConvertError> {
    if (0..DAY_NANOS as i64).contains(&n) {
        Ok(n)
    } else {
        err("time of day out of range")
    }
}

fn sub_second(n: i64) -> Result<i64, ConvertError> {
    if (0..NANOS as i64).contains(&n) {
        Ok(n)
    } else {
        err("nanoseconds out of range")
    }
}

fn offset_of(n: i64) -> Result<i32, ConvertError> {
    match i32::try_from(n) {
        Ok(o) if o.abs() <= 18 * 3600 => Ok(o),
        _ => err("time zone offset out of range"),
    }
}

/// Splits a local `seconds + nanos` instant into days and nanoseconds of day.
fn day_split(seconds: i64, nanos: i64) -> Result<(i64, i64), ConvertError> {
    let total = i128::from(seconds) * NANOS + i128::from(nanos);
    let days = i64::try_from(total.div_euclid(DAY_NANOS))
        .map_err(|_| ConvertError("date out of range".into()))?;
    Ok((days, total.rem_euclid(DAY_NANOS) as i64))
}

fn temporal_from_struct(s: &Structure) -> Result<Value, ConvertError> {
    let t = match s.tag {
        tag::DATE => {
            arity(s, Kind::Date)?;
            Temporal::Date { days: int(s, 0)? }
        }
        tag::LOCAL_TIME => {
            arity(s, Kind::LocalTime)?;
            Temporal::LocalTime {
                nanos: nanos_of_day(int(s, 0)?)?,
            }
        }
        tag::TIME => {
            arity(s, Kind::Time)?;
            Temporal::Time {
                nanos: nanos_of_day(int(s, 0)?)?,
                offset: offset_of(int(s, 1)?)?,
            }
        }
        tag::LOCAL_DATE_TIME => {
            arity(s, Kind::LocalDateTime)?;
            let (days, nanos) = day_split(int(s, 0)?, sub_second(int(s, 1)?)?)?;
            Temporal::LocalDateTime { days, nanos }
        }
        tag::DATE_TIME => {
            arity(s, Kind::DateTime)?;
            let offset = offset_of(int(s, 2)?)?;
            let utc = int(s, 0)?;
            let local = utc
                .checked_add(i64::from(offset))
                .ok_or_else(|| ConvertError("date out of range".into()))?;
            let (days, nanos) = day_split(local, sub_second(int(s, 1)?)?)?;
            Temporal::DateTime {
                days,
                nanos,
                offset,
                zone: None,
            }
        }
        tag::DATE_TIME_ZONE_ID => {
            arity(s, Kind::DateTimeZoneId)?;
            let Some(Pack::String(zone)) = s.fields.get(2) else {
                return err("time zone id must be a string");
            };
            Temporal::zoned_from_utc(int(s, 0)?, sub_second(int(s, 1)?)?, zone)
                .ok_or_else(|| ConvertError(format!("unknown time zone `{zone}`")))?
        }
        tag::DURATION => {
            arity(s, Kind::Duration)?;
            let (mut seconds, mut nanos) = (int(s, 2)?, int(s, 3)?);
            seconds = seconds
                .checked_add(nanos.div_euclid(NANOS as i64))
                .ok_or_else(|| ConvertError("duration out of range".into()))?;
            nanos = nanos.rem_euclid(NANOS as i64);
            Temporal::Duration(Duration {
                months: int(s, 0)?,
                days: int(s, 1)?,
                seconds,
                nanos,
            })
        }
        _ => unreachable!("checked by the caller"),
    };
    Ok(Value::Temporal(t))
}

fn srid(s: &Structure) -> Result<u32, ConvertError> {
    u32::try_from(int(s, point::SRID)?).or_else(|_| err("spatial reference id out of range"))
}

/// Converts a decoded parameter into an engine value.
pub fn pack_to_value(p: &Pack) -> Result<Value, ConvertError> {
    Ok(match p {
        Pack::Null => Value::Null,
        Pack::Bool(b) => Value::Bool(*b),
        Pack::Int(i) => Value::Int(*i),
        Pack::Float(f) => Value::Float(*f),
        Pack::String(s) => Value::String(s.clone()),
        Pack::Bytes(_) => return err("byte arrays are not supported as parameters"),
        Pack::List(l) => Value::List(l.iter().map(pack_to_value).collect::<Result<_, _>>()?),
        Pack::Map(m) => Value::Map(
            m.iter()
                .map(|(k, v)| Ok((k.clone(), pack_to_value(v)?)))
                .collect::<Result<BTreeMap<_, _>, ConvertError>>()?,
        ),
        Pack::Struct(s) => match s.tag {
            tag::DATE
            | tag::LOCAL_TIME
            | tag::TIME
            | tag::LOCAL_DATE_TIME
            | tag::DATE_TIME
            | tag::DATE_TIME_ZONE_ID
            | tag::DURATION => temporal_from_struct(s)?,
            tag::POINT_2D => {
                arity(s, Kind::Point2D)?;
                Value::Point(Point {
                    srid: srid(s)?,
                    x: float(s, point::X)?,
                    y: float(s, point::Y)?,
                    z: None,
                })
            }
            tag::POINT_3D => {
                arity(s, Kind::Point3D)?;
                Value::Point(Point {
                    srid: srid(s)?,
                    x: float(s, point::X)?,
                    y: float(s, point::Y)?,
                    z: Some(float(s, point::Z)?),
                })
            }
            tag::NODE | tag::REL | tag::UNBOUND_REL | tag::PATH => {
                return err("nodes, relationships and paths cannot be used as parameters");
            }
            other => return err(format!("unknown structure 0x{other:02X} in a parameter")),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packstream::decode;
    use cactusdb_protocol::structure::{node, relationship};

    fn enc(v: &Value) -> Pack {
        let mut buf = Vec::new();
        write_value(&mut Writer::new(&mut buf), v).unwrap();
        decode(&buf).unwrap()
    }

    #[test]
    fn plain_values_round_trip() {
        let v = Value::Map(BTreeMap::from([
            (
                "a".to_string(),
                Value::List(vec![Value::Int(1), Value::Null]),
            ),
            ("b".to_string(), Value::Float(2.5)),
            ("c".to_string(), Value::String("é".into())),
            ("d".to_string(), Value::Bool(true)),
        ]));
        assert_eq!(pack_to_value(&enc(&v)).unwrap(), v);
    }

    #[test]
    fn temporal_values_round_trip_through_their_bolt_structures() {
        for t in [
            Temporal::Date { days: -5 },
            Temporal::LocalTime {
                nanos: 3_723_000_000_123,
            },
            Temporal::Time {
                nanos: 1_000,
                offset: -3600,
            },
            Temporal::LocalDateTime {
                days: 19_000,
                nanos: 5,
            },
            Temporal::LocalDateTime {
                days: -1,
                nanos: 86_399_999_999_999,
            },
            Temporal::DateTime {
                days: 20_000,
                nanos: 7,
                offset: 7200,
                zone: None,
            },
            Temporal::DateTime {
                days: 0,
                nanos: 0,
                offset: -19_800,
                zone: None,
            },
            Temporal::Duration(Duration {
                months: 14,
                days: -3,
                seconds: 5,
                nanos: 6,
            }),
        ] {
            let v = Value::Temporal(t);
            assert_eq!(pack_to_value(&enc(&v)).unwrap(), v);
        }
    }

    #[test]
    fn a_datetime_travels_as_a_utc_instant() {
        // 1970-01-01T01:00:00+01:00 is the epoch.
        let v = Value::Temporal(Temporal::DateTime {
            days: 0,
            nanos: 3_600 * 1_000_000_000,
            offset: 3600,
            zone: None,
        });
        match enc(&v) {
            Pack::Struct(s) => {
                assert_eq!(s.tag, tag::DATE_TIME);
                assert_eq!(s.fields, vec![Pack::Int(0), Pack::Int(0), Pack::Int(3600)]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_named_zone_round_trips_through_datetime_zone_id() {
        let t = Temporal::zoned_from_utc(1_700_000_000, 5, "Europe/Paris").unwrap();
        let v = Value::Temporal(t);
        let p = enc(&v);
        match &p {
            Pack::Struct(s) => assert_eq!(s.tag, tag::DATE_TIME_ZONE_ID),
            other => panic!("{other:?}"),
        }
        assert_eq!(pack_to_value(&p).unwrap(), v);
    }

    #[test]
    fn points_round_trip() {
        for p in [
            Point {
                srid: 7203,
                x: 1.0,
                y: 2.0,
                z: None,
            },
            Point {
                srid: 4979,
                x: 1.0,
                y: 2.0,
                z: Some(3.0),
            },
        ] {
            let v = Value::Point(p);
            assert_eq!(pack_to_value(&enc(&v)).unwrap(), v);
        }
    }

    #[test]
    fn nodes_relationships_and_paths_have_the_bolt_5_shape() {
        let a = Node {
            id: 1,
            labels: vec!["A".into()],
            properties: BTreeMap::new(),
        };
        let b = Node {
            id: 2,
            labels: vec![],
            properties: BTreeMap::new(),
        };
        let r = Relationship {
            id: 9,
            rel_type: "T".into(),
            start: 2,
            end: 1,
            properties: BTreeMap::from([("w".to_string(), Value::Int(3))]),
        };
        match enc(&Value::Node(a.clone())) {
            Pack::Struct(s) => {
                assert_eq!(s.tag, tag::NODE);
                assert_eq!(s.fields.len(), fields::NODE);
                assert_eq!(s.fields[node::ELEMENT_ID], Pack::str("1"));
            }
            other => panic!("{other:?}"),
        }
        match enc(&Value::Relationship(r.clone())) {
            Pack::Struct(s) => {
                assert_eq!((s.tag, s.fields.len()), (tag::REL, fields::REL));
                assert_eq!(s.fields[relationship::TYPE], Pack::str("T"));
            }
            other => panic!("{other:?}"),
        }
        // a -> b walked against the relationship's direction (it runs b -> a)
        let path = Path {
            nodes: vec![a, b],
            relationships: vec![r],
        };
        match enc(&Value::Path(path)) {
            Pack::Struct(s) => {
                assert_eq!(s.tag, tag::PATH);
                assert_eq!(
                    s.fields[structure::path::SEQUENCE],
                    Pack::List(vec![Pack::Int(-1), Pack::Int(1)])
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn bad_parameters_are_rejected_with_a_message() {
        assert!(pack_to_value(&Pack::Bytes(vec![1])).is_err());
        let bad_nanos = Pack::Struct(Structure {
            tag: tag::LOCAL_TIME,
            fields: vec![Pack::Int(-1)],
        });
        assert!(pack_to_value(&bad_nanos).is_err());
        let node = Pack::Struct(Structure {
            tag: tag::NODE,
            fields: vec![],
        });
        assert!(pack_to_value(&node).is_err());
        let zone = Pack::Struct(Structure {
            tag: tag::DATE_TIME_ZONE_ID,
            fields: vec![Pack::Int(0), Pack::Int(0), Pack::str("Mars/Olympus")],
        });
        assert!(pack_to_value(&zone).is_err());
        let wrong = Pack::Struct(Structure {
            tag: 0x01,
            fields: vec![],
        });
        assert!(pack_to_value(&wrong).is_err());
    }
}
