//! Named graphs over Bolt. A client's `select_graph("social")` is Bolt's `db` field.

mod common;

use std::sync::mpsc;
use std::time::{Duration, Instant};

use cactusdb_graph::{Config as EngineConfig, Graphs};
use cactusdb_server::client::{BoltClient, ClientError};
use cactusdb_server::packstream::Pack;
use cactusdb_server::start_with_graphs;
use common::*;

fn code(e: ClientError) -> String {
    match e {
        ClientError::Failure { code, .. } => code,
        other => panic!("not a failure: {other:?}"),
    }
}

fn count(c: &mut BoltClient, label: &str) -> i64 {
    let r = c
        .run(&format!("MATCH (n:{label}) RETURN count(n) AS c"), vec![])
        .unwrap();
    match r.records[0][0] {
        Pack::Int(i) => i,
        ref other => panic!("{other:?}"),
    }
}

fn graph_names(c: &mut BoltClient) -> Vec<String> {
    c.run("SHOW GRAPHS", vec![])
        .unwrap()
        .records
        .iter()
        .map(|r| r[0].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn the_db_field_selects_the_graph_and_graphs_are_isolated() {
    let s = start_server(|_| {});
    let mut admin = s.client(ADMIN);
    admin.run("CREATE GRAPH social", vec![]).unwrap();
    admin.run("CREATE GRAPH roads", vec![]).unwrap();
    assert_eq!(graph_names(&mut admin), ["cactusdb", "roads", "social"]);

    let mut social = s.client(RW);
    social.select_graph("social");
    let r = social
        .run("CREATE (:P {name: 'Ann'}), (:P {name: 'Bob'})", vec![])
        .unwrap();
    assert_eq!(r.summary.get("db").and_then(Pack::as_str), Some("social"));
    let mut roads = s.client(RW);
    roads.select_graph("Roads"); // case-insensitive
    roads.run("CREATE (:Junction)", vec![]).unwrap();
    let mut default = s.client(RW);

    assert_eq!(count(&mut social, "P"), 2);
    assert_eq!(count(&mut social, "Junction"), 0);
    assert_eq!(count(&mut roads, "Junction"), 1);
    assert_eq!(count(&mut roads, "P"), 0);
    assert_eq!(count(&mut default, "P"), 0);
    let r = default.run("RETURN 1", vec![]).unwrap();
    assert_eq!(r.summary.get("db").and_then(Pack::as_str), Some("cactusdb"));
}

#[test]
fn an_unknown_graph_is_database_not_found() {
    let s = start_server(|_| {});
    let mut c = s.client(RW);
    c.select_graph("nope");
    let e = c.run("RETURN 1", vec![]).unwrap_err();
    assert_eq!(code(e), "Neo.ClientError.Database.DatabaseNotFound");
    // the connection is usable again on a graph that exists
    c.select_graph("cactusdb");
    c.run("RETURN 1", vec![]).unwrap();
    // an invalid name is the same error, not a crash
    c.select_graph("bad name/..");
    assert_eq!(
        code(c.run("RETURN 1", vec![]).unwrap_err()),
        "Neo.ClientError.Database.DatabaseNotFound"
    );
}

#[test]
fn only_administrators_create_and_drop_graphs() {
    let s = start_server(|_| {});
    let mut rw = s.client(RW);
    for q in ["CREATE GRAPH x", "DROP GRAPH cactusdb"] {
        assert_eq!(
            code(rw.run(q, vec![]).unwrap_err()),
            "Neo.ClientError.Security.Forbidden",
            "{q}"
        );
    }
    // anyone may list them
    assert_eq!(graph_names(&mut rw), ["cactusdb"]);
    let mut ro = s.client(RO);
    assert_eq!(graph_names(&mut ro), ["cactusdb"]);

    let mut admin = s.client(ADMIN);
    admin.run("CREATE GRAPH x", vec![]).unwrap();
    assert_eq!(
        code(admin.run("CREATE GRAPH X", vec![]).unwrap_err()),
        "Neo.ClientError.Database.ExistingDatabaseFound"
    );
    admin.run("CREATE GRAPH x IF NOT EXISTS", vec![]).unwrap();
    assert!(
        admin.run("DROP GRAPH cactusdb", vec![]).is_err(),
        "the default graph stays"
    );
    admin.run("DROP GRAPH x", vec![]).unwrap();
    assert_eq!(
        code(admin.run("DROP GRAPH x", vec![]).unwrap_err()),
        "Neo.ClientError.Database.DatabaseNotFound"
    );
    admin.run("DROP GRAPH x IF EXISTS", vec![]).unwrap();
    assert!(admin.run("CREATE GRAPH", vec![]).is_err());
    assert!(admin.run("CREATE GRAPH system", vec![]).is_err());
}

#[test]
fn graph_commands_are_refused_inside_a_transaction_and_neo4j_spellings_work() {
    let s = start_server(|_| {});
    let mut admin = s.client(ADMIN);
    admin.run("CREATE DATABASE alias", vec![]).unwrap();
    assert_eq!(graph_names(&mut admin), ["alias", "cactusdb"]);
    admin.begin("w").unwrap();
    // inside a transaction the text goes to the Cypher parser, which does not know it
    assert!(admin.run("CREATE GRAPH inside", vec![]).is_err());
    admin.reset().unwrap();
    admin.run("DROP DATABASE alias", vec![]).unwrap();
}

#[test]
fn auto_create_makes_a_graph_on_the_first_read_write_use_only() {
    let s = start_server(|c| c.graphs.auto_create = true);
    let mut ro = s.client(RO);
    ro.select_graph("fresh");
    assert_eq!(
        code(ro.run("RETURN 1", vec![]).unwrap_err()),
        "Neo.ClientError.Database.DatabaseNotFound",
        "a read-only user never creates graphs"
    );
    let mut rw = s.client(RW);
    rw.select_graph("fresh");
    rw.run_with("RETURN 1", vec![], Pack::map([("mode", Pack::str("r"))]))
        .unwrap_err();
    rw.run("CREATE (:Hello)", vec![]).unwrap();
    assert_eq!(count(&mut rw, "Hello"), 1);
    let mut admin = s.client(ADMIN);
    assert_eq!(graph_names(&mut admin), ["cactusdb", "fresh"]);
}

#[test]
fn graph_limit_is_enforced() {
    let s = start_server(|c| {
        c.graphs.max_graphs = 2;
        c.graphs.auto_create = true;
    });
    let mut admin = s.client(ADMIN);
    admin.run("CREATE GRAPH one", vec![]).unwrap();
    assert!(admin.run("CREATE GRAPH two", vec![]).is_err());
    let mut rw = s.client(RW);
    rw.select_graph("three");
    assert!(rw.run("CREATE (:X)", vec![]).is_err());
}

#[test]
fn transactions_belong_to_one_graph() {
    let s = start_server(|_| {});
    let mut admin = s.client(ADMIN);
    admin.run("CREATE GRAPH a", vec![]).unwrap();
    admin.run("CREATE GRAPH b", vec![]).unwrap();
    let mut c = s.client(RW);
    c.select_graph("a");
    c.begin("w").unwrap();
    c.run("CREATE (:T)", vec![]).unwrap();
    c.commit().unwrap();
    c.begin("w").unwrap();
    c.run("CREATE (:T)", vec![]).unwrap();
    c.rollback().unwrap();
    c.select_graph("b");
    assert_eq!(count(&mut c, "T"), 0);
    c.select_graph("a");
    assert_eq!(count(&mut c, "T"), 1);
    let meta = {
        c.begin("w").unwrap();
        c.run("CREATE (:T)", vec![]).unwrap();
        c.commit().unwrap()
    };
    assert!(
        meta.get("bookmark")
            .and_then(Pack::as_str)
            .unwrap()
            .starts_with("cactusdb:a:")
    );
}

#[test]
fn a_busy_writer_on_one_graph_does_not_block_another_graph() {
    let s = start_server(|_| {});
    let mut admin = s.client(ADMIN);
    admin.run("CREATE GRAPH a", vec![]).unwrap();
    admin.run("CREATE GRAPH b", vec![]).unwrap();

    let mut holder = s.client(RW);
    holder.select_graph("a");
    holder.begin("w").unwrap();
    holder.run("CREATE (:Held)", vec![]).unwrap(); // graph a's write latch is held

    let mut other = s.client(RW);
    other.select_graph("b");
    let t = Instant::now();
    other.run("CREATE (:Free)", vec![]).unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "graph b must not wait for graph a"
    );

    let addr = s.addr;
    let (tx, rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let mut c = BoltClient::connect(
            addr,
            &cactusdb_server::client::ClientOptions {
                user: RW.0.into(),
                password: RW.1.into(),
                ..Default::default()
            },
        )
        .unwrap();
        c.select_graph("a");
        c.run("CREATE (:Waiting)", vec![]).unwrap();
        tx.send(()).unwrap();
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(400)).is_err(),
        "same graph: must wait"
    );
    holder.commit().unwrap();
    rx.recv_timeout(Duration::from_secs(10))
        .expect("proceeds after the holder commits");
    waiter.join().unwrap();
}

#[test]
fn a_dropped_graph_fails_cleanly_for_connected_clients() {
    let s = start_server(|_| {});
    let mut admin = s.client(ADMIN);
    admin.run("CREATE GRAPH gone", vec![]).unwrap();
    let mut c = s.client(RW);
    c.select_graph("gone");
    c.run("CREATE (:N)", vec![]).unwrap();
    admin.run("DROP GRAPH gone", vec![]).unwrap();
    assert_eq!(
        code(c.run("RETURN 1", vec![]).unwrap_err()),
        "Neo.ClientError.Database.DatabaseNotFound"
    );
}

#[test]
fn a_transaction_open_on_a_dropped_graph_cannot_commit() {
    let s = start_server(|_| {});
    let mut admin = s.client(ADMIN);
    admin.run("CREATE GRAPH doomed", vec![]).unwrap();
    let mut c = s.client(RW);
    c.select_graph("doomed");
    c.begin("w").unwrap();
    c.run("CREATE (:N)", vec![]).unwrap();
    // the drop must not hang on the open transaction's latch
    admin.run("DROP GRAPH doomed", vec![]).unwrap();
    let e = c.commit().unwrap_err();
    assert!(matches!(e, ClientError::Failure { .. }), "{e:?}");
}

#[test]
fn route_answers_for_known_graphs_only() {
    let s = start_server(|_| {});
    let mut c = s.client(RW);
    c.send(
        0x66,
        vec![
            Pack::Map(vec![]),
            Pack::List(vec![]),
            Pack::map([("db", Pack::str("cactusdb"))]),
        ],
    )
    .unwrap();
    let ok = c.expect_success().unwrap();
    assert_eq!(
        ok.get("rt")
            .and_then(|r| r.get("db"))
            .and_then(Pack::as_str),
        Some("cactusdb")
    );
    c.send(
        0x66,
        vec![
            Pack::Map(vec![]),
            Pack::List(vec![]),
            Pack::map([("db", Pack::str("nope"))]),
        ],
    )
    .unwrap();
    assert_eq!(
        code(c.expect_success().unwrap_err()),
        "Neo.ClientError.Database.DatabaseNotFound"
    );
}

#[test]
fn metrics_and_the_admin_endpoints_are_per_graph() {
    let s = start_server(|_| {});
    let mut admin = s.client(ADMIN);
    admin.run("CREATE GRAPH social", vec![]).unwrap();
    let mut c = s.client(RW);
    c.select_graph("social");
    c.run("CREATE (:P)", vec![]).unwrap();
    let (_, body) = http(s.ops(), "GET", "/metrics", None);
    for needle in [
        "cactusdb_graphs 2",
        "cactusdb_graph_nodes{graph=\"social\"} 1",
        "cactusdb_graph_nodes{graph=\"cactusdb\"} 0",
        "cactusdb_pinned_snapshots{graph=\"social\"} 0",
        "cactusdb_graphs_created_total 1",
        "cactusdb_dev_mode 0",
    ] {
        assert!(body.contains(needle), "missing `{needle}` in:\n{body}");
    }
    assert_eq!(
        http(s.ops(), "GET", "/admin/graphs", None).0,
        "HTTP/1.1 401 Unauthorized"
    );
    let (st, list) = http(s.ops(), "GET", "/admin/graphs", Some(ADMIN));
    assert_eq!(st, "HTTP/1.1 200 OK");
    assert!(
        list.contains("\"name\":\"social\"") && list.contains("\"default\":true"),
        "{list}"
    );
    // checkpoints on an in-memory graph are refused, but the graph is found
    let (st, _) = http(
        s.ops(),
        "POST",
        "/admin/checkpoint?graph=social",
        Some(ADMIN),
    );
    assert_eq!(st, "HTTP/1.1 409 Conflict");
    let (st, _) = http(
        s.ops(),
        "POST",
        "/admin/checkpoint?graph=missing",
        Some(ADMIN),
    );
    assert_eq!(st, "HTTP/1.1 404 Not Found");
}

#[test]
fn durable_graphs_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let users = dir.path().join("users.json");
    write_users(&users);
    let make = || {
        let mut cfg = base_config(dir.path());
        cfg.server.data_dir = data.display().to_string();
        cfg.auth.users_file = users.display().to_string();
        cfg
    };
    {
        let cfg = make();
        let graphs = Graphs::open(&data, cfg.engine_config(), cfg.graphs_config()).unwrap();
        let h = start_with_graphs(cfg, graphs).unwrap();
        let o = cactusdb_server::client::ClientOptions {
            user: ADMIN.0.into(),
            password: ADMIN.1.into(),
            ..Default::default()
        };
        let mut c = BoltClient::connect(h.bolt_addr, &o).unwrap();
        c.run("CREATE GRAPH social", vec![]).unwrap();
        c.select_graph("social");
        c.run("CREATE (:P {n: 1}), (:P {n: 2})", vec![]).unwrap();
        drop(c);
        h.shutdown(); // checkpoints every graph
    }
    let cfg = make();
    let graphs = Graphs::open(&data, cfg.engine_config(), cfg.graphs_config()).unwrap();
    let h = start_with_graphs(cfg, graphs).unwrap();
    let o = cactusdb_server::client::ClientOptions {
        user: ADMIN.0.into(),
        password: ADMIN.1.into(),
        ..Default::default()
    };
    let mut c = BoltClient::connect(h.bolt_addr, &o).unwrap();
    assert_eq!(graph_names(&mut c), ["cactusdb", "social"]);
    c.select_graph("social");
    assert_eq!(count(&mut c, "P"), 2);
    drop(c);
    h.shutdown();
    let _ = EngineConfig::default();
}

#[test]
fn a_reader_killed_by_the_memory_policy_gets_a_retryable_error() {
    let s = start_server(|c| c.engine.read_snapshot_max_age_secs = 1);
    let mut c = s.client(RW);
    c.begin("r").unwrap();
    c.run("RETURN 1", vec![]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let err = loop {
        std::thread::sleep(Duration::from_millis(300));
        match c.run("RETURN 1", vec![]) {
            Err(e) => break e,
            Ok(_) if Instant::now() < deadline => {}
            Ok(_) => panic!("the old snapshot was never killed"),
        }
    };
    assert_eq!(code(err), "Neo.TransientError.Transaction.Terminated");
    c.reset().unwrap();
    // a new transaction works, and the metric shows the kill
    c.begin("r").unwrap();
    c.run("RETURN 1", vec![]).unwrap();
    c.commit().unwrap();
    let (_, body) = http(s.ops(), "GET", "/metrics", None);
    assert!(
        body.contains("cactusdb_snapshots_killed_total{graph=\"cactusdb\"} 1"),
        "{body}"
    );
}
