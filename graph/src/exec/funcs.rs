//! The scalar function library. Functions are dispatched by lower-cased name; arguments arrive
//! already evaluated, and a `null` argument yields `null` unless noted.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::eval::EvalCtx;
use super::temporal_fns;
use super::val::{Val, cypher_eq};
use crate::error::{Error, Result};
use crate::temporal::Point;

/// Canonical name (`&'static str`) of a function the engine can evaluate, with its arity range.
pub(crate) fn lookup(lower: &str) -> Option<(&'static str, usize, usize)> {
    const TABLE: &[(&str, usize, usize)] = &[
        ("coalesce", 1, usize::MAX),
        ("head", 1, 1),
        ("last", 1, 1),
        ("tail", 1, 1),
        ("size", 1, 1),
        ("length", 1, 1),
        ("nodes", 1, 1),
        ("relationships", 1, 1),
        ("rels", 1, 1),
        ("labels", 1, 1),
        ("type", 1, 1),
        ("id", 1, 1),
        ("elementid", 1, 1),
        ("properties", 1, 1),
        ("keys", 1, 1),
        ("startnode", 1, 1),
        ("endnode", 1, 1),
        ("exists", 1, 1),
        ("isempty", 1, 1),
        ("range", 2, 3),
        ("reverse", 1, 1),
        ("toboolean", 1, 1),
        ("tobooleanornull", 1, 1),
        ("tointeger", 1, 1),
        ("tointegerornull", 1, 1),
        ("tofloat", 1, 1),
        ("tofloatornull", 1, 1),
        ("tostring", 1, 1),
        ("tostringornull", 1, 1),
        ("timestamp", 0, 0),
        ("randomuuid", 0, 0),
        ("rand", 0, 0),
        ("abs", 1, 1),
        ("ceil", 1, 1),
        ("floor", 1, 1),
        ("round", 1, 3),
        ("sign", 1, 1),
        ("sqrt", 1, 1),
        ("exp", 1, 1),
        ("log", 1, 1),
        ("log10", 1, 1),
        ("e", 0, 0),
        ("pi", 0, 0),
        ("sin", 1, 1),
        ("cos", 1, 1),
        ("tan", 1, 1),
        ("cot", 1, 1),
        ("asin", 1, 1),
        ("acos", 1, 1),
        ("atan", 1, 1),
        ("atan2", 2, 2),
        ("degrees", 1, 1),
        ("radians", 1, 1),
        ("haversin", 1, 1),
        ("isnan", 1, 1),
        ("toupper", 1, 1),
        ("tolower", 1, 1),
        ("upper", 1, 1),
        ("lower", 1, 1),
        ("trim", 1, 1),
        ("ltrim", 1, 1),
        ("rtrim", 1, 1),
        ("left", 2, 2),
        ("right", 2, 2),
        ("substring", 2, 3),
        ("replace", 3, 3),
        ("split", 2, 2),
        ("point", 1, 1),
        ("distance", 2, 2),
        ("point.distance", 2, 2),
        ("point.withinbbox", 3, 3),
    ];
    if let Some((n, a, b)) = TABLE.iter().find(|(n, ..)| *n == lower) {
        return Some((n, *a, *b));
    }
    temporal_fns::lookup(lower)
}

pub(crate) fn fmt_float(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    let a = x.abs();
    if a != 0.0 && !(1e-3..1e7).contains(&a) {
        let s = format!("{x:e}");
        let (m, e) = s.split_once('e').unwrap();
        let m = if m.contains('.') {
            m.to_string()
        } else {
            format!("{m}.0")
        };
        return format!("{m}E{e}");
    }
    format!("{x:?}")
}

pub(crate) fn to_text(v: &Val) -> Option<String> {
    match v {
        Val::Str(s) => Some(s.to_string()),
        Val::Int(i) => Some(i.to_string()),
        Val::Float(x) => Some(fmt_float(*x)),
        Val::Bool(b) => Some(b.to_string()),
        Val::Temporal(t) => Some(t.to_string()),
        Val::Point(p) => Some(p.to_string()),
        _ => None,
    }
}

fn bad(name: &str, v: &Val) -> Error {
    let detail = if matches!(
        name,
        "labels" | "type" | "toboolean" | "tointeger" | "tofloat" | "tostring"
    ) {
        "InvalidArgumentValue"
    } else {
        "InvalidArgumentType"
    };
    Error::type_error(format!(
        "{detail}: {name}() does not accept a {}",
        v.type_name()
    ))
}

fn num(v: &Val) -> Option<f64> {
    match v {
        Val::Int(i) => Some(*i as f64),
        Val::Float(x) => Some(*x),
        _ => None,
    }
}

fn int_arg(name: &str, v: &Val) -> Result<i64> {
    match v {
        Val::Int(i) => Ok(*i),
        other => Err(bad(name, other)),
    }
}

fn str_arg<'a>(name: &str, v: &'a Val) -> Result<&'a str> {
    match v {
        Val::Str(s) => Ok(s),
        other => Err(bad(name, other)),
    }
}

fn f1(name: &str, v: &Val, f: impl Fn(f64) -> f64) -> Result<Val> {
    num(v).map(|x| Val::Float(f(x))).ok_or_else(|| bad(name, v))
}

fn parse_int_str(s: &str) -> Option<i64> {
    let t = s.trim();
    t.parse::<i64>().ok().or_else(|| {
        t.parse::<f64>()
            .ok()
            .filter(|x| x.is_finite())
            .map(|x| x.trunc() as i64)
    })
}

fn xorshift() -> f64 {
    use std::cell::Cell;
    thread_local!(static S: Cell<u64> = const { Cell::new(0x9E3779B97F4A7C15) });
    S.with(|s| {
        let mut x = s.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.set(x);
        (x >> 11) as f64 / (1u64 << 53) as f64
    })
}

pub(crate) fn path_rels_val(p: &super::val::PathVal) -> Val {
    Val::list(p.rels.iter().map(|r| Val::Rel(*r)).collect())
}

pub(crate) fn call(name: &str, args: &[Val], cx: &EvalCtx<'_>) -> Result<Val> {
    if name == "coalesce" {
        return Ok(args
            .iter()
            .find(|v| !v.is_null())
            .cloned()
            .unwrap_or(Val::Null));
    }
    if name.starts_with("date")
        || name.starts_with("time")
        || name.starts_with("local")
        || name.starts_with("duration")
    {
        if name == "timestamp" {
            return Ok(Val::Int(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64),
            ));
        }
        return temporal_fns::call(name, args);
    }
    match name {
        "timestamp" => {
            return Ok(Val::Int(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64),
            ));
        }
        "randomuuid" => {
            let (a, b) = ((xorshift() * 1e18) as u64, (xorshift() * 1e18) as u64);
            return Ok(Val::str(&format!(
                "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
                a >> 32,
                (a >> 16) & 0xffff,
                a & 0xfff,
                0x8000 | (b >> 48) & 0x3fff,
                b & 0xffff_ffff_ffff
            )));
        }
        "rand" => return Ok(Val::Float(xorshift())),
        "e" => return Ok(Val::Float(std::f64::consts::E)),
        "pi" => return Ok(Val::Float(std::f64::consts::PI)),
        "tobooleanornull" | "tointegerornull" | "tofloatornull" | "tostringornull" => {
            let base = &name[..name.len() - 6];
            return Ok(match call(base, args, cx) {
                Ok(v) => v,
                Err(_) => Val::Null,
            });
        }
        _ => {}
    }
    let a = match args.first() {
        Some(Val::Null) => return Ok(Val::Null),
        Some(a) => a,
        None => return Ok(Val::Null),
    };
    if args.iter().any(Val::is_null) && name != "properties" {
        return Ok(Val::Null);
    }
    Ok(match name {
        "id" => match a {
            Val::Node(id) => Val::Int(*id as i64),
            Val::Rel(r) => Val::Int(r.external_id() as i64),
            _ => return Err(bad(name, a)),
        },
        "elementid" => match a {
            Val::Node(id) => Val::str(&id.to_string()),
            Val::Rel(r) => Val::str(&r.external_id().to_string()),
            _ => return Err(bad(name, a)),
        },
        "type" => match a {
            Val::Rel(r) => Val::str(cx.graph.rel_type_name(r.ty)),
            _ => return Err(bad(name, a)),
        },
        "labels" => match a {
            Val::Node(id) => {
                super::eval::live_node(cx.graph, *id)?;
                Val::list(
                    cx.graph
                        .node_labels(*id)
                        .iter()
                        .map(|l| Val::str(cx.graph.label_name(*l)))
                        .collect(),
                )
            }
            _ => return Err(bad(name, a)),
        },
        "size" => match a {
            Val::List(items) => Val::Int(items.len() as i64),
            Val::Str(s) => Val::Int(s.chars().count() as i64),
            _ => return Err(bad(name, a)),
        },
        "length" => match a {
            Val::Path(p) => Val::Int(p.rels.len() as i64),
            Val::List(items) => Val::Int(items.len() as i64),
            Val::Str(s) => Val::Int(s.chars().count() as i64),
            _ => return Err(bad(name, a)),
        },
        "nodes" => match a {
            Val::Path(p) => Val::list(p.nodes.iter().map(|n| Val::Node(*n)).collect()),
            _ => return Err(bad(name, a)),
        },
        "relationships" | "rels" => match a {
            Val::Path(p) => path_rels_val(p),
            _ => return Err(bad(name, a)),
        },
        "startnode" | "endnode" => match a {
            Val::Rel(r) => {
                let (s, e) = cx.graph.rel_endpoints(*r);
                Val::Node(if name == "startnode" { s } else { e })
            }
            _ => return Err(bad(name, a)),
        },
        "head" => match a {
            Val::List(l) => l.first().cloned().unwrap_or(Val::Null),
            _ => return Err(bad(name, a)),
        },
        "last" => match a {
            Val::List(l) => l.last().cloned().unwrap_or(Val::Null),
            _ => return Err(bad(name, a)),
        },
        "tail" => match a {
            Val::List(l) => Val::list(l.iter().skip(1).cloned().collect()),
            _ => return Err(bad(name, a)),
        },
        "isempty" => match a {
            Val::List(l) => Val::Bool(l.is_empty()),
            Val::Str(s) => Val::Bool(s.is_empty()),
            Val::Map(m) => Val::Bool(m.is_empty()),
            _ => return Err(bad(name, a)),
        },
        "reverse" => match a {
            Val::List(l) => Val::list(l.iter().rev().cloned().collect()),
            Val::Str(s) => Val::str(&s.chars().rev().collect::<String>()),
            _ => return Err(bad(name, a)),
        },
        "exists" => match a {
            Val::Null => Val::Null,
            _ => Val::Bool(true),
        },
        "properties" => match a {
            Val::Null => Val::Null,
            Val::Map(_) => a.clone(),
            Val::Node(id) => {
                super::eval::live_node(cx.graph, *id)?;
                props_val(cx, cx.graph.node_props(*id))
            }
            Val::Rel(r) => {
                super::eval::live_rel(cx.graph, *r)?;
                props_val(cx, cx.graph.rel_props(*r))
            }
            _ => return Err(bad(name, a)),
        },
        "keys" => match a {
            Val::Map(m) => Val::list(m.keys().map(|k| Val::str(k)).collect()),
            Val::Node(id) => {
                super::eval::live_node(cx.graph, *id)?;
                keys_val(cx, cx.graph.node_props(*id))
            }
            Val::Rel(r) => {
                super::eval::live_rel(cx.graph, *r)?;
                keys_val(cx, cx.graph.rel_props(*r))
            }
            _ => return Err(bad(name, a)),
        },
        "range" => {
            let (s, e) = (int_arg(name, a)?, int_arg(name, &args[1])?);
            let step = match args.get(2) {
                Some(v) => int_arg(name, v)?,
                None => 1,
            };
            if step == 0 {
                return Err(Error::argument(
                    "NumberOutOfRange: range() step must not be zero",
                ));
            }
            let mut out = Vec::new();
            let mut x = s;
            while (step > 0 && x <= e) || (step < 0 && x >= e) {
                out.push(Val::Int(x));
                if out.len() > 50_000_000 {
                    return Err(Error::argument("range() result too large"));
                }
                match x.checked_add(step) {
                    Some(n) => x = n,
                    None => break,
                }
            }
            cx.ctl.reserve(out.len() * 24)?;
            Val::list(out)
        }
        "toboolean" => match a {
            Val::Bool(_) => a.clone(),
            Val::Str(s) => match s.to_lowercase().as_str() {
                "true" => Val::Bool(true),
                "false" => Val::Bool(false),
                _ => Val::Null,
            },
            _ => return Err(bad(name, a)),
        },
        "tointeger" => match a {
            Val::Int(_) => a.clone(),
            Val::Float(x) if x.is_finite() => Val::Int(x.trunc() as i64),
            Val::Float(_) => Val::Null,
            Val::Str(s) => parse_int_str(s).map_or(Val::Null, Val::Int),
            _ => return Err(bad(name, a)),
        },
        "tofloat" => match a {
            Val::Int(i) => Val::Float(*i as f64),
            Val::Float(_) => a.clone(),
            Val::Str(s) => s.trim().parse::<f64>().ok().map_or(Val::Null, Val::Float),
            _ => return Err(bad(name, a)),
        },
        "tostring" => match to_text(a) {
            Some(s) => Val::str(&s),
            None => return Err(bad(name, a)),
        },
        "abs" => match a {
            Val::Int(i) => Val::Int(i.checked_abs().ok_or_else(|| {
                Error::classified("ArithmeticError", "IntegerOverflow: integer overflow")
            })?),
            Val::Float(x) => Val::Float(x.abs()),
            _ => return Err(bad(name, a)),
        },
        "sign" => match a {
            Val::Int(i) => Val::Int(i.signum()),
            Val::Float(x) => Val::Int(if *x > 0.0 {
                1
            } else if *x < 0.0 {
                -1
            } else {
                0
            }),
            _ => return Err(bad(name, a)),
        },
        "ceil" => f1(name, a, f64::ceil)?,
        "floor" => f1(name, a, f64::floor)?,
        "round" => {
            let x = num(a).ok_or_else(|| bad(name, a))?;
            match args.get(1) {
                None => Val::Float((x + 0.5).floor()),
                Some(p) => {
                    let p = int_arg(name, p)?.clamp(0, 300) as i32;
                    let k = 10f64.powi(p);
                    let y = x * k;
                    Val::Float(if y.is_finite() {
                        y.signum() * (y.abs() + 0.5).floor() / k
                    } else {
                        x
                    })
                }
            }
        }
        "sqrt" => f1(name, a, f64::sqrt)?,
        "exp" => f1(name, a, f64::exp)?,
        "log" => f1(name, a, f64::ln)?,
        "log10" => f1(name, a, f64::log10)?,
        "sin" => f1(name, a, f64::sin)?,
        "cos" => f1(name, a, f64::cos)?,
        "tan" => f1(name, a, f64::tan)?,
        "cot" => f1(name, a, |x| 1.0 / x.tan())?,
        "asin" => f1(name, a, f64::asin)?,
        "acos" => f1(name, a, f64::acos)?,
        "atan" => f1(name, a, f64::atan)?,
        "atan2" => {
            let (y, x) = (
                num(a).ok_or_else(|| bad(name, a))?,
                num(&args[1]).ok_or_else(|| bad(name, &args[1]))?,
            );
            Val::Float(y.atan2(x))
        }
        "degrees" => f1(name, a, f64::to_degrees)?,
        "radians" => f1(name, a, f64::to_radians)?,
        "haversin" => f1(name, a, |x| (1.0 - x.cos()) / 2.0)?,
        "isnan" => match a {
            Val::Float(x) => Val::Bool(x.is_nan()),
            Val::Int(_) => Val::Bool(false),
            _ => return Err(bad(name, a)),
        },
        "toupper" | "upper" => Val::str(&str_arg(name, a)?.to_uppercase()),
        "tolower" | "lower" => Val::str(&str_arg(name, a)?.to_lowercase()),
        "trim" => Val::str(str_arg(name, a)?.trim()),
        "ltrim" => Val::str(str_arg(name, a)?.trim_start()),
        "rtrim" => Val::str(str_arg(name, a)?.trim_end()),
        "left" | "right" => {
            let s = str_arg(name, a)?;
            let n = int_arg(name, &args[1])?;
            if n < 0 {
                return Err(Error::argument(
                    "NegativeIntegerArgument: length must be non-negative",
                ));
            }
            let chars: Vec<char> = s.chars().collect();
            let n = (n as usize).min(chars.len());
            let part: String = if name == "left" {
                chars[..n].iter().collect()
            } else {
                chars[chars.len() - n..].iter().collect()
            };
            Val::str(&part)
        }
        "substring" => {
            let s = str_arg(name, a)?;
            let start = int_arg(name, &args[1])?;
            if start < 0 {
                return Err(Error::argument(
                    "NegativeIntegerArgument: start must be non-negative",
                ));
            }
            let chars = s.chars().skip(start as usize);
            let out: String = match args.get(2) {
                Some(l) => {
                    let l = int_arg(name, l)?;
                    if l < 0 {
                        return Err(Error::argument(
                            "NegativeIntegerArgument: length must be non-negative",
                        ));
                    }
                    chars.take(l as usize).collect()
                }
                None => chars.collect(),
            };
            Val::str(&out)
        }
        "replace" => {
            Val::str(&str_arg(name, a)?.replace(str_arg(name, &args[1])?, str_arg(name, &args[2])?))
        }
        "split" => {
            let (s, d) = (str_arg(name, a)?, str_arg(name, &args[1])?);
            if d.is_empty() {
                Val::list(s.chars().map(|c| Val::str(&c.to_string())).collect())
            } else {
                Val::list(s.split(d).map(Val::str).collect())
            }
        }
        "point" => point_from(a)?,
        "distance" | "point.distance" => match (a, &args[1]) {
            (Val::Point(p), Val::Point(q)) => p.distance(q).map_or(Val::Null, Val::Float),
            (x, y) => {
                return Err(Error::type_error(format!(
                    "{}() expects points, got {} and {}",
                    name,
                    x.type_name(),
                    y.type_name()
                )));
            }
        },
        "point.withinbbox" => match (a, &args[1], &args[2]) {
            (Val::Point(p), Val::Point(ll), Val::Point(ur)) => {
                if p.srid != ll.srid || p.srid != ur.srid {
                    Val::Null
                } else {
                    let x_ok = if ll.x <= ur.x {
                        p.x >= ll.x && p.x <= ur.x
                    } else {
                        p.x >= ll.x || p.x <= ur.x
                    };
                    Val::Bool(x_ok && p.y >= ll.y && p.y <= ur.y)
                }
            }
            _ => return Err(bad(name, a)),
        },
        other => {
            return Err(Error::runtime(format!(
                "function `{other}` is not implemented"
            )));
        }
    })
}

fn props_val(cx: &EvalCtx<'_>, props: Vec<(u32, crate::store::PropValue)>) -> Val {
    let m: BTreeMap<String, Val> = props
        .into_iter()
        .map(|(k, v)| (cx.graph.prop_key_name(k).to_string(), Val::from_prop(v)))
        .collect();
    Val::Map(Arc::new(m))
}

fn keys_val(cx: &EvalCtx<'_>, props: Vec<(u32, crate::store::PropValue)>) -> Val {
    let mut names: Vec<String> = props
        .into_iter()
        .map(|(k, _)| cx.graph.prop_key_name(k).to_string())
        .collect();
    names.sort();
    Val::list(names.iter().map(|n| Val::str(n)).collect())
}

fn point_from(a: &Val) -> Result<Val> {
    let Val::Map(m) = a else {
        return Err(bad("point", a));
    };
    let get = |k: &str| -> Result<Option<f64>> {
        match m.get(k) {
            None | Some(Val::Null) => Ok(None),
            Some(v) => num(v).map(Some).ok_or_else(|| bad("point", v)),
        }
    };
    if m.values().any(Val::is_null) {
        return Ok(Val::Null);
    }
    let crs = match m.get("crs") {
        Some(Val::Str(s)) => Some(s.to_lowercase()),
        _ => None,
    };
    let srid_arg = match m.get("srid") {
        Some(Val::Int(i)) => Some(*i as u32),
        _ => None,
    };
    let geographic = m.contains_key("latitude")
        || m.contains_key("longitude")
        || matches!(crs.as_deref(), Some("wgs-84" | "wgs-84-3d"))
        || matches!(srid_arg, Some(4326 | 4979));
    let (x, y, z);
    if geographic {
        x = get("longitude")?.or(get("x")?);
        y = get("latitude")?.or(get("y")?);
        z = get("height")?.or(get("z")?);
    } else {
        x = get("x")?;
        y = get("y")?;
        z = get("z")?;
    }
    let (Some(x), Some(y)) = (x, y) else {
        return Err(Error::argument(
            "InvalidArgumentValue: point() needs both coordinates",
        ));
    };
    if geographic && !(-90.0..=90.0).contains(&y) {
        return Err(Error::argument(
            "InvalidArgumentValue: latitude out of range",
        ));
    }
    let srid = match (geographic, z.is_some()) {
        (true, false) => 4326,
        (true, true) => 4979,
        (false, false) => 7203,
        (false, true) => 9157,
    };
    let x = if geographic && x > 180.0 {
        x - 360.0
    } else {
        x
    };
    Ok(Val::Point(Arc::new(Point { srid, x, y, z })))
}

/// `=`-based membership used by `IN`, shared with other modules.
pub(crate) fn list_contains(l: &[Val], v: &Val) -> Option<bool> {
    let mut unknown = false;
    for item in l {
        match cypher_eq(v, item) {
            Some(true) => return Some(true),
            None => unknown = true,
            Some(false) => {}
        }
    }
    if unknown { None } else { Some(false) }
}
