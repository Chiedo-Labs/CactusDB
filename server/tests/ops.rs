//! The operations endpoint: health, metrics and administration.

mod common;

use common::*;

#[test]
fn health_readiness_and_unknown_paths() {
    let s = start_server(|_| {});
    assert_eq!(http(s.ops(), "GET", "/healthz", None).0, "HTTP/1.1 200 OK");
    let (st, body) = http(s.ops(), "GET", "/readyz", None);
    assert_eq!(st, "HTTP/1.1 200 OK");
    assert!(body.contains("ready"));
    assert_eq!(
        http(s.ops(), "GET", "/nope", None).0,
        "HTTP/1.1 404 Not Found"
    );
    assert_eq!(
        http(s.ops(), "POST", "/healthz", None).0,
        "HTTP/1.1 405 Method Not Allowed"
    );
}

#[test]
fn metrics_reflect_traffic() {
    let s = start_server(|_| {});
    let mut c = s.client(RW);
    c.run("CREATE (:M)", vec![]).unwrap();
    c.run("MATCH (n:M) RETURN n", vec![]).unwrap();
    let _ = c.run("RETRUN 1", vec![]);
    let (st, body) = http(s.ops(), "GET", "/metrics", None);
    assert_eq!(st, "HTTP/1.1 200 OK");
    for needle in [
        "cactusdb_connections_active 1",
        "cactusdb_auth_success_total 1",
        "cactusdb_queries_total{outcome=\"ok\"} 2",
        "cactusdb_queries_total{outcome=\"client_error\"} 1",
        "cactusdb_messages_total{message=\"RUN\"} 3",
        "cactusdb_graph_nodes{graph=\"cactusdb\"} 1",
        "cactusdb_query_duration_seconds_count 3",
        "cactusdb_commits_total{graph=\"cactusdb\"} 1",
    ] {
        assert!(body.contains(needle), "missing `{needle}` in:\n{body}");
    }
    drop(c);
}

#[test]
fn metrics_can_be_switched_off() {
    let s = start_server(|c| c.ops.metrics = false);
    assert_eq!(
        http(s.ops(), "GET", "/metrics", None).0,
        "HTTP/1.1 404 Not Found"
    );
}

#[test]
fn admin_endpoints_need_the_admin_role() {
    let s = start_server(|_| {});
    assert_eq!(
        http(s.ops(), "POST", "/admin/reload", None).0,
        "HTTP/1.1 401 Unauthorized"
    );
    assert_eq!(
        http(s.ops(), "POST", "/admin/reload", Some((ADMIN.0, "wrong"))).0,
        "HTTP/1.1 401 Unauthorized"
    );
    assert_eq!(
        http(s.ops(), "POST", "/admin/reload", Some(RW)).0,
        "HTTP/1.1 403 Forbidden"
    );
    assert_eq!(
        http(s.ops(), "POST", "/admin/reload", Some(RO)).0,
        "HTTP/1.1 403 Forbidden"
    );
    let (st, body) = http(s.ops(), "POST", "/admin/reload", Some(ADMIN));
    assert_eq!(st, "HTTP/1.1 200 OK");
    assert!(body.contains("\"users\":3"), "{body}");
    assert_eq!(
        http(s.ops(), "GET", "/admin/reload", Some(ADMIN)).0,
        "HTTP/1.1 405 Method Not Allowed"
    );
}

#[test]
fn checkpoint_works_on_a_durable_database_and_is_refused_in_memory() {
    let s = start_server(|_| {});
    assert_eq!(
        http(s.ops(), "POST", "/admin/checkpoint", Some(ADMIN)).0,
        "HTTP/1.1 409 Conflict"
    );

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let users = dir.path().join("users.json");
    write_users(&users);
    let mut cfg = base_config(dir.path());
    cfg.server.data_dir = data.display().to_string();
    cfg.auth.users_file = users.display().to_string();
    let db = cactusdb_graph::Database::open_with_config(&data, cfg.engine_config()).unwrap();
    let h = cactusdb_server::start(cfg, db).unwrap();
    let mut c = cactusdb_server::client::BoltClient::connect(
        h.bolt_addr,
        &cactusdb_server::client::ClientOptions {
            user: RW.0.into(),
            password: RW.1.into(),
            ..Default::default()
        },
    )
    .unwrap();
    c.run("CREATE (:D)", vec![]).unwrap();
    let (st, body) = http(
        h.ops_addr.unwrap(),
        "POST",
        "/admin/checkpoint",
        Some(ADMIN),
    );
    assert_eq!(st, "HTTP/1.1 200 OK", "{body}");
    assert!(body.contains("\"lsn\""));
    drop(c);
    h.shutdown();
}

#[test]
fn users_added_while_running_can_log_on_after_a_reload() {
    use cactusdb_server::auth::{Role, UsersFile};
    let s = start_server(|_| {});
    let path = s.dir.path().join("users.json");
    let mut f = UsersFile::read(&path).unwrap();
    f.add("late", Role::ReadOnly, "late-password").unwrap();
    f.write(&path).unwrap();
    let (st, _) = http(s.ops(), "POST", "/admin/reload", Some(ADMIN));
    assert_eq!(st, "HTTP/1.1 200 OK");
    let mut c = s.client(("late", "late-password"));
    assert_eq!(c.run("RETURN 1", vec![]).unwrap().records.len(), 1);
    f.remove("late").unwrap();
    f.write(&path).unwrap();
    http(s.ops(), "POST", "/admin/reload", Some(ADMIN));
    assert!(
        cactusdb_server::client::BoltClient::connect(
            s.addr,
            &cactusdb_server::client::ClientOptions {
                user: "late".into(),
                password: "late-password".into(),
                ..Default::default()
            }
        )
        .is_err()
    );
}
