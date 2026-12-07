#![allow(dead_code, unreachable_pub)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Once;

use cactusdb_graph::Database;
use cactusdb_server::auth::{Role, UsersFile};
use cactusdb_server::client::{BoltClient, ClientOptions};
use cactusdb_server::config::Config;
use cactusdb_server::{ServerHandle, start};

pub const ADMIN: (&str, &str) = ("admin", "admin-password");
pub const RW: (&str, &str) = ("writer", "writer-password");
pub const RO: (&str, &str) = ("reader", "reader-password");

pub struct TestServer {
    pub handle: Option<ServerHandle>,
    pub dir: tempfile::TempDir,
    pub addr: SocketAddr,
}

static LOG: Once = Once::new();

pub fn base_config(dir: &Path) -> Config {
    let mut c = Config::default();
    c.server.bolt_listen = "127.0.0.1:0".into();
    c.server.shutdown_grace_secs = 5;
    c.server.handshake_timeout_secs = 5;
    c.ops.listen = "127.0.0.1:0".into();
    c.auth.users_file = dir.join("users.json").display().to_string();
    c.log.level = "warn".into();
    c
}

pub fn write_users(path: &Path) {
    let mut f = UsersFile {
        version: 1,
        users: vec![],
    };
    f.add(ADMIN.0, Role::Admin, ADMIN.1).unwrap();
    f.add(RW.0, Role::ReadWrite, RW.1).unwrap();
    f.add(RO.0, Role::ReadOnly, RO.1).unwrap();
    f.write(path).unwrap();
}

pub fn start_server(tweak: impl FnOnce(&mut Config)) -> TestServer {
    LOG.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("warn")
            .with_test_writer()
            .try_init();
    });
    let dir = tempfile::tempdir().unwrap();
    write_users(&dir.path().join("users.json"));
    let mut cfg = base_config(dir.path());
    tweak(&mut cfg);
    let db = Database::with_config(cfg.engine_config()).unwrap();
    let handle = start(cfg, db).expect("server starts");
    let addr = handle.bolt_addr;
    TestServer {
        handle: Some(handle),
        dir,
        addr,
    }
}

impl TestServer {
    pub fn client(&self, user: (&str, &str)) -> BoltClient {
        BoltClient::connect(
            self.addr,
            &ClientOptions {
                user: user.0.into(),
                password: user.1.into(),
                ..ClientOptions::default()
            },
        )
        .expect("client connects")
    }

    pub fn handle(&self) -> &ServerHandle {
        self.handle.as_ref().unwrap()
    }

    pub fn ops(&self) -> SocketAddr {
        self.handle().ops_addr.unwrap()
    }

    pub fn stop(&mut self) {
        if let Some(h) = self.handle.take() {
            h.shutdown();
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A minimal HTTP/1.1 request; returns (status line, body).
pub fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<(&str, &str)>,
) -> (String, String) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: x\r\n");
    if let Some((u, p)) = auth {
        req += &format!(
            "Authorization: Basic {}\r\n",
            b64(format!("{u}:{p}").as_bytes())
        );
    }
    req += "\r\n";
    s.write_all(req.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    let (head, body) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
    (
        head.lines().next().unwrap_or("").to_string(),
        body.to_string(),
    )
}

fn b64(b: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut o = String::new();
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        o.push(T[(n >> 18) as usize & 63] as char);
        o.push(T[(n >> 12) as usize & 63] as char);
        o.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        o.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    o
}
