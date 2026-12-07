//! Named graphs: many independent databases in one process.
//!
//! A [`Graphs`] registry owns any number of [`Database`]s, each addressed by name. Every graph is
//! a complete database of its own: its own versions, its own write latch and write-ahead log,
//! its own snapshots, indexes and statistics. So **writers on different graphs never wait for
//! each other** (one writer per graph, graphs in parallel), and a runaway reader or a long
//! write transaction on one graph cannot hold up another.
//!
//! On disk, a registry rooted at `dir` keeps one directory per graph:
//!
//! ```text
//! dir/LOCK                  held while the registry is open (one process per directory)
//! dir/graphs/<name>/...     a Database directory: wal/, snapshots/, LOCK
//! ```
//!
//! A directory written by an earlier milestone (`dir/wal`, `dir/snapshots`: one database) is
//! moved into `dir/graphs/<default>/` on first open, so existing data keeps working.
//!
//! Names are case-insensitive (stored lower-case, as Neo4j does with database names), 1 to 63
//! characters of `a-z 0-9 . _ -`, starting with a letter or digit. `system` is reserved.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::db::{Config, Database, DbStats};
use crate::error::{Error, Result};

/// The longest graph name.
pub const MAX_GRAPH_NAME: usize = 63;

/// Options of a [`Graphs`] registry.
#[derive(Debug, Clone)]
pub struct GraphsConfig {
    /// The graph that always exists (created at open if missing). Requests that name no graph use
    /// it.
    pub default_graph: String,
    /// The most graphs the registry will hold; creating more fails. Every graph costs a write-ahead
    /// log, its snapshots and some threads, so the limit is a guard rail rather than a tuning knob.
    pub max_graphs: usize,
}

impl Default for GraphsConfig {
    fn default() -> Self {
        Self {
            default_graph: "cactusdb".into(),
            max_graphs: 64,
        }
    }
}

/// A graph and its counters.
#[derive(Debug, Clone)]
pub struct GraphInfo {
    /// The canonical (lower-case) name.
    pub name: String,
    /// `true` for the default graph.
    pub is_default: bool,
    /// The graph's counters.
    pub stats: DbStats,
}

/// Normalizes and validates a graph name: returns the canonical lower-case form.
///
/// # Errors
/// An error that says what is wrong with the name.
pub fn canonical_graph_name(name: &str) -> Result<String> {
    let n = name.trim().to_ascii_lowercase();
    let bad = |why: &str| {
        Err(Error::classified(
            "ArgumentError",
            format!("graph name `{name}`: {why}"),
        ))
    };
    if n.is_empty() {
        return bad("must not be empty");
    }
    if n.len() > MAX_GRAPH_NAME {
        return bad("must be at most 63 characters");
    }
    if !n.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return bad("must start with a letter or a digit");
    }
    if !n
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return bad("may contain only letters, digits, `.`, `_` and `-`");
    }
    if n == "system" {
        return bad("is reserved");
    }
    Ok(n)
}

#[derive(Debug)]
struct Inner {
    root: Option<PathBuf>,
    _lock: Option<File>,
    config: Config,
    gcfg: GraphsConfig,
    graphs: RwLock<BTreeMap<String, Database>>,
}

/// A set of named graphs. Cloning the handle shares the registry.
#[derive(Debug, Clone)]
pub struct Graphs {
    inner: Arc<Inner>,
}

fn io_err(what: &str, e: &std::io::Error) -> Error {
    Error::io(what, e)
}

impl Graphs {
    /// An in-memory registry (nothing is persisted).
    ///
    /// # Errors
    /// If the default graph's name is invalid.
    pub fn open_in_memory(config: Config, gcfg: GraphsConfig) -> Result<Graphs> {
        let default = canonical_graph_name(&gcfg.default_graph)?;
        let mut map = BTreeMap::new();
        map.insert(default, Database::with_config(config.clone())?);
        Ok(Graphs {
            inner: Arc::new(Inner {
                root: None,
                _lock: None,
                config,
                gcfg,
                graphs: RwLock::new(map),
            }),
        })
    }

    /// Opens (creating if needed) a durable registry rooted at `dir`, recovering every graph in
    /// it. A single-database directory from an earlier version is migrated first.
    ///
    /// # Errors
    /// If the directory is in use by another process, a graph cannot be recovered, or the
    /// migration fails.
    pub fn open(dir: impl AsRef<Path>, config: Config, gcfg: GraphsConfig) -> Result<Graphs> {
        let dir = dir.as_ref();
        let default = canonical_graph_name(&gcfg.default_graph)?;
        fs::create_dir_all(dir.join("graphs")).map_err(|e| io_err("create data directory", &e))?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("LOCK"))
            .map_err(|e| io_err("open lock file", &e))?;
        lock.try_lock()
            .map_err(|_| Error::Io(format!("{} is in use by another process", dir.display())))?;
        migrate_single_database(dir, &default)?;

        let mut map = BTreeMap::new();
        for entry in fs::read_dir(dir.join("graphs")).map_err(|e| io_err("list graphs", &e))? {
            let entry = entry.map_err(|e| io_err("list graphs", &e))?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !entry.path().is_dir() || name.starts_with('.') {
                continue; // a tombstone of a dropped graph, or something that is not ours
            }
            if canonical_graph_name(&name).is_err() || name != name.to_ascii_lowercase() {
                return Err(Error::Corrupt(format!(
                    "{}/graphs/{name} is not a valid graph directory name",
                    dir.display()
                )));
            }
            map.insert(
                name.clone(),
                Database::open_with_config(entry.path(), config.clone())?,
            );
        }
        remove_tombstones(&dir.join("graphs"));
        if !map.contains_key(&default) {
            map.insert(
                default.clone(),
                Database::open_with_config(dir.join("graphs").join(&default), config.clone())?,
            );
        }
        Ok(Graphs {
            inner: Arc::new(Inner {
                root: Some(dir.to_path_buf()),
                _lock: Some(lock),
                config,
                gcfg,
                graphs: RwLock::new(map),
            }),
        })
    }

    /// A registry whose default graph is the given, already opened database. Further graphs
    /// created in it are in memory. For hosts (and tests) that open the one database themselves.
    ///
    /// # Errors
    /// If the default graph's name is invalid.
    pub fn from_database(db: Database, gcfg: GraphsConfig) -> Result<Graphs> {
        let default = canonical_graph_name(&gcfg.default_graph)?;
        let mut map = BTreeMap::new();
        map.insert(default, db);
        Ok(Graphs {
            inner: Arc::new(Inner {
                root: None,
                _lock: None,
                config: Config::default(),
                gcfg,
                graphs: RwLock::new(map),
            }),
        })
    }

    /// The default graph's canonical name.
    pub fn default_name(&self) -> String {
        canonical_graph_name(&self.inner.gcfg.default_graph).expect("validated at open")
    }

    /// `true` if the registry is durable.
    pub fn is_durable(&self) -> bool {
        self.inner.root.is_some()
    }

    /// The most graphs allowed.
    pub fn max_graphs(&self) -> usize {
        self.inner.gcfg.max_graphs
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, Database>> {
        self.inner.graphs.read().unwrap_or_else(|e| e.into_inner())
    }

    /// The graph called `name`, if it exists.
    pub fn get(&self, name: &str) -> Option<Database> {
        let n = canonical_graph_name(name).ok()?;
        self.read().get(&n).cloned()
    }

    /// The default graph.
    pub fn default_graph(&self) -> Database {
        self.get(&self.default_name())
            .expect("the default graph always exists")
    }

    /// `true` if a graph called `name` exists.
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// How many graphs exist.
    pub fn len(&self) -> usize {
        self.read().len()
    }

    /// `true` if there are no graphs (never the case: the default graph always exists).
    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    /// Creates the graph `name`.
    ///
    /// # Errors
    /// If the name is invalid, the graph exists (see [`Error::class`] `GraphExists`), or the limit
    /// of graphs is reached.
    pub fn create(&self, name: &str) -> Result<Database> {
        let n = canonical_graph_name(name)?;
        let mut map = self.inner.graphs.write().unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&n) {
            return Err(Error::classified(
                "GraphExists",
                format!("graph `{n}` already exists"),
            ));
        }
        self.create_locked(&mut map, n)
    }

    /// The graph `name`, created if it does not exist.
    ///
    /// # Errors
    /// If the name is invalid or the limit of graphs is reached.
    pub fn get_or_create(&self, name: &str) -> Result<Database> {
        let n = canonical_graph_name(name)?;
        if let Some(db) = self.read().get(&n) {
            return Ok(db.clone());
        }
        let mut map = self.inner.graphs.write().unwrap_or_else(|e| e.into_inner());
        if let Some(db) = map.get(&n) {
            return Ok(db.clone());
        }
        self.create_locked(&mut map, n)
    }

    fn create_locked(&self, map: &mut BTreeMap<String, Database>, n: String) -> Result<Database> {
        if map.len() >= self.inner.gcfg.max_graphs {
            return Err(Error::classified(
                "GraphLimit",
                format!(
                    "the limit of {} graphs is reached; drop one first",
                    self.inner.gcfg.max_graphs
                ),
            ));
        }
        let db = match &self.inner.root {
            Some(root) => {
                Database::open_with_config(root.join("graphs").join(&n), self.inner.config.clone())?
            }
            None => Database::with_config(self.inner.config.clone())?,
        };
        map.insert(n, db.clone());
        Ok(db)
    }

    /// Drops the graph `name` and deletes its data.
    ///
    /// The graph stops taking writes at once; a reader that already holds a version of it finishes
    /// on that version. The default graph cannot be dropped.
    ///
    /// # Errors
    /// If the graph does not exist (class `GraphNotFound`), is the default, or its files cannot
    /// be removed.
    pub fn drop_graph(&self, name: &str) -> Result<()> {
        let n = canonical_graph_name(name)?;
        if n == self.default_name() {
            return Err(Error::classified(
                "ArgumentError",
                format!("the default graph `{n}` cannot be dropped"),
            ));
        }
        let db = {
            let mut map = self.inner.graphs.write().unwrap_or_else(|e| e.into_inner());
            map.remove(&n).ok_or_else(|| {
                Error::classified("GraphNotFound", format!("graph `{n}` does not exist"))
            })?
        };
        db.retire();
        if let Some(root) = &self.inner.root {
            let graphs = root.join("graphs");
            let dir = graphs.join(&n);
            // Rename first so that a crash cannot leave a half-deleted graph that looks alive;
            // the tombstone is swept at the next open.
            let tomb = graphs.join(format!(".dropped-{n}-{}", std::process::id()));
            fs::rename(&dir, &tomb).map_err(|e| io_err("drop graph", &e))?;
            let _ = fs::remove_dir_all(&tomb);
        }
        Ok(())
    }

    /// Every graph with its counters, by name.
    pub fn list(&self) -> Vec<GraphInfo> {
        let default = self.default_name();
        self.read()
            .iter()
            .map(|(name, db)| GraphInfo {
                name: name.clone(),
                is_default: *name == default,
                stats: db.stats(),
            })
            .collect()
    }

    /// Every graph's name and handle.
    pub fn handles(&self) -> Vec<(String, Database)> {
        self.read()
            .iter()
            .map(|(n, d)| (n.clone(), d.clone()))
            .collect()
    }

    /// Checkpoints every durable graph; returns the failures by graph name.
    pub fn checkpoint_all(&self) -> Vec<(String, Error)> {
        if !self.is_durable() {
            return Vec::new();
        }
        self.handles()
            .into_iter()
            .filter_map(|(n, d)| d.checkpoint().err().map(|e| (n, e)))
            .collect()
    }

    /// Applies the snapshot kill policy to every graph; returns how many readers were killed.
    pub fn reap_snapshots(&self) -> usize {
        self.handles().iter().map(|(_, d)| d.reap_snapshots()).sum()
    }
}

/// Moves a single-database directory (`dir/wal`, `dir/snapshots`) into `dir/graphs/<default>/`.
/// Each step is idempotent, so an interrupted migration is finished by the next open.
fn migrate_single_database(dir: &Path, default: &str) -> Result<()> {
    let legacy: Vec<&str> = ["wal", "snapshots"]
        .into_iter()
        .filter(|n| dir.join(n).is_dir())
        .collect();
    if legacy.is_empty() {
        return Ok(());
    }
    let target = dir.join("graphs").join(default);
    for name in &legacy {
        if target.join(name).exists()
            && fs::read_dir(target.join(name)).is_ok_and(|mut d| d.next().is_some())
        {
            return Err(Error::Corrupt(format!(
                "{} has both a single-database layout and graphs/{default}/{name}; move one away",
                dir.display()
            )));
        }
    }
    fs::create_dir_all(&target).map_err(|e| io_err("create graph directory", &e))?;
    for name in legacy {
        let to = target.join(name);
        let _ = fs::remove_dir(&to); // an empty directory left by an interrupted step
        fs::rename(dir.join(name), &to).map_err(|e| io_err("migrate data directory", &e))?;
    }
    Ok(())
}

fn remove_tombstones(graphs: &Path) {
    if let Ok(rd) = fs::read_dir(graphs) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with(".dropped-") {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_normalized_and_validated() {
        assert_eq!(canonical_graph_name("Social").unwrap(), "social");
        assert_eq!(
            canonical_graph_name("my-graph_2.v1").unwrap(),
            "my-graph_2.v1"
        );
        for bad in [
            "",
            " ",
            "-x",
            ".x",
            "a b",
            "a/b",
            "ünï",
            "system",
            "SYSTEM",
            &"x".repeat(64),
        ] {
            assert!(canonical_graph_name(bad).is_err(), "{bad:?}");
        }
        assert!(canonical_graph_name(&"x".repeat(63)).is_ok());
    }
}
