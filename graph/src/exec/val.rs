//! Runtime values used inside the executor. Entities are references (ids), not materialized
//! maps, so scans and expansions stay cheap; they are materialized into [`Value`] only at the end
//! of a query.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::store::{Graph, PropValue, RelRef};
use crate::temporal::{Point, Temporal};
use crate::value::{Node, Path, Relationship, Value};

/// A path under construction or in a result: relationship `i` joins node `i` and node `i + 1`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PathVal {
    pub nodes: Vec<u64>,
    pub rels: Vec<RelRef>,
}

#[derive(Debug, Clone)]
pub(crate) enum Val {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    List(Arc<Vec<Val>>),
    Map(Arc<BTreeMap<String, Val>>),
    Node(u64),
    Rel(RelRef),
    Path(Arc<PathVal>),
    Temporal(Arc<Temporal>),
    Point(Arc<Point>),
}

impl Val {
    pub(crate) fn str(s: &str) -> Val {
        Val::Str(Arc::from(s))
    }

    pub(crate) fn list(v: Vec<Val>) -> Val {
        Val::List(Arc::new(v))
    }

    pub(crate) fn temporal(t: Temporal) -> Val {
        Val::Temporal(Arc::new(t))
    }

    pub(crate) fn is_null(&self) -> bool {
        matches!(self, Val::Null)
    }

    pub(crate) fn from_value(v: &Value) -> Result<Val> {
        Ok(match v {
            Value::Null => Val::Null,
            Value::Bool(b) => Val::Bool(*b),
            Value::Int(i) => Val::Int(*i),
            Value::Float(x) => Val::Float(*x),
            Value::String(s) => Val::str(s),
            Value::List(items) => {
                Val::list(items.iter().map(Val::from_value).collect::<Result<_>>()?)
            }
            Value::Map(m) => Val::Map(Arc::new(
                m.iter()
                    .map(|(k, v)| Ok((k.clone(), Val::from_value(v)?)))
                    .collect::<Result<_>>()?,
            )),
            Value::Temporal(t) => Val::temporal(t.clone()),
            Value::Point(p) => Val::Point(Arc::new(*p)),
            Value::Node(_) | Value::Relationship(_) | Value::Path(_) => {
                return Err(Error::argument(
                    "nodes, relationships and paths cannot be query parameters",
                ));
            }
        })
    }

    pub(crate) fn from_prop(p: PropValue) -> Val {
        match p {
            PropValue::Bool(b) => Val::Bool(b),
            PropValue::Int(i) => Val::Int(i),
            PropValue::Float(x) => Val::Float(x),
            PropValue::Str(s) => Val::Str(s),
            PropValue::List(items) => {
                Val::list(items.iter().cloned().map(Val::from_prop).collect())
            }
            PropValue::Temporal(t) => Val::temporal(t),
            PropValue::Point(p) => Val::Point(Arc::new(p)),
        }
    }

    /// `Ok(None)` means "null: do not store".
    pub(crate) fn to_prop(&self) -> Result<Option<PropValue>> {
        Ok(Some(match self {
            Val::Null => return Ok(None),
            Val::Bool(b) => PropValue::Bool(*b),
            Val::Int(i) => PropValue::Int(*i),
            Val::Float(x) => PropValue::Float(*x),
            Val::Str(s) => PropValue::Str(s.clone()),
            Val::Temporal(t) => PropValue::Temporal((**t).clone()),
            Val::Point(p) => PropValue::Point(**p),
            Val::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for i in items.iter() {
                    match i.to_prop()? {
                        Some(
                            p @ (PropValue::Bool(_)
                            | PropValue::Int(_)
                            | PropValue::Float(_)
                            | PropValue::Str(_)
                            | PropValue::Temporal(_)
                            | PropValue::Point(_)),
                        ) => out.push(p),
                        Some(PropValue::List(_)) | None => {
                            return Err(Error::type_error(
                                "InvalidPropertyType: property values can only be lists of primitive values",
                            ));
                        }
                    }
                }
                PropValue::List(Arc::new(out))
            }
            Val::Map(_) | Val::Node(_) | Val::Rel(_) | Val::Path(_) => {
                return Err(Error::type_error(
                    "InvalidPropertyType: property values can only be of primitive types or arrays thereof",
                ));
            }
        }))
    }

    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Val::Null => "Null",
            Val::Bool(_) => "Boolean",
            Val::Int(_) => "Integer",
            Val::Float(_) => "Float",
            Val::Str(_) => "String",
            Val::List(_) => "List",
            Val::Map(_) => "Map",
            Val::Node(_) => "Node",
            Val::Rel(_) => "Relationship",
            Val::Path(_) => "Path",
            Val::Temporal(t) => t.type_name(),
            Val::Point(_) => "Point",
        }
    }

    /// Rough heap footprint, for memory accounting.
    pub(crate) fn approx_size(&self) -> usize {
        24 + match self {
            Val::Str(s) => s.len(),
            Val::List(l) => l.iter().map(Val::approx_size).sum::<usize>() + 16,
            Val::Map(m) => m.iter().map(|(k, v)| k.len() + v.approx_size() + 32).sum(),
            Val::Path(p) => p.nodes.len() * 8 + p.rels.len() * 16 + 32,
            Val::Temporal(_) | Val::Point(_) => 48,
            _ => 0,
        }
    }

    pub(crate) fn materialize_node(g: &Graph, id: u64) -> Node {
        Node {
            id,
            labels: g
                .node_labels(id)
                .iter()
                .map(|l| g.label_name(*l).to_string())
                .collect(),
            properties: props_map(g, g.node_props(id)),
        }
    }

    pub(crate) fn materialize_rel(g: &Graph, r: RelRef) -> Relationship {
        let (s, e) = g.rel_endpoints(r);
        Relationship {
            id: r.external_id(),
            rel_type: g.rel_type_name(r.ty).to_string(),
            start: s,
            end: e,
            properties: props_map(g, g.rel_props(r)),
        }
    }

    pub(crate) fn materialize(&self, g: &Graph) -> Value {
        match self {
            Val::Null => Value::Null,
            Val::Bool(b) => Value::Bool(*b),
            Val::Int(i) => Value::Int(*i),
            Val::Float(x) => Value::Float(*x),
            Val::Str(s) => Value::String(s.to_string()),
            Val::List(items) => Value::List(items.iter().map(|v| v.materialize(g)).collect()),
            Val::Map(m) => Value::Map(
                m.iter()
                    .map(|(k, v)| (k.clone(), v.materialize(g)))
                    .collect(),
            ),
            Val::Node(id) => Value::Node(Self::materialize_node(g, *id)),
            Val::Rel(r) => Value::Relationship(Self::materialize_rel(g, *r)),
            Val::Path(p) => Value::Path(Path {
                nodes: p
                    .nodes
                    .iter()
                    .map(|n| Self::materialize_node(g, *n))
                    .collect(),
                relationships: p
                    .rels
                    .iter()
                    .map(|r| Self::materialize_rel(g, *r))
                    .collect(),
            }),
            Val::Temporal(t) => Value::Temporal((**t).clone()),
            Val::Point(p) => Value::Point(**p),
        }
    }
}

fn props_map(g: &Graph, props: Vec<(u32, PropValue)>) -> BTreeMap<String, Value> {
    props
        .into_iter()
        .map(|(k, v)| {
            (
                g.prop_key_name(k).to_string(),
                Val::from_prop(v).materialize(g),
            )
        })
        .collect()
}

fn f_eq(x: f64, y: f64) -> Option<bool> {
    if x.is_nan() || y.is_nan() {
        Some(false)
    } else {
        Some(x == y)
    }
}

fn int_float_eq(i: i64, f: f64) -> bool {
    // Exact comparison: the float must be integral and in range.
    f.is_finite()
        && f.fract() == 0.0
        && (-9.223_372_036_854_776e18..9.223_372_036_854_776e18).contains(&f)
        && (f as i64) == i
}

/// openCypher equality with null propagation: `None` is "unknown".
pub(crate) fn cypher_eq(a: &Val, b: &Val) -> Option<bool> {
    match (a, b) {
        (Val::Null, _) | (_, Val::Null) => None,
        (Val::Bool(x), Val::Bool(y)) => Some(x == y),
        (Val::Int(x), Val::Int(y)) => Some(x == y),
        (Val::Int(x), Val::Float(y)) | (Val::Float(y), Val::Int(x)) => Some(int_float_eq(*x, *y)),
        (Val::Float(x), Val::Float(y)) => f_eq(*x, *y),
        (Val::Str(x), Val::Str(y)) => Some(x == y),
        (Val::Node(x), Val::Node(y)) => Some(x == y),
        (Val::Rel(x), Val::Rel(y)) => Some(x == y),
        (Val::Path(x), Val::Path(y)) => Some(x == y),
        (Val::Temporal(x), Val::Temporal(y)) => Some(x.equals(y)),
        (Val::Point(x), Val::Point(y)) => {
            Some(x.srid == y.srid && x.x == y.x && x.y == y.y && x.z == y.z)
        }
        (Val::List(x), Val::List(y)) => {
            if x.len() != y.len() {
                return Some(false);
            }
            let mut unknown = false;
            for (p, q) in x.iter().zip(y.iter()) {
                match cypher_eq(p, q) {
                    Some(false) => return Some(false),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            if unknown { None } else { Some(true) }
        }
        (Val::Map(x), Val::Map(y)) => {
            if x.len() != y.len() || !x.keys().eq(y.keys()) {
                return Some(false);
            }
            let mut unknown = false;
            for (k, p) in x.iter() {
                match cypher_eq(p, &y[k]) {
                    Some(false) => return Some(false),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            if unknown { None } else { Some(true) }
        }
        _ => Some(false),
    }
}

fn cmp_int_float(i: i64, f: f64) -> Option<Ordering> {
    if f.is_nan() {
        return None;
    }
    // Compare without losing precision for large integers.
    if f >= 9.223_372_036_854_776e18 {
        return Some(Ordering::Less);
    }
    if f < -9.223_372_036_854_776e18 {
        return Some(Ordering::Greater);
    }
    let t = f.trunc();
    match i.cmp(&(t as i64)) {
        Ordering::Equal => 0.0f64.partial_cmp(&(f - t)),
        o => Some(o),
    }
}

/// Comparison for `<`, `<=`, `>`, `>=`: `None` when the operands are not comparable (including
/// null operands and lists with incomparable elements).
pub(crate) fn cypher_cmp(a: &Val, b: &Val) -> Option<Ordering> {
    match (a, b) {
        (Val::Bool(x), Val::Bool(y)) => Some(x.cmp(y)),
        (Val::Int(x), Val::Int(y)) => Some(x.cmp(y)),
        (Val::Int(x), Val::Float(y)) => cmp_int_float(*x, *y),
        (Val::Float(x), Val::Int(y)) => cmp_int_float(*y, *x).map(Ordering::reverse),
        (Val::Float(x), Val::Float(y)) => x.partial_cmp(y),
        (Val::Str(x), Val::Str(y)) => Some(x.cmp(y)),
        (Val::Temporal(x), Val::Temporal(y)) => match (&**x, &**y) {
            (Temporal::Duration(_), _) | (_, Temporal::Duration(_)) => None,
            _ => x.cmp_same_kind(y),
        },
        (Val::List(x), Val::List(y)) => {
            for (p, q) in x.iter().zip(y.iter()) {
                match cypher_eq(p, q) {
                    Some(true) => continue,
                    _ => return cypher_cmp(p, q),
                }
            }
            Some(x.len().cmp(&y.len()))
        }
        _ => None,
    }
}

fn rank(v: &Val) -> u8 {
    match v {
        Val::Map(_) => 0,
        Val::Node(_) => 1,
        Val::Rel(_) => 2,
        Val::List(_) => 3,
        Val::Path(_) => 4,
        Val::Point(_) => 5,
        Val::Temporal(_) => 6,
        Val::Str(_) => 7,
        Val::Bool(_) => 8,
        Val::Int(_) => 9,
        Val::Float(x) if x.is_nan() => 10,
        Val::Float(_) => 9,
        Val::Null => 11,
    }
}

/// Total order used by `ORDER BY` (ascending): maps, nodes, relationships, lists, paths, points,
/// temporal values, strings, booleans, numbers, `NaN`, then null last.
pub(crate) fn order_cmp(a: &Val, b: &Val) -> Ordering {
    let (ra, rb) = (rank(a), rank(b));
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (Val::Node(x), Val::Node(y)) => x.cmp(y),
        (Val::Rel(x), Val::Rel(y)) => x.cmp(y),
        (Val::Map(x), Val::Map(y)) => {
            for ((k1, v1), (k2, v2)) in x.iter().zip(y.iter()) {
                let o = k1.cmp(k2).then_with(|| order_cmp(v1, v2));
                if o != Ordering::Equal {
                    return o;
                }
            }
            x.len().cmp(&y.len())
        }
        (Val::List(x), Val::List(y)) => {
            for (p, q) in x.iter().zip(y.iter()) {
                let o = order_cmp(p, q);
                if o != Ordering::Equal {
                    return o;
                }
            }
            x.len().cmp(&y.len())
        }
        (Val::Path(x), Val::Path(y)) => {
            for (p, q) in x.nodes.iter().zip(&y.nodes) {
                let o = p.cmp(q);
                if o != Ordering::Equal {
                    return o;
                }
            }
            x.nodes.len().cmp(&y.nodes.len())
        }
        (Val::Temporal(x), Val::Temporal(y)) => x.order(y),
        (Val::Point(x), Val::Point(y)) => (x.srid, x.x, x.y)
            .partial_cmp(&(y.srid, y.x, y.y))
            .unwrap_or(Ordering::Equal),
        _ => cypher_cmp(a, b).unwrap_or(Ordering::Equal),
    }
}

/// Equivalence key for `DISTINCT` and grouping: `1` and `1.0` are the same group, `null` groups
/// with `null`, `NaN` with `NaN`.
#[derive(Debug, Clone)]
pub(crate) struct GroupKey(pub Vec<Val>);

pub(crate) fn equivalent(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Null, Val::Null) => true,
        (Val::Float(x), Val::Float(y)) if x.is_nan() && y.is_nan() => true,
        (Val::List(x), Val::List(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| equivalent(p, q))
        }
        (Val::Map(x), Val::Map(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|((k1, v1), (k2, v2))| k1 == k2 && equivalent(v1, v2))
        }
        _ => cypher_eq(a, b) == Some(true),
    }
}

fn hash_val<H: Hasher>(v: &Val, h: &mut H) {
    match v {
        Val::Null => 0u8.hash(h),
        Val::Bool(b) => (1u8, b).hash(h),
        Val::Int(i) => hash_num(*i as f64, h),
        Val::Float(x) => hash_num(*x, h),
        Val::Str(s) => (3u8, s).hash(h),
        Val::Node(n) => (4u8, n).hash(h),
        Val::Rel(r) => (5u8, r).hash(h),
        Val::List(items) => {
            6u8.hash(h);
            for i in items.iter() {
                hash_val(i, h);
            }
        }
        Val::Map(m) => {
            7u8.hash(h);
            for (k, v) in m.iter() {
                k.hash(h);
                hash_val(v, h);
            }
        }
        Val::Path(p) => (8u8, &p.nodes, &p.rels).hash(h),
        Val::Temporal(t) => (9u8, t.type_name()).hash(h),
        Val::Point(p) => (10u8, p.srid, p.x.to_bits(), p.y.to_bits()).hash(h),
    }
}

fn hash_num<H: Hasher>(x: f64, h: &mut H) {
    2u8.hash(h);
    let x = if x == 0.0 { 0.0 } else { x };
    if x.is_nan() {
        f64::NAN.to_bits().hash(h)
    } else {
        x.to_bits().hash(h)
    }
}

impl Hash for GroupKey {
    fn hash<H: Hasher>(&self, h: &mut H) {
        for v in &self.0 {
            hash_val(v, h);
        }
    }
}

impl PartialEq for GroupKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len() && self.0.iter().zip(&other.0).all(|(a, b)| equivalent(a, b))
    }
}

impl Eq for GroupKey {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn equality_is_three_valued() {
        assert_eq!(cypher_eq(&Val::Int(1), &Val::Float(1.0)), Some(true));
        assert_eq!(cypher_eq(&Val::Int(1), &Val::str("1")), Some(false));
        assert_eq!(cypher_eq(&Val::Null, &Val::Null), None);
        assert_eq!(
            cypher_eq(&Val::Float(f64::NAN), &Val::Float(f64::NAN)),
            Some(false)
        );
        let l1 = Val::list(vec![Val::Int(1), Val::Null]);
        let l2 = Val::list(vec![Val::Int(1), Val::Int(2)]);
        let l3 = Val::list(vec![Val::Int(9), Val::Null]);
        assert_eq!(cypher_eq(&l1, &l2), None);
        assert_eq!(cypher_eq(&l1, &l3), Some(false));
    }

    #[test]
    fn large_integers_compare_exactly() {
        let big = i64::MAX;
        assert_eq!(
            cypher_cmp(&Val::Int(big), &Val::Float(9.223_372_036_854_776e18)),
            Some(Ordering::Less)
        );
        assert_eq!(
            cypher_eq(&Val::Int(big), &Val::Float(big as f64)),
            Some(false)
        );
        assert_eq!(cypher_cmp(&Val::Int(1), &Val::Float(f64::NAN)), None);
    }

    #[test]
    fn ordering_puts_null_last_and_numbers_together() {
        let mut v = [
            Val::Null,
            Val::Int(3),
            Val::Float(2.5),
            Val::str("a"),
            Val::Bool(true),
        ];
        v.sort_by(order_cmp);
        let names: Vec<_> = v.iter().map(Val::type_name).collect();
        assert_eq!(names, ["String", "Boolean", "Float", "Integer", "Null"]);
    }

    #[test]
    fn group_keys_merge_equivalent_numbers() {
        let mut set = HashSet::new();
        set.insert(GroupKey(vec![Val::Int(1)]));
        assert!(set.contains(&GroupKey(vec![Val::Float(1.0)])));
        set.insert(GroupKey(vec![Val::Null]));
        assert!(set.contains(&GroupKey(vec![Val::Null])));
        assert!(!set.contains(&GroupKey(vec![Val::Float(1.5)])));
    }

    #[test]
    fn maps_and_lists_compare() {
        let m = |a: i64| {
            let mut x = BTreeMap::new();
            x.insert("a".to_string(), Val::Int(a));
            Val::Map(Arc::new(x))
        };
        assert_eq!(cypher_eq(&m(1), &m(1)), Some(true));
        assert_eq!(cypher_eq(&m(1), &m(2)), Some(false));
        let l = |v: Vec<i64>| Val::list(v.into_iter().map(Val::Int).collect());
        assert_eq!(
            cypher_cmp(&l(vec![1, 2]), &l(vec![1, 3])),
            Some(Ordering::Less)
        );
        assert_eq!(
            cypher_cmp(&l(vec![1]), &l(vec![1, 0])),
            Some(Ordering::Less)
        );
    }
}
