//! The operations HTTP listener: health, readiness, Prometheus metrics and the administration
//! endpoints. It is a deliberately tiny HTTP/1.1 server (one short request per connection, bounded
//! sizes and timeouts) so it adds no dependencies. It listens on loopback by default.
//!
//! * `GET /healthz`: the process is alive.
//! * `GET /readyz`: ready to serve (503 while shutting down).
//! * `GET /metrics`: Prometheus text format (when `ops.metrics` is on).
//! * `POST /admin/checkpoint`, `POST /admin/reload`: HTTP basic auth, `admin` role.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use crate::auth::AuthFailure;
use crate::server::Shared;

const MAX_REQUEST: usize = 8 * 1024;
const MAX_CONCURRENT: usize = 32;

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

struct Request {
    method: String,
    path: String,
    authorization: Option<String>,
}

fn read_request(s: &mut TcpStream) -> io::Result<Request> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        if buf.len() > MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request too large",
            ));
        }
        let n = s.read(&mut tmp)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split(' ');
    let (method, path) = (
        parts.next().unwrap_or("").to_string(),
        parts.next().unwrap_or("").to_string(),
    );
    let mut authorization = None;
    for l in lines {
        if let Some((k, v)) = l.split_once(':')
            && k.eq_ignore_ascii_case("authorization")
        {
            authorization = Some(v.trim().to_string());
        }
    }
    Ok(Request {
        method,
        path,
        authorization,
    })
}

fn respond(s: &mut TcpStream, status: &str, ctype: &str, extra: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n{extra}\r\n",
        body.len()
    );
    let _ = s
        .write_all(head.as_bytes())
        .and_then(|()| s.write_all(body.as_bytes()));
}

fn json_escape(s: &str) -> String {
    let mut o = String::new();
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if c.is_control() => o.push(' '),
            c => o.push(c),
        }
    }
    o
}

/// `Ok(())` if the request carries valid admin credentials, else the response to send.
fn require_admin(sh: &Shared, req: &Request) -> Result<(), (&'static str, &'static str)> {
    const CHALLENGE: &str = "WWW-Authenticate: Basic realm=\"cactusdb\"\r\n";
    let Some(h) = &req.authorization else {
        return Err(("401 Unauthorized", CHALLENGE));
    };
    let creds = h
        .strip_prefix("Basic ")
        .and_then(base64_decode)
        .and_then(|b| String::from_utf8(b).ok());
    let Some((user, pass)) = creds.as_deref().and_then(|c| c.split_once(':')) else {
        return Err(("401 Unauthorized", CHALLENGE));
    };
    match sh.env.auth.logon("basic", user, pass) {
        Ok(id) if id.role.is_admin() => Ok(()),
        Ok(_) => Err(("403 Forbidden", "")),
        Err(AuthFailure::RateLimited) => Err(("429 Too Many Requests", "")),
        Err(_) => Err(("401 Unauthorized", CHALLENGE)),
    }
}

/// `POST /admin/checkpoint[?graph=name]`: the default graph, the named one, or `graph=*` for all.
fn checkpoint(sh: &Shared, req: &Request, s: &mut TcpStream) {
    let json = "application/json";
    let want = req
        .path
        .split_once('?')
        .map(|(_, q)| q)
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("graph=")))
        .unwrap_or("");
    let graphs = &sh.env.graphs;
    let one = |name: &str| -> Result<String, (String, String)> {
        let db = graphs.get(name).ok_or_else(|| {
            (
                "404 Not Found".to_string(),
                format!("graph `{name}` does not exist"),
            )
        })?;
        db.checkpoint()
            .map(|c| {
                format!(
                    "{{\"lsn\":{},\"snapshot_bytes\":{},\"wal_segments_removed\":{}}}",
                    c.lsn, c.snapshot_bytes, c.wal_segments_removed
                )
            })
            .map_err(|e| ("409 Conflict".to_string(), e.to_string()))
    };
    let err = |s: &mut TcpStream, st: &str, m: &str| {
        respond(
            s,
            st,
            json,
            "",
            &format!("{{\"error\":\"{}\"}}", json_escape(m)),
        );
    };
    if want == "*" {
        let mut parts = Vec::new();
        for (name, _) in graphs.handles() {
            match one(&name) {
                Ok(b) => parts.push(format!("\"{}\":{b}", json_escape(&name))),
                Err((st, m)) => return err(s, &st, &format!("{name}: {m}")),
            }
        }
        return respond(
            s,
            "200 OK",
            json,
            "",
            &format!("{{\"graphs\":{{{}}}}}", parts.join(",")),
        );
    }
    let name = if want.is_empty() {
        graphs.default_name()
    } else {
        want.to_string()
    };
    match one(&name) {
        Ok(b) => respond(s, "200 OK", json, "", &b),
        Err((st, m)) => err(s, &st, &m),
    }
}

fn route(sh: &Shared, req: &Request, s: &mut TcpStream) {
    let path = req.path.split('?').next().unwrap_or("");
    let text = "text/plain; charset=utf-8";
    let json = "application/json";
    match (req.method.as_str(), path) {
        ("GET", "/healthz") => respond(s, "200 OK", text, "", "ok\n"),
        ("GET", "/readyz") => {
            if sh.env.shutdown.load(Ordering::Relaxed) {
                respond(
                    s,
                    "503 Service Unavailable",
                    json,
                    "",
                    "{\"status\":\"shutting-down\"}",
                );
            } else {
                respond(s, "200 OK", json, "", "{\"status\":\"ready\"}");
            }
        }
        ("GET", "/metrics") if sh.env.cfg.ops.metrics => {
            let graphs: Vec<_> = sh
                .env
                .graphs
                .list()
                .into_iter()
                .map(|g| (g.name, g.stats))
                .collect();
            let body = sh.env.metrics.render(&graphs);
            respond(
                s,
                "200 OK",
                "text/plain; version=0.0.4; charset=utf-8",
                "",
                &body,
            );
        }
        ("GET", "/admin/graphs") => match require_admin(sh, req) {
            Err((st, extra)) => respond(s, st, text, extra, &format!("{st}\n")),
            Ok(()) => {
                let items: Vec<String> = sh
                    .env
                    .graphs
                    .list()
                    .into_iter()
                    .map(|g| {
                        format!(
                            "{{\"name\":\"{}\",\"default\":{},\"nodes\":{},\"relationships\":{},\"lsn\":{},\"pinned_snapshots\":{}}}",
                            json_escape(&g.name),
                            g.is_default,
                            g.stats.nodes,
                            g.stats.relationships,
                            g.stats.lsn,
                            g.stats.pinned_snapshots
                        )
                    })
                    .collect();
                respond(
                    s,
                    "200 OK",
                    json,
                    "",
                    &format!("{{\"graphs\":[{}]}}", items.join(",")),
                );
            }
        },
        ("POST", "/admin/checkpoint") => match require_admin(sh, req) {
            Err((st, extra)) => respond(s, st, text, extra, &format!("{st}\n")),
            Ok(()) => checkpoint(sh, req, s),
        },
        ("POST", "/admin/reload") => match require_admin(sh, req) {
            Err((st, extra)) => respond(s, st, text, extra, &format!("{st}\n")),
            Ok(()) => {
                let r = sh.reload_all();
                let tls = match &r.tls {
                    None => "\"off\"".to_string(),
                    Some(Ok(())) => "\"ok\"".into(),
                    Some(Err(e)) => format!("\"error: {}\"", json_escape(e)),
                };
                let users = match &r.users {
                    Ok(n) => n.to_string(),
                    Err(e) => format!("\"error: {}\"", json_escape(e)),
                };
                let failed = matches!(r.tls, Some(Err(_))) || r.users.is_err();
                respond(
                    s,
                    if failed {
                        "500 Internal Server Error"
                    } else {
                        "200 OK"
                    },
                    json,
                    "",
                    &format!("{{\"tls\":{tls},\"users\":{users}}}"),
                );
            }
        },
        (_, "/healthz" | "/readyz" | "/admin/checkpoint" | "/admin/reload" | "/admin/graphs") => {
            respond(
                s,
                "405 Method Not Allowed",
                text,
                "",
                "method not allowed\n",
            );
        }
        (_, "/metrics") if sh.env.cfg.ops.metrics => {
            respond(
                s,
                "405 Method Not Allowed",
                text,
                "",
                "method not allowed\n",
            );
        }
        _ => respond(s, "404 Not Found", text, "", "not found\n"),
    }
}

/// Accepts operations connections until `stop` is set.
pub fn serve_ops(l: &TcpListener, sh: &Arc<Shared>, stop: &AtomicBool) {
    let busy = Arc::new(AtomicUsize::new(0));
    for stream in l.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(mut s) = stream else { continue };
        if busy.fetch_add(1, Ordering::SeqCst) >= MAX_CONCURRENT {
            busy.fetch_sub(1, Ordering::SeqCst);
            respond(
                &mut s,
                "503 Service Unavailable",
                "text/plain",
                "",
                "busy\n",
            );
            continue;
        }
        let (sh, busy) = (sh.clone(), busy.clone());
        let r = std::thread::Builder::new()
            .name("ops-request".into())
            .spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
                match read_request(&mut s) {
                    Ok(req) => route(&sh, &req, &mut s),
                    Err(_) => respond(&mut s, "400 Bad Request", "text/plain", "", "bad request\n"),
                }
                busy.fetch_sub(1, Ordering::SeqCst);
            });
        if r.is_err() {
            // the closure (and the counter decrement) never ran
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::base64_decode;

    #[test]
    fn base64_decodes_basic_auth_values() {
        assert_eq!(base64_decode("YWRtaW46cGFzcw==").unwrap(), b"admin:pass");
        assert_eq!(base64_decode("YTpi").unwrap(), b"a:b");
        assert_eq!(base64_decode("YQ").unwrap(), b"a");
        assert!(base64_decode("!!").is_none());
    }
}
