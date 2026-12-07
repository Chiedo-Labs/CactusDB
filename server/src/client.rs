//! A small blocking Bolt client: enough to test the server (including TLS and malformed traffic)
//! and to power `cactusdb shell --uri ...`. It is not a general-purpose driver; use either an official
//! Neo4j driver or the Rust client library for applications.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::bolt::framing::{MessageReader, frame};
use crate::bolt::handshake::{ClientHandshake, ClientStep, client_proposals};
use crate::bolt::message::tag;
use crate::packstream::{Pack, Structure, decode};
use crate::tls::{load_certs, load_key};

/// A client error.
#[derive(Debug)]
pub enum ClientError {
    /// Socket or TLS failure.
    Io(io::Error),
    /// The server sent something unexpected.
    Protocol(String),
    /// The server answered `FAILURE`.
    Failure {
        /// The status code (`neo4j_code` or `code`).
        code: String,
        /// The message.
        message: String,
    },
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Io(e) => write!(f, "i/o error: {e}"),
            ClientError::Protocol(m) => write!(f, "protocol error: {m}"),
            ClientError::Failure { code, message } => write!(f, "{code}: {message}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        ClientError::Io(e)
    }
}

/// TLS settings for the client.
#[derive(Debug, Clone, Default)]
pub struct ClientTls {
    /// PEM file with the CA that signed the server certificate.
    pub ca_file: String,
    /// The name to verify in the server certificate.
    pub server_name: String,
    /// PEM certificate chain and key for mutual TLS.
    pub client_cert: Option<(String, String)>,
}

/// How the client decides to trust the server's certificate (when `tls` is set).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TlsTrust {
    /// Verify the chain against the CA file of [`ClientTls`] and the server name (the default).
    #[default]
    CaFile,
    /// Accept exactly the certificate whose SHA-256 fingerprint (hex, colons optional) is given.
    /// This is how to trust the self-signed certificate a fresh container generates, without
    /// turning verification off.
    Fingerprint(String),
    /// Accept any certificate (`bolt+ssc://`). Encrypts, but does not authenticate the server.
    AnySelfSigned,
}

/// How to connect.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// TLS settings; `None` is plain Bolt.
    pub tls: Option<ClientTls>,
    /// User name (empty skips `LOGON`).
    pub user: String,
    /// Password.
    pub password: String,
    /// The highest Bolt 5 minor version to offer.
    pub max_minor: u8,
    /// Offer the manifest handshake form.
    pub manifest: bool,
    /// Read timeout.
    pub timeout: Duration,
    /// How to trust the server certificate when `tls` is set.
    pub trust: TlsTrust,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            tls: None,
            user: String::new(),
            password: String::new(),
            max_minor: 8,
            manifest: true,
            timeout: Duration::from_secs(20),
            trust: TlsTrust::CaFile,
        }
    }
}

#[derive(Debug)]
enum Wire {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for Wire {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Wire::Plain(s) => s.read(b),
            Wire::Tls(s) => s.read(b),
        }
    }
}

impl Write for Wire {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Wire::Plain(s) => s.write(b),
            Wire::Tls(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Wire::Plain(s) => s.flush(),
            Wire::Tls(s) => s.flush(),
        }
    }
}

/// The reply to a statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    /// Column names.
    pub fields: Vec<String>,
    /// Records.
    pub records: Vec<Vec<Pack>>,
    /// The final `SUCCESS` metadata.
    pub summary: Pack,
}

/// A connected Bolt client.
#[derive(Debug)]
pub struct BoltClient {
    wire: Wire,
    reader: MessageReader,
    /// The negotiated minor version.
    pub minor: u8,
    /// The graph statements run on (Bolt's `db`), if one was selected with
    /// [`BoltClient::select_graph`]; otherwise the server's default graph.
    graph: Option<String>,
}

/// Accepts one pinned certificate, or any certificate, while still checking handshake signatures.
#[derive(Debug)]
struct PinnedVerifier {
    pin: Option<Vec<u8>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if let Some(pin) = &self.pin
            && crate::tls::sha256(end_entity.as_ref()) != *pin
        {
            return Err(rustls::Error::General(
                "the server certificate does not match the pinned fingerprint".into(),
            ));
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Builds a rustls client configuration that verifies against the CA file in `t`.
pub fn client_config(t: &ClientTls) -> Result<Arc<ClientConfig>, ClientError> {
    client_config_with(t, &TlsTrust::CaFile)
}

/// Builds a rustls client configuration for the given trust mode.
pub fn client_config_with(
    t: &ClientTls,
    trust: &TlsTrust,
) -> Result<Arc<ClientConfig>, ClientError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let perr = |e: &dyn std::fmt::Display| ClientError::Protocol(e.to_string());
    let versions = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| perr(&e))?;
    let b = match trust {
        TlsTrust::CaFile => {
            let mut roots = RootCertStore::empty();
            for c in load_certs(&t.ca_file).map_err(|e| perr(&e))? {
                roots.add(c).map_err(|e| perr(&e))?;
            }
            versions.with_root_certificates(roots)
        }
        TlsTrust::Fingerprint(fp) => {
            let pin = cactusdb_protocol::fingerprint::parse(fp).map_err(|e| perr(&e))?;
            versions
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(PinnedVerifier {
                    pin: Some(pin.to_vec()),
                    provider,
                }))
        }
        TlsTrust::AnySelfSigned => versions
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedVerifier {
                pin: None,
                provider,
            })),
    };
    let cfg = match &t.client_cert {
        Some((cert, key)) => {
            let key: PrivateKeyDer<'static> = load_key(key).map_err(|e| perr(&e))?;
            b.with_client_auth_cert(load_certs(cert).map_err(|e| perr(&e))?, key)
                .map_err(|e| perr(&e))?
        }
        None => b.with_no_client_auth(),
    };
    Ok(Arc::new(cfg))
}

/// The preamble and four proposals a client sends (see
/// [`cactusdb_protocol::handshake::client_proposals`]).
pub fn proposals(max_minor: u8, manifest: bool) -> Vec<u8> {
    client_proposals(max_minor, manifest)
}

impl BoltClient {
    /// Connects, handshakes, says `HELLO` and `LOGON` (basic with a user, `none` without).
    pub fn connect(addr: impl ToSocketAddrs, o: &ClientOptions) -> Result<BoltClient, ClientError> {
        let mut c = Self::connect_unauthenticated(addr, o)?;
        if o.user.is_empty() {
            // What a driver does with no credentials. A server with authentication off accepts
            // it; one with authentication on refuses it here, at connect time, with its reason.
            c.logon_none()?;
        } else {
            c.logon(&o.user, &o.password)?;
        }
        Ok(c)
    }

    /// Connects, handshakes and says `HELLO`, without `LOGON`.
    pub fn connect_unauthenticated(
        addr: impl ToSocketAddrs,
        o: &ClientOptions,
    ) -> Result<BoltClient, ClientError> {
        let mut c = Self::connect_raw(addr, o)?;
        c.request(
            tag::HELLO,
            vec![Pack::map([
                ("user_agent", Pack::str("cactusdb-client/0")),
                (
                    "bolt_agent",
                    Pack::map([("product", Pack::str("cactusdb-client/0"))]),
                ),
            ])],
        )?;
        Ok(c)
    }

    /// Connects (TLS if configured) and runs the Bolt handshake only.
    pub fn connect_raw(
        addr: impl ToSocketAddrs,
        o: &ClientOptions,
    ) -> Result<BoltClient, ClientError> {
        let sock = TcpStream::connect(addr)?;
        sock.set_read_timeout(Some(o.timeout))?;
        sock.set_write_timeout(Some(o.timeout))?;
        sock.set_nodelay(true)?;
        let mut wire = match &o.tls {
            None => Wire::Plain(sock),
            Some(t) => {
                let name = ServerName::try_from(t.server_name.clone())
                    .map_err(|e| ClientError::Protocol(format!("server name: {e}")))?;
                let conn = ClientConnection::new(client_config_with(t, &o.trust)?, name)
                    .map_err(|e| ClientError::Protocol(e.to_string()))?;
                Wire::Tls(Box::new(StreamOwned::new(conn, sock)))
            }
        };
        let mut hs = ClientHandshake::new(o.max_minor, o.manifest);
        wire.write_all(&hs.request())?;
        wire.flush()?;
        let minor = loop {
            // The server sends nothing after its handshake reply until it hears from us, so
            // reading greedily cannot swallow a Bolt message.
            let mut buf = [0u8; 64];
            let n = wire.read(&mut buf)?;
            if n == 0 {
                return Err(ClientError::Io(io::ErrorKind::UnexpectedEof.into()));
            }
            match hs
                .feed(&buf[..n])
                .map_err(|e| ClientError::Protocol(e.to_string()))?
            {
                ClientStep::NeedMore => {}
                ClientStep::SendAndDone { bytes, minor } => {
                    wire.write_all(&bytes)?;
                    wire.flush()?;
                    break minor;
                }
                ClientStep::Done { minor } => break minor,
            }
        };
        Ok(BoltClient {
            wire,
            reader: MessageReader::new(),
            minor,
            graph: None,
        })
    }

    /// Selects the graph later statements and transactions run on (`db` in Bolt `RUN`/`BEGIN`).
    pub fn select_graph(&mut self, name: &str) -> &mut Self {
        self.graph = Some(name.to_string());
        self
    }

    /// The selected graph, if any.
    pub fn graph(&self) -> Option<&str> {
        self.graph.as_deref()
    }

    fn with_graph(&self, extra: Pack) -> Pack {
        let (Some(g), Pack::Map(mut m)) = (&self.graph, extra.clone()) else {
            return extra;
        };
        if !m.iter().any(|(k, _)| k == "db") {
            m.push(("db".to_string(), Pack::str(g.clone())));
        }
        Pack::Map(m)
    }

    /// Sends `LOGON` with the `none` scheme (no credentials).
    pub fn logon_none(&mut self) -> Result<Pack, ClientError> {
        self.request(tag::LOGON, vec![Pack::map([("scheme", Pack::str("none"))])])
    }

    /// Sends `LOGON` with basic credentials.
    pub fn logon(&mut self, user: &str, password: &str) -> Result<Pack, ClientError> {
        self.request(
            tag::LOGON,
            vec![Pack::map([
                ("scheme", Pack::str("basic")),
                ("principal", Pack::str(user)),
                ("credentials", Pack::str(password)),
            ])],
        )
    }

    /// Sends one message without waiting.
    pub fn send(&mut self, tag: u8, fields: Vec<Pack>) -> Result<(), ClientError> {
        self.send_bytes(&Pack::Struct(Structure { tag, fields }).to_bytes())
    }

    /// Sends a raw payload as one framed message.
    pub fn send_bytes(&mut self, payload: &[u8]) -> Result<(), ClientError> {
        let mut out = Vec::new();
        frame(payload, &mut out);
        self.wire.write_all(&out)?;
        self.wire.flush()?;
        Ok(())
    }

    /// Writes raw bytes to the socket (for malformed-traffic tests).
    pub fn send_raw(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        self.wire.write_all(bytes)?;
        self.wire.flush()?;
        Ok(())
    }

    /// Reads one server message: its signature and fields.
    pub fn recv(&mut self) -> Result<(u8, Vec<Pack>), ClientError> {
        match self.reader.read(&mut self.wire, usize::MAX)? {
            None => Err(ClientError::Io(io::ErrorKind::UnexpectedEof.into())),
            Some(m) => match decode(&m).map_err(|e| ClientError::Protocol(e.to_string()))? {
                Pack::Struct(s) => Ok((s.tag, s.fields)),
                other => Err(ClientError::Protocol(format!("not a structure: {other:?}"))),
            },
        }
    }

    fn failure(fields: &[Pack]) -> ClientError {
        let m = fields.first().cloned().unwrap_or(Pack::Null);
        let text = |k: &str| m.get(k).and_then(Pack::as_str).unwrap_or("").to_string();
        let code = if text("neo4j_code").is_empty() {
            text("code")
        } else {
            text("neo4j_code")
        };
        ClientError::Failure {
            code,
            message: text("message"),
        }
    }

    /// Sends a message and expects `SUCCESS`; returns its metadata. After a failure the connection
    /// is reset so it can be used again.
    pub fn request(&mut self, t: u8, fields: Vec<Pack>) -> Result<Pack, ClientError> {
        self.send(t, fields)?;
        self.expect_success()
    }

    /// Reads one reply and expects `SUCCESS`.
    pub fn expect_success(&mut self) -> Result<Pack, ClientError> {
        let (t, f) = self.recv()?;
        match t {
            tag::SUCCESS => Ok(f.into_iter().next().unwrap_or(Pack::Null)),
            tag::FAILURE => Err(Self::failure(&f)),
            other => Err(ClientError::Protocol(format!(
                "expected SUCCESS, got 0x{other:02X}"
            ))),
        }
    }

    /// Resets the connection after a failure.
    pub fn reset(&mut self) -> Result<(), ClientError> {
        self.send(tag::RESET, vec![])?;
        loop {
            let (t, _) = self.recv()?;
            match t {
                tag::SUCCESS => return Ok(()),
                tag::IGNORED | tag::RECORD | tag::FAILURE => {}
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected 0x{other:02X} after RESET"
                    )));
                }
            }
        }
    }

    /// Runs a statement and pulls every record. In an explicit transaction pass `in_tx = true`.
    pub fn run(&mut self, query: &str, params: Vec<(&str, Pack)>) -> Result<Reply, ClientError> {
        self.run_with(query, params, Pack::Map(vec![]))
    }

    /// Like [`BoltClient::run`] with `RUN` extras (`mode`, `tx_timeout`, ...).
    pub fn run_with(
        &mut self,
        query: &str,
        params: Vec<(&str, Pack)>,
        extra: Pack,
    ) -> Result<Reply, ClientError> {
        let extra = self.with_graph(extra);
        self.send(tag::RUN, vec![Pack::str(query), Pack::map(params), extra])?;
        self.send(tag::PULL, vec![Pack::map([("n", Pack::Int(-1))])])?;
        let first = self.recv()?;
        let fields = match first.0 {
            tag::SUCCESS => {
                let meta = first.1.first().cloned().unwrap_or(Pack::Map(vec![]));
                cactusdb_protocol::metadata::RunSuccess::from_pack(&meta)
                    .map_err(|e| ClientError::Protocol(e.to_string()))?
                    .fields
            }
            tag::FAILURE => {
                let e = Self::failure(&first.1);
                self.reset()?;
                return Err(e);
            }
            other => {
                return Err(ClientError::Protocol(format!(
                    "unexpected 0x{other:02X} after RUN"
                )));
            }
        };
        let mut records = Vec::new();
        loop {
            let (t, f) = self.recv()?;
            match t {
                tag::RECORD => {
                    if let Some(Pack::List(l)) = f.into_iter().next() {
                        records.push(l);
                    }
                }
                tag::SUCCESS => {
                    return Ok(Reply {
                        fields,
                        records,
                        summary: f.into_iter().next().unwrap_or(Pack::Null),
                    });
                }
                tag::FAILURE => {
                    let e = Self::failure(&f);
                    self.reset()?;
                    return Err(e);
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected 0x{other:02X} while pulling"
                    )));
                }
            }
        }
    }

    /// `BEGIN` (`mode` is `"r"` or `"w"`).
    pub fn begin(&mut self, mode: &str) -> Result<(), ClientError> {
        let extra = self.with_graph(Pack::map([("mode", Pack::str(mode))]));
        self.request(tag::BEGIN, vec![extra]).map(|_| ())
    }

    /// `COMMIT`; returns the metadata (the bookmark).
    pub fn commit(&mut self) -> Result<Pack, ClientError> {
        self.request(tag::COMMIT, vec![])
    }

    /// `ROLLBACK`.
    pub fn rollback(&mut self) -> Result<(), ClientError> {
        self.request(tag::ROLLBACK, vec![]).map(|_| ())
    }

    /// `GOODBYE`.
    pub fn goodbye(mut self) {
        let _ = self.send(tag::GOODBYE, vec![]);
    }

    /// `true` if the server has closed the connection (reads end of stream or an error).
    pub fn is_closed(&mut self) -> bool {
        matches!(self.recv(), Err(ClientError::Io(_)))
    }
}
