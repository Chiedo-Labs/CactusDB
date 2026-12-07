//! The `cactusdb` command: `serve`, `shell`, `user`, `check-config`, `version`.

use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use cactusdb_graph::Graphs;
use cactusdb_protocol::uri::{ConnectionUri, Tls};
use cactusdb_server::auth::{Role, UsersFile};
use cactusdb_server::client::{BoltClient, ClientOptions, ClientTls, TlsTrust};
use cactusdb_server::config::Config;
use cactusdb_server::repl::{self, Embedded, Remote};
use clap::{Args, Parser, Subcommand};

#[derive(Parser)]
#[command(name = "cactusdb", version, about = "CactusDB graph database server")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Args, Clone)]
struct ConfigArgs {
    /// Configuration file (TOML). Without one, built-in defaults apply.
    #[arg(long, short = 'c', env = "CACTUSDB_CONFIG")]
    config: Option<PathBuf>,
    /// Override one setting: `section.key=value` (repeatable).
    #[arg(long = "set", value_name = "SECTION.KEY=VALUE")]
    set: Vec<String>,
    /// Shorthand for `--set server.data_dir=DIR`.
    #[arg(long)]
    data_dir: Option<String>,
}

impl ConfigArgs {
    fn load(&self) -> Result<Config, String> {
        let mut set = self.set.clone();
        if let Some(d) = &self.data_dir {
            set.push(format!("server.data_dir={}", toml_string(d)));
        }
        Config::load(self.config.as_deref(), &set, std::env::vars()).map_err(|e| e.to_string())
    }
}

fn toml_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server.
    Serve(ConfigArgs),
    /// Check a configuration file and print the settings in effect.
    CheckConfig(ConfigArgs),
    /// Manage users (works on the users file; a running server reloads it).
    #[command(subcommand)]
    User(UserCmd),
    /// Interactive shell on an embedded database or a remote server.
    Shell(ShellArgs),
    /// Print how this binary was built (version, GraphBLAS kernels, OpenMP). Images and release
    /// archives are checked with this, so a smoke-test build can never ship by accident.
    BuildInfo,
    /// Ask a running server's operations endpoint whether it is healthy (for container health checks).
    Healthcheck {
        /// Address of the operations endpoint.
        #[arg(long, default_value = "127.0.0.1:7474")]
        addr: String,
    },
}

#[derive(Args, Clone)]
struct PasswordArgs {
    /// Read the password from the first line of standard input.
    #[arg(long)]
    password_stdin: bool,
    /// Read the password from this environment variable.
    #[arg(long, value_name = "VAR")]
    password_env: Option<String>,
}

impl PasswordArgs {
    fn get(&self, prompt: &str) -> Result<String, String> {
        if let Some(v) = &self.password_env {
            return std::env::var(v).map_err(|_| format!("environment variable {v} is not set"));
        }
        if self.password_stdin {
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .map_err(|e| e.to_string())?;
            return Ok(s.lines().next().unwrap_or("").to_string());
        }
        if !std::io::stdin().is_terminal() {
            return Err(
                "no terminal to ask for a password: use --password-stdin or --password-env".into(),
            );
        }
        rpassword::prompt_password(prompt).map_err(|e| e.to_string())
    }
}

#[derive(Subcommand)]
enum UserCmd {
    /// Add a user.
    Add {
        /// User name.
        name: String,
        /// `read-only`, `read-write` or `admin`.
        #[arg(long, default_value = "read-write")]
        role: Role,
        #[command(flatten)]
        pw: PasswordArgs,
        #[command(flatten)]
        cfg: ConfigArgs,
    },
    /// Remove a user.
    Remove {
        /// User name.
        name: String,
        #[command(flatten)]
        cfg: ConfigArgs,
    },
    /// Change a user's role.
    SetRole {
        /// User name.
        name: String,
        /// New role.
        role: Role,
        #[command(flatten)]
        cfg: ConfigArgs,
    },
    /// Change a user's password.
    Passwd {
        /// User name.
        name: String,
        #[command(flatten)]
        pw: PasswordArgs,
        #[command(flatten)]
        cfg: ConfigArgs,
    },
    /// List users and roles.
    List {
        #[command(flatten)]
        cfg: ConfigArgs,
    },
}

#[derive(Args)]
struct ShellArgs {
    /// Connect to a server, for example `bolt://127.0.0.1:7687`. Without it the shell runs an
    /// embedded database.
    #[arg(long)]
    uri: Option<String>,
    /// Embedded database directory (default: in memory).
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// User name for `--uri`.
    #[arg(long, short = 'u')]
    user: Option<String>,
    #[command(flatten)]
    pw: PasswordArgs,
    /// PEM CA file: connect with TLS and trust this CA.
    #[arg(long)]
    tls_ca: Option<String>,
    /// Name to verify in the server certificate (default: the host in `--uri`).
    #[arg(long)]
    tls_server_name: Option<String>,
    /// Trust exactly the certificate with this SHA-256 fingerprint (the server logs it at start).
    #[arg(long, value_name = "SHA256")]
    tls_fingerprint: Option<String>,
    /// The graph to use (Bolt's `db`). Default: the server's default graph.
    #[arg(long, short = 'g')]
    graph: Option<String>,
}

fn users_path(cfg: &ConfigArgs) -> Result<(PathBuf, Config), String> {
    let c = cfg.load_lenient()?;
    let p = c
        .users_file()
        .ok_or("no users file: set server.data_dir or auth.users_file")?;
    Ok((p, c))
}

impl ConfigArgs {
    /// Loads the configuration without the checks `serve` needs (a user can be managed before the
    /// server is runnable).
    fn load_lenient(&self) -> Result<Config, String> {
        self.load()
    }
}

fn init_tracing(c: &Config) {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&c.log.level));
    let b = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false);
    if c.log.format == "json" {
        b.json().init();
    } else {
        b.init();
    }
}

fn serve(args: &ConfigArgs) -> Result<(), String> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let cfg = args.load()?;
    init_tracing(&cfg);
    let mut cfg = cfg;
    print_build_banner();
    let graphs = if cfg.server.data_dir.is_empty() {
        tracing::warn!("no data_dir: running in memory; data is lost at exit");
        Graphs::open_in_memory(cfg.engine_config(), cfg.graphs_config())
    } else {
        Graphs::open(
            &cfg.server.data_dir,
            cfg.engine_config(),
            cfg.graphs_config(),
        )
    }
    .map_err(|e| format!("cannot open the database: {e}"))?;

    // First start: the initial administrator and, if asked for, a self-signed certificate.
    let report = cactusdb_server::bootstrap::prepare(&mut cfg, &|k| std::env::var(k).ok())?;
    if let Some((name, generated)) = &report.admin_created {
        match generated {
            Some(pw) => {
                eprintln!(
                    "\n==============================================================\n\
                     Created the administrator `{name}` with the generated password:\n\n    {pw}\n\n\
                     This is the only time it is shown. Change it with `cactusdb user passwd`,\n\
                     or start with CACTUSDB_INITIAL_ADMIN_PASSWORD to choose your own.\n\
                     =============================================================="
                );
                tracing::info!(user = %name, "created the initial administrator with a generated password");
            }
            None => {
                tracing::info!(user = %name, "created the initial administrator from the environment")
            }
        }
    }
    if let Some(fp) = &report.tls_fingerprint {
        eprintln!(
            "\nTLS: using a self-signed certificate. Its SHA-256 fingerprint is\n    {fp}\n\
             Pin it in your client, or connect with bolt+ssc:// to accept it without checking.\n\
             Replace it with a real certificate (tls.cert_file, tls.key_file) for anything shared.\n"
        );
        tracing::info!(fingerprint = %fp, "self-signed certificate in use");
    }

    // what the ready banner tells a person (the config is consumed by `start_with_graphs`)
    let tls_mode = cfg.tls.mode;
    let auth_on = cfg.auth.enabled;
    let dev = cfg.server.dev_mode;
    let self_signed = report.tls_fingerprint.is_some();
    let default_graph = graphs.default_name();
    let graph_count = graphs.len();

    let handle = cactusdb_server::start_with_graphs(cfg, graphs).map_err(|e| e.to_string())?;
    print_ready_banner(&ReadyInfo {
        version: env!("CARGO_PKG_VERSION"),
        bolt: handle.bolt_addr,
        ops: handle.ops_addr,
        tls_mode,
        self_signed,
        auth_on,
        dev,
        default_graph,
        graphs: graph_count,
    });
    let shared = handle.shared().clone();
    let (tx, rx) = std::sync::mpsc::channel::<i32>();
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP])
        .map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        for sig in signals.forever() {
            if sig == SIGHUP {
                let r = shared.reload_all();
                tracing::info!(?r, "reload on SIGHUP");
            } else {
                let _ = tx.send(sig);
                break;
            }
        }
    });
    let sig = rx.recv().unwrap_or(SIGTERM);
    let name = if sig == SIGINT { "SIGINT" } else { "SIGTERM" };
    tracing::info!(
        "received {name}: shutting down (finishing connections, checkpointing every graph)"
    );
    handle.shutdown();
    tracing::info!("CactusDB stopped cleanly, bye");
    Ok(())
}

struct ReadyInfo {
    version: &'static str,
    bolt: std::net::SocketAddr,
    ops: Option<std::net::SocketAddr>,
    tls_mode: cactusdb_server::config::TlsMode,
    self_signed: bool,
    auth_on: bool,
    dev: bool,
    default_graph: String,
    graphs: usize,
}

/// The block a person looking at the log (or `docker logs`) needs: that the server is ready, where,
/// how it is secured, and the connection string to use.
fn print_ready_banner(i: &ReadyInfo) {
    use cactusdb_server::config::TlsMode;
    let tls = match (i.tls_mode, i.self_signed) {
        (TlsMode::Disabled, _) => "no TLS",
        (_, true) => "TLS with a self-signed certificate",
        _ => "TLS",
    };
    let auth = if i.auth_on {
        "authentication on"
    } else {
        "NO authentication"
    };
    let host = if i.bolt.ip().is_unspecified() {
        "localhost".to_string()
    } else {
        i.bolt.ip().to_string()
    };
    let scheme = match (i.tls_mode, i.self_signed) {
        (TlsMode::Disabled, _) => "cactus",
        (_, true) => "cactus+ssc",
        _ => "cactus+s",
    };
    let user = if i.auth_on { "-u admin " } else { "" };
    eprintln!(
        "\nCactusDB {} is ready to accept connections.\n  Bolt    {}  ({tls}, {auth})\n  Ops     {}  (/healthz /readyz /metrics)\n  Graphs  {} (default: {})\n  Connect {scheme}://{host}:{}   e.g.  cactusdb shell --uri {scheme}://{host}:{} {user}\n  Stop    Ctrl+C (or SIGTERM): data is checkpointed before exit\n",
        i.version,
        i.bolt,
        i.ops.map_or("disabled".to_string(), |a| a.to_string()),
        i.graphs,
        i.default_graph,
        i.bolt.port(),
        i.bolt.port(),
    );
    if i.dev {
        eprintln!("  *** DEVELOPMENT MODE: anyone who can reach this port has full access. ***\n");
    }
}

fn user(cmd: UserCmd) -> Result<(), String> {
    let e = |e: cactusdb_server::auth::AuthError| e.to_string();
    match cmd {
        UserCmd::Add {
            name,
            role,
            pw,
            cfg,
        } => {
            let (path, _) = users_path(&cfg)?;
            let password = pw.get("Password: ")?;
            let mut f = UsersFile::read(&path).map_err(e)?;
            f.version = 1;
            f.add(&name, role, &password).map_err(e)?;
            f.write(&path).map_err(e)?;
            println!("added {name} ({role}) to {}", path.display());
        }
        UserCmd::Remove { name, cfg } => {
            let (path, _) = users_path(&cfg)?;
            let mut f = UsersFile::read(&path).map_err(e)?;
            f.remove(&name).map_err(e)?;
            f.write(&path).map_err(e)?;
            println!("removed {name}");
        }
        UserCmd::SetRole { name, role, cfg } => {
            let (path, _) = users_path(&cfg)?;
            let mut f = UsersFile::read(&path).map_err(e)?;
            f.set_role(&name, role).map_err(e)?;
            f.write(&path).map_err(e)?;
            println!("{name} is now {role}");
        }
        UserCmd::Passwd { name, pw, cfg } => {
            let (path, _) = users_path(&cfg)?;
            let password = pw.get("New password: ")?;
            let mut f = UsersFile::read(&path).map_err(e)?;
            f.set_password(&name, &password).map_err(e)?;
            f.write(&path).map_err(e)?;
            println!("password changed for {name}");
        }
        UserCmd::List { cfg } => {
            let (path, _) = users_path(&cfg)?;
            for u in UsersFile::read(&path).map_err(e)?.users {
                println!(
                    "{}\t{}{}",
                    u.name,
                    u.role,
                    if u.disabled { "\t(disabled)" } else { "" }
                );
            }
        }
    }
    Ok(())
}

fn shell(a: ShellArgs) -> Result<(), String> {
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    let mut out = std::io::stdout();
    let failed = if let Some(uri) = a.uri {
        // `cactus://`, `cactus+s://`, `cactus+ssc://` and the `bolt`/`neo4j` spellings; a bare
        // `host:port` still means plain Bolt.
        let text = if uri.contains("://") {
            uri.clone()
        } else {
            format!("bolt://{uri}")
        };
        let parsed = ConnectionUri::parse(&text).map_err(|e| e.to_string())?;
        let hostport = parsed.authority();
        let server_name = a
            .tls_server_name
            .clone()
            .unwrap_or_else(|| parsed.host.clone());
        let pin = a
            .tls_fingerprint
            .clone()
            .or_else(|| parsed.fingerprint.clone());
        let tls_of = |ca_file: String| ClientTls {
            ca_file,
            server_name: server_name.clone(),
            client_cert: None,
        };
        let (tls, trust) = match (parsed.tls, &a.tls_ca, pin) {
            (Tls::None, None, None) => (None, TlsTrust::CaFile),
            (_, _, Some(fp)) => (Some(tls_of(String::new())), TlsTrust::Fingerprint(fp)),
            (_, Some(ca), None) => (Some(tls_of(ca.clone())), TlsTrust::CaFile),
            (Tls::SelfSigned, None, None) => (Some(tls_of(String::new())), TlsTrust::AnySelfSigned),
            (Tls::Verified, None, None) => {
                return Err(format!(
                    "{}:// needs --tls-ca or a pinned fingerprint (--tls-fingerprint, or \
                     ?fingerprint=... in the URI); use the +ssc scheme to accept a self-signed \
                     certificate without checking it",
                    parsed.scheme
                ));
            }
        };
        let user = a
            .user
            .clone()
            .or_else(|| parsed.user.clone())
            .unwrap_or_default();
        let password = if user.is_empty() {
            String::new()
        } else if let (None, Some(p)) = (&a.user, &parsed.password) {
            p.clone()
        } else {
            a.pw.get("Password: ")?
        };
        let graph = a.graph.clone().or_else(|| parsed.graph.clone());
        let mut client = BoltClient::connect(
            &hostport,
            &ClientOptions {
                tls,
                trust,
                user,
                password,
                ..ClientOptions::default()
            },
        )
        .map_err(|e| e.to_string())?;
        if let Some(g) = &graph {
            client.select_graph(g);
        }
        repl::run(
            &mut Remote::new(client),
            stdin.lock(),
            &mut out,
            interactive,
        )
    } else {
        // The same layout the server uses (`<dir>/graphs/<name>`), so that a data directory can be
        // opened by either, one at a time.
        let ecfg = cactusdb_graph::Config::default();
        let gcfg = cactusdb_graph::GraphsConfig::default();
        let graphs = match &a.data_dir {
            Some(d) => Graphs::open(d, ecfg, gcfg),
            None => Graphs::open_in_memory(ecfg, gcfg),
        }
        .map_err(|e| e.to_string())?;
        let db = match &a.graph {
            Some(g) => graphs.get_or_create(g),
            None => Ok(graphs.default_graph()),
        }
        .map_err(|e| e.to_string())?;
        repl::run(
            &mut Embedded::with_graphs(graphs, db),
            stdin.lock(),
            &mut out,
            interactive,
        )
    }
    .map_err(|e| e.to_string())?;
    if failed > 0 && !interactive {
        return Err(format!("{failed} statement(s) failed"));
    }
    Ok(())
}

/// How this binary was built, one `key: value` per line (machine-checked by the image build).
fn build_info() -> String {
    format!(
        "version: {}\ngraphblas_kernels: {}\nopenmp: {}\ntarget: {}-{}\n",
        env!("CARGO_PKG_VERSION"),
        if cfg!(feature = "compact") {
            "compact"
        } else {
            "full"
        },
        if cfg!(feature = "openmp") {
            "on"
        } else {
            "off"
        },
        std::env::consts::ARCH,
        std::env::consts::OS,
    )
}

/// A compact build is for smoke tests only; say so loudly when one is started as a server.
fn print_build_banner() {
    if cfg!(feature = "compact") {
        tracing::warn!(
            "this binary was built with compact GraphBLAS kernels: it is for testing only and is much slower than a release build"
        );
    }
    if !cfg!(feature = "openmp") {
        tracing::info!("built without OpenMP: GraphBLAS runs single-threaded");
    }
}

fn healthcheck(addr: &str) -> Result<(), String> {
    use std::io::Write;
    let sock: std::net::SocketAddr = addr.parse().map_err(|e| format!("{addr}: {e}"))?;
    let mut s = std::net::TcpStream::connect_timeout(&sock, std::time::Duration::from_secs(3))
        .map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;
    s.write_all(b"GET /readyz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .map_err(|e| e.to_string())?;
    let mut out = String::new();
    s.read_to_string(&mut out).map_err(|e| e.to_string())?;
    if out.starts_with("HTTP/1.1 200") {
        Ok(())
    } else {
        Err(format!("not ready: {}", out.lines().next().unwrap_or("")))
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let r = match cli.command {
        Cmd::Serve(a) => serve(&a),
        Cmd::CheckConfig(a) => a.load().map(|c| {
            println!("{}", toml::to_string_pretty(&c).unwrap_or_default());
            eprintln!("configuration is valid");
        }),
        Cmd::User(c) => user(c),
        Cmd::Shell(a) => shell(a),
        Cmd::BuildInfo => {
            print!("{}", build_info());
            Ok(())
        }
        Cmd::Healthcheck { addr } => healthcheck(&addr),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
