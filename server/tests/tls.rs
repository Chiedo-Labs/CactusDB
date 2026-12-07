//! TLS, mutual TLS and certificate reload, against real certificates generated for the test.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

use cactusdb_server::client::{BoltClient, ClientOptions, ClientTls, proposals};
use cactusdb_server::config::{ClientAuth, TlsMode};
use cactusdb_server::packstream::Pack;
use common::*;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};

struct Ca {
    params: CertificateParams,
    key: KeyPair,
    pem: String,
}

fn ca(name: &str) -> Ca {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, name);
    let key = KeyPair::generate().unwrap();
    let pem = params.self_signed(&key).unwrap().pem();
    Ca { params, key, pem }
}

/// A leaf certificate and key (PEM) signed by `ca`.
fn leaf(ca: &Ca, names: &[&str]) -> (String, String) {
    let params =
        CertificateParams::new(names.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
    let key = KeyPair::generate().unwrap();
    let issuer = Issuer::from_params(&ca.params, &ca.key);
    let cert = params.signed_by(&key, &issuer).unwrap();
    (cert.pem(), key.serialize_pem())
}

struct Pki {
    dir: tempfile::TempDir,
    ca: Ca,
}

impl Pki {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ca = ca("test-ca");
        std::fs::write(dir.path().join("ca.pem"), &ca.pem).unwrap();
        let (c, k) = leaf(&ca, &["localhost", "127.0.0.1"]);
        std::fs::write(dir.path().join("server.pem"), c).unwrap();
        std::fs::write(dir.path().join("server.key"), k).unwrap();
        let (c, k) = leaf(&ca, &["client"]);
        std::fs::write(dir.path().join("client.pem"), c).unwrap();
        std::fs::write(dir.path().join("client.key"), k).unwrap();
        Pki { dir, ca }
    }
    fn p(&self, f: &str) -> String {
        self.dir.path().join(f).display().to_string()
    }
    fn client_tls(&self, with_cert: bool) -> ClientTls {
        ClientTls {
            ca_file: self.p("ca.pem"),
            server_name: "localhost".into(),
            client_cert: with_cert.then(|| (self.p("client.pem"), self.p("client.key"))),
        }
    }
}

fn tls_server(pki: &Pki, mode: TlsMode, client_auth: ClientAuth, reload_secs: u64) -> TestServer {
    start_server(|c| {
        c.tls.mode = mode;
        c.tls.cert_file = pki.p("server.pem");
        c.tls.key_file = pki.p("server.key");
        c.tls.client_auth = client_auth;
        c.tls.client_ca_file = pki.p("ca.pem");
        c.tls.reload_interval_secs = reload_secs;
    })
}

fn connect(
    s: &TestServer,
    tls: Option<ClientTls>,
    user: (&str, &str),
) -> Result<BoltClient, String> {
    BoltClient::connect(
        s.addr,
        &ClientOptions {
            tls,
            user: user.0.into(),
            password: user.1.into(),
            timeout: Duration::from_secs(10),
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())
}

#[test]
fn required_tls_serves_tls_clients_and_refuses_plain_ones() {
    let pki = Pki::new();
    let s = tls_server(&pki, TlsMode::Required, ClientAuth::None, 0);
    let mut c = connect(&s, Some(pki.client_tls(false)), RW).expect("TLS client");
    assert_eq!(
        c.run("RETURN 1", vec![]).unwrap().records[0][0],
        Pack::Int(1)
    );
    // plain Bolt: the server expects a TLS ClientHello, so the connection fails
    assert!(connect(&s, None, RW).is_err());
    // a client that does not trust the server's CA refuses to connect
    let other = ca("other");
    std::fs::write(pki.dir.path().join("other.pem"), &other.pem).unwrap();
    let wrong = ClientTls {
        ca_file: pki.p("other.pem"),
        server_name: "localhost".into(),
        client_cert: None,
    };
    assert!(connect(&s, Some(wrong), RW).is_err());
    // a wrong server name is refused too
    let bad_name = ClientTls {
        server_name: "evil.example".into(),
        ..pki.client_tls(false)
    };
    assert!(connect(&s, Some(bad_name), RW).is_err());
    assert!(
        s.handle()
            .metrics()
            .tls_handshake_failures
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 1
    );
    // authentication still applies inside TLS
    assert!(connect(&s, Some(pki.client_tls(false)), (RW.0, "wrong")).is_err());
}

#[test]
fn optional_tls_accepts_both_on_one_port() {
    let pki = Pki::new();
    let s = tls_server(&pki, TlsMode::Optional, ClientAuth::None, 0);
    let mut plain = connect(&s, None, RW).expect("plain");
    let mut tls = connect(&s, Some(pki.client_tls(false)), RW).expect("tls");
    assert_eq!(plain.run("RETURN 1", vec![]).unwrap().records.len(), 1);
    assert_eq!(tls.run("RETURN 2", vec![]).unwrap().records.len(), 1);
}

#[test]
fn mutual_tls_requires_a_certificate_from_the_configured_ca() {
    let pki = Pki::new();
    let s = tls_server(&pki, TlsMode::Required, ClientAuth::Required, 0);
    assert!(connect(&s, Some(pki.client_tls(true)), RW).is_ok());
    // without a client certificate the handshake fails (the failure may surface on first use)
    let r = connect(&s, Some(pki.client_tls(false)), RW);
    assert!(r.is_err(), "no certificate must not be accepted");
    // a certificate from another CA is refused
    let rogue = ca("rogue");
    let (c, k) = leaf(&rogue, &["client"]);
    std::fs::write(pki.dir.path().join("rogue.pem"), c).unwrap();
    std::fs::write(pki.dir.path().join("rogue.key"), k).unwrap();
    let tls = ClientTls {
        client_cert: Some((pki.p("rogue.pem"), pki.p("rogue.key"))),
        ..pki.client_tls(false)
    };
    assert!(connect(&s, Some(tls), RW).is_err());
    let _ = &pki.ca;
}

#[test]
fn optional_client_certificates_are_verified_when_sent() {
    let pki = Pki::new();
    let s = tls_server(&pki, TlsMode::Required, ClientAuth::Optional, 0);
    assert!(connect(&s, Some(pki.client_tls(false)), RW).is_ok());
    assert!(connect(&s, Some(pki.client_tls(true)), RW).is_ok());
}

#[test]
fn tls_1_3_only_refuses_a_tls_1_2_client() {
    let pki = Pki::new();
    let s = start_server(|c| {
        c.tls.mode = TlsMode::Required;
        c.tls.cert_file = pki.p("server.pem");
        c.tls.key_file = pki.p("server.key");
        c.tls.min_version = "1.3".into();
    });
    assert!(connect(&s, Some(pki.client_tls(false)), RW).is_ok());
    // a client limited to TLS 1.2
    let mut roots = rustls::RootCertStore::empty();
    for c in cactusdb_server::tls::load_certs(&pki.p("ca.pem")).unwrap() {
        roots.add(c).unwrap();
    }
    let cfg = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS12])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let sock = TcpStream::connect(s.addr).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let conn =
        rustls::ClientConnection::new(std::sync::Arc::new(cfg), "localhost".try_into().unwrap())
            .unwrap();
    let mut stream = rustls::StreamOwned::new(conn, sock);
    let r = stream.write_all(&proposals(8, false)).and_then(|()| {
        let mut b = [0u8; 4];
        stream.read_exact(&mut b)
    });
    assert!(r.is_err());
}

/// A TLS client handshake against `s`, with the given crypto provider; the connection after the
/// handshake, or the error that stopped it.
fn tls_handshake(
    s: &TestServer,
    pki: &Pki,
    provider: rustls::crypto::CryptoProvider,
) -> Result<rustls::ClientConnection, String> {
    let mut roots = rustls::RootCertStore::empty();
    for c in cactusdb_server::tls::load_certs(&pki.p("ca.pem")).unwrap() {
        roots.add(c).unwrap();
    }
    let cfg = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut sock = TcpStream::connect(s.addr).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut conn =
        rustls::ClientConnection::new(std::sync::Arc::new(cfg), "localhost".try_into().unwrap())
            .map_err(|e| e.to_string())?;
    while conn.is_handshaking() {
        conn.complete_io(&mut sock).map_err(|e| e.to_string())?;
    }
    Ok(conn)
}

/// The key exchange of a default TLS 1.3 handshake is hybrid post-quantum (X25519 with ML-KEM-768).
#[test]
fn the_handshake_negotiates_a_post_quantum_key_exchange() {
    let pki = Pki::new();
    let s = tls_server(&pki, TlsMode::Required, ClientAuth::None, 0);
    let conn = tls_handshake(&s, &pki, rustls::crypto::aws_lc_rs::default_provider()).unwrap();
    let group = conn
        .negotiated_key_exchange_group()
        .expect("a key exchange group was negotiated");
    assert_eq!(group.name(), rustls::NamedGroup::X25519MLKEM768);
}

/// `post_quantum = "require"`: a client with a post-quantum key exchange connects, a
/// client that offers only classical groups does not, and TLS 1.2 is not available.
#[test]
fn requiring_post_quantum_refuses_clients_without_a_post_quantum_key_exchange() {
    use rustls::crypto::aws_lc_rs::{self, kx_group};
    let pki = Pki::new();
    let s = start_server(|c| {
        c.tls.mode = TlsMode::Required;
        c.tls.cert_file = pki.p("server.pem");
        c.tls.key_file = pki.p("server.key");
        c.tls.post_quantum = cactusdb_server::config::PostQuantum::Require;
    });

    let ok = tls_handshake(&s, &pki, aws_lc_rs::default_provider()).expect("a PQ client connects");
    assert_eq!(
        ok.negotiated_key_exchange_group().unwrap().name(),
        rustls::NamedGroup::X25519MLKEM768
    );
    // the other hybrid group is accepted too
    let mut p256 = aws_lc_rs::default_provider();
    p256.kx_groups = vec![kx_group::SECP256R1MLKEM768];
    let ok = tls_handshake(&s, &pki, p256).expect("P-256 + ML-KEM connects");
    assert_eq!(
        ok.negotiated_key_exchange_group().unwrap().name(),
        rustls::NamedGroup::secp256r1MLKEM768
    );

    // classical-only clients fail the handshake
    for classical in [kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1] {
        let mut p = aws_lc_rs::default_provider();
        p.kx_groups = vec![classical];
        let e = tls_handshake(&s, &pki, p).expect_err("a classical-only client is refused");
        assert!(!e.is_empty());
    }
    // so does a TLS 1.2 client (it has no post-quantum key exchange)
    let mut cfg_roots = rustls::RootCertStore::empty();
    for c in cactusdb_server::tls::load_certs(&pki.p("ca.pem")).unwrap() {
        cfg_roots.add(c).unwrap();
    }
    let cfg = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS12])
    .unwrap()
    .with_root_certificates(cfg_roots)
    .with_no_client_auth();
    let mut sock = TcpStream::connect(s.addr).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut conn =
        rustls::ClientConnection::new(std::sync::Arc::new(cfg), "localhost".try_into().unwrap())
            .unwrap();
    let mut failed = false;
    while conn.is_handshaking() {
        if conn.complete_io(&mut sock).is_err() {
            failed = true;
            break;
        }
    }
    assert!(
        failed,
        "TLS 1.2 must be refused when post-quantum is required"
    );
}

/// `cipher_suites = "aes-256-gcm"`: the connection uses AES-256-GCM, and a client that offers
/// only AES-128-GCM or ChaCha20 cannot connect.
#[test]
fn aes_256_gcm_only_negotiates_aes_256_gcm() {
    use rustls::crypto::aws_lc_rs::{self, cipher_suite};
    let pki = Pki::new();
    let s = start_server(|c| {
        c.tls.mode = TlsMode::Required;
        c.tls.cert_file = pki.p("server.pem");
        c.tls.key_file = pki.p("server.key");
        c.tls.cipher_suites = cactusdb_server::config::CipherSuites::Aes256Gcm;
    });
    let conn = tls_handshake(&s, &pki, aws_lc_rs::default_provider()).unwrap();
    assert_eq!(
        conn.negotiated_cipher_suite().unwrap().suite(),
        rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
    );
    for other in [
        cipher_suite::TLS13_AES_128_GCM_SHA256,
        cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
    ] {
        let mut p = aws_lc_rs::default_provider();
        p.cipher_suites = vec![other];
        assert!(tls_handshake(&s, &pki, p).is_err(), "{:?}", other.suite());
    }
}

fn new_server_cert(pki: &Pki, ca: &Ca) {
    let (c, k) = leaf(ca, &["localhost", "127.0.0.1"]);
    std::fs::write(pki.dir.path().join("server.pem.tmp"), c).unwrap();
    std::fs::write(pki.dir.path().join("server.key.tmp"), k).unwrap();
    std::fs::rename(
        pki.dir.path().join("server.key.tmp"),
        pki.dir.path().join("server.key"),
    )
    .unwrap();
    std::fs::rename(
        pki.dir.path().join("server.pem.tmp"),
        pki.dir.path().join("server.pem"),
    )
    .unwrap();
}

fn trust_only(pki: &Pki, name: &str, pem: &str) -> ClientTls {
    std::fs::write(pki.dir.path().join(name), pem).unwrap();
    ClientTls {
        ca_file: pki.p(name),
        server_name: "localhost".into(),
        client_cert: None,
    }
}

#[test]
fn certificates_reload_on_demand_without_dropping_sessions() {
    let pki = Pki::new();
    let s = tls_server(&pki, TlsMode::Required, ClientAuth::None, 0);
    let mut existing = connect(&s, Some(pki.client_tls(false)), RW).unwrap();
    let ca2 = ca("second-ca");
    let trust1 = trust_only(&pki, "t1.pem", &pki.ca.pem);
    let trust2 = trust_only(&pki, "t2.pem", &ca2.pem);
    assert!(
        connect(&s, Some(trust2.clone()), RW).is_err(),
        "not trusted yet"
    );
    new_server_cert(&pki, &ca2);
    // nothing changes until a reload is requested (reload_interval_secs = 0)
    assert!(connect(&s, Some(trust1.clone()), RW).is_ok());
    let r = s.handle().reload();
    assert_eq!(r.tls, Some(Ok(())));
    assert!(
        connect(&s, Some(trust2.clone()), RW).is_ok(),
        "new certificate in force"
    );
    assert!(
        connect(&s, Some(trust1), RW).is_err(),
        "old certificate gone"
    );
    // the session opened before the reload keeps working
    assert_eq!(existing.run("RETURN 1", vec![]).unwrap().records.len(), 1);
    assert_eq!(
        s.handle()
            .metrics()
            .tls_reload_ok
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

#[test]
fn a_broken_certificate_file_keeps_the_previous_certificate() {
    let pki = Pki::new();
    let s = tls_server(&pki, TlsMode::Required, ClientAuth::None, 0);
    std::fs::write(pki.dir.path().join("server.pem"), "not a certificate").unwrap();
    let r = s.handle().reload();
    assert!(matches!(r.tls, Some(Err(_))), "{r:?}");
    assert!(
        connect(&s, Some(pki.client_tls(false)), RW).is_ok(),
        "still serving with the old certificate"
    );
    assert_eq!(
        s.handle()
            .metrics()
            .tls_reload_failed
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    // a key that does not match the certificate is refused as well
    let (c2, _) = leaf(&pki.ca, &["localhost"]);
    std::fs::write(pki.dir.path().join("server.pem"), c2).unwrap();
    assert!(matches!(s.handle().reload().tls, Some(Err(_))));
    assert!(connect(&s, Some(pki.client_tls(false)), RW).is_ok());
}

#[test]
fn changed_certificate_files_are_picked_up_automatically() {
    let pki = Pki::new();
    let s = tls_server(&pki, TlsMode::Required, ClientAuth::None, 1);
    let ca2 = ca("auto-ca");
    let trust2 = trust_only(&pki, "t2.pem", &ca2.pem);
    assert!(connect(&s, Some(trust2.clone()), RW).is_err());
    std::thread::sleep(Duration::from_millis(50));
    new_server_cert(&pki, &ca2);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if connect(&s, Some(trust2.clone()), RW).is_ok() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the new certificate was never picked up"
        );
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
fn a_server_refuses_to_start_with_unusable_tls_files() {
    let dir = tempfile::tempdir().unwrap();
    write_users(&dir.path().join("users.json"));
    let mut cfg = base_config(dir.path());
    cfg.tls.mode = TlsMode::Required;
    cfg.tls.cert_file = Path::new("/nonexistent/c.pem").display().to_string();
    cfg.tls.key_file = Path::new("/nonexistent/k.pem").display().to_string();
    let db = cactusdb_graph::Database::open_in_memory().unwrap();
    let e = cactusdb_server::start(cfg, db).unwrap_err();
    assert!(e.to_string().contains("/nonexistent/c.pem"), "{e}");
}
