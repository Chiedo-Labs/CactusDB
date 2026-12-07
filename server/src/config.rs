//! Server configuration: a TOML file, overridable by `--set section.key=value` and by
//! `CACTUSDB_SECTION__KEY` environment variables, validated before anything starts.
//!
//! Unknown keys are errors (a typo in a security setting must not be silently ignored).

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A configuration problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

fn cfg_err<T>(m: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(m.into()))
}

/// Whether and how TLS is used on the Bolt port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsMode {
    /// Plain Bolt only.
    Disabled,
    /// Both: the first byte of a connection tells TLS from plain Bolt.
    Optional,
    /// TLS only; plain connections are refused.
    Required,
}

/// Whether the key exchange must be post-quantum (ADR 0026).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PostQuantum {
    /// Offer a hybrid post-quantum key exchange first and fall back to a classical one for clients
    /// that have none (the default: every driver can still connect).
    #[default]
    Prefer,
    /// Accept only hybrid post-quantum key exchanges (X25519 or P-256 with ML-KEM-768) and only TLS
    /// 1.3. Clients without one (older TLS libraries, many drivers) cannot connect.
    Require,
}

/// Which symmetric cipher suites TLS offers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CipherSuites {
    /// The provider's defaults: AES-256-GCM, AES-128-GCM and ChaCha20-Poly1305.
    #[default]
    #[serde(rename = "default")]
    Default,
    /// AES-256-GCM only (the 256-bit key keeps a comfortable margin against Grover's algorithm).
    #[serde(rename = "aes-256-gcm")]
    Aes256Gcm,
}

/// The signature algorithm of the self-signed certificate that `tls.self_signed` generates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CertificateAlgorithm {
    /// ECDSA with P-256: every client can verify it, and a quantum computer could forge it.
    #[default]
    #[serde(rename = "ecdsa-p256")]
    EcdsaP256,
    /// ML-DSA-65 (FIPS 204, security category 3): post-quantum. Needs a client that supports ML-DSA
    /// certificates in TLS 1.3 (this server's own client and shell do; most drivers do not yet).
    #[serde(rename = "ml-dsa-65")]
    MlDsa65,
    /// ML-DSA-87 (security category 5), the level the NSA's CNSA 2.0 asks for.
    #[serde(rename = "ml-dsa-87")]
    MlDsa87,
}

impl CertificateAlgorithm {
    /// The name used in file names and log lines.
    pub const fn name(self) -> &'static str {
        match self {
            CertificateAlgorithm::EcdsaP256 => "ecdsa-p256",
            CertificateAlgorithm::MlDsa65 => "ml-dsa-65",
            CertificateAlgorithm::MlDsa87 => "ml-dsa-87",
        }
    }
}

/// Whether clients must present a certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientAuth {
    /// No client certificate is requested.
    None,
    /// A certificate is requested and verified if sent.
    Optional,
    /// A valid certificate is required (mutual TLS).
    Required,
}

/// The `[server]` section.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerSection {
    /// Directory of the durable database; empty runs an in-memory database.
    pub data_dir: String,
    /// Address of the Bolt listener.
    pub bolt_listen: String,
    /// Address advertised in routing tables; empty uses the connection's local address.
    pub advertised_address: String,
    /// Name of the default graph: the one a request that names no `db` uses. It always exists.
    pub database_name: String,
    /// Connections beyond this are closed at once.
    pub max_connections: usize,
    /// Seconds a new connection has to finish the TLS and Bolt handshakes.
    pub handshake_timeout_secs: u64,
    /// Seconds a connection may sit idle between messages (0 = never).
    pub idle_timeout_secs: u64,
    /// Seconds a message may take to arrive once its first byte has (slow-client defence).
    pub message_timeout_secs: u64,
    /// Seconds a write to a client may stall before the connection is dropped.
    pub write_timeout_secs: u64,
    /// Largest accepted message in bytes.
    pub max_message_bytes: usize,
    /// Seconds to let sessions finish at shutdown.
    pub shutdown_grace_secs: u64,
    /// Allow a plain (non-TLS) listener on a non-loopback address.
    pub allow_plaintext_remote: bool,
    /// Development mode: the single, loudly announced opt-in that allows what production
    /// refuses: no authentication and plain-text Bolt on a non-loopback address. It exists for
    /// the `cactusdb/cactusdb:dev` container image and local experiments; never use it on a
    /// network you do not fully control. Implies automatic creation of graphs.
    pub dev_mode: bool,
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            data_dir: String::new(),
            bolt_listen: "127.0.0.1:7687".into(),
            advertised_address: String::new(),
            database_name: "cactusdb".into(),
            max_connections: 1000,
            handshake_timeout_secs: 10,
            idle_timeout_secs: 1800,
            message_timeout_secs: 60,
            write_timeout_secs: 60,
            max_message_bytes: 64 << 20,
            shutdown_grace_secs: 30,
            allow_plaintext_remote: false,
            dev_mode: false,
        }
    }
}

/// The `[graphs]` section: named graphs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GraphsSection {
    /// The most graphs the server will hold.
    pub max_graphs: usize,
    /// Create a graph the first time a read-write client names it (`select_graph("social")`),
    /// instead of failing with `database_not_found`. Off by default: production graphs are
    /// created on purpose with `CREATE GRAPH`. Creating still needs the read-write role.
    pub auto_create: bool,
}

impl Default for GraphsSection {
    fn default() -> Self {
        Self {
            max_graphs: 64,
            auto_create: false,
        }
    }
}

/// The `[tls]` section.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TlsSection {
    /// Disabled, optional or required.
    pub mode: TlsMode,
    /// PEM certificate chain of the server.
    pub cert_file: String,
    /// PEM private key of the server.
    pub key_file: String,
    /// Client certificates: none, optional or required (mutual TLS).
    pub client_auth: ClientAuth,
    /// PEM CA certificates that sign client certificates.
    pub client_ca_file: String,
    /// `"1.2"` or `"1.3"`. `post_quantum = "require"` implies `"1.3"`.
    pub min_version: String,
    /// Post-quantum key exchange: `"prefer"` (default) or `"require"`.
    pub post_quantum: PostQuantum,
    /// Symmetric cipher suites: `"default"` or `"aes-256-gcm"` (AES-256-GCM only).
    pub cipher_suites: CipherSuites,
    /// Seconds between checks for changed certificate files (0 = only on SIGHUP or admin reload).
    pub reload_interval_secs: u64,
    /// With `mode = "required"` or `"optional"` and no `cert_file`/`key_file`: generate a
    /// self-signed certificate at start (kept in `<data_dir>/tls/`, so its fingerprint is stable
    /// across restarts) and log its SHA-256 fingerprint. Encrypts the connection out of the box;
    /// clients pin the fingerprint or accept self-signed certificates (`bolt+ssc://`). Replace it
    /// with a real certificate for anything that faces other people.
    pub self_signed: bool,
    /// Extra DNS names or IP addresses for the generated certificate (`localhost`, `127.0.0.1` and
    /// `::1` are always included).
    pub self_signed_names: Vec<String>,
    /// The signature algorithm of the generated certificate: `"ecdsa-p256"` (default),
    /// `"ml-dsa-65"` or `"ml-dsa-87"`. A certificate you provide yourself can use any algorithm
    /// the server's TLS library supports, ML-DSA included.
    pub self_signed_algorithm: CertificateAlgorithm,
}

impl TlsSection {
    /// The lowest TLS version that will be accepted: 1.3 when the key exchange must be
    /// post-quantum (TLS 1.2 has none), otherwise `min_version`.
    pub fn effective_min_version(&self) -> &str {
        if self.post_quantum == PostQuantum::Require {
            "1.3"
        } else {
            &self.min_version
        }
    }
}

impl Default for TlsSection {
    fn default() -> Self {
        Self {
            mode: TlsMode::Disabled,
            cert_file: String::new(),
            key_file: String::new(),
            client_auth: ClientAuth::None,
            client_ca_file: String::new(),
            min_version: "1.2".into(),
            post_quantum: PostQuantum::Prefer,
            cipher_suites: CipherSuites::Default,
            reload_interval_secs: 30,
            self_signed: false,
            self_signed_names: Vec::new(),
            self_signed_algorithm: CertificateAlgorithm::EcdsaP256,
        }
    }
}

/// The `[auth]` section.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthSection {
    /// `false` lets everyone in as an administrator (only for loopback development).
    pub enabled: bool,
    /// The users file; empty means `<data_dir>/users.json`.
    pub users_file: String,
    /// Failed logons for one name before it is locked out for `lockout_secs`.
    pub max_failed_attempts: u32,
    /// Seconds a name stays locked out.
    pub lockout_secs: u64,
    /// Password checks that may run at once (each uses about 19 MiB).
    pub max_concurrent_hashes: usize,
    /// On the first start with no users and no `CACTUSDB_INITIAL_ADMIN_PASSWORD`, create an
    /// administrator named `admin` with a random password and print it once in the log. This is
    /// what lets a bare `docker run` start a server that is authenticated from the first second.
    pub generate_initial_admin: bool,
}

impl Default for AuthSection {
    fn default() -> Self {
        Self {
            enabled: true,
            users_file: String::new(),
            max_failed_attempts: 5,
            lockout_secs: 60,
            max_concurrent_hashes: 4,
            generate_initial_admin: false,
        }
    }
}

/// The `[limits]` section.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitsSection {
    /// Default per-statement time limit in seconds (0 = none); a client `tx_timeout` can only lower it.
    pub query_timeout_secs: u64,
    /// Per-statement memory budget in MiB (0 = none).
    pub query_memory_limit_mb: usize,
    /// Longest an explicit transaction may stay open, in seconds.
    pub max_transaction_secs: u64,
    /// Open result streams one transaction may hold.
    pub max_open_results: usize,
}

impl Default for LimitsSection {
    fn default() -> Self {
        Self {
            query_timeout_secs: 0,
            query_memory_limit_mb: 1024,
            max_transaction_secs: 600,
            max_open_results: 64,
        }
    }
}

/// The `[engine]` section: the storage engine's settings (see `cactusdb_graph::Config`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EngineSection {
    /// `"always"`, `"interval"` or `"never"`.
    pub fsync: String,
    /// Writers allowed to wait for the write latch.
    pub max_queued_writers: usize,
    /// Seconds a writer waits for the latch.
    pub write_acquire_timeout_secs: u64,
    /// Seconds an idle write transaction may keep the latch while others wait.
    pub tx_idle_timeout_secs: u64,
    /// Seconds a write transaction may hold the latch.
    pub tx_max_duration_secs: u64,
    /// Bytes at which the log starts a new segment.
    pub wal_segment_bytes: u64,
    /// Log bytes that trigger an automatic checkpoint (0 = never).
    pub checkpoint_wal_bytes: u64,
    /// Delta merge baseline, ratio and ceiling (ADR 0018).
    pub delta_merge_threshold: usize,
    /// Merge once the delta exceeds this fraction of main.
    pub delta_merge_ratio: f64,
    /// Always merge above this many delta entries.
    pub delta_merge_max: usize,
    /// A read transaction older than this many seconds is killed (its memory is what an old
    /// snapshot costs while writers commit); 0 never kills by age.
    pub read_snapshot_max_age_secs: u64,
    /// A read transaction more than this many commits behind is killed; 0 never kills by lag.
    pub read_snapshot_max_lag: u64,
    /// Microseconds the writer that performs the shared `fsync` waits for queued writers to join
    /// it (group-commit tuning); 0 never waits.
    pub group_commit_delay_us: u64,
    /// Writers that must be queued for `group_commit_delay_us` to apply.
    pub group_commit_min_queued: usize,
}

impl Default for EngineSection {
    fn default() -> Self {
        let d = cactusdb_graph::Config::default();
        Self {
            fsync: "always".into(),
            max_queued_writers: d.max_queued_writers,
            write_acquire_timeout_secs: 30,
            tx_idle_timeout_secs: 60,
            tx_max_duration_secs: 600,
            wal_segment_bytes: d.wal_segment_bytes,
            checkpoint_wal_bytes: d.checkpoint_wal_bytes.unwrap_or(0),
            delta_merge_threshold: d.delta_merge_threshold,
            delta_merge_ratio: d.delta_merge_ratio,
            delta_merge_max: d.delta_merge_max,
            read_snapshot_max_age_secs: d.read_snapshot_max_age.map_or(0, |a| a.as_secs()),
            read_snapshot_max_lag: d.read_snapshot_max_lag.unwrap_or(0),
            group_commit_delay_us: d
                .group_commit_delay
                .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX)),
            group_commit_min_queued: d.group_commit_min_queued,
        }
    }
}

/// The `[ops]` section: the HTTP listener for health, metrics and admin.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpsSection {
    /// Address of the operations listener; empty disables it.
    pub listen: String,
    /// Serve `/metrics`.
    pub metrics: bool,
}

impl Default for OpsSection {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:7474".into(),
            metrics: true,
        }
    }
}

/// The `[log]` section.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogSection {
    /// An `EnvFilter` directive such as `info` or `cactusdb_server=debug`.
    pub level: String,
    /// `"text"` or `"json"`.
    pub format: String,
    /// Statements slower than this many milliseconds are logged at `warn` (0 = off).
    pub slow_query_ms: u64,
}

impl Default for LogSection {
    fn default() -> Self {
        Self {
            level: "info".into(),
            format: "text".into(),
            slow_query_ms: 1000,
        }
    }
}

/// The whole configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Listener, timeouts and storage location.
    pub server: ServerSection,
    /// TLS.
    pub tls: TlsSection,
    /// Authentication.
    pub auth: AuthSection,
    /// Per-statement and per-transaction limits.
    pub limits: LimitsSection,
    /// Storage engine settings.
    pub engine: EngineSection,
    /// Named graphs.
    pub graphs: GraphsSection,
    /// Health, metrics and admin endpoint.
    pub ops: OpsSection,
    /// Logging.
    pub log: LogSection,
}

fn secs(n: u64) -> Option<Duration> {
    (n > 0).then(|| Duration::from_secs(n))
}

impl Config {
    /// Reads `path` (if any), then applies `overrides` (`section.key=value`) and the environment.
    pub fn load(
        path: Option<&Path>,
        overrides: &[String],
        env: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Config, ConfigError> {
        let mut doc: toml::Value = match path {
            Some(p) => {
                let text = std::fs::read_to_string(p)
                    .map_err(|e| ConfigError(format!("cannot read {}: {e}", p.display())))?;
                toml::from_str::<toml::Value>(&text)
                    .map_err(|e| ConfigError(format!("{}: {e}", p.display())))?
            }
            None => toml::Value::Table(Default::default()),
        };
        for (k, v) in env {
            if let Some(rest) = k.strip_prefix("CACTUSDB_")
                && rest.contains("__")
            {
                let key = rest.to_ascii_lowercase().replace("__", ".");
                apply_override(&mut doc, &key, &v)?;
            }
        }
        for o in overrides {
            let Some((k, v)) = o.split_once('=') else {
                return cfg_err(format!("override `{o}` must look like section.key=value"));
            };
            apply_override(&mut doc, k.trim(), v)?;
        }
        let cfg: Config = doc
            .try_into()
            .map_err(|e: toml::de::Error| ConfigError(e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// The users file in effect.
    pub fn users_file(&self) -> Option<PathBuf> {
        if !self.auth.users_file.is_empty() {
            Some(PathBuf::from(&self.auth.users_file))
        } else if !self.server.data_dir.is_empty() {
            Some(Path::new(&self.server.data_dir).join("users.json"))
        } else {
            None
        }
    }

    /// Resolves the Bolt listen address.
    pub fn bolt_addr(&self) -> Result<SocketAddr, ConfigError> {
        resolve(&self.server.bolt_listen, "server.bolt_listen")
    }

    /// Resolves the operations listen address, if enabled.
    pub fn ops_addr(&self) -> Result<Option<SocketAddr>, ConfigError> {
        if self.ops.listen.is_empty() {
            Ok(None)
        } else {
            resolve(&self.ops.listen, "ops.listen").map(Some)
        }
    }

    /// Checks everything that can be checked without starting: ranges, files and the secure-default
    /// rules (no plain-text remote listener, no anonymous remote access).
    pub fn validate(&self) -> Result<(), ConfigError> {
        let addr = self.bolt_addr()?;
        let remote = !addr.ip().is_loopback();
        let plain_possible = self.tls.mode != TlsMode::Required;
        let dev = self.server.dev_mode;
        if remote && plain_possible && !self.server.allow_plaintext_remote && !dev {
            return cfg_err(format!(
                "server.bolt_listen {addr} is not a loopback address, so tls.mode must be \"required\" \
                 (or set server.allow_plaintext_remote = true to accept plain-text Bolt there)"
            ));
        }
        if remote && !self.auth.enabled && !dev {
            return cfg_err(
                "auth.enabled = false is only allowed on a loopback address \
                 (or with server.dev_mode = true, which is for development only)",
            );
        }
        if let Some(a) = self.ops_addr()?
            && !a.ip().is_loopback()
            && !self.auth.enabled
            && !dev
        {
            return cfg_err("ops.listen on a non-loopback address needs auth.enabled = true");
        }
        if self.tls.mode != TlsMode::Disabled {
            let files = !self.tls.cert_file.is_empty() || !self.tls.key_file.is_empty();
            if files && (self.tls.cert_file.is_empty() || self.tls.key_file.is_empty()) {
                return cfg_err("tls.cert_file and tls.key_file must be set together");
            }
            if !files && !self.tls.self_signed {
                return cfg_err(
                    "tls.cert_file and tls.key_file are required when TLS is on \
                     (or set tls.self_signed = true to generate a certificate)",
                );
            }
            if self.tls.self_signed && files {
                return cfg_err("tls.self_signed cannot be combined with tls.cert_file/key_file");
            }
            if self.tls.self_signed && self.tls.client_auth != ClientAuth::None {
                return cfg_err("tls.self_signed cannot be combined with client certificates");
            }
            if self.tls.client_auth != ClientAuth::None && self.tls.client_ca_file.is_empty() {
                return cfg_err(
                    "tls.client_ca_file is required when tls.client_auth is not \"none\"",
                );
            }
            if !matches!(self.tls.min_version.as_str(), "1.2" | "1.3") {
                return cfg_err("tls.min_version must be \"1.2\" or \"1.3\"");
            }
            if self.tls.self_signed_algorithm != CertificateAlgorithm::EcdsaP256
                && !self.tls.self_signed
            {
                return cfg_err(
                    "tls.self_signed_algorithm applies to the generated certificate: set \
                     tls.self_signed = true (a certificate you provide has the algorithm it has)",
                );
            }
        }
        if self.auth.enabled && self.users_file().is_none() {
            return cfg_err(
                "auth.enabled needs a users file: set server.data_dir or auth.users_file",
            );
        }
        if !matches!(self.engine.fsync.as_str(), "always" | "interval" | "never") {
            return cfg_err("engine.fsync must be \"always\", \"interval\" or \"never\"");
        }
        if !matches!(self.log.format.as_str(), "text" | "json") {
            return cfg_err("log.format must be \"text\" or \"json\"");
        }
        if self.server.max_connections == 0 {
            return cfg_err("server.max_connections must be at least 1");
        }
        if self.server.max_message_bytes < 1024 {
            return cfg_err("server.max_message_bytes must be at least 1024");
        }
        if self.auth.max_concurrent_hashes == 0 {
            return cfg_err("auth.max_concurrent_hashes must be at least 1");
        }
        if self.graphs.max_graphs == 0 {
            return cfg_err("graphs.max_graphs must be at least 1");
        }
        if cactusdb_graph::canonical_graph_name(&self.server.database_name).is_err() {
            return cfg_err(format!(
                "server.database_name {:?} is not a valid graph name (1-63 characters of letters, \
                 digits, `.`, `_`, `-`; not `system`)",
                self.server.database_name
            ));
        }
        if self.limits.max_open_results == 0 {
            return cfg_err("limits.max_open_results must be at least 1");
        }
        Ok(())
    }

    /// The storage engine's configuration.
    pub fn engine_config(&self) -> cactusdb_graph::Config {
        let e = &self.engine;
        cactusdb_graph::Config {
            fsync: match e.fsync.as_str() {
                "never" => cactusdb_graph::FsyncPolicy::Never,
                "interval" => cactusdb_graph::FsyncPolicy::Interval(Duration::from_millis(100)),
                _ => cactusdb_graph::FsyncPolicy::Always,
            },
            max_queued_writers: e.max_queued_writers,
            write_acquire_timeout: secs(e.write_acquire_timeout_secs),
            tx_idle_timeout: secs(e.tx_idle_timeout_secs),
            tx_max_duration: secs(e.tx_max_duration_secs),
            wal_segment_bytes: e.wal_segment_bytes,
            checkpoint_wal_bytes: (e.checkpoint_wal_bytes > 0).then_some(e.checkpoint_wal_bytes),
            delta_merge_threshold: e.delta_merge_threshold,
            delta_merge_ratio: e.delta_merge_ratio,
            delta_merge_max: e.delta_merge_max,
            read_snapshot_max_age: secs(e.read_snapshot_max_age_secs),
            read_snapshot_max_lag: (e.read_snapshot_max_lag > 0).then_some(e.read_snapshot_max_lag),
            group_commit_delay: (e.group_commit_delay_us > 0)
                .then(|| Duration::from_micros(e.group_commit_delay_us)),
            group_commit_min_queued: e.group_commit_min_queued.max(1),
            ..cactusdb_graph::Config::default()
        }
    }

    /// The graph registry's options.
    pub fn graphs_config(&self) -> cactusdb_graph::GraphsConfig {
        cactusdb_graph::GraphsConfig {
            default_graph: self.server.database_name.clone(),
            max_graphs: self.graphs.max_graphs,
        }
    }

    /// `true` if clients may create a graph just by naming it.
    pub fn auto_create_graphs(&self) -> bool {
        self.graphs.auto_create || self.server.dev_mode
    }

    pub(crate) fn handshake_timeout(&self) -> Duration {
        Duration::from_secs(self.server.handshake_timeout_secs.max(1))
    }
    pub(crate) fn idle_timeout(&self) -> Option<Duration> {
        secs(self.server.idle_timeout_secs)
    }
    pub(crate) fn message_timeout(&self) -> Duration {
        Duration::from_secs(self.server.message_timeout_secs.max(1))
    }
    pub(crate) fn write_timeout(&self) -> Duration {
        Duration::from_secs(self.server.write_timeout_secs.max(1))
    }
}

fn resolve(s: &str, key: &str) -> Result<SocketAddr, ConfigError> {
    s.to_socket_addrs()
        .map_err(|e| ConfigError(format!("{key} = {s:?}: {e}")))?
        .next()
        .ok_or_else(|| ConfigError(format!("{key} = {s:?} resolves to no address")))
}

/// Sets `section.key` in a TOML document, reading the value as a TOML scalar when it parses as one
/// (`true`, `42`, `0.5`, `"x"`) and as a plain string otherwise.
pub fn apply_override(doc: &mut toml::Value, key: &str, raw: &str) -> Result<(), ConfigError> {
    let Some((section, name)) = key.split_once('.') else {
        return cfg_err(format!("override key `{key}` must look like section.key"));
    };
    let value = toml::from_str::<toml::Value>(&format!("v = {raw}"))
        .ok()
        .and_then(|t| t.get("v").cloned())
        .unwrap_or_else(|| toml::Value::String(raw.to_string()));
    let table = doc
        .as_table_mut()
        .ok_or_else(|| ConfigError("configuration root must be a table".into()))?;
    let sec = table
        .entry(section.to_string())
        .or_insert_with(|| toml::Value::Table(Default::default()))
        .as_table_mut()
        .ok_or_else(|| ConfigError(format!("`{section}` is not a section")))?;
    sec.insert(name.to_string(), value);
    Ok(())
}

/// `true` if `ip` is a loopback address.
pub fn is_loopback(ip: IpAddr) -> bool {
    ip.is_loopback()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str, ov: &[&str]) -> Result<Config, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.toml");
        std::fs::write(&p, text).unwrap();
        let ov: Vec<String> = ov.iter().map(|s| s.to_string()).collect();
        Config::load(Some(&p), &ov, Vec::new())
    }

    #[test]
    fn defaults_are_secure_and_valid_once_a_users_file_exists() {
        let c = load("[server]\ndata_dir = \"d\"\n", &[]).unwrap();
        assert_eq!(c.server.bolt_listen, "127.0.0.1:7687");
        assert!(c.auth.enabled);
        assert_eq!(c.tls.mode, TlsMode::Disabled);
        // an in-memory server with auth on has nowhere to keep users
        assert!(load("", &[]).is_err());
        assert!(load("[auth]\nenabled = false\n", &[]).is_ok());
    }

    #[test]
    fn unknown_keys_and_bad_values_are_errors() {
        assert!(load("[server]\ndata_dir = \"d\"\nbolt_listn = \"x\"\n", &[]).is_err());
        assert!(
            load(
                "[server]\ndata_dir = \"d\"\n[engine]\nfsync = \"sometimes\"\n",
                &[]
            )
            .is_err()
        );
        assert!(load("[server]\ndata_dir = \"d\"\n[tls]\nmin_version = \"1.0\"\nmode = \"required\"\ncert_file = \"a\"\nkey_file = \"b\"\n", &[]).is_err());
    }

    #[test]
    fn the_post_quantum_tls_options_parse_and_default_to_the_compatible_choice() {
        let base = "[server]\ndata_dir = \"d\"\n[tls]\nmode = \"required\"\nself_signed = true\n";
        let d = load(base, &[]).unwrap();
        assert_eq!(d.tls.post_quantum, PostQuantum::Prefer);
        assert_eq!(d.tls.cipher_suites, CipherSuites::Default);
        assert_eq!(d.tls.self_signed_algorithm, CertificateAlgorithm::EcdsaP256);
        assert_eq!(d.tls.effective_min_version(), "1.2");

        let strict = load(
            &format!(
                "{base}post_quantum = \"require\"\ncipher_suites = \"aes-256-gcm\"\n\
                 self_signed_algorithm = \"ml-dsa-87\"\n"
            ),
            &[],
        )
        .unwrap();
        assert_eq!(strict.tls.post_quantum, PostQuantum::Require);
        assert_eq!(strict.tls.cipher_suites, CipherSuites::Aes256Gcm);
        assert_eq!(
            strict.tls.self_signed_algorithm,
            CertificateAlgorithm::MlDsa87
        );
        // post-quantum key exchange exists only in TLS 1.3, so requiring it implies 1.3
        assert_eq!(strict.tls.effective_min_version(), "1.3");

        for bad in [
            "post_quantum = \"always\"\n",
            "cipher_suites = \"aes-128-gcm\"\n",
            "self_signed_algorithm = \"rsa\"\n",
        ] {
            assert!(load(&format!("{base}{bad}"), &[]).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_certificate_algorithm_is_for_the_generated_certificate_only() {
        let files = "[server]\ndata_dir = \"d\"\n[tls]\nmode = \"required\"\ncert_file = \"a\"\n\
                     key_file = \"b\"\nself_signed_algorithm = \"ml-dsa-65\"\n";
        let e = load(files, &[]).unwrap_err();
        assert!(e.0.contains("self_signed_algorithm"), "{e}");
    }

    #[test]
    fn a_remote_plain_text_listener_must_be_asked_for() {
        let base = "[server]\ndata_dir = \"d\"\nbolt_listen = \"0.0.0.0:7687\"\n";
        let e = load(base, &[]).unwrap_err();
        assert!(e.0.contains("tls.mode"), "{e}");
        assert!(load(&format!("{base}allow_plaintext_remote = true\n"), &[]).is_ok());
        let tls =
            format!("{base}[tls]\nmode = \"required\"\ncert_file = \"c\"\nkey_file = \"k\"\n");
        assert!(load(&tls, &[]).is_ok());
        assert!(load("[server]\nbolt_listen = \"0.0.0.0:1\"\nallow_plaintext_remote = true\n[auth]\nenabled = false\n", &[]).is_err());
    }

    #[test]
    fn overrides_and_environment_win_over_the_file() {
        let c = load(
            "[server]\ndata_dir = \"d\"\nmax_connections = 5\n",
            &[
                "server.max_connections=7",
                "log.format=json",
                "limits.query_timeout_secs=3",
            ],
        )
        .unwrap();
        assert_eq!(
            (
                c.server.max_connections,
                c.log.format.as_str(),
                c.limits.query_timeout_secs
            ),
            (7, "json", 3)
        );
        let env = vec![
            ("CACTUSDB_SERVER__DATA_DIR".to_string(), "/x".to_string()),
            (
                "CACTUSDB_SERVER__MAX_CONNECTIONS".to_string(),
                "9".to_string(),
            ),
            (
                "CACTUSDB_INITIAL_ADMIN_PASSWORD".to_string(),
                "ignored".to_string(),
            ),
        ];
        let c = Config::load(None, &[], env).unwrap();
        assert_eq!(
            (c.server.data_dir.as_str(), c.server.max_connections),
            ("/x", 9)
        );
        assert!(Config::load(None, &["nokey".into()], Vec::new()).is_err());
    }

    #[test]
    fn the_engine_section_maps_to_the_engine_config() {
        let c = load("[server]\ndata_dir = \"d\"\n[engine]\nfsync = \"never\"\ncheckpoint_wal_bytes = 0\ntx_idle_timeout_secs = 0\n", &[]).unwrap();
        let e = c.engine_config();
        assert_eq!(e.fsync, cactusdb_graph::FsyncPolicy::Never);
        assert_eq!(e.checkpoint_wal_bytes, None);
        assert_eq!(e.tx_idle_timeout, None);
    }
}
