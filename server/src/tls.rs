//! TLS with rustls: certificate loading, optional mutual TLS, and reload without a restart.
//!
//! The server holds the current `ServerConfig` behind a lock; each new connection takes the config
//! that is current when it arrives, so a reload affects new connections only and never interrupts
//! a running session. A reload that fails (unreadable or mismatched files) is reported and the
//! previous certificate stays in force.

use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig, ServerConnection, StreamOwned};

use crate::config::{CertificateAlgorithm, CipherSuites, ClientAuth, PostQuantum, TlsSection};

/// A TLS configuration problem.
#[derive(Debug)]
pub struct TlsError(pub String);

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TlsError {}

fn terr<T>(m: impl Into<String>) -> Result<T, TlsError> {
    Err(TlsError(m.into()))
}

/// Reads PEM certificates from a file.
pub fn load_certs(path: &str) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let certs: Vec<_> = CertificateDer::pem_file_iter(path)
        .map_err(|e| TlsError(format!("cannot read certificates from {path}: {e}")))?
        .collect::<Result<_, _>>()
        .map_err(|e| TlsError(format!("invalid certificate in {path}: {e}")))?;
    if certs.is_empty() {
        return terr(format!("{path} contains no certificates"));
    }
    Ok(certs)
}

/// Reads a PEM private key from a file.
pub fn load_key(path: &str) -> Result<PrivateKeyDer<'static>, TlsError> {
    PrivateKeyDer::from_pem_file(path)
        .map_err(|e| TlsError(format!("cannot read a private key from {path}: {e}")))
}

/// The TLS crypto provider for the `[tls]` section: AWS-LC with the key exchange and
/// cipher suite policy.
///
/// * `post_quantum = "prefer"` keeps the provider's defaults, whose first choice is the hybrid
///   X25519 + ML-KEM-768 key exchange, with classical groups as the fallback.
/// * `post_quantum = "require"` offers only the hybrid groups (X25519 and P-256, each with
///   ML-KEM-768), so a client without a post-quantum key exchange fails the handshake.
/// * `cipher_suites = "aes-256-gcm"` offers only the AES-256-GCM suites.
pub fn crypto_provider(t: &TlsSection) -> Arc<rustls::crypto::CryptoProvider> {
    use rustls::crypto::aws_lc_rs::{cipher_suite, kx_group};
    let mut p = rustls::crypto::aws_lc_rs::default_provider();
    if t.post_quantum == PostQuantum::Require {
        p.kx_groups = vec![kx_group::X25519MLKEM768, kx_group::SECP256R1MLKEM768];
    }
    if t.cipher_suites == CipherSuites::Aes256Gcm {
        p.cipher_suites = vec![
            cipher_suite::TLS13_AES_256_GCM_SHA384,
            cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            cipher_suite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
        ];
    }
    Arc::new(p)
}

/// Builds a `ServerConfig` from the `[tls]` section.
pub fn build_server_config(t: &TlsSection) -> Result<ServerConfig, TlsError> {
    let provider = crypto_provider(t);
    let versions: &[&'static rustls::SupportedProtocolVersion] =
        if t.effective_min_version() == "1.3" {
            &[&rustls::version::TLS13]
        } else {
            rustls::ALL_VERSIONS
        };
    let builder = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .map_err(|e| TlsError(format!("TLS versions: {e}")))?;
    let builder = match t.client_auth {
        ClientAuth::None => builder.with_no_client_auth(),
        mode => {
            let mut roots = RootCertStore::empty();
            for c in load_certs(&t.client_ca_file)? {
                roots
                    .add(c)
                    .map_err(|e| TlsError(format!("client CA in {}: {e}", t.client_ca_file)))?;
            }
            let b =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), crypto_provider(t));
            let b = if mode == ClientAuth::Optional {
                b.allow_unauthenticated()
            } else {
                b
            };
            builder.with_client_cert_verifier(
                b.build()
                    .map_err(|e| TlsError(format!("client verifier: {e}")))?,
            )
        }
    };
    builder
        .with_single_cert(load_certs(&t.cert_file)?, load_key(&t.key_file)?)
        .map_err(|e| {
            TlsError(format!(
                "certificate and key do not match or are unusable: {e}"
            ))
        })
}

fn stamp(paths: &[&str]) -> Vec<Option<SystemTime>> {
    paths
        .iter()
        .map(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
        .collect()
}

/// The current server TLS configuration, replaceable at run time.
#[derive(Debug)]
pub struct TlsState {
    cfg: TlsSection,
    current: RwLock<Arc<ServerConfig>>,
    stamps: RwLock<Vec<Option<SystemTime>>>,
}

impl TlsState {
    /// Loads the configuration; fails if the files are unusable.
    pub fn load(cfg: &TlsSection) -> Result<TlsState, TlsError> {
        let c = build_server_config(cfg)?;
        let s = TlsState {
            cfg: cfg.clone(),
            current: RwLock::new(Arc::new(c)),
            stamps: RwLock::new(Vec::new()),
        };
        *s.stamps.write().unwrap_or_else(|e| e.into_inner()) = s.file_stamps();
        Ok(s)
    }

    fn file_stamps(&self) -> Vec<Option<SystemTime>> {
        let mut paths = vec![self.cfg.cert_file.as_str(), self.cfg.key_file.as_str()];
        if !self.cfg.client_ca_file.is_empty() {
            paths.push(self.cfg.client_ca_file.as_str());
        }
        stamp(&paths)
    }

    /// The configuration for the next connection.
    pub fn config(&self) -> Arc<ServerConfig> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Re-reads the files. On an error the previous configuration stays in force.
    pub fn reload(&self) -> Result<(), TlsError> {
        let c = build_server_config(&self.cfg)?;
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(c);
        *self.stamps.write().unwrap_or_else(|e| e.into_inner()) = self.file_stamps();
        Ok(())
    }

    /// `true` if a certificate, key or client CA file changed since the last load.
    pub fn files_changed(&self) -> bool {
        *self.stamps.read().unwrap_or_else(|e| e.into_inner()) != self.file_stamps()
    }

    /// The paths watched for changes.
    pub fn watched(&self) -> Vec<PathBuf> {
        let mut v = vec![
            PathBuf::from(&self.cfg.cert_file),
            PathBuf::from(&self.cfg.key_file),
        ];
        if !self.cfg.client_ca_file.is_empty() {
            v.push(PathBuf::from(&self.cfg.client_ca_file));
        }
        v
    }
}

/// A client connection, plain or TLS.
#[derive(Debug)]
pub enum Conn {
    /// Plain Bolt.
    Plain(TcpStream),
    /// Bolt inside TLS.
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl Conn {
    /// The underlying socket (for timeouts and addresses).
    pub fn socket(&self) -> &TcpStream {
        match self {
            Conn::Plain(s) => s,
            Conn::Tls(s) => &s.sock,
        }
    }

    /// `true` if the connection is inside TLS.
    pub fn is_tls(&self) -> bool {
        matches!(self, Conn::Tls(_))
    }

    /// The subject of the client certificate, if one was presented and verified.
    pub fn peer_certificate_present(&self) -> bool {
        match self {
            Conn::Plain(_) => false,
            Conn::Tls(s) => s.conn.peer_certificates().is_some_and(|c| !c.is_empty()),
        }
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            Conn::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            Conn::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
        }
    }
}

/// SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> Vec<u8> {
    aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data)
        .as_ref()
        .to_vec()
}

/// Generates (or reuses) a self-signed certificate for `tls.self_signed` and points the TLS
/// settings at it. The files live in `<data_dir>/tls/`, so the certificate, and the fingerprint
/// clients pin, stay the same across restarts; with no data directory they go to a fresh
/// temporary directory. Returns the certificate's SHA-256 fingerprint. `tls.self_signed` and
/// `tls.self_signed_algorithm` are consumed: afterwards `tls` points at the files.
///
/// # Errors
/// If the certificate cannot be generated or the files cannot be written.
pub fn ensure_self_signed(t: &mut TlsSection, data_dir: &str) -> Result<String, TlsError> {
    let dir = if data_dir.is_empty() {
        std::env::temp_dir().join(format!("cactusdb-tls-{}", std::process::id()))
    } else {
        PathBuf::from(data_dir).join("tls")
    };
    // The default algorithm keeps the file names of earlier versions, so an existing certificate
    // (and the fingerprint clients pinned) survives an upgrade; another algorithm has files of its
    // own, so switching back and forth does not regenerate anything.
    let alg = t.self_signed_algorithm;
    let (cert_path, key_path) = if alg == CertificateAlgorithm::EcdsaP256 {
        (dir.join("cert.pem"), dir.join("key.pem"))
    } else {
        (
            dir.join(format!("cert-{}.pem", alg.name())),
            dir.join(format!("key-{}.pem", alg.name())),
        )
    };
    if !(cert_path.is_file() && key_path.is_file()) {
        fs::create_dir_all(&dir).map_err(|e| TlsError(format!("{}: {e}", dir.display())))?;
        let mut names: Vec<String> = ["localhost", "127.0.0.1", "::1"].map(String::from).to_vec();
        names.extend(t.self_signed_names.iter().cloned());
        let mut params = rcgen::CertificateParams::new(names)
            .map_err(|e| TlsError(format!("self-signed certificate names: {e}")))?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "CactusDB self-signed");
        let key = rcgen::KeyPair::generate_for(match alg {
            CertificateAlgorithm::EcdsaP256 => &rcgen::PKCS_ECDSA_P256_SHA256,
            CertificateAlgorithm::MlDsa65 => &rcgen::PKCS_ML_DSA_65,
            CertificateAlgorithm::MlDsa87 => &rcgen::PKCS_ML_DSA_87,
        })
        .map_err(|e| TlsError(format!("generate {} key: {e}", alg.name())))?;
        let cert = params
            .self_signed(&key)
            .map_err(|e| TlsError(format!("generate certificate: {e}")))?;
        write_private(&key_path, key.serialize_pem().as_bytes())?;
        fs::write(&cert_path, cert.pem())
            .map_err(|e| TlsError(format!("{}: {e}", cert_path.display())))?;
    }
    let certs = load_certs(&cert_path.to_string_lossy())?;
    let first = certs
        .first()
        .ok_or_else(|| TlsError(format!("{} holds no certificate", cert_path.display())))?;
    let fingerprint = cactusdb_protocol::fingerprint::to_hex(&sha256(first.as_ref()));
    t.cert_file = cert_path.to_string_lossy().into_owned();
    t.key_file = key_path.to_string_lossy().into_owned();
    // Consumed, like `self_signed`: from here on these are ordinary certificate files, and the
    // configuration must validate again (an algorithm without `self_signed` is an error).
    t.self_signed = false;
    t.self_signed_algorithm = CertificateAlgorithm::EcdsaP256;
    Ok(fingerprint)
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<(), TlsError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| TlsError(format!("{}: {e}", path.display())))?;
        f.write_all(bytes)
            .map_err(|e| TlsError(format!("{}: {e}", path.display())))
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes).map_err(|e| TlsError(format!("{}: {e}", path.display())))
    }
}

#[cfg(test)]
mod self_signed_tests {
    use super::*;

    #[test]
    fn a_self_signed_certificate_is_generated_once_and_reused() {
        let dir = std::env::temp_dir().join(format!("cactusdb-ss-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut t = TlsSection {
            self_signed: true,
            ..TlsSection::default()
        };
        let a = ensure_self_signed(&mut t, &dir.to_string_lossy()).unwrap();
        assert!(!t.self_signed && t.cert_file.ends_with("cert.pem"));
        let mut t2 = TlsSection {
            self_signed: true,
            ..TlsSection::default()
        };
        let b = ensure_self_signed(&mut t2, &dir.to_string_lossy()).unwrap();
        assert_eq!(a, b, "the fingerprint is stable across restarts");
        assert_eq!(a.split(':').count(), 32);
        let _ = fs::remove_dir_all(&dir);
    }

    /// DER content of the ML-DSA algorithm identifiers (2.16.840.1.101.3.4.3.17 to .19).
    fn ml_dsa_oid(last: u8) -> [u8; 9] {
        [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, last]
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn ml_dsa_certificates_are_generated_with_files_of_their_own_and_usable_for_tls() {
        let dir = std::env::temp_dir().join(format!("cactusdb-ss-pq-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let dir_s = dir.to_string_lossy().into_owned();

        // the default algorithm keeps the file names (and so the fingerprints) of earlier versions
        let mut ec = TlsSection {
            self_signed: true,
            ..TlsSection::default()
        };
        let ec_fp = ensure_self_signed(&mut ec, &dir_s).unwrap();
        assert!(ec.cert_file.ends_with("cert.pem") && ec.key_file.ends_with("key.pem"));

        for (alg, scheme, oid) in [
            (
                CertificateAlgorithm::MlDsa65,
                rustls::SignatureScheme::ML_DSA_65,
                0x12,
            ),
            (
                CertificateAlgorithm::MlDsa87,
                rustls::SignatureScheme::ML_DSA_87,
                0x13,
            ),
        ] {
            let mut t = TlsSection {
                self_signed: true,
                self_signed_algorithm: alg,
                ..TlsSection::default()
            };
            let a = ensure_self_signed(&mut t, &dir_s).unwrap();
            assert!(
                t.cert_file.ends_with(&format!("cert-{}.pem", alg.name())),
                "{}",
                t.cert_file
            );
            assert_ne!(a, ec_fp, "another algorithm is another certificate");

            // the certificate carries an ML-DSA public key ...
            let certs = load_certs(&t.cert_file).unwrap();
            assert!(
                contains(certs[0].as_ref(), &ml_dsa_oid(oid)),
                "{}",
                alg.name()
            );
            // ... and the TLS library can sign with the key that was written for it
            let key = load_key(&t.key_file).unwrap();
            let signer = rustls::crypto::aws_lc_rs::default_provider()
                .key_provider
                .load_private_key(key)
                .expect("rustls loads the ML-DSA key rcgen wrote");
            assert!(signer.choose_scheme(&[scheme]).is_some(), "{}", alg.name());

            // generated once and reused, like the default
            let mut again = TlsSection {
                self_signed: true,
                self_signed_algorithm: alg,
                ..TlsSection::default()
            };
            assert_eq!(ensure_self_signed(&mut again, &dir_s).unwrap(), a);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_provider_follows_the_key_exchange_and_cipher_policy() {
        let names = |p: &rustls::crypto::CryptoProvider| -> Vec<String> {
            p.kx_groups
                .iter()
                .map(|g| format!("{:?}", g.name()))
                .collect()
        };
        let prefer = crypto_provider(&TlsSection::default());
        let n = names(&prefer);
        assert_eq!(n[0], "X25519MLKEM768", "post-quantum first by default");
        assert!(
            n.iter().any(|g| g == "X25519"),
            "with a classical fallback: {n:?}"
        );

        let require = crypto_provider(&TlsSection {
            post_quantum: PostQuantum::Require,
            ..TlsSection::default()
        });
        assert_eq!(names(&require), ["X25519MLKEM768", "secp256r1MLKEM768"]);

        let aes = crypto_provider(&TlsSection {
            cipher_suites: CipherSuites::Aes256Gcm,
            ..TlsSection::default()
        });
        assert!(!aes.cipher_suites.is_empty());
        assert!(
            aes.cipher_suites
                .iter()
                .all(|s| format!("{:?}", s.suite()).contains("AES_256_GCM")),
            "{:?}",
            aes.cipher_suites
                .iter()
                .map(|s| s.suite())
                .collect::<Vec<_>>()
        );
        assert!(prefer.cipher_suites.len() > aes.cipher_suites.len());
    }
}
