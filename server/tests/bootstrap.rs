//! The zero-configuration paths behind `docker run -p 7687:7687 cactusdb/cactusdb`, and the
//! development mode behind the `:dev` image tag.

mod common;

use cactusdb_graph::Graphs;
use cactusdb_server::bootstrap;
use cactusdb_server::client::{BoltClient, ClientOptions, ClientTls, TlsTrust};
use cactusdb_server::config::{Config, TlsMode};
use cactusdb_server::start_with_graphs;
use common::*;

fn load(toml: &str) -> Result<Config, String> {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("c.toml");
    std::fs::write(&p, toml).unwrap();
    Config::load(Some(&p), &[], std::iter::empty()).map_err(|e| e.to_string())
}

#[test]
fn production_refuses_what_dev_mode_allows() {
    let remote = "[server]\nbolt_listen = \"0.0.0.0:7687\"\n[auth]\nenabled = false\n";
    assert!(
        load(remote).is_err(),
        "no auth and no TLS on a remote address"
    );
    // (the operations listener stays on loopback by default, so only the Bolt rules are in play)
    let dev =
        "[server]\ndev_mode = true\nbolt_listen = \"0.0.0.0:7687\"\n[auth]\nenabled = false\n";
    let c = load(dev).unwrap();
    assert!(
        c.auto_create_graphs(),
        "dev mode creates graphs on first use"
    );
    // dev mode does not weaken anything unless it is on: the flag is the whole opt-in
    assert!(load("[server]\nbolt_listen = \"0.0.0.0:7687\"\nallow_plaintext_remote = true\n[auth]\nenabled = false\n").is_err());
}

#[test]
fn tls_needs_files_or_the_self_signed_opt_in() {
    // (auth is off so that only the TLS rules are in play)
    let t = |body: &str| load(&format!("[auth]\nenabled = false\n[tls]\n{body}"));
    assert!(t("mode = \"required\"\n").is_err());
    assert!(t("mode = \"required\"\nself_signed = true\n").is_ok());
    assert!(
        t("mode = \"required\"\nself_signed = true\ncert_file = \"a\"\nkey_file = \"b\"\n")
            .is_err()
    );
    assert!(t("mode = \"required\"\ncert_file = \"a\"\n").is_err());
}

#[test]
fn the_first_start_creates_an_administrator_with_a_generated_password() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_config(dir.path());
    cfg.server.data_dir = dir.path().join("d").display().to_string();
    cfg.auth.users_file = String::new();
    cfg.auth.generate_initial_admin = true;
    let r = bootstrap::prepare(&mut cfg, &|_| None).unwrap();
    let (name, pw) = r.admin_created.expect("created");
    assert_eq!(name, "admin");
    let pw = pw.expect("the password was generated");
    assert_eq!(pw.len(), 24);
    // the second start finds users and creates nothing (the password is shown once)
    let again = bootstrap::prepare(&mut cfg, &|_| None).unwrap();
    assert!(again.admin_created.is_none());

    let graphs = Graphs::open(
        &cfg.server.data_dir,
        cfg.engine_config(),
        cfg.graphs_config(),
    )
    .unwrap();
    let h = start_with_graphs(cfg, graphs).unwrap();
    let ok = BoltClient::connect(
        h.bolt_addr,
        &ClientOptions {
            user: "admin".into(),
            password: pw,
            ..Default::default()
        },
    );
    assert!(ok.is_ok());
    let bad = BoltClient::connect(
        h.bolt_addr,
        &ClientOptions {
            user: "admin".into(),
            password: "admin".into(),
            ..Default::default()
        },
    );
    assert!(bad.is_err());
    h.shutdown();
}

#[test]
fn a_chosen_password_wins_over_generating_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_config(dir.path());
    cfg.auth.users_file = dir.path().join("u.json").display().to_string();
    cfg.auth.generate_initial_admin = true;
    let env = |k: &str| match k {
        "CACTUSDB_INITIAL_ADMIN_PASSWORD" => Some("my-own-password".to_string()),
        "CACTUSDB_INITIAL_ADMIN_USER" => Some("root".to_string()),
        _ => None,
    };
    let r = bootstrap::prepare(&mut cfg, &env).unwrap();
    assert_eq!(r.admin_created, Some(("root".to_string(), None)));
}

#[test]
fn without_the_opt_in_no_users_stays_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_config(dir.path());
    cfg.auth.users_file = dir.path().join("none.json").display().to_string();
    let r = bootstrap::prepare(&mut cfg, &|_| None).unwrap();
    assert!(r.admin_created.is_none());
    let db = cactusdb_graph::Database::open_in_memory().unwrap();
    assert!(
        cactusdb_server::start(cfg, db).is_err(),
        "still refuses to start without users"
    );
}

#[test]
fn a_self_signed_server_is_encrypted_and_clients_pin_its_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_config(dir.path());
    cfg.server.data_dir = dir.path().join("d").display().to_string();
    cfg.tls.mode = TlsMode::Required;
    cfg.tls.self_signed = true;
    cfg.auth.users_file = dir.path().join("users.json").display().to_string();
    write_users(&dir.path().join("users.json"));
    let report = bootstrap::prepare(&mut cfg, &|_| None).unwrap();
    let fp = report.tls_fingerprint.expect("fingerprint");
    let h =
        cactusdb_server::start(cfg, cactusdb_graph::Database::open_in_memory().unwrap()).unwrap();

    let tls = || {
        Some(ClientTls {
            ca_file: String::new(),
            server_name: "localhost".into(),
            client_cert: None,
        })
    };
    let connect = |trust: TlsTrust, with_tls: bool| {
        BoltClient::connect(
            h.bolt_addr,
            &ClientOptions {
                tls: if with_tls { tls() } else { None },
                trust,
                user: RW.0.into(),
                password: RW.1.into(),
                ..Default::default()
            },
        )
    };
    // the right fingerprint, with and without colons
    let mut c = connect(TlsTrust::Fingerprint(fp.clone()), true).expect("pinned");
    assert_eq!(c.run("RETURN 1 AS one", vec![]).unwrap().fields, ["one"]);
    assert!(
        connect(
            TlsTrust::Fingerprint(fp.replace(':', "").to_lowercase()),
            true
        )
        .is_ok()
    );
    // a wrong fingerprint, a CA that does not exist, and no TLS at all are all refused
    let wrong = "00:".repeat(31) + "00";
    assert!(connect(TlsTrust::Fingerprint(wrong), true).is_err());
    assert!(connect(TlsTrust::CaFile, true).is_err());
    assert!(connect(TlsTrust::CaFile, false).is_err());
    // bolt+ssc:// accepts it without checking (encrypted, not authenticated)
    assert!(connect(TlsTrust::AnySelfSigned, true).is_ok());
    h.shutdown();
}

fn shell(args: &[&str], stdin: &str) -> (bool, String, String) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(env!("CARGO_BIN_EXE_cactusdb"))
        .arg("shell")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The strictest post-quantum TLS profile end to end: an ML-DSA certificate generated at start, a
/// post-quantum key exchange required, AES-256-GCM only; a client pins the certificate's
/// fingerprint, logs on and runs a query.
#[test]
fn a_post_quantum_profile_serves_logon_over_an_ml_dsa_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_config(dir.path());
    cfg.server.data_dir = dir.path().join("d").display().to_string();
    cfg.tls.mode = TlsMode::Required;
    cfg.tls.self_signed = true;
    cfg.tls.self_signed_algorithm = cactusdb_server::config::CertificateAlgorithm::MlDsa65;
    cfg.tls.post_quantum = cactusdb_server::config::PostQuantum::Require;
    cfg.tls.cipher_suites = cactusdb_server::config::CipherSuites::Aes256Gcm;
    cfg.auth.users_file = dir.path().join("users.json").display().to_string();
    write_users(&dir.path().join("users.json"));
    let report = bootstrap::prepare(&mut cfg, &|_| None).unwrap();
    let fp = report.tls_fingerprint.expect("fingerprint");
    assert!(
        dir.path().join("d/tls/cert-ml-dsa-65.pem").is_file(),
        "the ML-DSA certificate has files of its own"
    );
    let h =
        cactusdb_server::start(cfg, cactusdb_graph::Database::open_in_memory().unwrap()).unwrap();

    let connect = |trust: TlsTrust, user: (&str, &str)| {
        BoltClient::connect(
            h.bolt_addr,
            &ClientOptions {
                tls: Some(ClientTls {
                    ca_file: String::new(),
                    server_name: "localhost".into(),
                    client_cert: None,
                }),
                trust,
                user: user.0.into(),
                password: user.1.into(),
                ..Default::default()
            },
        )
    };
    // the pinned ML-DSA certificate verifies (the client checks the handshake signature with
    // ML-DSA), the logon succeeds, and a query runs
    let mut c = connect(TlsTrust::Fingerprint(fp.clone()), RW).expect("pinned ML-DSA server");
    assert_eq!(c.run("RETURN 1 AS one", vec![]).unwrap().fields, ["one"]);
    // a wrong password is still an authentication failure over this channel
    assert!(connect(TlsTrust::Fingerprint(fp), (RW.0, "wrong-password")).is_err());
    h.shutdown();
}

#[test]
fn the_shell_connects_with_a_cactus_connection_string() {
    let s = start_server(|c| c.graphs.auto_create = true);
    let port = s.addr.port();
    // user, password and graph travel in the string; `cactus://` is plain Bolt, like `bolt://`
    let uri = format!("cactus://{}:{}@127.0.0.1:{port}/from-uri", RW.0, RW.1);
    let (ok, _, err) = shell(&["--uri", &uri], "CREATE (:A);\n");
    assert!(ok, "{err}");
    // the graph in the string is where the data went: the same string reads it back
    let (ok, out, err) = shell(&["--uri", &uri], "MATCH (n:A) RETURN count(n) AS c;\n");
    assert!(ok && out.contains("| 1 "), "{out}{err}");
    // and the default graph does not have it (`-g` overrides the graph in the string)
    let (ok, out, err) = shell(
        &["--uri", &uri, "-g", "cactusdb"],
        "MATCH (n:A) RETURN count(n) AS c;\n",
    );
    assert!(ok && out.contains("| 0 "), "{out}{err}");
    // the old spellings still work, and a bare host:port still means bolt://
    for u in [
        format!("bolt://127.0.0.1:{port}"),
        format!("neo4j://127.0.0.1:{port}"),
        format!("127.0.0.1:{port}"),
    ] {
        let (_, _, err) = shell(&["--uri", &u, "-g", "nope"], "RETURN 1;\n");
        assert!(
            !err.contains("unsupported scheme") && !err.contains("not a connection string"),
            "{u}: {err}"
        );
    }
    // a wrong scheme is explained, not guessed at
    let (ok, _, err) = shell(&["--uri", "http://localhost:7687"], "RETURN 1;\n");
    assert!(!ok && err.contains("unsupported scheme"), "{err}");
    // +s without anything to verify against says what to do
    let (ok, _, err) = shell(
        &["--uri", &format!("cactus+s://127.0.0.1:{port}")],
        "RETURN 1;\n",
    );
    assert!(!ok && err.contains("--tls-ca"), "{err}");
}

#[test]
fn a_client_with_no_credentials_works_against_a_server_with_authentication_off() {
    // the `:dev` image's situation: the shell and the clients send no user, and must still be let in
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_config(dir.path());
    cfg.auth.enabled = false;
    let h =
        cactusdb_server::start(cfg, cactusdb_graph::Database::open_in_memory().unwrap()).unwrap();
    let mut c =
        BoltClient::connect(h.bolt_addr, &ClientOptions::default()).expect("no credentials");
    assert_eq!(c.run("RETURN 1 AS one", vec![]).unwrap().fields, ["one"]);
    h.shutdown();
}

#[test]
fn a_client_with_no_credentials_is_refused_at_connect_by_a_server_with_authentication_on() {
    let s = start_server(|_| {});
    let e = BoltClient::connect(s.addr, &ClientOptions::default()).expect_err("refused");
    assert!(
        e.to_string().contains("nauthorized") || e.to_string().contains("scheme"),
        "{e}"
    );
}

#[test]
fn plain_bolt_to_a_tls_only_server_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_config(dir.path());
    cfg.server.data_dir = dir.path().join("d").display().to_string();
    cfg.tls.mode = TlsMode::Required;
    cfg.tls.self_signed = true;
    cfg.auth.enabled = false;
    bootstrap::prepare(&mut cfg, &|_| None).unwrap();
    let h =
        cactusdb_server::start(cfg, cactusdb_graph::Database::open_in_memory().unwrap()).unwrap();
    let e = BoltClient::connect(h.bolt_addr, &ClientOptions::default()).expect_err("refused");
    assert!(e.to_string().contains("requires TLS"), "{e}");
    h.shutdown();
}
