//! The listener: accepts connections, applies TLS and the connection limit, runs one thread per
//! connection, reloads certificates and users, and shuts down gracefully.

use std::io::{self, Read};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cactusdb_graph::{Database, Graphs};
use rustls::{ServerConnection, StreamOwned};

use crate::auth::Auth;
use crate::bolt::session::{Env, serve};
use crate::config::{Config, TlsMode};
use crate::metrics::Metrics;
use crate::tls::{Conn, TlsState};

/// Why the server could not start.
#[derive(Debug)]
pub struct StartError(pub String);

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StartError {}

/// State shared by the listeners and the operations endpoint.
#[derive(Debug)]
pub struct Shared {
    /// What sessions use.
    pub env: Env,
    /// The TLS configuration, if TLS is on.
    pub tls: Option<Arc<TlsState>>,
    /// Connections open now.
    pub active: AtomicUsize,
    next_conn: AtomicU64,
    reload_lock: Mutex<()>,
}

/// The outcome of a reload request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadReport {
    /// `None` if TLS is off, else `Ok(())` or the error (the old certificate stays in force).
    pub tls: Option<Result<(), String>>,
    /// Users loaded, or the error (the previous users stay in force).
    pub users: Result<usize, String>,
}

impl Shared {
    /// Re-reads the certificate files and the users file.
    pub fn reload_all(&self) -> ReloadReport {
        let _g = self.reload_lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = &self.env.metrics;
        let tls = self.tls.as_ref().map(|t| match t.reload() {
            Ok(()) => {
                m.tls_reload_ok.fetch_add(1, Ordering::Relaxed);
                tracing::info!("TLS certificates reloaded");
                Ok(())
            }
            Err(e) => {
                m.tls_reload_failed.fetch_add(1, Ordering::Relaxed);
                tracing::error!("TLS reload failed, keeping the previous certificate: {e}");
                Err(e.to_string())
            }
        });
        let users = self.env.auth.reload().map_err(|e| {
            tracing::error!("users reload failed, keeping the previous users: {e}");
            e.to_string()
        });
        ReloadReport { tls, users }
    }
}

/// A running server.
#[derive(Debug)]
pub struct ServerHandle {
    /// The Bolt address actually bound.
    pub bolt_addr: SocketAddr,
    /// The operations address actually bound, if enabled.
    pub ops_addr: Option<SocketAddr>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    grace: Duration,
}

/// Starts the server with `db` as its default graph (further graphs, if clients create any, live
/// in memory). Use [`start_with_graphs`] to serve a durable set of graphs.
pub fn start(cfg: Config, db: Database) -> Result<ServerHandle, StartError> {
    let graphs =
        Graphs::from_database(db, cfg.graphs_config()).map_err(|e| StartError(e.to_string()))?;
    start_with_graphs(cfg, graphs)
}

/// Starts the server on a set of named graphs. Binds the listeners, loads TLS and users, and
/// returns at once.
pub fn start_with_graphs(cfg: Config, graphs: Graphs) -> Result<ServerHandle, StartError> {
    let cfg = Arc::new(cfg);
    cfg.validate().map_err(|e| StartError(e.to_string()))?;
    let auth =
        Arc::new(Auth::new(&cfg.auth, cfg.users_file()).map_err(|e| StartError(e.to_string()))?);
    if auth.enabled() && auth.user_count() == 0 {
        return Err(StartError(format!(
            "no users in {}: create an administrator first with `cactusdb user add <name> --role admin`",
            cfg.users_file()
                .map_or_else(String::new, |p| p.display().to_string())
        )));
    }
    let tls = if cfg.tls.mode == TlsMode::Disabled {
        None
    } else {
        Some(Arc::new(
            TlsState::load(&cfg.tls).map_err(|e| StartError(e.to_string()))?,
        ))
    };
    let stop = Arc::new(AtomicBool::new(false));
    let metrics = Arc::new(Metrics::new());
    if cfg.server.dev_mode {
        metrics.dev_mode.store(1, Ordering::Relaxed);
    }
    let env = Env {
        graphs,
        cfg: cfg.clone(),
        auth,
        metrics,
        shutdown: stop.clone(),
    };
    let shared = Arc::new(Shared {
        env,
        tls,
        active: AtomicUsize::new(0),
        next_conn: AtomicU64::new(1),
        reload_lock: Mutex::new(()),
    });
    let bind = |addr: SocketAddr, what: &str| {
        TcpListener::bind(addr)
            .map_err(|e| StartError(format!("cannot listen on {addr} for {what}: {e}")))
    };
    let bolt = bind(
        cfg.bolt_addr().map_err(|e| StartError(e.to_string()))?,
        "Bolt",
    )?;
    let bolt_addr = bolt.local_addr().map_err(|e| StartError(e.to_string()))?;
    let ops = match cfg.ops_addr().map_err(|e| StartError(e.to_string()))? {
        Some(a) => Some(bind(a, "operations")?),
        None => None,
    };
    let ops_addr = ops.as_ref().and_then(|l| l.local_addr().ok());

    let mut threads = Vec::new();
    {
        let (sh, st) = (shared.clone(), stop.clone());
        threads.push(spawn("cactusdb-accept", move || {
            accept_loop(&bolt, &sh, &st)
        }));
    }
    if let Some(l) = ops {
        let (sh, st) = (shared.clone(), stop.clone());
        threads.push(spawn("cactusdb-ops", move || {
            crate::ops::serve_ops(&l, &sh, &st)
        }));
    }
    {
        let (sh, st) = (shared.clone(), stop.clone());
        threads.push(spawn("cactusdb-watch", move || watch_loop(&sh, &st)));
    }
    if cfg.server.dev_mode {
        tracing::warn!(
            "DEVELOPMENT MODE: authentication and TLS are not required and graphs are created on first use. \
             Do not expose this server to a network you do not control."
        );
    }
    tracing::info!(%bolt_addr, ?ops_addr, tls = ?cfg.tls.mode, auth = cfg.auth.enabled, graphs = shared.env.graphs.len(), "CactusDB server started");
    Ok(ServerHandle {
        bolt_addr,
        ops_addr,
        shared,
        stop,
        threads,
        grace: Duration::from_secs(cfg.server.shutdown_grace_secs),
    })
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .expect("spawn thread")
}

impl ServerHandle {
    /// The shared state (metrics, reload, the database handle).
    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// The server's metrics.
    pub fn metrics(&self) -> &Arc<Metrics> {
        &self.shared.env.metrics
    }

    /// Re-reads certificates and users now.
    pub fn reload(&self) -> ReloadReport {
        self.shared.reload_all()
    }

    /// Connections open now.
    pub fn active_connections(&self) -> usize {
        self.shared.active.load(Ordering::Relaxed)
    }

    /// Stops accepting, lets sessions finish for up to the grace period, then returns. A durable
    /// database is checkpointed on the way out so the next start is quick.
    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // wake the blocking accept calls
        for a in [Some(self.bolt_addr), self.ops_addr].into_iter().flatten() {
            let _ = TcpStream::connect_timeout(&a, Duration::from_millis(500));
        }
        let deadline = Instant::now() + self.grace;
        while self.shared.active.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        let left = self.shared.active.load(Ordering::SeqCst);
        if left > 0 {
            tracing::warn!(
                left,
                "shutdown grace period over; closing remaining connections"
            );
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        if self.shared.env.graphs.is_durable() {
            let mut failed = self.shared.env.graphs.checkpoint_all();
            for (graph, e) in failed.drain(..) {
                tracing::warn!(%graph, "checkpoint at shutdown failed: {e}");
            }
            tracing::info!("checkpoints written at shutdown");
        }
        tracing::info!("CactusDB server stopped");
    }
}

fn accept_loop(l: &TcpListener, sh: &Arc<Shared>, stop: &AtomicBool) {
    let max = sh.env.cfg.server.max_connections;
    for stream in l.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("accept failed: {e}");
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        let m = &sh.env.metrics;
        m.connections_accepted.fetch_add(1, Ordering::Relaxed);
        if sh.active.fetch_add(1, Ordering::SeqCst) >= max {
            sh.active.fetch_sub(1, Ordering::SeqCst);
            m.connections_rejected.fetch_add(1, Ordering::Relaxed);
            tracing::warn!("connection refused: limit of {max} connections reached");
            continue;
        }
        m.connections_active.fetch_add(1, Ordering::Relaxed);
        let id = sh.next_conn.fetch_add(1, Ordering::Relaxed);
        let sh2 = sh.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("bolt-{id}"))
            .spawn(move || {
                let peer = stream
                    .peer_addr()
                    .map_or_else(|_| "?".into(), |a| a.to_string());
                let span = tracing::info_span!("conn", id, %peer);
                let _e = span.enter();
                handle(&sh2, stream, id);
                sh2.active.fetch_sub(1, Ordering::SeqCst);
                sh2.env
                    .metrics
                    .connections_active
                    .fetch_sub(1, Ordering::Relaxed);
            });
        if let Err(e) = spawned {
            tracing::error!("cannot start a connection thread: {e}");
            sh.active.fetch_sub(1, Ordering::SeqCst);
            m.connections_active.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn wrap_tls(sh: &Shared, stream: TcpStream) -> io::Result<Conn> {
    let tls = sh.tls.as_ref().expect("tls configured");
    let conn = ServerConnection::new(tls.config())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut s = StreamOwned::new(conn, stream);
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock)?;
    }
    Ok(Conn::Tls(Box::new(s)))
}

fn handle(sh: &Arc<Shared>, stream: TcpStream, id: u64) {
    let cfg = &sh.env.cfg;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(cfg.handshake_timeout()));
    let _ = stream.set_write_timeout(Some(cfg.write_timeout()));
    let mode = cfg.tls.mode;
    let tls_first = match mode {
        TlsMode::Disabled => false,
        TlsMode::Required => true,
        TlsMode::Optional => {
            let mut b = [0u8; 1];
            match stream.peek(&mut b) {
                Ok(1) => b[0] == 0x16,
                _ => {
                    sh.env
                        .metrics
                        .bolt_handshake_failures
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
        }
    };
    let conn = if tls_first {
        match wrap_tls(sh, stream) {
            Ok(c) => c,
            Err(e) => {
                sh.env
                    .metrics
                    .tls_handshake_failures
                    .fetch_add(1, Ordering::Relaxed);
                tracing::info!("TLS handshake failed: {e}");
                return;
            }
        }
    } else {
        Conn::Plain(stream)
    };
    tracing::debug!(
        tls = conn.is_tls(),
        client_cert = conn.peer_certificate_present(),
        "connection open"
    );
    match serve(&sh.env, conn, id) {
        Ok(()) => tracing::debug!("connection closed"),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            ) =>
        {
            tracing::debug!("connection ended: {e}");
        }
        Err(e) => tracing::info!("connection ended: {e}"),
    }
}

/// Polls for changed certificate and users files.
fn watch_loop(sh: &Arc<Shared>, stop: &AtomicBool) {
    let tls_every = Duration::from_secs(sh.env.cfg.tls.reload_interval_secs);
    let (mut last_tls, mut last_users) = (Instant::now(), Instant::now());
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(200));
        let now = Instant::now();
        if let Some(t) = &sh.tls
            && !tls_every.is_zero()
            && now.duration_since(last_tls) >= tls_every
        {
            last_tls = now;
            if t.files_changed() {
                let m = &sh.env.metrics;
                match t.reload() {
                    Ok(()) => {
                        m.tls_reload_ok.fetch_add(1, Ordering::Relaxed);
                        tracing::info!("certificate files changed: TLS certificates reloaded");
                    }
                    Err(e) => {
                        m.tls_reload_failed.fetch_add(1, Ordering::Relaxed);
                        tracing::error!(
                            "certificate files changed but cannot be loaded, keeping the previous certificate: {e}"
                        );
                    }
                }
            }
        }
        if now.duration_since(last_users) >= Duration::from_secs(2) {
            last_users = now;
            match sh.env.auth.reload_if_changed() {
                Ok(true) => tracing::info!(
                    users = sh.env.auth.user_count(),
                    "users file changed: reloaded"
                ),
                Ok(false) => {}
                Err(e) => tracing::error!(
                    "users file changed but cannot be loaded, keeping the previous users: {e}"
                ),
            }
        }
    }
}

/// Reads and discards up to `n` bytes; used by tests that need a quiet socket.
#[allow(dead_code)]
fn drain(s: &mut TcpStream, n: usize) {
    let mut buf = vec![0u8; n];
    let _ = s.read(&mut buf);
}
