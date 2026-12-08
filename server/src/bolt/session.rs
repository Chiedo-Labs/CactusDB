//! One Bolt connection: handshake, the message state machine, transactions and result streaming.
//!
//! The states follow the Bolt specification (`CONNECTED`, `AUTHENTICATION`, `READY`, `STREAMING`,
//! `TX_READY`, `TX_STREAMING`, `FAILED`, `DEFUNCT`). A message that is not valid in the current state
//! is a protocol violation: the server answers `FAILURE` and closes the connection. After a
//! `FAILURE`, everything except `RESET` and `GOODBYE` is answered `IGNORED` until the client resets.
//!
//! Statements run to completion when `RUN` arrives (the engine materializes a result), and `PULL`
//! streams the rows in the batch sizes the client asks for; a stalled client blocks only its own
//! connection thread (TCP back-pressure) and is dropped after `write_timeout_secs`. Explicit write
//! transactions hold the engine's write latch from `BEGIN` to `COMMIT`/`ROLLBACK`, under the
//! latch's FIFO queue, acquire timeout, idle eviction and maximum duration.

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cactusdb_graph::{
    Database, Graphs, Params, PlanNode, QueryOptions, QueryResult, QueryStats, ReadTransaction,
    Value, WriteTransaction,
};

use cactusdb_protocol::metadata::{
    CommitSuccess, HelloSuccess, PullSuccess, QueryType, RunSuccess, Stats,
};

use super::framing::{MessageReader, frame};
use super::handshake::{Negotiation, server_handshake};
use super::message::{Request, encode, parse, tag};
use super::status::{self, Status};
use super::{MAX_MINOR, MIN_MINOR};
use crate::auth::{Auth, AuthFailure, Identity};
use crate::config::Config;
use crate::convert::{pack_to_value, write_value};
use crate::metrics::Metrics;
use crate::packstream::{Pack, Writer};
use crate::tls::Conn;

/// What a connection needs from the server.
#[derive(Debug, Clone)]
pub struct Env {
    /// The named graphs.
    pub graphs: Graphs,
    /// The configuration.
    pub cfg: Arc<Config>,
    /// Authentication.
    pub auth: Arc<Auth>,
    /// Metrics.
    pub metrics: Arc<Metrics>,
    /// Set when the server is shutting down.
    pub shutdown: Arc<AtomicBool>,
}

const POLL: Duration = Duration::from_millis(250);
const FLUSH_AT: usize = 256 * 1024;
// const SERVER_AGENT: &str = concat!("CactusDB/", env!("CARGO_PKG_VERSION"));
const SERVER_AGENT: &str = concat!(
    "Neo4j/5.26.0 compatible graph database server - CactusDB/",
    env!("CARGO_PKG_VERSION")
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Connected,
    Authentication,
    Ready,
    Streaming,
    TxReady,
    TxStreaming,
    Failed,
    Defunct,
}

enum Tx {
    None,
    Read(Box<ReadTransaction>),
    Write(Box<WriteTransaction>),
}

struct Stream {
    qid: i64,
    rows: std::vec::IntoIter<Vec<Value>>,
    stats: QueryStats,
    /// The plan of an `EXPLAIN` or `PROFILE`, reported with the summary.
    plan: Option<PlanNode>,
    schema: bool,
    started: Instant,
    bookmark: Option<String>,
    /// The graph the statement ran on, reported as `db` in the summary.
    db: String,
}

struct Session<'a> {
    env: &'a Env,
    conn: &'a mut Conn,
    id: u64,
    minor: u8,
    state: State,
    identity: Option<Identity>,
    tx: Tx,
    /// The graph of the open transaction, or of the auto-commit statement being run.
    graph: Option<(String, Database)>,
    tx_deadline: Option<Instant>,
    streams: Vec<Stream>,
    next_qid: i64,
    out: Vec<u8>,
    user_agent: String,
}

/// Runs one connection to its end: Bolt handshake, then messages until the client leaves, an error
/// occurs, a timeout expires or the server shuts down. Rolls back an open transaction on the way out.
pub fn serve(env: &Env, mut conn: Conn, id: u64) -> io::Result<()> {
    let sock = conn.socket().try_clone()?;
    sock.set_read_timeout(Some(env.cfg.handshake_timeout()))?;
    sock.set_write_timeout(Some(env.cfg.write_timeout()))?;
    let minor = match server_handshake(&mut conn, MIN_MINOR, MAX_MINOR) {
        Ok(Negotiation::Accepted { minor, offered }) => {
            tracing::debug!(conn = id, minor, ?offered, "bolt version negotiated");
            minor
        }
        Ok(Negotiation::NoCommonVersion { offered }) => {
            env.metrics
                .bolt_handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                conn = id,
                ?offered,
                "no common Bolt version (supported 5.{MIN_MINOR}-5.{MAX_MINOR})"
            );
            return Ok(());
        }
        Err(e) => {
            env.metrics
                .bolt_handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
    };
    sock.set_read_timeout(Some(POLL))?;
    let mut s = Session {
        env,
        conn: &mut conn,
        id,
        minor,
        state: State::Connected,
        identity: None,
        tx: Tx::None,
        graph: None,
        tx_deadline: None,
        streams: Vec::new(),
        next_qid: 0,
        out: Vec::new(),
        user_agent: String::new(),
    };
    let r = s.run();
    s.drop_tx("connection closed");
    r
}

fn timed_out(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn int_opt(p: &Pack, key: &str) -> Option<i64> {
    match p.get(key) {
        Some(Pack::Int(i)) => Some(*i),
        _ => None,
    }
}

fn str_opt<'p>(p: &'p Pack, key: &str) -> Option<&'p str> {
    p.get(key).and_then(Pack::as_str)
}

impl Session<'_> {
    fn cfg(&self) -> &Config {
        &self.env.cfg
    }

    fn read_only_role(&self) -> bool {
        self.identity.as_ref().is_some_and(|i| !i.role.can_write())
    }

    fn push(&mut self, payload: &[u8]) {
        frame(payload, &mut self.out);
    }

    fn send(&mut self, tag: u8, fields: Vec<Pack>) {
        let p = encode(tag, fields);
        self.push(&p);
    }

    fn success(&mut self, meta: Pack) {
        self.send(tag::SUCCESS, vec![meta]);
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.out.is_empty() {
            return Ok(());
        }
        let n = self.out.len() as u64;
        self.conn.write_all(&self.out)?;
        self.conn.flush()?;
        self.env.metrics.bytes_out.fetch_add(n, Ordering::Relaxed);
        self.out.clear();
        Ok(())
    }

    fn failure(&mut self, st: &Status) {
        tracing::debug!(conn = self.id, code = st.code, "failure: {}", st.message);
        self.send(tag::FAILURE, vec![st.metadata(self.minor)]);
    }

    /// A failure the client can recover from with `RESET`.
    fn fail(&mut self, st: Status) {
        self.streams.clear();
        self.failure(&st);
        self.state = State::Failed;
    }

    /// A protocol violation: tell the client, then end the connection.
    fn violation(&mut self, st: Status) {
        tracing::warn!(conn = self.id, "protocol violation: {}", st.message);
        self.failure(&st);
        self.state = State::Defunct;
    }

    fn drop_tx(&mut self, _why: &str) {
        self.graph = None;
        if !matches!(self.tx, Tx::None) {
            self.tx = Tx::None;
            self.env
                .metrics
                .tx_rolled_back
                .fetch_add(1, Ordering::Relaxed);
        }
        self.tx_deadline = None;
        self.streams.clear();
    }

    fn run(&mut self) -> io::Result<()> {
        let max = self.cfg().server.max_message_bytes;
        let message_timeout = self.cfg().message_timeout();
        let idle = self.cfg().idle_timeout();
        let handshake_timeout = self.cfg().handshake_timeout();
        let started = Instant::now();
        let mut reader = MessageReader::new();
        let mut last_activity = Instant::now();
        let mut partial_since: Option<Instant> = None;
        while self.state != State::Defunct {
            let before_in = reader.in_message();
            match reader.read(self.conn, max) {
                Ok(Some(payload)) => {
                    partial_since = None;
                    last_activity = Instant::now();
                    self.env
                        .metrics
                        .bytes_in
                        .fetch_add(payload.len() as u64, Ordering::Relaxed);
                    match parse(&payload) {
                        Ok(req) => {
                            if self.handle(req)? {
                                break;
                            }
                        }
                        Err(e) => self.violation(Status::invalid_format(e.to_string())),
                    }
                    self.flush()?;
                }
                Ok(None) => break,
                Err(e) if timed_out(&e) => {
                    let now = Instant::now();
                    if reader.in_message() {
                        let since = *partial_since.get_or_insert(now);
                        if now.duration_since(since) > message_timeout {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "slow client: message not completed in time",
                            ));
                        }
                    } else if before_in {
                        partial_since = None;
                    }
                    if self.identity.is_none() {
                        if now.duration_since(started) > handshake_timeout {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "no logon within the handshake timeout",
                            ));
                        }
                    } else if let Some(limit) = idle
                        && now.duration_since(last_activity) > limit
                    {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "idle timeout"));
                    }
                    if self.env.shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        self.flush()
    }

    /// Handles one request; `Ok(true)` means close the connection.
    fn handle(&mut self, req: Request) -> io::Result<bool> {
        let name = req.name();
        self.env.metrics.message(name);
        tracing::trace!(conn = self.id, message = name, state = ?self.state);
        if matches!(req, Request::Goodbye) {
            return Ok(true);
        }
        if matches!(req, Request::Reset) {
            if self.state == State::Connected {
                self.violation(Status::invalid_request("RESET is not valid before HELLO"));
            } else {
                self.drop_tx("reset");
                self.state = if self.identity.is_some() {
                    State::Ready
                } else {
                    State::Authentication
                };
                self.success(Pack::Map(vec![]));
            }
            return Ok(false);
        }
        if self.state == State::Failed {
            self.send(tag::IGNORED, vec![]);
            return Ok(false);
        }
        let invalid = |s: &mut Self| {
            let st = Status::invalid_request(format!("{name} is not valid in state {:?}", s.state));
            s.violation(st);
        };
        match (self.state, &req) {
            (State::Connected, Request::Hello(extra)) => self.hello(extra),
            (State::Authentication, Request::Logon(auth)) => self.logon(auth),
            (State::Ready, Request::Logoff) => {
                self.identity = None;
                self.state = State::Authentication;
                self.success(Pack::Map(vec![]));
            }
            (State::Ready, Request::Telemetry) => self.success(Pack::Map(vec![])),
            (State::Ready, Request::Route { db, .. }) => self.route(db.as_deref()),
            (
                State::Ready,
                Request::Run {
                    query,
                    params,
                    extra,
                },
            ) => self.run_stmt(query, params, extra, false),
            (
                State::TxReady | State::TxStreaming,
                Request::Run {
                    query,
                    params,
                    extra,
                },
            ) => self.run_stmt(query, params, extra, true),
            (State::Ready, Request::Begin(extra)) => self.begin(extra),
            (State::Streaming | State::TxStreaming, Request::Pull { n, qid }) => {
                self.pull(*n, *qid, false)?
            }
            (State::Streaming | State::TxStreaming, Request::Discard { n, qid }) => {
                self.pull(*n, *qid, true)?
            }
            (State::TxReady | State::TxStreaming, Request::Commit) => self.commit(),
            (State::TxReady | State::TxStreaming, Request::Rollback) => self.rollback(),
            _ => invalid(self),
        }
        Ok(false)
    }

    fn hello(&mut self, extra: &Pack) {
        self.user_agent = str_opt(extra, "user_agent")
            .unwrap_or("")
            .chars()
            .take(200)
            .collect();
        tracing::debug!(conn = self.id, agent = %self.user_agent, "hello");
        self.state = State::Authentication;
        self.success(
            HelloSuccess {
                server: Some(SERVER_AGENT.to_string()),
                connection_id: Some(format!("bolt-{}", self.id)),
            }
            .to_pack(),
        );
    }

    fn logon(&mut self, auth: &Pack) {
        let scheme = str_opt(auth, "scheme").unwrap_or("");
        let principal = str_opt(auth, "principal").unwrap_or("");
        let credentials = str_opt(auth, "credentials").unwrap_or("");
        match self.env.auth.logon(scheme, principal, credentials) {
            Ok(id) => {
                self.env
                    .metrics
                    .auth_success
                    .fetch_add(1, Ordering::Relaxed);
                tracing::info!(conn = self.id, user = %id.name, role = %id.role, "logon");
                self.identity = Some(id);
                self.state = State::Ready;
                self.success(Pack::Map(vec![]));
            }
            Err(f) => {
                self.env
                    .metrics
                    .auth_failure
                    .fetch_add(1, Ordering::Relaxed);
                let st = match f {
                    AuthFailure::RateLimited => {
                        Status::rate_limited("too many failed logons; try again later")
                    }
                    AuthFailure::UnsupportedScheme => {
                        Status::unauthorized("unsupported authentication scheme")
                    }
                    AuthFailure::Unauthorized => Status::unauthorized(
                        "the client is unauthorized due to authentication failure",
                    ),
                };
                let shown: String = principal
                    .chars()
                    .take(64)
                    .filter(|c| !c.is_control())
                    .collect();
                tracing::warn!(conn = self.id, user = %shown, reason = ?f, "logon failed");
                // A failed logon ends the connection (the client must connect again).
                self.violation(st);
            }
        }
    }

    fn route(&mut self, db: Option<&str>) {
        let name = match db {
            None => self.env.graphs.default_name(),
            Some(d) => match cactusdb_graph::canonical_graph_name(d) {
                // a graph that does not exist yet is routable when it could be created on first use
                Ok(n) if self.env.graphs.contains(&n) || self.env.cfg.auto_create_graphs() => n,
                _ => {
                    self.fail(Status::database_not_found(d));
                    return;
                }
            },
        };
        let addr = if self.cfg().server.advertised_address.is_empty() {
            self.conn
                .socket()
                .local_addr()
                .map_or_else(|_| String::new(), |a| a.to_string())
        } else {
            self.cfg().server.advertised_address.clone()
        };
        let server = |role: &str| {
            Pack::map([
                ("addresses", Pack::List(vec![Pack::str(addr.clone())])),
                ("role", Pack::str(role)),
            ])
        };
        self.success(Pack::map([(
            "rt",
            Pack::map([
                ("ttl", Pack::Int(300)),
                ("db", Pack::str(name)),
                (
                    "servers",
                    Pack::List(vec![server("WRITE"), server("READ"), server("ROUTE")]),
                ),
            ]),
        )]));
    }

    /// Resolves the graph a `BEGIN` or auto-commit `RUN` addresses (its `db` extra; the default
    /// graph when absent) and checks the `imp_user` extra. With automatic creation a read-write
    /// client that names a graph that does not exist creates it.
    fn resolve_graph(&mut self, extra: &Pack, writes: bool) -> Result<(String, Database), Status> {
        if str_opt(extra, "imp_user").is_some() {
            return Err(Status::forbidden("impersonation is not supported"));
        }
        let graphs = &self.env.graphs;
        let Some(asked) = str_opt(extra, "db").filter(|d| !d.is_empty()) else {
            return Ok((graphs.default_name(), graphs.default_graph()));
        };
        let Ok(name) = cactusdb_graph::canonical_graph_name(asked) else {
            return Err(Status::database_not_found(asked));
        };
        if let Some(db) = graphs.get(&name) {
            return Ok((name, db));
        }
        if writes && self.env.cfg.auto_create_graphs() && !self.read_only_role() {
            return match graphs.get_or_create(&name) {
                Ok(db) => {
                    self.env
                        .metrics
                        .graphs_created
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::info!(conn = self.id, graph = %name, "graph created on first use");
                    Ok((name, db))
                }
                Err(e) => Err(status::from_engine(&e, false)),
            };
        }
        Err(Status::database_not_found(asked))
    }

    fn timeout_for(&self, extra: &Pack) -> Option<Duration> {
        let mut best = (self.cfg().limits.query_timeout_secs > 0)
            .then(|| Duration::from_secs(self.cfg().limits.query_timeout_secs));
        let mut lower = |d: Duration| best = Some(best.map_or(d, |b| b.min(d)));
        if let Some(ms) = int_opt(extra, "tx_timeout")
            && ms > 0
        {
            lower(Duration::from_millis(ms as u64));
        }
        if let Some(deadline) = self.tx_deadline {
            lower(deadline.saturating_duration_since(Instant::now()));
        }
        best
    }

    fn begin(&mut self, extra: &Pack) {
        let want_read = str_opt(extra, "mode") == Some("r") || self.read_only_role();
        let (name, db) = match self.resolve_graph(extra, !want_read) {
            Ok(g) => g,
            Err(st) => return self.fail(st),
        };
        let tx = if want_read {
            Ok(Tx::Read(Box::new(db.begin_read())))
        } else {
            db.begin_write().map(|w| Tx::Write(Box::new(w)))
        };
        match tx {
            Ok(tx) => {
                self.graph = Some((name, db));
                let limit = Duration::from_secs(self.cfg().limits.max_transaction_secs.max(1));
                let asked = int_opt(extra, "tx_timeout")
                    .filter(|ms| *ms > 0)
                    .map(|ms| Duration::from_millis(ms as u64));
                self.tx = tx;
                self.tx_deadline = Some(Instant::now() + asked.map_or(limit, |a| a.min(limit)));
                self.env.metrics.tx_begun.fetch_add(1, Ordering::Relaxed);
                self.state = State::TxReady;
                self.success(Pack::Map(vec![]));
            }
            Err(e) => {
                let st = status::from_engine(&e, self.read_only_role());
                self.fail(st);
            }
        }
    }

    /// Runs `CREATE GRAPH`, `DROP GRAPH` or `SHOW GRAPHS` (auto-commit only).
    fn graph_command(&mut self, cmd: Result<crate::graph_cmd::GraphCmd, String>, extra: &Pack) {
        use crate::graph_cmd::GraphCmd;
        let _ = extra;
        let started = Instant::now();
        let cmd = match cmd {
            Ok(c) => c,
            Err(m) => {
                return self.fail(Status::new(
                    "Neo.ClientError.Statement.SyntaxError",
                    cactusdb_protocol::status::GQL_SYNTAX,
                    m,
                ));
            }
        };
        let admin = self.identity.as_ref().is_some_and(|i| i.role.is_admin());
        let graphs = self.env.graphs.clone();
        let mut columns: Vec<String> = Vec::new();
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let outcome: Result<(), Status> = match cmd {
            GraphCmd::Show { name } => {
                columns = ["name", "default", "nodes", "relationships", "lsn"]
                    .map(String::from)
                    .to_vec();
                let wanted = name.as_deref().map(cactusdb_graph::canonical_graph_name);
                let mut found = wanted.is_none();
                for g in graphs.list() {
                    if let Some(Ok(w)) = &wanted
                        && *w != g.name
                    {
                        continue;
                    }
                    found = true;
                    rows.push(vec![
                        Value::String(g.name),
                        Value::Bool(g.is_default),
                        Value::Int(g.stats.nodes as i64),
                        Value::Int(g.stats.relationships as i64),
                        Value::Int(g.stats.lsn as i64),
                    ]);
                }
                if found {
                    Ok(())
                } else {
                    Err(Status::database_not_found(name.as_deref().unwrap_or("")))
                }
            }
            _ if !admin => Err(Status::forbidden(
                "creating and dropping graphs needs the administrator role",
            )),
            GraphCmd::Create {
                name,
                if_not_exists,
            } => match graphs.create(&name) {
                Ok(_) => {
                    self.env
                        .metrics
                        .graphs_created
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::info!(conn = self.id, graph = %name, "graph created");
                    Ok(())
                }
                Err(e) if if_not_exists && e.class() == Some("GraphExists") => Ok(()),
                Err(e) if e.class() == Some("GraphExists") => Err(Status::graph_exists(&name)),
                Err(e) => Err(status::from_engine(&e, false)),
            },
            GraphCmd::Drop { name, if_exists } => match graphs.drop_graph(&name) {
                Ok(()) => {
                    self.env
                        .metrics
                        .graphs_dropped
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::info!(conn = self.id, graph = %name, "graph dropped");
                    Ok(())
                }
                Err(e) if if_exists && e.class() == Some("GraphNotFound") => Ok(()),
                Err(e) if e.class() == Some("GraphNotFound") => {
                    Err(Status::database_not_found(&name))
                }
                Err(e) => Err(status::from_engine(&e, false)),
            },
        };
        let took = started.elapsed();
        match outcome {
            Ok(()) => {
                self.env.metrics.query(Ok(()), took);
                let qid = self.next_qid;
                self.next_qid += 1;
                self.streams.push(Stream {
                    qid,
                    rows: rows.into_iter(),
                    stats: QueryStats::default(),
                    plan: None,
                    schema: columns.is_empty(),
                    started,
                    bookmark: None,
                    db: graphs.default_name(),
                });
                self.state = State::Streaming;
                self.success(
                    RunSuccess {
                        fields: columns.to_vec(),
                        t_first: Some(took.as_millis() as i64),
                        qid: None,
                    }
                    .to_pack(),
                );
            }
            Err(st) => {
                self.env.metrics.query(Err(st.classification()), took);
                self.fail(st);
            }
        }
    }

    fn tx_expired(&self) -> bool {
        self.tx_deadline.is_some_and(|d| Instant::now() >= d)
    }

    fn run_stmt(&mut self, query: &str, params: &Pack, extra: &Pack, in_tx: bool) {
        if in_tx && self.tx_expired() {
            self.drop_tx("transaction timeout");
            return self.fail(Status::tx_timed_out(
                "the transaction exceeded its time limit and was rolled back",
            ));
        }
        if !in_tx && let Some(cmd) = crate::graph_cmd::parse(query) {
            return self.graph_command(cmd, extra);
        }
        if !in_tx {
            let writes = !(self.read_only_role() || str_opt(extra, "mode") == Some("r"));
            match self.resolve_graph(extra, writes) {
                Ok(g) => self.graph = Some(g),
                Err(st) => return self.fail(st),
            }
        }
        if self.streams.len() >= self.cfg().limits.max_open_results {
            return self.fail(Status::invalid_request(
                "too many open result streams in this transaction",
            ));
        }
        let mut p = Params::new();
        if let Some(m) = params.as_map() {
            for (k, v) in m {
                match pack_to_value(v) {
                    Ok(v) => {
                        p.insert(k.clone(), v);
                    }
                    Err(e) => {
                        return self.fail(Status::bad_parameter(format!("parameter ${k}: {e}")));
                    }
                }
            }
        }
        let mem = self.cfg().limits.query_memory_limit_mb;
        let opts = QueryOptions {
            timeout: if in_tx {
                self.timeout_for(&Pack::Map(vec![]))
            } else {
                self.timeout_for(extra)
            },
            memory_limit: (mem > 0).then_some(mem << 20),
            cancel: None,
            deny_schema: self.identity.as_ref().is_some_and(|i| !i.role.is_admin()),
        };
        let read_only = self.read_only_role() || (!in_tx && str_opt(extra, "mode") == Some("r"));
        let started = Instant::now();
        tracing::debug!(conn = self.id, user = %self.identity.as_ref().map_or("", |i| i.name.as_str()), query, "run");
        let result = self.exec(query, &p, &opts, read_only);
        let took = started.elapsed();
        let (graph_name, graph_lsn) = self
            .graph
            .as_ref()
            .map_or_else(|| (String::new(), 0), |(n, d)| (n.clone(), d.stats().lsn));
        if !in_tx {
            self.graph = None;
        }
        match result {
            Ok(r) => {
                self.env.metrics.query(Ok(()), took);
                self.slow(took);
                let columns = r.columns().to_vec();
                let stats = r.stats();
                let plan = r.plan().cloned();
                let schema = r.is_schema_change();
                let bookmark = (!in_tx).then(|| format!("cactusdb:{graph_name}:{graph_lsn}"));
                let qid = self.next_qid;
                self.next_qid += 1;
                let meta = RunSuccess {
                    fields: columns.to_vec(),
                    t_first: Some(took.as_millis() as i64),
                    qid: in_tx.then_some(qid),
                };
                self.streams.push(Stream {
                    qid,
                    rows: r.into_rows().into_iter(),
                    stats,
                    plan,
                    schema,
                    started,
                    bookmark,
                    db: graph_name,
                });
                self.state = if in_tx {
                    State::TxStreaming
                } else {
                    State::Streaming
                };
                self.success(meta.to_pack());
            }
            Err(e) => {
                let st = status::from_engine(&e, self.read_only_role());
                self.env.metrics.query(Err(st.classification()), took);
                self.slow(took);
                self.fail(st);
            }
        }
    }

    fn slow(&self, took: Duration) {
        let ms = self.cfg().log.slow_query_ms;
        if ms > 0 && took >= Duration::from_millis(ms) {
            self.env
                .metrics
                .slow_queries
                .fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                conn = self.id,
                took_ms = took.as_millis() as u64,
                "slow statement"
            );
        }
    }

    fn exec(
        &mut self,
        query: &str,
        p: &Params,
        o: &QueryOptions,
        read_only: bool,
    ) -> cactusdb_graph::Result<QueryResult> {
        match &mut self.tx {
            Tx::Write(w) => w.execute_with_options(query, p, o),
            Tx::Read(r) => r.execute_with_options(query, p, o),
            Tx::None => {
                let (_, db) = self.graph.as_ref().expect("resolved before running");
                if read_only {
                    db.begin_read().execute_with_options(query, p, o)
                } else {
                    db.execute_with_options(query, p, o)
                }
            }
        }
    }

    fn pull(&mut self, n: i64, qid: i64, discard: bool) -> io::Result<()> {
        let idx = if qid < 0 {
            self.streams.len().checked_sub(1)
        } else {
            self.streams.iter().position(|s| s.qid == qid)
        };
        let Some(idx) = idx else {
            self.fail(Status::invalid_request(
                "there is no open result to pull from",
            ));
            return Ok(());
        };
        let want = if n < 0 { usize::MAX } else { n as usize };
        let mut s = self.streams.remove(idx);
        let mut sent = 0usize;
        let mut convert_error: Option<String> = None;
        let mut flush_error: Option<io::Error> = None;
        if discard {
            for _ in 0..want {
                if s.rows.next().is_none() {
                    break;
                }
            }
        } else {
            while sent < want {
                let Some(row) = s.rows.next() else { break };
                let mut body = Vec::with_capacity(64 + row.len() * 16);
                {
                    let mut w = Writer::new(&mut body);
                    w.struct_header(tag::RECORD, 1);
                    w.list_header(row.len());
                    for v in &row {
                        if let Err(e) = write_value(&mut w, v) {
                            convert_error = Some(e.to_string());
                            break;
                        }
                    }
                }
                if convert_error.is_some() {
                    break;
                }
                frame(&body, &mut self.out);
                sent += 1;
                if self.out.len() >= FLUSH_AT
                    && let Err(e) = self.flush()
                {
                    flush_error = Some(e);
                    break;
                }
            }
        }
        self.env
            .metrics
            .records_sent
            .fetch_add(sent as u64, Ordering::Relaxed);
        if let Some(e) = flush_error {
            return Err(e);
        }
        if let Some(m) = convert_error {
            self.fail(Status::bad_parameter(m));
            return Ok(());
        }
        if s.rows.len() > 0 {
            self.streams.insert(idx, s);
            self.success(PullSuccess::more().to_pack());
            return Ok(());
        }
        let writes = !s.stats.is_empty();
        // a profiled plan travels as `profile`, an `EXPLAIN` plan as `plan`
        let (plan, profile) = match &s.plan {
            Some(p) if p.rows.is_some() => (None, Some(plan_map(p))),
            Some(p) => (Some(plan_map(p)), None),
            None => (None, None),
        };
        let meta = PullSuccess {
            has_more: false,
            t_last: Some(s.started.elapsed().as_millis() as i64),
            query_type: Some(if s.schema {
                QueryType::Schema
            } else if writes {
                QueryType::WriteOnly
            } else {
                QueryType::ReadOnly
            }),
            db: Some(s.db.clone()),
            bookmark: s.bookmark,
            stats: writes.then(|| stats_of(&s.stats)),
            plan,
            profile,
        };
        self.state = match (self.state, self.streams.is_empty()) {
            (State::Streaming, _) => State::Ready,
            (_, true) => State::TxReady,
            _ => State::TxStreaming,
        };
        self.success(meta.to_pack());
        Ok(())
    }

    fn commit(&mut self) {
        if self.tx_expired() {
            self.drop_tx("transaction timeout");
            return self.fail(Status::tx_timed_out(
                "the transaction exceeded its time limit and was rolled back",
            ));
        }
        self.streams.clear();
        self.tx_deadline = None;
        let (graph_name, graph_db) = self.graph.take().unzip();
        let lsn = match std::mem::replace(&mut self.tx, Tx::None) {
            Tx::Write(w) => w.commit().map(|c| c.lsn),
            Tx::Read(r) => Ok(r.lsn()),
            Tx::None => Ok(0),
        };
        match lsn {
            Ok(lsn) => {
                self.env
                    .metrics
                    .tx_committed
                    .fetch_add(1, Ordering::Relaxed);
                self.state = State::Ready;
                let lsn = lsn.max(graph_db.map_or(0, |d| d.stats().lsn));
                self.success(
                    CommitSuccess {
                        bookmark: Some(format!(
                            "cactusdb:{}:{lsn}",
                            graph_name.unwrap_or_default()
                        )),
                    }
                    .to_pack(),
                );
            }
            Err(e) => {
                self.env
                    .metrics
                    .tx_rolled_back
                    .fetch_add(1, Ordering::Relaxed);
                let st = status::from_engine(&e, self.read_only_role());
                self.fail(st);
            }
        }
    }

    fn rollback(&mut self) {
        self.drop_tx("rollback");
        self.state = State::Ready;
        self.success(Pack::Map(vec![]));
    }
}

/// An `EXPLAIN` / `PROFILE` plan in the shape Neo4j drivers expose as `summary.plan` and
/// `summary.profile`: `operatorType`, `args`, `identifiers`, `children`.
fn plan_map(n: &PlanNode) -> Pack {
    let mut args: Vec<(&str, Pack)> = vec![
        ("EstimatedRows", Pack::Float(n.estimated_rows)),
        ("Details", Pack::str(n.details.clone())),
    ];
    if let Some(r) = n.rows {
        args.push(("Rows", Pack::Int(r as i64)));
    }
    if let Some(h) = n.db_hits {
        args.push(("DbHits", Pack::Int(h as i64)));
    }
    if let Some(t) = n.time_us {
        args.push(("Time", Pack::Int(t as i64)));
    }
    Pack::map([
        ("operatorType", Pack::str(n.operator.clone())),
        ("args", Pack::map(args)),
        ("identifiers", Pack::List(vec![])),
        (
            "children",
            Pack::List(n.children.iter().map(plan_map).collect()),
        ),
    ])
}

/// The engine's counters in the shape that travels (`removed properties` have no Bolt counter, so
/// a statement that only removed properties still says it contains updates).
fn stats_of(s: &QueryStats) -> Stats {
    Stats {
        contains_updates: !s.is_empty(),
        nodes_created: s.nodes_created,
        nodes_deleted: s.nodes_deleted,
        relationships_created: s.relationships_created,
        relationships_deleted: s.relationships_deleted,
        properties_set: s.properties_set,
        labels_added: s.labels_added,
        labels_removed: s.labels_removed,
        indexes_added: s.indexes_added,
        indexes_removed: s.indexes_removed,
        constraints_added: s.constraints_added,
        constraints_removed: s.constraints_removed,
    }
}
