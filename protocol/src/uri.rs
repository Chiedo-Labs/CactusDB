//! Connection strings: `cactus://host:7687`, `bolt+ssc://host`, `neo4j://user:pw@host/graph`.
//!
//! One parser for every client (the shell and the Rust client library), so that all of them
//! accept the same strings. The scheme says how to secure the connection:
//!
//! | Scheme | Encryption |
//! |---|---|
//! | `cactus`, `bolt`, `neo4j` | none (plain text) |
//! | `cactus+s`, `bolt+s`, `neo4j+s` | TLS, certificate verified (a CA file, or a pinned fingerprint) |
//! | `cactus+ssc`, `bolt+ssc`, `neo4j+ssc` | TLS, any certificate accepted (encrypts, does not authenticate the server) |
//!
//! Beyond what Neo4j's strings carry, CactusDB adds the graph and the pinned fingerprint:
//! `cactus+s://host:7687/social?fingerprint=AA:BB:...` selects the graph `social` (Bolt's `db`) and
//! trusts exactly that certificate. Credentials may be given as `user:password@` (percent-encoded);
//! prefer passing them separately so they stay out of logs and shell history. A pinned fingerprint
//! is checked when the string is parsed (see [`crate::fingerprint`] for the accepted spellings), so
//! a typo fails at once and not at the first connection.
//!
//! The Neo4j drivers validate the scheme themselves and do not know `cactus://`; it is for the
//! CactusDB clients.

use std::fmt;

use crate::fingerprint;

/// The default Bolt port.
pub const DEFAULT_PORT: u16 = 7687;

/// How a connection is secured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tls {
    /// Plain text.
    None,
    /// TLS; the server certificate must verify (CA file) or match a pinned fingerprint.
    Verified,
    /// TLS; any certificate is accepted.
    SelfSigned,
}

impl Tls {
    /// True if the connection is encrypted (`+s` or `+ssc`).
    pub const fn is_encrypted(self) -> bool {
        !matches!(self, Tls::None)
    }
}

/// A parsed connection string.
///
/// `Debug` does not print the password, so a connection string that ends up in a log line or a
/// panic message does not leak it.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionUri {
    /// The scheme as written (lower-cased).
    pub scheme: String,
    /// How to secure the connection.
    pub tls: Tls,
    /// The host name or address (IPv6 without brackets).
    pub host: String,
    /// The port (7687 if absent).
    pub port: u16,
    /// The graph to use (Bolt's `db`): the path, or the `graph` query parameter.
    pub graph: Option<String>,
    /// A pinned certificate fingerprint (`fingerprint` query parameter).
    pub fingerprint: Option<String>,
    /// The user name, if the string carries one.
    pub user: Option<String>,
    /// The password, if the string carries one.
    pub password: Option<String>,
}

impl fmt::Debug for ConnectionUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionUri")
            .field("scheme", &self.scheme)
            .field("tls", &self.tls)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("graph", &self.graph)
            .field("fingerprint", &self.fingerprint)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Why a connection string was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UriError(pub String);

impl fmt::Display for UriError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UriError {}

fn err<T>(m: impl Into<String>) -> Result<T, UriError> {
    Err(UriError(m.into()))
}

fn percent_decode(s: &str) -> Result<String, UriError> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            let Some(v) = hex else {
                return err("invalid percent-encoding in the connection string");
            };
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| UriError("the connection string is not valid UTF-8".into()))
}

impl ConnectionUri {
    /// Parses a connection string.
    ///
    /// # Errors
    /// [`UriError`] for an unknown scheme, a missing host, or a malformed port, escape or query.
    pub fn parse(input: &str) -> Result<Self, UriError> {
        let input = input.trim();
        let Some((scheme, rest)) = input.split_once("://") else {
            return err(format!(
                "`{input}` is not a connection string: expected scheme://host[:port], e.g. cactus://localhost:7687"
            ));
        };
        if rest.contains('#') {
            return err("a connection string has no fragment (`#`); percent-encode it as %23");
        }
        let scheme = scheme.to_ascii_lowercase();
        let (family, suffix) = match scheme.split_once('+') {
            Some((f, s)) => (f, s),
            None => (scheme.as_str(), ""),
        };
        if !matches!(family, "cactus" | "bolt" | "neo4j") {
            return err(format!(
                "unsupported scheme `{scheme}`: use cactus, cactus+s, cactus+ssc (or bolt/neo4j)"
            ));
        }
        let tls = match suffix {
            "" => Tls::None,
            "s" => Tls::Verified,
            "ssc" => Tls::SelfSigned,
            _ => {
                return err(format!(
                    "unsupported scheme `{scheme}`: the suffix must be +s or +ssc"
                ));
            }
        };

        let (authority_path, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        let (authority, path) = match authority_path.split_once('/') {
            Some((a, p)) => (a, p),
            None => (authority_path, ""),
        };
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        let (user, password) = match userinfo {
            None => (None, None),
            Some(u) => match u.split_once(':') {
                Some((n, p)) => (Some(percent_decode(n)?), Some(percent_decode(p)?)),
                None => (Some(percent_decode(u)?), None),
            },
        };

        let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
            let Some((h, after)) = v6.split_once(']') else {
                return err("unterminated `[` in the host of the connection string");
            };
            let port = match after.strip_prefix(':') {
                Some(p) => Some(p),
                None if after.is_empty() => None,
                None => return err("unexpected text after the IPv6 address"),
            };
            (h.to_string(), port)
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), Some(p)),
                None => (hostport.to_string(), None),
            }
        };
        if host.is_empty() {
            return err("the connection string has no host");
        }
        let port = match port {
            None | Some("") => DEFAULT_PORT,
            Some(p) => match p.parse::<u16>() {
                Ok(0) | Err(_) => return err(format!("`{p}` is not a valid port")),
                Ok(port) => port,
            },
        };

        let mut graph = match path.trim_matches('/') {
            "" => None,
            p if p.contains('/') => return err("the path may name only a graph: /<graph>"),
            p => Some(percent_decode(p)?),
        };
        let mut fingerprint = None;
        for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            match k {
                "graph" | "db" | "database" => {
                    let name = percent_decode(v)?;
                    if name.is_empty() {
                        return err("the graph name in the connection string is empty");
                    }
                    graph = Some(name);
                }
                "fingerprint" => {
                    let fp = percent_decode(v)?;
                    if fingerprint::parse(&fp).is_err() {
                        return err(format!(
                            "`{fp}` is not a SHA-256 fingerprint: it is 64 hexadecimal digits (colons allowed)"
                        ));
                    }
                    fingerprint = Some(fp);
                }
                // routing and driver tuning options of Neo4j strings are accepted and ignored
                "policy" | "region" | "connection_timeout" => {}
                other => return err(format!("unknown connection option `{other}`")),
            }
        }
        if fingerprint.is_some() && tls == Tls::None {
            return err("a fingerprint needs a TLS scheme: use cactus+s://");
        }
        Ok(ConnectionUri {
            scheme,
            tls,
            host,
            port,
            graph,
            fingerprint,
            user,
            password,
        })
    }

    /// `host:port`, with IPv6 addresses in brackets, ready for a socket connection.
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> ConnectionUri {
        ConnectionUri::parse(s).unwrap()
    }

    #[test]
    fn the_cactus_scheme_means_what_bolt_means() {
        for (cactus, bolt) in [
            ("cactus://localhost:7687", "bolt://localhost:7687"),
            ("cactus+s://db.example:7687", "bolt+s://db.example:7687"),
            ("cactus+ssc://127.0.0.1:7687", "neo4j+ssc://127.0.0.1:7687"),
        ] {
            let (a, b) = (p(cactus), p(bolt));
            assert_eq!(
                (a.tls, &a.host, a.port),
                (b.tls, &b.host, b.port),
                "{cactus}"
            );
        }
        assert_eq!(
            p("cactus://localhost").port,
            7687,
            "the port defaults to 7687"
        );
        assert_eq!(p("cactus://127.0.0.1:7687").tls, Tls::None);
        assert_eq!(p("CACTUS+S://h").tls, Tls::Verified);
        assert_eq!(p("neo4j://h").scheme, "neo4j");
    }

    #[test]
    fn graph_credentials_and_fingerprint() {
        let fp = fingerprint::to_hex(&[0xAB; 32]);
        let u = p(&format!(
            "cactus+s://al%40ice:p%3Aw@host:7000/Social?fingerprint={fp}"
        ));
        assert_eq!(u.user.as_deref(), Some("al@ice"));
        assert_eq!(u.password.as_deref(), Some("p:w"));
        assert_eq!(u.graph.as_deref(), Some("Social"));
        assert_eq!(u.fingerprint.as_deref(), Some(fp.as_str()));
        assert_eq!((u.host.as_str(), u.port), ("host", 7000));
        assert_eq!(p("cactus://h?graph=g").graph.as_deref(), Some("g"));
        assert_eq!(p("cactus://h/").graph, None);
        assert_eq!(p("neo4j://h?policy=x").graph, None);
    }

    #[test]
    fn ipv6_hosts() {
        let u = p("cactus://[::1]:7687/g");
        assert_eq!(u.host, "::1");
        assert_eq!(u.authority(), "[::1]:7687");
        assert_eq!(p("cactus://[::1]").port, 7687);
        assert_eq!(p("cactus://example.org:1").authority(), "example.org:1");
    }

    #[test]
    fn malformed_strings_are_refused_with_a_reason() {
        for bad in [
            "localhost:7687",
            "http://localhost",
            "cactus+x://h",
            "cactus+tls://h",
            "cactus://",
            "cactus://:7687",
            "cactus://h:notaport",
            "cactus://h:70000",
            "cactus://[::1",
            "cactus://h/a/b",
            "cactus://h?bogus=1",
            "cactus://h?fingerprint=AA",
            "cactus://u%zz@h",
            "cactus://h:0",
            "cactus://h/g#frag",
            "cactus://h?graph=",
            "cactus+s://h?fingerprint=AA:BB",
            "cactus+s://h?fingerprint=",
        ] {
            assert!(ConnectionUri::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_fingerprint_is_checked_when_the_string_is_parsed() {
        let digest = [0x5A; 32];
        let colon = fingerprint::to_hex(&digest);
        let bare = colon.replace(':', "").to_lowercase();
        for spelling in [colon.clone(), bare, format!("sha256:{colon}")] {
            let u = p(&format!("cactus+s://h?fingerprint={spelling}"));
            let kept = u.fingerprint.expect("fingerprint");
            assert_eq!(fingerprint::parse(&kept).unwrap(), digest, "{spelling}");
        }
        // the colon-free spelling also works percent-encoded
        let encoded = colon.replace(':', "%3A");
        assert!(ConnectionUri::parse(&format!("cactus+s://h?fingerprint={encoded}")).is_ok());
        let e = ConnectionUri::parse("cactus+ssc://h?fingerprint=nope").unwrap_err();
        assert!(e.0.contains("SHA-256"), "{e}");
    }

    #[test]
    fn graph_names_can_be_percent_encoded_and_come_from_the_path_or_a_query_option() {
        assert_eq!(
            p("cactus://h/my%20graph").graph.as_deref(),
            Some("my graph")
        );
        assert_eq!(p("cactus://h?db=a").graph.as_deref(), Some("a"));
        assert_eq!(p("cactus://h?database=b").graph.as_deref(), Some("b"));
        // the query option wins over the path, as the documentation says
        assert_eq!(
            p("cactus://h/path?graph=query").graph.as_deref(),
            Some("query")
        );
        assert_eq!(p("cactus://h/g/").graph.as_deref(), Some("g"));
        assert_eq!(p("cactus://h/g%23x").graph.as_deref(), Some("g#x"));
    }

    #[test]
    fn credentials_edge_cases() {
        // an unencoded `@` in the password: the last `@` separates the host
        let u = p("cactus://admin:p@ss@host");
        assert_eq!(u.user.as_deref(), Some("admin"));
        assert_eq!(u.password.as_deref(), Some("p@ss"));
        assert_eq!(u.host, "host");
        // a user without a password, and a password without a user
        let u = p("cactus://admin@host");
        assert_eq!(
            (u.user.as_deref(), u.password.as_deref()),
            (Some("admin"), None)
        );
        let u = p("cactus://:secret@host");
        assert_eq!(
            (u.user.as_deref(), u.password.as_deref()),
            (Some(""), Some("secret"))
        );
        // credentials with an IPv6 host and a port
        let u = p("cactus+s://u:p@[2001:db8::1]:7000/g");
        assert_eq!(u.authority(), "[2001:db8::1]:7000");
        assert_eq!(u.user.as_deref(), Some("u"));
    }

    #[test]
    fn debug_output_does_not_contain_the_password() {
        let u = p("cactus://admin:hunter2@host");
        let shown = format!("{u:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
        assert!(shown.contains("admin"));
        assert!(!format!("{:?}", p("cactus://host")).contains("redacted"));
    }

    #[test]
    fn encrypted_schemes() {
        assert!(!p("cactus://h").tls.is_encrypted());
        assert!(p("cactus+s://h").tls.is_encrypted());
        assert!(p("cactus+ssc://h").tls.is_encrypted());
    }
}
