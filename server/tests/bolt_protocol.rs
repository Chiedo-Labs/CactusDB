//! End-to-end tests of the Bolt server over real sockets.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use cactusdb_server::bolt::message::tag;
use cactusdb_server::client::{BoltClient, ClientError, ClientOptions, proposals};
use cactusdb_server::packstream::{Pack, Structure};
use common::*;

fn int(p: &Pack) -> i64 {
    p.as_int().expect("an integer")
}

fn code(e: &ClientError) -> &str {
    match e {
        ClientError::Failure { code, .. } => code,
        other => panic!("not a failure: {other}"),
    }
}

#[test]
fn legacy_and_manifest_handshakes_negotiate_5_8_and_old_bolt_is_refused() {
    let s = start_server(|_| {});
    for manifest in [false, true] {
        let mut c = BoltClient::connect(
            s.addr,
            &ClientOptions {
                user: RW.0.into(),
                password: RW.1.into(),
                manifest,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(c.minor, 8, "manifest = {manifest}");
        let r = c.run("RETURN 1 AS x", vec![]).unwrap();
        assert_eq!(r.records, vec![vec![Pack::Int(1)]]);
    }
    // a client that stops at 5.6 gets 5.6
    let c = BoltClient::connect(
        s.addr,
        &ClientOptions {
            user: RW.0.into(),
            password: RW.1.into(),
            max_minor: 6,
            manifest: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(c.minor, 6);
    // Bolt 4.4 only: the server answers 0.0
    let mut raw = TcpStream::connect(s.addr).unwrap();
    let mut hello = vec![0x60, 0x60, 0xB0, 0x17, 0, 2, 4, 4];
    hello.extend([0u8; 12]);
    raw.write_all(&hello).unwrap();
    let mut v = [9u8; 4];
    raw.read_exact(&mut v).unwrap();
    assert_eq!(v, [0, 0, 0, 0]);
    let mut rest = Vec::new();
    raw.read_to_end(&mut rest).unwrap();
    // 5.3 only is below the floor
    let mut raw = TcpStream::connect(s.addr).unwrap();
    let mut p = vec![0x60, 0x60, 0xB0, 0x17, 0, 0, 3, 5];
    p.extend([0u8; 12]);
    raw.write_all(&p).unwrap();
    raw.read_exact(&mut v).unwrap();
    assert_eq!(v, [0, 0, 0, 0]);
}

#[test]
fn a_non_bolt_client_is_dropped_without_a_reply() {
    let s = start_server(|_| {});
    let mut raw = TcpStream::connect(s.addr).unwrap();
    raw.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut out = Vec::new();
    let _ = raw.read_to_end(&mut out);
    assert!(out.is_empty());
}

#[test]
fn logon_is_required_and_bad_credentials_end_the_connection() {
    let s = start_server(|_| {});
    // wrong password
    let mut c = BoltClient::connect_unauthenticated(s.addr, &ClientOptions::default()).unwrap();
    let e = c.logon(RW.0, "wrong").unwrap_err();
    assert_eq!(code(&e), "Neo.ClientError.Security.Unauthorized");
    assert!(c.is_closed());
    // RUN before LOGON is a protocol violation
    let mut c = BoltClient::connect_unauthenticated(s.addr, &ClientOptions::default()).unwrap();
    c.send(
        tag::RUN,
        vec![Pack::str("RETURN 1"), Pack::Map(vec![]), Pack::Map(vec![])],
    )
    .unwrap();
    let (t, f) = c.recv().unwrap();
    assert_eq!(t, tag::FAILURE);
    assert_eq!(
        f[0].get("neo4j_code").and_then(Pack::as_str),
        Some("Neo.ClientError.Request.Invalid")
    );
    assert!(c.is_closed());
    // unknown scheme
    let mut c = BoltClient::connect_unauthenticated(s.addr, &ClientOptions::default()).unwrap();
    let e = c
        .request(
            tag::LOGON,
            vec![Pack::map([
                ("scheme", Pack::str("bearer")),
                ("credentials", Pack::str("t")),
            ])],
        )
        .unwrap_err();
    assert_eq!(code(&e), "Neo.ClientError.Security.Unauthorized");
    assert!(
        s.handle()
            .metrics()
            .auth_failure
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 2
    );
}

#[test]
fn repeated_bad_logons_are_rate_limited_per_name() {
    let s = start_server(|c| {
        c.auth.max_failed_attempts = 3;
        c.auth.lockout_secs = 30;
    });
    for _ in 0..3 {
        let mut c = BoltClient::connect_unauthenticated(s.addr, &ClientOptions::default()).unwrap();
        assert_eq!(
            code(&c.logon(RW.0, "bad").unwrap_err()),
            "Neo.ClientError.Security.Unauthorized"
        );
    }
    let mut c = BoltClient::connect_unauthenticated(s.addr, &ClientOptions::default()).unwrap();
    assert_eq!(
        code(&c.logon(RW.0, RW.1).unwrap_err()),
        "Neo.ClientError.Security.AuthenticationRateLimit"
    );
    // other users are unaffected
    s.client(RO);
}

#[test]
fn logoff_returns_to_authentication_and_a_new_logon_changes_the_user() {
    let s = start_server(|_| {});
    let mut c = s.client(RO);
    c.request(tag::LOGOFF, vec![]).unwrap();
    c.send(
        tag::RUN,
        vec![Pack::str("RETURN 1"), Pack::Map(vec![]), Pack::Map(vec![])],
    )
    .unwrap();
    assert_eq!(c.recv().unwrap().0, tag::FAILURE);
    let mut c = s.client(RO);
    c.request(tag::LOGOFF, vec![]).unwrap();
    c.logon(RW.0, RW.1).unwrap();
    c.run("CREATE (:Switched)", vec![]).unwrap();
}

#[test]
fn queries_parameters_and_values_round_trip() {
    let s = start_server(|_| {});
    let mut c = s.client(RW);
    let r = c
        .run(
            "CREATE (a:Person {name: $name, age: $age})-[:KNOWS {since: 2020}]->(b:Person {name: 'Bo'}) RETURN a, b.name AS other",
            vec![("name", Pack::str("Al")), ("age", Pack::Int(41))],
        )
        .unwrap();
    assert_eq!(r.fields, ["a", "other"]);
    let Pack::Struct(node) = &r.records[0][0] else {
        panic!()
    };
    assert_eq!((node.tag, node.fields.len()), (0x4E, 4));
    assert_eq!(node.fields[1], Pack::List(vec![Pack::str("Person")]));
    assert_eq!(node.fields[2].get("name"), Some(&Pack::str("Al")));
    assert_eq!(r.records[0][1], Pack::str("Bo"));
    assert_eq!(r.summary.get("type").and_then(Pack::as_str), Some("w"));
    assert_eq!(
        int(r
            .summary
            .get("stats")
            .unwrap()
            .get("nodes-created")
            .unwrap()),
        2
    );
    assert!(r.summary.get("bookmark").is_some());
    assert_eq!(r.summary.get("db").and_then(Pack::as_str), Some("cactusdb"));

    let r = c
        .run(
            "MATCH p = (:Person {name: 'Al'})-[r:KNOWS]->(:Person) RETURN p, r",
            vec![],
        )
        .unwrap();
    let Pack::Struct(path) = &r.records[0][0] else {
        panic!()
    };
    assert_eq!(path.tag, 0x50);
    let Pack::Struct(rel) = &r.records[0][1] else {
        panic!()
    };
    assert_eq!((rel.tag, rel.fields.len()), (0x52, 8));
    assert_eq!(rel.fields[3], Pack::str("KNOWS"));
    assert_eq!(r.summary.get("type").and_then(Pack::as_str), Some("r"));

    // lists, maps, nulls, floats, big integers
    let r = c
        .run(
            "RETURN $l AS l, $m AS m, $n AS n, $f AS f, $i AS i",
            vec![
                (
                    "l",
                    Pack::List(vec![Pack::Int(1), Pack::str("x"), Pack::Null]),
                ),
                ("m", Pack::map([("k", Pack::Bool(true))])),
                ("n", Pack::Null),
                ("f", Pack::Float(2.5)),
                ("i", Pack::Int(i64::MIN)),
            ],
        )
        .unwrap();
    assert_eq!(
        r.records[0][0],
        Pack::List(vec![Pack::Int(1), Pack::str("x"), Pack::Null])
    );
    assert_eq!(r.records[0][1], Pack::map([("k", Pack::Bool(true))]));
    assert_eq!(r.records[0][2], Pack::Null);
    assert_eq!(r.records[0][3], Pack::Float(2.5));
    assert_eq!(r.records[0][4], Pack::Int(i64::MIN));
}

#[test]
fn temporal_and_point_parameters_round_trip_through_cypher() {
    let s = start_server(|_| {});
    let mut c = s.client(RW);
    let date = Pack::Struct(Structure {
        tag: 0x44,
        fields: vec![Pack::Int(19_000)],
    });
    let r = c
        .run("RETURN $d AS d, $d.year AS y", vec![("d", date.clone())])
        .unwrap();
    assert_eq!(r.records[0][0], date);
    assert_eq!(r.records[0][1], Pack::Int(2022));
    let dt = Pack::Struct(Structure {
        tag: 0x49,
        fields: vec![Pack::Int(1_700_000_000), Pack::Int(5), Pack::Int(3600)],
    });
    let r = c.run("RETURN $t AS t", vec![("t", dt.clone())]).unwrap();
    assert_eq!(r.records[0][0], dt);
    let zoned = Pack::Struct(Structure {
        tag: 0x69,
        fields: vec![
            Pack::Int(1_700_000_000),
            Pack::Int(0),
            Pack::str("Europe/Paris"),
        ],
    });
    let r = c.run("RETURN $t AS t", vec![("t", zoned.clone())]).unwrap();
    assert_eq!(r.records[0][0], zoned);
    let p = Pack::Struct(Structure {
        tag: 0x58,
        fields: vec![Pack::Int(7203), Pack::Float(1.0), Pack::Float(2.0)],
    });
    let r = c.run("RETURN $p AS p", vec![("p", p.clone())]).unwrap();
    assert_eq!(r.records[0][0], p);
    // a parameter that cannot be converted is a client error, and the connection stays usable
    let e = c
        .run("RETURN $b", vec![("b", Pack::Bytes(vec![1]))])
        .unwrap_err();
    assert_eq!(code(&e), "Neo.ClientError.Statement.TypeError");
    assert_eq!(c.run("RETURN 1", vec![]).unwrap().records.len(), 1);
}

#[test]
fn pull_streams_in_batches_and_discard_drops_the_rest() {
    let s = start_server(|_| {});
    let mut c = s.client(RW);
    c.send(
        tag::RUN,
        vec![
            Pack::str("UNWIND range(1, 25) AS i RETURN i"),
            Pack::Map(vec![]),
            Pack::Map(vec![]),
        ],
    )
    .unwrap();
    assert_eq!(c.recv().unwrap().0, tag::SUCCESS);
    let mut seen = Vec::new();
    for expected_more in [true, true, false] {
        c.send(tag::PULL, vec![Pack::map([("n", Pack::Int(10))])])
            .unwrap();
        loop {
            let (t, f) = c.recv().unwrap();
            if t == tag::RECORD {
                let Pack::List(l) = &f[0] else { panic!() };
                seen.push(int(&l[0]));
            } else {
                assert_eq!(t, tag::SUCCESS);
                assert_eq!(f[0].get("has_more"), Some(&Pack::Bool(expected_more)));
                break;
            }
        }
    }
    assert_eq!(seen, (1..=25).collect::<Vec<_>>());
    // DISCARD
    c.send(
        tag::RUN,
        vec![
            Pack::str("UNWIND range(1, 25) AS i RETURN i"),
            Pack::Map(vec![]),
            Pack::Map(vec![]),
        ],
    )
    .unwrap();
    c.expect_success().unwrap();
    c.send(tag::PULL, vec![Pack::map([("n", Pack::Int(2))])])
        .unwrap();
    for _ in 0..2 {
        assert_eq!(c.recv().unwrap().0, tag::RECORD);
    }
    assert_eq!(
        c.expect_success().unwrap().get("has_more"),
        Some(&Pack::Bool(true))
    );
    c.send(tag::DISCARD, vec![Pack::map([("n", Pack::Int(-1))])])
        .unwrap();
    assert_eq!(
        c.expect_success().unwrap().get("has_more"),
        Some(&Pack::Bool(false))
    );
    assert_eq!(
        c.run("RETURN 7", vec![]).unwrap().records[0][0],
        Pack::Int(7)
    );
}

#[test]
fn a_large_result_streams_completely() {
    let s = start_server(|_| {});
    let mut c = s.client(RW);
    let r = c
        .run(
            "UNWIND range(1, 30000) AS i RETURN i, 'row ' + toString(i) AS s",
            vec![],
        )
        .unwrap();
    assert_eq!(r.records.len(), 30_000);
    assert_eq!(r.records[29_999][1], Pack::str("row 30000"));
}

#[test]
fn explicit_transactions_commit_roll_back_and_isolate() {
    let s = start_server(|_| {});
    let mut a = s.client(RW);
    let mut b = s.client(RW);
    a.begin("w").unwrap();
    a.run("CREATE (:Tx {v: 1})", vec![]).unwrap();
    // an uncommitted write is invisible to others
    assert_eq!(
        b.run("MATCH (n:Tx) RETURN count(n) AS c", vec![])
            .unwrap()
            .records[0][0],
        Pack::Int(0)
    );
    // and visible inside
    assert_eq!(
        a.run("MATCH (n:Tx) RETURN count(n) AS c", vec![])
            .unwrap()
            .records[0][0],
        Pack::Int(1)
    );
    let meta = a.commit().unwrap();
    assert!(
        meta.get("bookmark")
            .and_then(Pack::as_str)
            .unwrap()
            .starts_with("cactusdb:")
    );
    assert_eq!(
        b.run("MATCH (n:Tx) RETURN count(n) AS c", vec![])
            .unwrap()
            .records[0][0],
        Pack::Int(1)
    );
    a.begin("w").unwrap();
    a.run("CREATE (:Tx {v: 2})", vec![]).unwrap();
    a.rollback().unwrap();
    assert_eq!(
        b.run("MATCH (n:Tx) RETURN count(n) AS c", vec![])
            .unwrap()
            .records[0][0],
        Pack::Int(1)
    );
    // a read transaction refuses writes
    a.begin("r").unwrap();
    a.send(
        tag::RUN,
        vec![
            Pack::str("CREATE (:Nope)"),
            Pack::Map(vec![]),
            Pack::Map(vec![]),
        ],
    )
    .unwrap();
    let (t, f) = a.recv().unwrap();
    assert_eq!(t, tag::FAILURE);
    assert_eq!(
        f[0].get("neo4j_code").and_then(Pack::as_str),
        Some("Neo.ClientError.General.ReadOnly")
    );
    a.reset().unwrap();
    assert_eq!(
        a.run("MATCH (n:Nope) RETURN count(n) AS c", vec![])
            .unwrap()
            .records[0][0],
        Pack::Int(0)
    );
}

#[test]
fn after_a_failure_messages_are_ignored_until_reset() {
    let s = start_server(|_| {});
    let mut c = s.client(RW);
    c.send(
        tag::RUN,
        vec![Pack::str("RETRUN 1"), Pack::Map(vec![]), Pack::Map(vec![])],
    )
    .unwrap();
    c.send(tag::PULL, vec![Pack::map([("n", Pack::Int(-1))])])
        .unwrap();
    c.send(
        tag::RUN,
        vec![Pack::str("RETURN 1"), Pack::Map(vec![]), Pack::Map(vec![])],
    )
    .unwrap();
    let (t, f) = c.recv().unwrap();
    assert_eq!(t, tag::FAILURE);
    assert_eq!(
        f[0].get("neo4j_code").and_then(Pack::as_str),
        Some("Neo.ClientError.Statement.SyntaxError")
    );
    assert_eq!(f[0].get("gql_status").and_then(Pack::as_str), Some("42001"));
    assert_eq!(c.recv().unwrap().0, tag::IGNORED);
    assert_eq!(c.recv().unwrap().0, tag::IGNORED);
    c.reset().unwrap();
    assert_eq!(
        c.run("RETURN 2", vec![]).unwrap().records[0][0],
        Pack::Int(2)
    );
    // below Bolt 5.7 the code travels in `code`
    let mut old = BoltClient::connect(
        s.addr,
        &ClientOptions {
            user: RW.0.into(),
            password: RW.1.into(),
            max_minor: 6,
            manifest: false,
            ..Default::default()
        },
    )
    .unwrap();
    old.send(
        tag::RUN,
        vec![Pack::str("RETRUN 1"), Pack::Map(vec![]), Pack::Map(vec![])],
    )
    .unwrap();
    let (_, f) = old.recv().unwrap();
    assert!(f[0].get("code").is_some() && f[0].get("neo4j_code").is_none());
}

#[test]
fn messages_in_the_wrong_state_close_the_connection() {
    let s = start_server(|_| {});
    for t in [tag::PULL, tag::COMMIT, tag::ROLLBACK, tag::DISCARD] {
        let mut c = s.client(RW);
        let fields = if t == tag::PULL || t == tag::DISCARD {
            vec![Pack::map([("n", Pack::Int(-1))])]
        } else {
            vec![]
        };
        c.send(t, fields).unwrap();
        let (r, f) = c.recv().unwrap();
        assert_eq!(r, tag::FAILURE, "message 0x{t:02X}");
        assert_eq!(
            f[0].get("neo4j_code").and_then(Pack::as_str),
            Some("Neo.ClientError.Request.Invalid")
        );
        assert!(c.is_closed());
    }
    // BEGIN inside a transaction
    let mut c = s.client(RW);
    c.begin("w").unwrap();
    c.send(tag::BEGIN, vec![Pack::Map(vec![])]).unwrap();
    assert_eq!(c.recv().unwrap().0, tag::FAILURE);
    assert!(c.is_closed());
}

#[test]
fn malformed_traffic_never_crashes_the_server() {
    let s = start_server(|_| {});
    let payloads: Vec<Vec<u8>> = vec![
        vec![0xC4],                               // invalid marker
        vec![0xB1, 0x10],                         // RUN with a missing field
        vec![0xB3, 0x10, 0xC0, 0xA0, 0xA0],       // query is not a string
        vec![0xD6, 0xFF, 0xFF, 0xFF, 0xFF],       // list claiming 4 billion elements
        vec![0x91; 5000],                         // nesting bomb
        vec![0xB1, 0x55, 0xA0],                   // unknown message
        vec![0xA0],                               // not a structure
        vec![0xB1, 0x3F, 0xA1, 0x81, b'n', 0x00], // PULL n = 0
    ];
    for p in payloads {
        let mut c = s.client(RW);
        c.send_bytes(&p).unwrap();
        let (t, _) = c.recv().unwrap();
        assert_eq!(t, tag::FAILURE, "{p:02X?}");
        assert!(c.is_closed());
    }
    // raw garbage after a valid handshake: bad chunk framing, truncated chunk, then close
    for junk in [
        vec![0xFF; 100],
        vec![0x00, 0x10, 0x01],
        vec![0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    ] {
        let mut c = s.client(RW);
        c.send_raw(&junk).unwrap();
        c.send_raw(&[]).unwrap();
        drop(c);
    }
    // the server is still healthy
    assert_eq!(
        s.client(RW).run("RETURN 1", vec![]).unwrap().records.len(),
        1
    );
}

#[test]
fn an_oversized_message_is_refused() {
    let s = start_server(|c| c.server.max_message_bytes = 4096);
    let mut c = s.client(RW);
    let big = "x".repeat(10_000);
    let _ = c.send(
        tag::RUN,
        vec![
            Pack::str(format!("RETURN '{big}'")),
            Pack::Map(vec![]),
            Pack::Map(vec![]),
        ],
    );
    assert!(c.is_closed());
    assert_eq!(
        s.client(RW).run("RETURN 1", vec![]).unwrap().records.len(),
        1
    );
}

#[test]
fn roles_are_enforced_on_every_path() {
    let s = start_server(|_| {});
    let mut ro = s.client(RO);
    assert_eq!(ro.run("RETURN 1", vec![]).unwrap().records.len(), 1);
    // autocommit write
    let e = ro.run("CREATE (:X)", vec![]).unwrap_err();
    assert_eq!(code(&e), "Neo.ClientError.Security.Forbidden");
    // write-mode transaction
    ro.begin("w").unwrap();
    ro.send(
        tag::RUN,
        vec![
            Pack::str("CREATE (:X)"),
            Pack::Map(vec![]),
            Pack::Map(vec![]),
        ],
    )
    .unwrap();
    let (t, f) = ro.recv().unwrap();
    assert_eq!(t, tag::FAILURE);
    assert_eq!(
        f[0].get("neo4j_code").and_then(Pack::as_str),
        Some("Neo.ClientError.Security.Forbidden")
    );
    ro.reset().unwrap();
    // reads in a transaction are fine, and the read-only user never took the write latch
    ro.begin("w").unwrap();
    assert_eq!(
        ro.run("MATCH (n) RETURN count(n) AS c", vec![])
            .unwrap()
            .records[0][0],
        Pack::Int(0)
    );
    ro.commit().unwrap();
    let mut rw = s.client(RW);
    rw.run("CREATE (:X)", vec![]).unwrap();
    assert_eq!(
        ro.run("MATCH (n:X) RETURN count(n) AS c", vec![])
            .unwrap()
            .records[0][0],
        Pack::Int(1)
    );
    // a read-write user in read mode cannot write either
    let e = rw
        .run_with("CREATE (:Y)", vec![], Pack::map([("mode", Pack::str("r"))]))
        .unwrap_err();
    assert_eq!(code(&e), "Neo.ClientError.General.ReadOnly");
}

#[test]
fn other_databases_and_impersonation_are_refused() {
    let s = start_server(|_| {});
    let mut c = s.client(RW);
    let e = c
        .run_with("RETURN 1", vec![], Pack::map([("db", Pack::str("other"))]))
        .unwrap_err();
    assert_eq!(code(&e), "Neo.ClientError.Database.DatabaseNotFound");
    c.run_with(
        "RETURN 1",
        vec![],
        Pack::map([("db", Pack::str("cactusdb"))]),
    )
    .unwrap();
    let e = c
        .run_with(
            "RETURN 1",
            vec![],
            Pack::map([("imp_user", Pack::str("admin"))]),
        )
        .unwrap_err();
    assert_eq!(code(&e), "Neo.ClientError.Security.Forbidden");
}

#[test]
fn route_returns_a_single_server_table() {
    let s = start_server(|c| c.server.advertised_address = "db.example:7687".into());
    let mut c = s.client(RW);
    let m = c
        .request(
            tag::ROUTE,
            vec![Pack::Map(vec![]), Pack::List(vec![]), Pack::Null],
        )
        .unwrap();
    let rt = m.get("rt").unwrap();
    assert_eq!(rt.get("db").and_then(Pack::as_str), Some("cactusdb"));
    let servers = rt.get("servers").and_then(Pack::as_list).unwrap();
    let roles: Vec<_> = servers
        .iter()
        .map(|s| s.get("role").and_then(Pack::as_str).unwrap())
        .collect();
    assert_eq!(roles, ["WRITE", "READ", "ROUTE"]);
    assert_eq!(
        servers[0].get("addresses"),
        Some(&Pack::List(vec![Pack::str("db.example:7687")]))
    );
    let e = c
        .request(
            tag::ROUTE,
            vec![Pack::Map(vec![]), Pack::List(vec![]), Pack::str("nope")],
        )
        .unwrap_err();
    assert_eq!(code(&e), "Neo.ClientError.Database.DatabaseNotFound");
}

#[test]
fn a_transaction_timeout_rolls_back_and_reports_a_client_error() {
    let s = start_server(|_| {});
    let mut c = s.client(RW);
    c.request(
        tag::BEGIN,
        vec![Pack::map([("tx_timeout", Pack::Int(150))])],
    )
    .unwrap();
    c.run("CREATE (:Slow)", vec![]).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    c.send(
        tag::RUN,
        vec![
            Pack::str("CREATE (:Slow)"),
            Pack::Map(vec![]),
            Pack::Map(vec![]),
        ],
    )
    .unwrap();
    let (t, f) = c.recv().unwrap();
    assert_eq!(t, tag::FAILURE);
    assert_eq!(
        f[0].get("neo4j_code").and_then(Pack::as_str),
        Some("Neo.ClientError.Transaction.TransactionTimedOut")
    );
    c.reset().unwrap();
    assert_eq!(
        s.client(RW)
            .run("MATCH (n:Slow) RETURN count(n) AS c", vec![])
            .unwrap()
            .records[0][0],
        Pack::Int(0)
    );
}

#[test]
fn a_dropped_connection_rolls_back_and_frees_the_write_latch() {
    let s = start_server(|_| {});
    let mut a = s.client(RW);
    a.begin("w").unwrap();
    a.run("CREATE (:Gone)", vec![]).unwrap();
    drop(a); // no COMMIT, no GOODBYE
    let started = Instant::now();
    let mut b = s.client(RW);
    b.run("CREATE (:Next)", vec![]).unwrap(); // would block on the latch if it were still held
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        b.run("MATCH (n:Gone) RETURN count(n) AS c", vec![])
            .unwrap()
            .records[0][0],
        Pack::Int(0)
    );
}

#[test]
fn writers_queue_behind_an_open_transaction_and_a_full_queue_is_a_transient_error() {
    let s = start_server(|c| {
        c.engine.max_queued_writers = 1;
        c.engine.write_acquire_timeout_secs = 2;
    });
    let mut holder = s.client(RW);
    holder.begin("w").unwrap();
    let addr = s.addr;
    let waiter = std::thread::spawn(move || {
        let mut c = BoltClient::connect(
            addr,
            &ClientOptions {
                user: RW.0.into(),
                password: RW.1.into(),
                ..Default::default()
            },
        )
        .unwrap();
        c.run("CREATE (:Queued)", vec![]).unwrap()
    });
    std::thread::sleep(Duration::from_millis(400));
    let mut third = s.client(RW);
    let e = third.run("CREATE (:Rejected)", vec![]).unwrap_err();
    assert!(code(&e).starts_with("Neo.TransientError."), "{e}");
    holder.commit().unwrap();
    waiter.join().unwrap();
    assert_eq!(
        s.client(RO)
            .run("MATCH (n:Queued) RETURN count(n) AS c", vec![])
            .unwrap()
            .records[0][0],
        Pack::Int(1)
    );
}

#[test]
fn many_concurrent_clients_read_and_write_consistently() {
    let s = start_server(|_| {});
    let addr = s.addr;
    let threads: Vec<_> = (0..8)
        .map(|t| {
            std::thread::spawn(move || {
                let mut c = BoltClient::connect(
                    addr,
                    &ClientOptions {
                        user: RW.0.into(),
                        password: RW.1.into(),
                        ..Default::default()
                    },
                )
                .unwrap();
                for i in 0..25 {
                    c.run(
                        "CREATE (:C {t: $t, i: $i})",
                        vec![("t", Pack::Int(t)), ("i", Pack::Int(i))],
                    )
                    .unwrap();
                    let n = int(&c
                        .run("MATCH (n:C) RETURN count(n) AS c", vec![])
                        .unwrap()
                        .records[0][0]);
                    assert!(n > i);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(
        s.client(RO)
            .run("MATCH (n:C) RETURN count(n) AS c", vec![])
            .unwrap()
            .records[0][0],
        Pack::Int(200)
    );
}

#[test]
fn the_connection_limit_refuses_the_excess_and_recovers() {
    let s = start_server(|c| c.server.max_connections = 2);
    let a = s.client(RW);
    let b = s.client(RW);
    // the third connection is closed at once, before the handshake completes
    let mut raw = TcpStream::connect(s.addr).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let _ = raw.write_all(&proposals(8, false));
    let mut buf = [0u8; 4];
    assert!(raw.read_exact(&mut buf).is_err());
    assert!(
        s.handle()
            .metrics()
            .connections_rejected
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 1
    );
    a.goodbye();
    let deadline = Instant::now() + Duration::from_secs(5);
    while s.handle().active_connections() > 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut c = s.client(RW);
    assert_eq!(c.run("RETURN 1", vec![]).unwrap().records.len(), 1);
    drop(b);
}

#[test]
fn slow_and_idle_clients_are_dropped() {
    let s = start_server(|c| {
        c.server.message_timeout_secs = 1;
        c.server.idle_timeout_secs = 1;
        c.server.handshake_timeout_secs = 1;
    });
    // a client that never finishes the handshake
    let mut raw = TcpStream::connect(s.addr).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
    raw.write_all(&[0x60, 0x60, 0xB0]).unwrap();
    let mut b = [0u8; 1];
    assert!(matches!(raw.read(&mut b), Ok(0) | Err(_)));
    // a client that starts a message and stalls
    let mut c = s.client(RW);
    c.send_raw(&[0x00, 0x40, 0xB3, 0x10]).unwrap();
    let t = Instant::now();
    assert!(c.is_closed());
    assert!(t.elapsed() < Duration::from_secs(8));
    // an idle logged-on client
    let mut c = s.client(RW);
    let t = Instant::now();
    assert!(c.is_closed());
    assert!(t.elapsed() < Duration::from_secs(8));
    // a client that connects and says HELLO but never logs on
    let mut c = BoltClient::connect_unauthenticated(s.addr, &ClientOptions::default()).unwrap();
    assert!(c.is_closed());
}

#[test]
fn graceful_shutdown_lets_an_idle_session_end_and_refuses_new_connections() {
    let mut s = start_server(|_| {});
    let addr = s.addr;
    let mut c = s.client(RW);
    c.run("CREATE (:Before)", vec![]).unwrap();
    s.stop();
    assert!(c.is_closed(), "the open session is closed at shutdown");
    assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err());
}

#[test]
fn telemetry_and_extra_hello_fields_are_accepted() {
    let s = start_server(|_| {});
    let mut c = BoltClient::connect_raw(s.addr, &ClientOptions::default()).unwrap();
    c.request(
        tag::HELLO,
        vec![Pack::map([
            ("user_agent", Pack::str("neo4j-python/6.0")),
            (
                "bolt_agent",
                Pack::map([("product", Pack::str("x")), ("platform", Pack::str("y"))]),
            ),
            ("routing", Pack::Map(vec![])),
            ("notifications_minimum_severity", Pack::str("WARNING")),
            (
                "notifications_disabled_classifications",
                Pack::List(vec![Pack::str("HINT")]),
            ),
        ])],
    )
    .unwrap();
    c.logon(RW.0, RW.1).unwrap();
    c.request(tag::TELEMETRY, vec![Pack::map([("api", Pack::Int(1))])])
        .unwrap();
    c.run("RETURN 1", vec![]).unwrap();
}

#[test]
fn schema_commands_need_admin_and_explain_and_profile_reach_the_summary() {
    let s = start_server(|_| {});
    let mut admin = s.client(ADMIN);
    let mut rw = s.client(RW);
    let mut ro = s.client(RO);

    // Only the administrator changes the schema.
    let e = rw
        .run("CREATE INDEX FOR (n:Person) ON (n.id)", vec![])
        .unwrap_err();
    assert_eq!(code(&e), "Neo.ClientError.Security.Forbidden");
    let e = ro
        .run(
            "CREATE CONSTRAINT FOR (n:Person) REQUIRE n.id IS UNIQUE",
            vec![],
        )
        .unwrap_err();
    assert_eq!(code(&e), "Neo.ClientError.Security.Forbidden");
    let r = admin
        .run("CREATE INDEX FOR (n:Person) ON (n.id)", vec![])
        .unwrap();
    assert_eq!(r.summary.get("type").and_then(Pack::as_str), Some("s"));
    let stats = r.summary.get("stats").expect("schema counters");
    assert_eq!(stats.get("indexes-added"), Some(&Pack::Int(1)));
    admin
        .run(
            "CREATE CONSTRAINT FOR (n:Person) REQUIRE n.email IS UNIQUE",
            vec![],
        )
        .unwrap();

    // Everyone may look.
    let shown = ro.run("SHOW INDEXES", vec![]).unwrap();
    assert_eq!(shown.records.len(), 2);
    assert_eq!(shown.fields[0], "name");

    // Constraint violations carry the schema error code.
    rw.run("CREATE (:Person {id: 1, email: 'a@x'})", vec![])
        .unwrap();
    let e = rw
        .run("CREATE (:Person {id: 2, email: 'a@x'})", vec![])
        .unwrap_err();
    assert_eq!(
        code(&e),
        "Neo.ClientError.Schema.ConstraintValidationFailed"
    );
    let e = admin
        .run("CREATE INDEX FOR (n:Person) ON (n.id)", vec![])
        .unwrap_err();
    assert_eq!(
        code(&e),
        "Neo.ClientError.Schema.EquivalentSchemaRuleAlreadyExists"
    );

    // EXPLAIN: no records, a plan in the summary.
    let r = ro
        .run("EXPLAIN MATCH (n:Person) WHERE n.id = 1 RETURN n", vec![])
        .unwrap();
    assert!(r.records.is_empty());
    let plan = r.summary.get("plan").expect("a plan");
    assert!(plan.get("operatorType").is_some());
    assert!(
        plan.get("args")
            .and_then(|a| a.get("EstimatedRows"))
            .is_some()
    );
    assert!(plan.get("children").is_some());
    assert!(r.summary.get("profile").is_none());

    // PROFILE: the records and a profile with the counters.
    let r = ro
        .run(
            "PROFILE MATCH (n:Person) WHERE n.id = 1 RETURN n.email",
            vec![],
        )
        .unwrap();
    assert_eq!(r.records.len(), 1);
    let profile = r.summary.get("profile").expect("a profile");
    assert_eq!(
        profile.get("args").and_then(|a| a.get("Rows")),
        Some(&Pack::Int(1))
    );
    assert!(profile.get("args").and_then(|a| a.get("DbHits")).is_some());
}
