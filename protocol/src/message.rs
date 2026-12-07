//! Client-to-server Bolt messages, parsed and validated from PackStream.

use std::fmt;

use crate::packstream::{DecodeError, Pack, Structure, decode};

/// Message signatures.
pub mod tag {
    /// `HELLO`
    pub const HELLO: u8 = 0x01;
    /// `GOODBYE`
    pub const GOODBYE: u8 = 0x02;
    /// `RESET`
    pub const RESET: u8 = 0x0F;
    /// `RUN`
    pub const RUN: u8 = 0x10;
    /// `BEGIN`
    pub const BEGIN: u8 = 0x11;
    /// `COMMIT`
    pub const COMMIT: u8 = 0x12;
    /// `ROLLBACK`
    pub const ROLLBACK: u8 = 0x13;
    /// `DISCARD`
    pub const DISCARD: u8 = 0x2F;
    /// `PULL`
    pub const PULL: u8 = 0x3F;
    /// `TELEMETRY`
    pub const TELEMETRY: u8 = 0x54;
    /// `ROUTE`
    pub const ROUTE: u8 = 0x66;
    /// `LOGON`
    pub const LOGON: u8 = 0x6A;
    /// `LOGOFF`
    pub const LOGOFF: u8 = 0x6B;
    /// `SUCCESS`
    pub const SUCCESS: u8 = 0x70;
    /// `RECORD`
    pub const RECORD: u8 = 0x71;
    /// `IGNORED`
    pub const IGNORED: u8 = 0x7E;
    /// `FAILURE`
    pub const FAILURE: u8 = 0x7F;
}

/// A request from the client.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// `HELLO {extra}`
    Hello(Pack),
    /// `LOGON {auth}`
    Logon(Pack),
    /// `LOGOFF`
    Logoff,
    /// `TELEMETRY {metadata}`
    Telemetry,
    /// `ROUTE {routing} [bookmarks] db-or-extra`
    Route {
        /// The routing context sent in `HELLO`/`ROUTE`.
        context: Pack,
        /// The database named in the extra field, if any.
        db: Option<String>,
    },
    /// `RUN query params extra`
    Run {
        /// The Cypher text.
        query: String,
        /// The parameter map.
        params: Pack,
        /// Extra metadata (`mode`, `db`, `tx_timeout`, ...).
        extra: Pack,
    },
    /// `PULL {n, qid}`
    Pull {
        /// Records wanted; `-1` for all.
        n: i64,
        /// Which open result; `-1` for the last.
        qid: i64,
    },
    /// `DISCARD {n, qid}`
    Discard {
        /// Records to drop; `-1` for all.
        n: i64,
        /// Which open result; `-1` for the last.
        qid: i64,
    },
    /// `BEGIN {extra}`
    Begin(Pack),
    /// `COMMIT`
    Commit,
    /// `ROLLBACK`
    Rollback,
    /// `RESET`
    Reset,
    /// `GOODBYE`
    Goodbye,
}

impl Request {
    /// The message name, for logs and metrics (a fixed, small set).
    pub fn name(&self) -> &'static str {
        match self {
            Request::Hello(_) => "HELLO",
            Request::Logon(_) => "LOGON",
            Request::Logoff => "LOGOFF",
            Request::Telemetry => "TELEMETRY",
            Request::Route { .. } => "ROUTE",
            Request::Run { .. } => "RUN",
            Request::Pull { .. } => "PULL",
            Request::Discard { .. } => "DISCARD",
            Request::Begin(_) => "BEGIN",
            Request::Commit => "COMMIT",
            Request::Rollback => "ROLLBACK",
            Request::Reset => "RESET",
            Request::Goodbye => "GOODBYE",
        }
    }
}

/// A message that is not valid Bolt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// The payload is not valid PackStream.
    Decode(DecodeError),
    /// The payload is valid PackStream but not a structure.
    NotAStructure,
    /// A structure signature that is not a request.
    UnknownMessage(u8),
    /// A known message with the wrong fields.
    BadFields(String),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtocolError::Decode(e) => write!(f, "invalid PackStream: {e}"),
            ProtocolError::NotAStructure => write!(f, "a Bolt message must be a structure"),
            ProtocolError::UnknownMessage(t) => write!(f, "unknown message 0x{t:02X}"),
            ProtocolError::BadFields(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

fn bad<T>(m: impl Into<String>) -> Result<T, ProtocolError> {
    Err(ProtocolError::BadFields(m.into()))
}

fn fields(s: Structure, name: &str, n: usize) -> Result<Vec<Pack>, ProtocolError> {
    if s.fields.len() == n {
        Ok(s.fields)
    } else {
        bad(format!("{name} takes {n} field(s), got {}", s.fields.len()))
    }
}

fn map_field(p: Pack, name: &str) -> Result<Pack, ProtocolError> {
    match p {
        Pack::Map(_) => Ok(p),
        _ => bad(format!("{name} needs a map")),
    }
}

fn stream_selector(s: Structure, name: &str) -> Result<(i64, i64), ProtocolError> {
    let f = fields(s, name, 1)?;
    let m = map_field(f.into_iter().next().expect("one field"), name)?;
    let n = match m.get("n") {
        Some(Pack::Int(n)) => *n,
        _ => return bad(format!("{name} needs an integer `n`")),
    };
    if n == 0 || n < -1 {
        return bad(format!("{name} `n` must be positive or -1"));
    }
    let qid = match m.get("qid") {
        None => -1,
        Some(Pack::Int(q)) if *q >= -1 => *q,
        Some(_) => return bad(format!("{name} `qid` must be an integer")),
    };
    Ok((n, qid))
}

/// Parses one message payload.
pub fn parse(payload: &[u8]) -> Result<Request, ProtocolError> {
    let Pack::Struct(s) = decode(payload).map_err(ProtocolError::Decode)? else {
        return Err(ProtocolError::NotAStructure);
    };
    Ok(match s.tag {
        tag::HELLO => {
            let f = fields(s, "HELLO", 1)?;
            Request::Hello(map_field(f.into_iter().next().expect("one"), "HELLO")?)
        }
        tag::LOGON => {
            let f = fields(s, "LOGON", 1)?;
            Request::Logon(map_field(f.into_iter().next().expect("one"), "LOGON")?)
        }
        tag::LOGOFF => {
            fields(s, "LOGOFF", 0)?;
            Request::Logoff
        }
        tag::TELEMETRY => {
            let f = fields(s, "TELEMETRY", 1)?;
            map_field(f.into_iter().next().expect("one"), "TELEMETRY")?;
            Request::Telemetry
        }
        tag::ROUTE => {
            let f = fields(s, "ROUTE", 3)?;
            let mut it = f.into_iter();
            let context = map_field(it.next().expect("three"), "ROUTE")?;
            let _bookmarks = it.next();
            let db = match it.next().expect("three") {
                Pack::Null => None,
                Pack::String(s) => Some(s),
                m @ Pack::Map(_) => match m.get("db") {
                    Some(Pack::String(s)) => Some(s.clone()),
                    _ => None,
                },
                _ => return bad("ROUTE database must be a string or a map"),
            };
            Request::Route { context, db }
        }
        tag::RUN => {
            let f = fields(s, "RUN", 3)?;
            let mut it = f.into_iter();
            let Pack::String(query) = it.next().expect("three") else {
                return bad("RUN needs a query string");
            };
            let params = map_field(it.next().expect("three"), "RUN parameters")?;
            let extra = map_field(it.next().expect("three"), "RUN extra")?;
            Request::Run {
                query,
                params,
                extra,
            }
        }
        tag::PULL => {
            let (n, qid) = stream_selector(s, "PULL")?;
            Request::Pull { n, qid }
        }
        tag::DISCARD => {
            let (n, qid) = stream_selector(s, "DISCARD")?;
            Request::Discard { n, qid }
        }
        tag::BEGIN => {
            let f = fields(s, "BEGIN", 1)?;
            Request::Begin(map_field(f.into_iter().next().expect("one"), "BEGIN")?)
        }
        tag::COMMIT => {
            fields(s, "COMMIT", 0)?;
            Request::Commit
        }
        tag::ROLLBACK => {
            fields(s, "ROLLBACK", 0)?;
            Request::Rollback
        }
        tag::RESET => {
            fields(s, "RESET", 0)?;
            Request::Reset
        }
        tag::GOODBYE => {
            fields(s, "GOODBYE", 0)?;
            Request::Goodbye
        }
        other => return Err(ProtocolError::UnknownMessage(other)),
    })
}

/// Encodes a server message: a structure with the given signature and fields.
pub fn encode(tag: u8, fields: Vec<Pack>) -> Vec<u8> {
    Pack::Struct(Structure { tag, fields }).to_bytes()
}

/// A message from the server, parsed.
#[derive(Debug, Clone, PartialEq)]
pub enum Response {
    /// `SUCCESS {metadata}`
    Success(Pack),
    /// `RECORD [values]`
    Record(Vec<Pack>),
    /// `FAILURE {metadata}`
    Failure(Failure),
    /// `IGNORED`
    Ignored,
}

/// The content of a `FAILURE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The status code: `neo4j_code` (Bolt 5.7+) or `code`.
    pub code: String,
    /// The message.
    pub message: String,
}

/// Parses one server message payload (what a client does with every frame it receives).
pub fn parse_response(payload: &[u8]) -> Result<Response, ProtocolError> {
    let Pack::Struct(s) = decode(payload).map_err(ProtocolError::Decode)? else {
        return Err(ProtocolError::NotAStructure);
    };
    Ok(match s.tag {
        tag::SUCCESS => {
            let f = fields(s, "SUCCESS", 1)?;
            Response::Success(map_field(f.into_iter().next().expect("one"), "SUCCESS")?)
        }
        tag::RECORD => {
            let f = fields(s, "RECORD", 1)?;
            match f.into_iter().next().expect("one") {
                Pack::List(l) => Response::Record(l),
                _ => return bad("RECORD needs a list"),
            }
        }
        tag::FAILURE => {
            let f = fields(s, "FAILURE", 1)?;
            let m = map_field(f.into_iter().next().expect("one"), "FAILURE")?;
            let text = |k: &str| m.get(k).and_then(Pack::as_str).unwrap_or("").to_string();
            let code = if text("neo4j_code").is_empty() {
                text("code")
            } else {
                text("neo4j_code")
            };
            Response::Failure(Failure {
                code,
                message: text("message"),
            })
        }
        tag::IGNORED => {
            fields(s, "IGNORED", 0)?;
            Response::Ignored
        }
        other => return Err(ProtocolError::UnknownMessage(other)),
    })
}

/// Encoders for client messages: each returns one unframed message payload (pass it to
/// [`crate::framing::frame`]). The server's test client, the shell and the future Rust client
/// library all build their requests with these.
pub mod build {
    use super::{Pack, encode, tag};

    /// `HELLO` with a user agent (and the `bolt_agent` map Bolt 5.3+ asks for).
    pub fn hello(user_agent: &str) -> Vec<u8> {
        encode(
            tag::HELLO,
            vec![Pack::map([
                ("user_agent", Pack::str(user_agent)),
                (
                    "bolt_agent",
                    Pack::map([("product", Pack::str(user_agent))]),
                ),
            ])],
        )
    }

    /// `LOGON` with the `basic` scheme.
    pub fn logon_basic(user: &str, password: &str) -> Vec<u8> {
        encode(
            tag::LOGON,
            vec![Pack::map([
                ("scheme", Pack::str("basic")),
                ("principal", Pack::str(user)),
                ("credentials", Pack::str(password)),
            ])],
        )
    }

    /// `LOGOFF`
    pub fn logoff() -> Vec<u8> {
        encode(tag::LOGOFF, vec![])
    }

    /// `RUN query params extra`. `extra` may carry `db` (the graph), `mode`, `tx_timeout`.
    pub fn run(query: &str, params: Pack, extra: Pack) -> Vec<u8> {
        encode(tag::RUN, vec![Pack::str(query), params, extra])
    }

    /// `PULL {n, qid}`; `n = -1` pulls everything, `qid = -1` the latest result.
    pub fn pull(n: i64, qid: i64) -> Vec<u8> {
        encode(
            tag::PULL,
            vec![Pack::map([("n", Pack::Int(n)), ("qid", Pack::Int(qid))])],
        )
    }

    /// `DISCARD {n, qid}`
    pub fn discard(n: i64, qid: i64) -> Vec<u8> {
        encode(
            tag::DISCARD,
            vec![Pack::map([("n", Pack::Int(n)), ("qid", Pack::Int(qid))])],
        )
    }

    /// `BEGIN {extra}`
    pub fn begin(extra: Pack) -> Vec<u8> {
        encode(tag::BEGIN, vec![extra])
    }

    /// `COMMIT`
    pub fn commit() -> Vec<u8> {
        encode(tag::COMMIT, vec![])
    }

    /// `ROLLBACK`
    pub fn rollback() -> Vec<u8> {
        encode(tag::ROLLBACK, vec![])
    }

    /// `RESET`
    pub fn reset() -> Vec<u8> {
        encode(tag::RESET, vec![])
    }

    /// `GOODBYE`
    pub fn goodbye() -> Vec<u8> {
        encode(tag::GOODBYE, vec![])
    }

    /// `ROUTE {context} [] {db}`
    pub fn route(context: Pack, db: Option<&str>) -> Vec<u8> {
        let extra = match db {
            Some(d) => Pack::map([("db", Pack::str(d))]),
            None => Pack::Null,
        };
        encode(tag::ROUTE, vec![context, Pack::List(vec![]), extra])
    }

    /// The `extra` map of `RUN`/`BEGIN` that selects a graph (`select_graph("social")` in a client
    /// maps to Bolt's `db` field) and, optionally, a mode (`"r"` or `"w"`).
    pub fn extra(graph: Option<&str>, mode: Option<&str>) -> Pack {
        let mut v: Vec<(&str, Pack)> = Vec::new();
        if let Some(g) = graph {
            v.push(("db", Pack::str(g)));
        }
        if let Some(m) = mode {
            v.push(("mode", Pack::str(m)));
        }
        Pack::map(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(tag: u8, fields: Vec<Pack>) -> Vec<u8> {
        encode(tag, fields)
    }

    #[test]
    fn every_request_parses() {
        let m = || Pack::Map(vec![]);
        assert_eq!(parse(&msg(tag::RESET, vec![])).unwrap(), Request::Reset);
        assert_eq!(parse(&msg(tag::GOODBYE, vec![])).unwrap(), Request::Goodbye);
        assert_eq!(parse(&msg(tag::COMMIT, vec![])).unwrap(), Request::Commit);
        assert_eq!(
            parse(&msg(tag::ROLLBACK, vec![])).unwrap(),
            Request::Rollback
        );
        assert_eq!(parse(&msg(tag::LOGOFF, vec![])).unwrap(), Request::Logoff);
        assert_eq!(
            parse(&msg(tag::TELEMETRY, vec![m()])).unwrap(),
            Request::Telemetry
        );
        assert!(matches!(
            parse(&msg(tag::HELLO, vec![m()])).unwrap(),
            Request::Hello(_)
        ));
        assert!(matches!(
            parse(&msg(tag::LOGON, vec![m()])).unwrap(),
            Request::Logon(_)
        ));
        assert!(matches!(
            parse(&msg(tag::BEGIN, vec![m()])).unwrap(),
            Request::Begin(_)
        ));
        match parse(&msg(tag::RUN, vec![Pack::str("RETURN 1"), m(), m()])).unwrap() {
            Request::Run { query, .. } => assert_eq!(query, "RETURN 1"),
            other => panic!("{other:?}"),
        }
        let pull = Pack::map([("n", Pack::Int(100)), ("qid", Pack::Int(3))]);
        assert_eq!(
            parse(&msg(tag::PULL, vec![pull])).unwrap(),
            Request::Pull { n: 100, qid: 3 }
        );
        let all = Pack::map([("n", Pack::Int(-1))]);
        assert_eq!(
            parse(&msg(tag::DISCARD, vec![all])).unwrap(),
            Request::Discard { n: -1, qid: -1 }
        );
        match parse(&msg(tag::ROUTE, vec![m(), Pack::List(vec![]), Pack::Null])).unwrap() {
            Request::Route { db, .. } => assert_eq!(db, None),
            other => panic!("{other:?}"),
        }
        match parse(&msg(
            tag::ROUTE,
            vec![m(), Pack::List(vec![]), Pack::map([("db", Pack::str("x"))])],
        ))
        .unwrap()
        {
            Request::Route { db, .. } => assert_eq!(db.as_deref(), Some("x")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn malformed_messages_are_protocol_errors() {
        assert!(matches!(parse(&[0xC0]), Err(ProtocolError::NotAStructure)));
        assert!(matches!(parse(&[0xC4]), Err(ProtocolError::Decode(_))));
        assert!(matches!(
            parse(&msg(0x55, vec![])),
            Err(ProtocolError::UnknownMessage(0x55))
        ));
        assert!(matches!(
            parse(&msg(tag::RUN, vec![])),
            Err(ProtocolError::BadFields(_))
        ));
        assert!(matches!(
            parse(&msg(
                tag::RUN,
                vec![Pack::Int(1), Pack::Map(vec![]), Pack::Map(vec![])]
            )),
            Err(ProtocolError::BadFields(_))
        ));
        assert!(matches!(
            parse(&msg(tag::COMMIT, vec![Pack::Null])),
            Err(ProtocolError::BadFields(_))
        ));
        for n in [0, -2] {
            let bad_n = Pack::map([("n", Pack::Int(n))]);
            assert!(parse(&msg(tag::PULL, vec![bad_n])).is_err(), "n = {n}");
        }
        assert!(parse(&msg(tag::PULL, vec![Pack::map([("qid", Pack::Int(1))])])).is_err());
    }

    #[test]
    fn built_requests_parse_and_responses_round_trip() {
        assert_eq!(parse(&build::reset()).unwrap(), Request::Reset);
        match parse(&build::run(
            "RETURN 1",
            Pack::Map(vec![]),
            build::extra(Some("social"), Some("r")),
        ))
        .unwrap()
        {
            Request::Run { extra, .. } => {
                assert_eq!(extra.get("db").and_then(Pack::as_str), Some("social"));
                assert_eq!(extra.get("mode").and_then(Pack::as_str), Some("r"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parse(&build::pull(10, -1)).unwrap(),
            Request::Pull { n: 10, qid: -1 }
        );
        assert!(matches!(
            parse(&build::route(Pack::Map(vec![]), Some("g"))).unwrap(),
            Request::Route { db: Some(_), .. }
        ));
        assert!(matches!(
            parse_response(&encode(tag::SUCCESS, vec![Pack::Map(vec![])])).unwrap(),
            Response::Success(_)
        ));
        let f = Pack::map([
            ("neo4j_code", Pack::str("Neo.X")),
            ("message", Pack::str("m")),
        ]);
        assert_eq!(
            parse_response(&encode(tag::FAILURE, vec![f])).unwrap(),
            Response::Failure(Failure {
                code: "Neo.X".into(),
                message: "m".into()
            })
        );
        assert_eq!(
            parse_response(&encode(tag::IGNORED, vec![])).unwrap(),
            Response::Ignored
        );
        assert!(parse_response(&encode(tag::RUN, vec![])).is_err());
    }
}
