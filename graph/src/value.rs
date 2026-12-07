//! Values that cross the public API: query parameters and result cells.

use std::collections::BTreeMap;
use std::fmt;

pub use crate::temporal::{Duration, Point, Temporal};

/// A property graph value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// `null`
    Null,
    /// Boolean.
    Bool(bool),
    /// 64-bit signed integer.
    Int(i64),
    /// 64-bit float.
    Float(f64),
    /// UTF-8 string.
    String(String),
    /// Heterogeneous list.
    List(Vec<Value>),
    /// Map from string keys to values.
    Map(BTreeMap<String, Value>),
    /// A node, fully materialized (only in query results).
    Node(Node),
    /// A relationship, fully materialized (only in query results).
    Relationship(Relationship),
    /// A path (only in query results).
    Path(Path),
    /// A date, time, date-time or duration.
    Temporal(Temporal),
    /// A spatial point.
    Point(Point),
}

/// A node in a result.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    /// Internal node id. Dense and stable within a process, but not a durable identifier.
    pub id: u64,
    /// Label names, in catalog order.
    pub labels: Vec<String>,
    /// Properties by name.
    pub properties: BTreeMap<String, Value>,
}

/// A relationship in a result.
#[derive(Debug, Clone, PartialEq)]
pub struct Relationship {
    /// Opaque relationship id, unique across types.
    pub id: u64,
    /// Relationship type name.
    pub rel_type: String,
    /// Id of the start node.
    pub start: u64,
    /// Id of the end node.
    pub end: u64,
    /// Properties by name.
    pub properties: BTreeMap<String, Value>,
}

/// A path: `nodes.len() == relationships.len() + 1`, and relationship `i` connects node `i` and
/// node `i + 1` (in either direction).
#[derive(Debug, Clone, PartialEq)]
pub struct Path {
    /// The nodes along the path.
    pub nodes: Vec<Node>,
    /// The relationships along the path.
    pub relationships: Vec<Relationship>,
}

impl Value {
    /// The integer, if this is `Int`.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }

    /// The float, if this is `Float`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(x) => Some(*x),
            _ => None,
        }
    }

    /// The string, if this is `String`.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    /// The boolean, if this is `Bool`.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// `true` for `Null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// The node, if this is `Node`.
    pub fn as_node(&self) -> Option<&Node> {
        match self {
            Value::Node(n) => Some(n),
            _ => None,
        }
    }

    /// The relationship, if this is `Relationship`.
    pub fn as_relationship(&self) -> Option<&Relationship> {
        match self {
            Value::Relationship(r) => Some(r),
            _ => None,
        }
    }

    /// The list, if this is `List`.
    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Value::List(v) => Some(v),
            _ => None,
        }
    }

    /// The map, if this is `Map`.
    pub fn as_map(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Value::Map(m) => Some(m),
            _ => None,
        }
    }

    /// The path, if this is `Path`.
    pub fn as_path(&self) -> Option<&Path> {
        match self {
            Value::Path(p) => Some(p),
            _ => None,
        }
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Int(v)
    }
}
impl From<i32> for Value {
    fn from(v: i32) -> Self {
        Value::Int(i64::from(v))
    }
}
impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Value::Float(v)
    }
}
impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}
impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::String(v.to_string())
    }
}
impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::String(v)
    }
}
impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(v: Vec<T>) -> Self {
        Value::List(v.into_iter().map(Into::into).collect())
    }
}

fn write_props(f: &mut fmt::Formatter<'_>, props: &BTreeMap<String, Value>) -> fmt::Result {
    if props.is_empty() {
        return Ok(());
    }
    write!(f, " ")?;
    write_map(f, props)
}

fn write_map(f: &mut fmt::Formatter<'_>, props: &BTreeMap<String, Value>) -> fmt::Result {
    write!(f, "{{")?;
    for (i, (k, v)) in props.iter().enumerate() {
        if i > 0 {
            write!(f, ", ")?;
        }
        write!(f, "{k}: {v}")?;
    }
    write!(f, "}}")
}

fn write_node(f: &mut fmt::Formatter<'_>, n: &Node) -> fmt::Result {
    write!(f, "(")?;
    for l in &n.labels {
        write!(f, ":{l}")?;
    }
    write_props(f, &n.properties)?;
    write!(f, ")")
}

fn write_rel(f: &mut fmt::Formatter<'_>, r: &Relationship) -> fmt::Result {
    write!(f, "[:{}", r.rel_type)?;
    write_props(f, &r.properties)?;
    write!(f, "]")
}

/// Cypher-style text: strings are single-quoted, nodes look like `(:Label {k: v})`.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => write!(f, "null"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Float(x) => write!(f, "{x:?}"),
            Value::String(s) => write!(f, "'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
            Value::List(items) => {
                write!(f, "[")?;
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{v}")?;
                }
                write!(f, "]")
            }
            Value::Map(m) => write_map(f, m),
            Value::Node(n) => write_node(f, n),
            Value::Relationship(r) => write_rel(f, r),
            Value::Path(p) => {
                write!(f, "<")?;
                for (i, n) in p.nodes.iter().enumerate() {
                    write_node(f, n)?;
                    if let Some(r) = p.relationships.get(i) {
                        let forward = r.start == n.id;
                        write!(f, "{}", if forward { "-" } else { "<-" })?;
                        write_rel(f, r)?;
                        write!(f, "{}", if forward { "->" } else { "-" })?;
                    }
                }
                write!(f, ">")
            }
            Value::Temporal(t) => write!(f, "{t}"),
            Value::Point(p) => write!(f, "{p}"),
        }
    }
}
