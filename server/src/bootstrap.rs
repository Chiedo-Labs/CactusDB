//! What a first start does before the listeners come up: the zero-configuration paths that let a
//! bare `docker run` produce a server that is encrypted and authenticated from the first second.
//!
//! * **Initial administrator.** With auth on and no users yet, the first administrator comes from
//!   `CACTUSDB_INITIAL_ADMIN_PASSWORD` (or `..._FILE`, for container secrets), and, only if
//!   `auth.generate_initial_admin` is set, from a random password printed once in the log.
//! * **Self-signed certificate.** With `tls.self_signed`, a certificate is generated into the data
//!   directory and its fingerprint logged, so clients can pin it (`bolt+ssc://` accepts it
//!   without checking).
//!
//! Neither is on by default: a bare-metal `cactusdb serve` still refuses to start without users or
//! a certificate. The container images turn them on (`docker/cactusdb.toml`).

use argon2::password_hash::rand_core::{OsRng, RngCore};

use crate::auth::{Role, UsersFile};
use crate::config::{Config, TlsMode};

/// What the bootstrap did, for logging and tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    /// The administrator created, and the password if it was generated.
    pub admin_created: Option<(String, Option<String>)>,
    /// SHA-256 fingerprint of the self-signed certificate in use.
    pub tls_fingerprint: Option<String>,
}

/// A random password of `len` letters and digits (rejection sampling: no modulo bias).
pub fn random_password(len: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let limit = 256 - (256 % ALPHABET.len());
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    while out.len() < len {
        OsRng.fill_bytes(&mut buf);
        for b in buf {
            if (b as usize) < limit && out.len() < len {
                out.push(ALPHABET[(b as usize) % ALPHABET.len()] as char);
            }
        }
    }
    out
}

/// Runs the first-start steps against `cfg` (which may be adjusted: the self-signed certificate
/// fills in the certificate paths).
///
/// # Errors
/// A message if the users file or the certificate cannot be written.
pub fn prepare(cfg: &mut Config, env: &dyn Fn(&str) -> Option<String>) -> Result<Report, String> {
    let mut report = Report::default();

    if cfg.auth.enabled
        && let Some(path) = cfg.users_file()
    {
        let mut f = UsersFile::read(&path).map_err(|e| e.to_string())?;
        if f.users.is_empty() {
            let from_env = env("CACTUSDB_INITIAL_ADMIN_PASSWORD").or_else(|| {
                env("CACTUSDB_INITIAL_ADMIN_PASSWORD_FILE").and_then(|p| {
                    std::fs::read_to_string(p)
                        .ok()
                        .map(|s| s.lines().next().unwrap_or("").to_string())
                })
            });
            let (password, generated) = match from_env {
                Some(p) if !p.is_empty() => (Some(p), false),
                _ if cfg.auth.generate_initial_admin => (Some(random_password(24)), true),
                _ => (None, false),
            };
            if let Some(pw) = password {
                let name = env("CACTUSDB_INITIAL_ADMIN_USER").unwrap_or_else(|| "admin".into());
                f.version = 1;
                f.add(&name, Role::Admin, &pw).map_err(|e| e.to_string())?;
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                }
                f.write(&path).map_err(|e| e.to_string())?;
                report.admin_created = Some((name, generated.then_some(pw)));
            }
        }
    }

    if cfg.tls.mode != TlsMode::Disabled && cfg.tls.self_signed {
        let fp = crate::tls::ensure_self_signed(&mut cfg.tls, &cfg.server.data_dir)
            .map_err(|e| e.to_string())?;
        report.tls_fingerprint = Some(fp);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_passwords_have_the_length_and_alphabet() {
        let a = random_password(24);
        let b = random_password(24);
        assert_eq!(a.len(), 24);
        assert_ne!(a, b);
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() && !"0O1lI".contains(c))
        );
    }
}
