//! Signatures of the built-in functions, used for arity and argument-type checking and for
//! result-type inference. Aggregates are flagged so the analyzer can validate their placement.

use crate::types::*;

/// Declared type of a function parameter or result, as a plain enum for embedders registering
/// their own functions and procedures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StaticType {
    /// Any value.
    Any,
    /// `true` / `false`.
    Boolean,
    /// 64-bit integer.
    Integer,
    /// 64-bit float.
    Float,
    /// Integer or float.
    Number,
    /// String.
    String,
    /// List (element type unknown).
    List,
    /// Map.
    Map,
    /// Node.
    Node,
    /// Relationship.
    Relationship,
    /// Path.
    Path,
}

impl StaticType {
    pub(crate) fn mask(self) -> Mask {
        match self {
            StaticType::Any => ANY,
            StaticType::Boolean => BOOL,
            StaticType::Integer => INT,
            StaticType::Float => FLOAT,
            StaticType::Number => NUM,
            StaticType::String => STR,
            StaticType::List => LIST,
            StaticType::Map => MAP,
            StaticType::Node => NODE,
            StaticType::Relationship => REL,
            StaticType::Path => PATH,
        }
    }
}

/// A function signature. Register extra functions with
/// [`AnalyzeOptions::functions`](crate::AnalyzeOptions::functions).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct FunctionSig {
    /// Name, dotted if namespaced; matched case-insensitively.
    pub name: String,
    /// Minimum number of arguments.
    pub min_args: usize,
    /// Maximum number of arguments; `None` for variadic.
    pub max_args: Option<usize>,
    /// Accepted type of each argument; the last entry applies to any further arguments.
    pub arg_types: Vec<StaticType>,
    /// Result type.
    pub result: StaticType,
    /// Whether this is an aggregating function.
    pub aggregate: bool,
}

impl FunctionSig {
    /// A scalar function with the given arity range and uniform argument type.
    pub fn scalar(
        name: impl Into<String>,
        min_args: usize,
        max_args: Option<usize>,
        arg: StaticType,
        result: StaticType,
    ) -> Self {
        Self {
            name: name.into(),
            min_args,
            max_args,
            arg_types: vec![arg],
            result,
            aggregate: false,
        }
    }
}

/// Internal static signature.
pub(crate) struct Sig {
    pub name: &'static str,
    pub min: usize,
    pub max: Option<usize>,
    pub args: &'static [Mask],
    pub ret: Ty,
    pub aggregate: bool,
    /// Result may be non-deterministic (`rand()`); not allowed as an aggregate argument.
    pub volatile: bool,
}

const fn s(name: &'static str, min: usize, max: usize, args: &'static [Mask], ret: Ty) -> Sig {
    Sig {
        name,
        min,
        max: Some(max),
        args,
        ret,
        aggregate: false,
        volatile: false,
    }
}

const fn v(name: &'static str, min: usize, args: &'static [Mask], ret: Ty) -> Sig {
    Sig {
        name,
        min,
        max: None,
        args,
        ret,
        aggregate: false,
        volatile: false,
    }
}

const fn agg(name: &'static str, min: usize, max: usize, args: &'static [Mask], ret: Ty) -> Sig {
    Sig {
        name,
        min,
        max: Some(max),
        args,
        ret,
        aggregate: true,
        volatile: false,
    }
}

const fn vol(name: &'static str, min: usize, max: usize, args: &'static [Mask], ret: Ty) -> Sig {
    Sig {
        name,
        min,
        max: Some(max),
        args,
        ret,
        aggregate: false,
        volatile: true,
    }
}

const T_ANY: Ty = Ty::ANY;
const T_INT: Ty = Ty::of(INT);
const T_FLOAT: Ty = Ty::of(FLOAT);
const T_NUM: Ty = Ty::of(NUM);
const T_STR: Ty = Ty::of(STR);
const T_BOOL: Ty = Ty::of(BOOL);
const T_MAP: Ty = Ty::of(MAP);
const T_NODE: Ty = Ty::of(NODE);
const T_TEMP: Ty = Ty::of(TEMPORAL);

pub(crate) static BUILTINS: &[Sig] = &[
    // scalar and list
    v("coalesce", 1, &[ANY], T_ANY),
    s("head", 1, 1, &[LIST], T_ANY),
    s("last", 1, 1, &[LIST], T_ANY),
    s("tail", 1, 1, &[LIST], Ty::list_of(ANY)),
    s("size", 1, 1, &[LIST | STR], T_INT),
    s("length", 1, 1, &[PATH | LIST | STR], T_INT),
    s("nodes", 1, 1, &[PATH], Ty::list_of(NODE)),
    s("relationships", 1, 1, &[PATH], Ty::list_of(REL)),
    s("rels", 1, 1, &[PATH], Ty::list_of(REL)),
    s("labels", 1, 1, &[NODE], Ty::list_of(STR)),
    s("type", 1, 1, &[REL], T_STR),
    s("id", 1, 1, &[NODE | REL], T_INT),
    s("elementId", 1, 1, &[NODE | REL], T_STR),
    s("properties", 1, 1, &[MAP | NODE | REL], T_MAP),
    s("keys", 1, 1, &[MAP | NODE | REL], Ty::list_of(STR)),
    s("startNode", 1, 1, &[REL], T_NODE),
    s("endNode", 1, 1, &[REL], T_NODE),
    s("exists", 1, 1, &[ANY], T_BOOL),
    s("isEmpty", 1, 1, &[LIST | MAP | STR], T_BOOL),
    s("range", 2, 3, &[ANY], Ty::list_of(INT)),
    s("reverse", 1, 1, &[LIST | STR], Ty::of(LIST | STR)),
    s("toBoolean", 1, 1, &[ANY], T_BOOL),
    s("toBooleanOrNull", 1, 1, &[ANY], T_BOOL),
    s("toInteger", 1, 1, &[ANY], T_INT),
    s("toIntegerOrNull", 1, 1, &[ANY], T_INT),
    s("toFloat", 1, 1, &[ANY], T_FLOAT),
    s("toFloatOrNull", 1, 1, &[ANY], T_FLOAT),
    s("toString", 1, 1, &[ANY], T_STR),
    s("toStringOrNull", 1, 1, &[ANY], T_STR),
    vol("timestamp", 0, 0, &[], T_INT),
    vol("randomUUID", 0, 0, &[], T_STR),
    vol("rand", 0, 0, &[], T_FLOAT),
    // numeric
    s("abs", 1, 1, &[NUM], T_NUM),
    s("ceil", 1, 1, &[NUM], T_FLOAT),
    s("floor", 1, 1, &[NUM], T_FLOAT),
    s("round", 1, 3, &[NUM, INT, STR], T_FLOAT),
    s("sign", 1, 1, &[NUM], T_INT),
    s("sqrt", 1, 1, &[NUM], T_FLOAT),
    s("exp", 1, 1, &[NUM], T_FLOAT),
    s("log", 1, 1, &[NUM], T_FLOAT),
    s("log10", 1, 1, &[NUM], T_FLOAT),
    s("e", 0, 0, &[], T_FLOAT),
    s("pi", 0, 0, &[], T_FLOAT),
    s("sin", 1, 1, &[NUM], T_FLOAT),
    s("cos", 1, 1, &[NUM], T_FLOAT),
    s("tan", 1, 1, &[NUM], T_FLOAT),
    s("cot", 1, 1, &[NUM], T_FLOAT),
    s("asin", 1, 1, &[NUM], T_FLOAT),
    s("acos", 1, 1, &[NUM], T_FLOAT),
    s("atan", 1, 1, &[NUM], T_FLOAT),
    s("atan2", 2, 2, &[NUM], T_FLOAT),
    s("degrees", 1, 1, &[NUM], T_FLOAT),
    s("radians", 1, 1, &[NUM], T_FLOAT),
    s("haversin", 1, 1, &[NUM], T_FLOAT),
    s("isNaN", 1, 1, &[NUM], T_BOOL),
    // strings
    s("toUpper", 1, 1, &[STR], T_STR),
    s("toLower", 1, 1, &[STR], T_STR),
    s("upper", 1, 1, &[STR], T_STR),
    s("lower", 1, 1, &[STR], T_STR),
    s("trim", 1, 1, &[STR], T_STR),
    s("ltrim", 1, 1, &[STR], T_STR),
    s("rtrim", 1, 1, &[STR], T_STR),
    s("left", 2, 2, &[STR, INT], T_STR),
    s("right", 2, 2, &[STR, INT], T_STR),
    s("substring", 2, 3, &[STR, INT, INT], T_STR),
    s("replace", 3, 3, &[STR], T_STR),
    s("split", 2, 2, &[STR], Ty::list_of(STR)),
    // spatial and temporal (argument shapes are checked at run time)
    s("point", 1, 1, &[MAP], Ty::of(POINT)),
    s("distance", 2, 2, &[POINT], T_FLOAT),
    s("point.distance", 2, 2, &[POINT], T_FLOAT),
    s("point.withinBBox", 3, 3, &[POINT], T_BOOL),
    s("date", 0, 1, &[ANY], T_TEMP),
    s("date.transaction", 0, 1, &[ANY], T_TEMP),
    s("date.statement", 0, 1, &[ANY], T_TEMP),
    s("date.realtime", 0, 1, &[ANY], T_TEMP),
    s("date.truncate", 2, 3, &[ANY], T_TEMP),
    s("datetime", 0, 1, &[ANY], T_TEMP),
    s("datetime.transaction", 0, 1, &[ANY], T_TEMP),
    s("datetime.statement", 0, 1, &[ANY], T_TEMP),
    s("datetime.realtime", 0, 1, &[ANY], T_TEMP),
    s("datetime.truncate", 2, 3, &[ANY], T_TEMP),
    s("datetime.fromepoch", 2, 2, &[ANY], T_TEMP),
    s("datetime.fromepochmillis", 1, 1, &[ANY], T_TEMP),
    s("localdatetime", 0, 1, &[ANY], T_TEMP),
    s("localdatetime.transaction", 0, 1, &[ANY], T_TEMP),
    s("localdatetime.statement", 0, 1, &[ANY], T_TEMP),
    s("localdatetime.realtime", 0, 1, &[ANY], T_TEMP),
    s("localdatetime.truncate", 2, 3, &[ANY], T_TEMP),
    s("time", 0, 1, &[ANY], T_TEMP),
    s("time.transaction", 0, 1, &[ANY], T_TEMP),
    s("time.statement", 0, 1, &[ANY], T_TEMP),
    s("time.realtime", 0, 1, &[ANY], T_TEMP),
    s("time.truncate", 2, 3, &[ANY], T_TEMP),
    s("localtime", 0, 1, &[ANY], T_TEMP),
    s("localtime.transaction", 0, 1, &[ANY], T_TEMP),
    s("localtime.statement", 0, 1, &[ANY], T_TEMP),
    s("localtime.realtime", 0, 1, &[ANY], T_TEMP),
    s("localtime.truncate", 2, 3, &[ANY], T_TEMP),
    s("duration", 1, 1, &[ANY], T_TEMP),
    s("duration.between", 2, 2, &[ANY], T_TEMP),
    s("duration.inmonths", 2, 2, &[ANY], T_TEMP),
    s("duration.indays", 2, 2, &[ANY], T_TEMP),
    s("duration.inseconds", 2, 2, &[ANY], T_TEMP),
    // aggregates
    agg("count", 1, 1, &[ANY], T_INT),
    agg("sum", 1, 1, &[NUM | TEMPORAL], Ty::of(NUM | TEMPORAL)),
    agg("avg", 1, 1, &[NUM | TEMPORAL], Ty::of(NUM | TEMPORAL)),
    agg("min", 1, 1, &[ANY], T_ANY),
    agg("max", 1, 1, &[ANY], T_ANY),
    agg("collect", 1, 1, &[ANY], Ty::list_of(ANY)),
    agg("stdev", 1, 1, &[NUM], T_FLOAT),
    agg("stdevp", 1, 1, &[NUM], T_FLOAT),
    agg("percentilecont", 2, 2, &[NUM], T_FLOAT),
    agg("percentiledisc", 2, 2, &[NUM], T_NUM),
];

/// Case-insensitive lookup in the built-in table.
pub(crate) fn lookup(name: &str) -> Option<&'static Sig> {
    BUILTINS.iter().find(|s| s.name.eq_ignore_ascii_case(name))
}

/// The names of all built-in functions.
pub(crate) fn names() -> impl Iterator<Item = &'static str> {
    BUILTINS.iter().map(|s| s.name)
}

fn to_static(m: Mask) -> StaticType {
    match m {
        BOOL => StaticType::Boolean,
        INT => StaticType::Integer,
        FLOAT => StaticType::Float,
        NUM => StaticType::Number,
        STR => StaticType::String,
        LIST => StaticType::List,
        MAP => StaticType::Map,
        NODE => StaticType::Node,
        REL => StaticType::Relationship,
        PATH => StaticType::Path,
        _ => StaticType::Any,
    }
}

/// All built-in functions as public signatures (types are approximated by [`StaticType`]).
pub fn builtin_functions() -> Vec<FunctionSig> {
    BUILTINS
        .iter()
        .map(|s| FunctionSig {
            name: s.name.to_string(),
            min_args: s.min,
            max_args: s.max,
            arg_types: s.args.iter().map(|m| to_static(*m)).collect(),
            result: to_static(s.ret.mask),
            aggregate: s.aggregate,
        })
        .collect()
}
