//! Authentication and coarse roles.
//!
//! Users live in a JSON file (`users.json`) as `{name, role, password_hash}`; the hash is an
//! Argon2id PHC string, so the file holds no password. The server reads the file at start and again
//! when it changes (or on `SIGHUP` / `POST /admin/reload`), so `cactusdb user ...` works against a
//! running server.
//!
//! Roles are coarse: `read-only` may run read-only statements, `read-write` may also
//! write, `admin` may also use the administration endpoints.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime};

use argon2::Argon2;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use serde::{Deserialize, Serialize};

use crate::config::AuthSection;

/// The shortest password `user add` accepts.
pub const MIN_PASSWORD_LEN: usize = 8;

/// A coarse role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Role {
    /// Read-only statements only.
    #[serde(rename = "read-only")]
    ReadOnly,
    /// Reads and writes.
    #[serde(rename = "read-write")]
    ReadWrite,
    /// Reads, writes and administration.
    #[serde(rename = "admin")]
    Admin,
}

impl Role {
    /// `true` if the role may write.
    pub fn can_write(self) -> bool {
        self >= Role::ReadWrite
    }

    /// `true` if the role may administer the server.
    pub fn is_admin(self) -> bool {
        self == Role::Admin
    }

    /// The role's name as written in the users file and the CLI.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::ReadOnly => "read-only",
            Role::ReadWrite => "read-write",
            Role::Admin => "admin",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "read-only" => Ok(Role::ReadOnly),
            "read-write" => Ok(Role::ReadWrite),
            "admin" => Ok(Role::Admin),
            other => Err(format!(
                "unknown role `{other}` (read-only, read-write or admin)"
            )),
        }
    }
}

/// One stored user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRecord {
    /// The user name.
    pub name: String,
    /// The user's role.
    pub role: Role,
    /// Argon2id PHC string.
    pub password_hash: String,
    /// A disabled user cannot log on.
    #[serde(default)]
    pub disabled: bool,
}

/// The users file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsersFile {
    /// Format version (1).
    pub version: u32,
    /// The users.
    pub users: Vec<UserRecord>,
}

/// A user store problem.
#[derive(Debug)]
pub struct AuthError(pub String);

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AuthError {}

fn aerr<T>(m: impl Into<String>) -> Result<T, AuthError> {
    Err(AuthError(m.into()))
}

/// Hashes a password with Argon2id (the library's defaults: 19 MiB, 2 passes, 1 lane).
pub fn hash_password(password: &str) -> Result<String, AuthError> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| AuthError(format!("cannot hash the password: {e}")))
}

/// Checks a password against a stored hash.
pub fn verify_password(password: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(h) => Argon2::default()
            .verify_password(password.as_bytes(), &h)
            .is_ok(),
        Err(_) => false,
    }
}

fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '@'))
}

impl UsersFile {
    /// Reads the file; a missing file is an empty store.
    pub fn read(path: &Path) -> Result<UsersFile, AuthError> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let f: UsersFile = serde_json::from_str(&text)
                    .map_err(|e| AuthError(format!("{}: {e}", path.display())))?;
                if f.version != 1 {
                    return aerr(format!(
                        "{}: unsupported users file version {}",
                        path.display(),
                        f.version
                    ));
                }
                Ok(f)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(UsersFile {
                version: 1,
                users: Vec::new(),
            }),
            Err(e) => aerr(format!("cannot read {}: {e}", path.display())),
        }
    }

    /// Writes the file atomically with owner-only permissions.
    pub fn write(&self, path: &Path) -> Result<(), AuthError> {
        use std::io::Write;
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)
                .map_err(|e| AuthError(format!("{}: {e}", dir.display())))?;
        }
        let tmp = path.with_extension("json.tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .map_err(|e| AuthError(format!("{}: {e}", tmp.display())))?;
        let text = serde_json::to_string_pretty(self).map_err(|e| AuthError(e.to_string()))?;
        f.write_all(text.as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| AuthError(format!("{}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, path).map_err(|e| AuthError(format!("{}: {e}", path.display())))
    }

    /// Adds a user. Fails if the name exists, is malformed, or the password is too short.
    pub fn add(&mut self, name: &str, role: Role, password: &str) -> Result<(), AuthError> {
        if !valid_name(name) {
            return aerr("user names are 1-64 characters of letters, digits and _-.@");
        }
        if password.len() < MIN_PASSWORD_LEN {
            return aerr(format!(
                "passwords need at least {MIN_PASSWORD_LEN} characters"
            ));
        }
        if self.users.iter().any(|u| u.name == name) {
            return aerr(format!("user `{name}` already exists"));
        }
        self.users.push(UserRecord {
            name: name.to_string(),
            role,
            password_hash: hash_password(password)?,
            disabled: false,
        });
        Ok(())
    }

    fn find_mut(&mut self, name: &str) -> Result<&mut UserRecord, AuthError> {
        self.users
            .iter_mut()
            .find(|u| u.name == name)
            .ok_or_else(|| AuthError(format!("no user `{name}`")))
    }

    /// Removes a user. The last administrator cannot be removed.
    pub fn remove(&mut self, name: &str) -> Result<(), AuthError> {
        let u = self.find_mut(name)?.clone();
        if u.role.is_admin()
            && !self
                .users
                .iter()
                .any(|x| x.name != name && x.role.is_admin() && !x.disabled)
        {
            return aerr("refusing to remove the last enabled administrator");
        }
        self.users.retain(|x| x.name != name);
        Ok(())
    }

    /// Changes a user's role (the last administrator cannot be demoted).
    pub fn set_role(&mut self, name: &str, role: Role) -> Result<(), AuthError> {
        let was_admin = self.find_mut(name)?.role.is_admin();
        if was_admin
            && !role.is_admin()
            && !self
                .users
                .iter()
                .any(|x| x.name != name && x.role.is_admin() && !x.disabled)
        {
            return aerr("refusing to demote the last enabled administrator");
        }
        self.find_mut(name)?.role = role;
        Ok(())
    }

    /// Replaces a user's password.
    pub fn set_password(&mut self, name: &str, password: &str) -> Result<(), AuthError> {
        if password.len() < MIN_PASSWORD_LEN {
            return aerr(format!(
                "passwords need at least {MIN_PASSWORD_LEN} characters"
            ));
        }
        self.find_mut(name)?.password_hash = hash_password(password)?;
        Ok(())
    }
}

/// Why a logon failed. The client is told only `Unauthorized` or `RateLimited`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    /// Unknown user, wrong password or disabled user (indistinguishable on purpose).
    Unauthorized,
    /// Too many recent failures for this name.
    RateLimited,
    /// The scheme is not supported.
    UnsupportedScheme,
}

/// A logged-on user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The user name (`"anonymous"` when authentication is off).
    pub name: String,
    /// The user's role.
    pub role: Role,
}

#[derive(Debug, Default)]
struct Limiter {
    fails: HashMap<String, (u32, Option<Instant>)>,
}

/// A counting semaphore so only a few password checks (each allocating ~19 MiB) run at once.
#[derive(Debug)]
struct Gate {
    free: Mutex<usize>,
    cv: Condvar,
}

impl Gate {
    fn new(n: usize) -> Self {
        Self {
            free: Mutex::new(n),
            cv: Condvar::new(),
        }
    }
    fn run<T>(&self, f: impl FnOnce() -> T) -> T {
        let mut g = self.free.lock().unwrap_or_else(|e| e.into_inner());
        while *g == 0 {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        *g -= 1;
        drop(g);
        let r = f();
        *self.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.cv.notify_one();
        r
    }
}

/// The authentication service shared by every connection.
#[derive(Debug)]
pub struct Auth {
    enabled: bool,
    path: Option<PathBuf>,
    users: RwLock<HashMap<String, UserRecord>>,
    stamp: Mutex<Option<SystemTime>>,
    limiter: Mutex<Limiter>,
    max_fails: u32,
    lockout: Duration,
    gate: Gate,
    failures_total: AtomicU64,
}

const LIMITER_CAPACITY: usize = 10_000;

fn dummy_hash() -> &'static str {
    static H: OnceLock<String> = OnceLock::new();
    H.get_or_init(|| hash_password("not-a-real-password").unwrap_or_default())
}

impl Auth {
    /// Builds the service from the `[auth]` section and its users file.
    pub fn new(cfg: &AuthSection, users_path: Option<PathBuf>) -> Result<Auth, AuthError> {
        let a = Auth {
            enabled: cfg.enabled,
            path: users_path,
            users: RwLock::new(HashMap::new()),
            stamp: Mutex::new(None),
            limiter: Mutex::new(Limiter::default()),
            max_fails: cfg.max_failed_attempts.max(1),
            lockout: Duration::from_secs(cfg.lockout_secs),
            gate: Gate::new(cfg.max_concurrent_hashes.max(1)),
            failures_total: AtomicU64::new(0),
        };
        if a.enabled {
            a.reload()?;
        }
        Ok(a)
    }

    /// `true` if logons are checked.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Number of users loaded.
    pub fn user_count(&self) -> usize {
        self.users.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Failed logons since start.
    pub fn failures_total(&self) -> u64 {
        self.failures_total.load(Ordering::Relaxed)
    }

    fn mtime(&self) -> Option<SystemTime> {
        self.path.as_ref()?.metadata().ok()?.modified().ok()
    }

    /// Re-reads the users file. On an error the previous users stay in force.
    pub fn reload(&self) -> Result<usize, AuthError> {
        let Some(path) = &self.path else { return Ok(0) };
        let file = UsersFile::read(path)?;
        let map: HashMap<String, UserRecord> = file
            .users
            .into_iter()
            .map(|u| (u.name.clone(), u))
            .collect();
        let n = map.len();
        *self.users.write().unwrap_or_else(|e| e.into_inner()) = map;
        *self.stamp.lock().unwrap_or_else(|e| e.into_inner()) = self.mtime();
        Ok(n)
    }

    /// Reloads if the file's modification time changed. Returns `true` if it reloaded.
    pub fn reload_if_changed(&self) -> Result<bool, AuthError> {
        let now = self.mtime();
        let changed = *self.stamp.lock().unwrap_or_else(|e| e.into_inner()) != now;
        if changed {
            self.reload()?;
        }
        Ok(changed)
    }

    fn locked(&self, name: &str) -> bool {
        let l = self.limiter.lock().unwrap_or_else(|e| e.into_inner());
        matches!(l.fails.get(name), Some((_, Some(until))) if Instant::now() < *until)
    }

    fn note(&self, name: &str, ok: bool) {
        let mut l = self.limiter.lock().unwrap_or_else(|e| e.into_inner());
        if ok {
            l.fails.remove(name);
            return;
        }
        if l.fails.len() >= LIMITER_CAPACITY && !l.fails.contains_key(name) {
            let now = Instant::now();
            l.fails
                .retain(|_, (_, until)| matches!(until, Some(u) if *u > now));
            if l.fails.len() >= LIMITER_CAPACITY {
                l.fails.clear();
            }
        }
        let e = l.fails.entry(name.to_string()).or_insert((0, None));
        if matches!(e.1, Some(u) if Instant::now() >= u) {
            *e = (0, None);
        }
        e.0 += 1;
        if e.0 >= self.max_fails {
            e.1 = Some(Instant::now() + self.lockout);
            e.0 = 0;
        }
    }

    /// Checks a LOGON token (`scheme`, `principal`, `credentials`).
    pub fn logon(
        &self,
        scheme: &str,
        principal: &str,
        credentials: &str,
    ) -> Result<Identity, AuthFailure> {
        if !self.enabled {
            return Ok(Identity {
                name: if principal.is_empty() {
                    "anonymous".into()
                } else {
                    principal.to_string()
                },
                role: Role::Admin,
            });
        }
        if scheme != "basic" {
            return Err(AuthFailure::UnsupportedScheme);
        }
        let key: String = principal.chars().take(128).collect();
        if self.locked(&key) {
            self.failures_total.fetch_add(1, Ordering::Relaxed);
            return Err(AuthFailure::RateLimited);
        }
        let user = self
            .users
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(principal)
            .cloned();
        // Always run one password check, so timing does not reveal whether the name exists.
        let hash = user
            .as_ref()
            .map_or_else(|| dummy_hash().to_string(), |u| u.password_hash.clone());
        let ok = self.gate.run(|| verify_password(credentials, &hash));
        match user {
            Some(u) if ok && !u.disabled => {
                self.note(&key, true);
                Ok(Identity {
                    name: u.name,
                    role: u.role,
                })
            }
            _ => {
                self.note(&key, false);
                self.failures_total.fetch_add(1, Ordering::Relaxed);
                Err(AuthFailure::Unauthorized)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth_with(users: &[(&str, Role, &str)], max_fails: u32) -> (Auth, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.json");
        let mut f = UsersFile {
            version: 1,
            users: vec![],
        };
        for (n, r, p) in users {
            f.add(n, *r, p).unwrap();
        }
        f.write(&path).unwrap();
        let cfg = AuthSection {
            max_failed_attempts: max_fails,
            lockout_secs: 60,
            ..AuthSection::default()
        };
        (Auth::new(&cfg, Some(path)).unwrap(), dir)
    }

    #[test]
    fn roles_order_and_parse() {
        assert!(
            Role::Admin.can_write() && Role::ReadWrite.can_write() && !Role::ReadOnly.can_write()
        );
        assert!(Role::Admin.is_admin() && !Role::ReadWrite.is_admin());
        assert_eq!("read-only".parse::<Role>().unwrap(), Role::ReadOnly);
        assert!("root".parse::<Role>().is_err());
    }

    #[test]
    fn hashes_are_argon2id_salted_and_verify() {
        let a = hash_password("correct horse").unwrap();
        let b = hash_password("correct horse").unwrap();
        assert!(a.starts_with("$argon2id$"), "{a}");
        assert_ne!(a, b, "salted");
        assert!(verify_password("correct horse", &a));
        assert!(!verify_password("wrong", &a));
        assert!(!verify_password("x", "not a hash"));
    }

    #[test]
    fn logon_checks_the_password_and_returns_the_role() {
        let (a, _d) = auth_with(
            &[
                ("ann", Role::ReadWrite, "password-1"),
                ("bob", Role::ReadOnly, "password-2"),
            ],
            5,
        );
        let id = a.logon("basic", "ann", "password-1").unwrap();
        assert_eq!((id.name.as_str(), id.role), ("ann", Role::ReadWrite));
        assert_eq!(
            a.logon("basic", "ann", "nope"),
            Err(AuthFailure::Unauthorized)
        );
        assert_eq!(
            a.logon("basic", "nobody", "password-1"),
            Err(AuthFailure::Unauthorized)
        );
        assert_eq!(
            a.logon("bearer", "ann", "x"),
            Err(AuthFailure::UnsupportedScheme)
        );
        assert_eq!(a.failures_total(), 2);
    }

    #[test]
    fn repeated_failures_lock_a_name_out_even_for_the_right_password() {
        let (a, _d) = auth_with(&[("ann", Role::Admin, "password-1")], 3);
        for _ in 0..3 {
            assert_eq!(
                a.logon("basic", "ann", "bad"),
                Err(AuthFailure::Unauthorized)
            );
        }
        assert_eq!(
            a.logon("basic", "ann", "password-1"),
            Err(AuthFailure::RateLimited)
        );
        assert!(
            a.logon("basic", "other", "x").is_err(),
            "other names are unaffected by the lock"
        );
    }

    #[test]
    fn a_disabled_user_cannot_log_on_and_auth_off_admits_everyone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("u.json");
        let mut f = UsersFile {
            version: 1,
            users: vec![],
        };
        f.add("ann", Role::Admin, "password-1").unwrap();
        f.users[0].disabled = true;
        f.write(&path).unwrap();
        let a = Auth::new(&AuthSection::default(), Some(path)).unwrap();
        assert_eq!(
            a.logon("basic", "ann", "password-1"),
            Err(AuthFailure::Unauthorized)
        );
        let off = Auth::new(
            &AuthSection {
                enabled: false,
                ..AuthSection::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(off.logon("none", "", "").unwrap().role, Role::Admin);
    }

    #[test]
    fn the_file_round_trips_and_edits_keep_one_administrator() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/users.json");
        let mut f = UsersFile::read(&path).unwrap();
        assert!(f.users.is_empty());
        f.add("root", Role::Admin, "password-1").unwrap();
        f.add("ann", Role::ReadOnly, "password-2").unwrap();
        assert!(
            f.add("ann", Role::Admin, "password-3").is_err(),
            "duplicate"
        );
        assert!(f.add("x y", Role::Admin, "password-3").is_err(), "bad name");
        assert!(
            f.add("short", Role::Admin, "abc").is_err(),
            "short password"
        );
        assert!(f.remove("root").is_err(), "last administrator");
        assert!(f.set_role("root", Role::ReadOnly).is_err());
        f.set_role("ann", Role::Admin).unwrap();
        f.remove("root").unwrap();
        f.write(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(UsersFile::read(&path).unwrap(), f);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("password-2"),
            "no plain-text password in the file"
        );
    }

    #[test]
    fn a_running_service_picks_up_file_changes_and_survives_a_bad_file() {
        let (a, d) = auth_with(&[("ann", Role::Admin, "password-1")], 5);
        let path = d.path().join("users.json");
        assert_eq!(a.user_count(), 1);
        let mut f = UsersFile::read(&path).unwrap();
        f.add("bob", Role::ReadOnly, "password-2").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        f.write(&path).unwrap();
        assert!(a.reload_if_changed().unwrap());
        assert_eq!(a.user_count(), 2);
        std::fs::write(&path, "{ not json").unwrap();
        assert!(a.reload().is_err());
        assert_eq!(a.user_count(), 2, "previous users stay in force");
        assert!(a.logon("basic", "bob", "password-2").is_ok());
    }
}
