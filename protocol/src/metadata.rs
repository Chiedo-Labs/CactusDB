//! The metadata of `SUCCESS` responses, as typed values that encode and decode.
//!
//! A `SUCCESS` message carries a map. The server builds one for `HELLO`, for the `RUN` that opens a
//! result, for the `PULL` that ends it, and for `COMMIT`; the client reads the same maps. Keeping
//! the writer and the reader of each shape side by side means a key is spelled once, an optional
//! key is optional on both sides, and a round-trip test covers both.
//!
//! Decoding is lenient where Bolt allows it: unknown keys are ignored (servers add keys over
//! time), and an absent optional key is `None`. It is strict about a known key with the wrong type,
//! which is reported as a [`MetadataError`] naming the message and the key.
//!
//! Plans (`plan` and `profile` of an `EXPLAIN` or `PROFILE`) stay raw [`Pack`] values: their shape
//! is the one Neo4j drivers expose, and the server and the client do not need to share a typed
//! tree for it.

use std::fmt;

use crate::packstream::Pack;

/// Metadata that does not have the expected shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataError(pub String);

impl fmt::Display for MetadataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MetadataError {}

fn bad<T>(what: &str, key: &str, expected: &str) -> Result<T, MetadataError> {
    Err(MetadataError(format!(
        "{what} metadata: `{key}` must be {expected}"
    )))
}

fn check_map<'a>(meta: &'a Pack, what: &str) -> Result<&'a Pack, MetadataError> {
    match meta {
        Pack::Map(_) => Ok(meta),
        _ => Err(MetadataError(format!("{what} metadata must be a map"))),
    }
}

fn opt_string(meta: &Pack, what: &str, key: &str) -> Result<Option<String>, MetadataError> {
    match meta.get(key) {
        None | Some(Pack::Null) => Ok(None),
        Some(Pack::String(s)) => Ok(Some(s.clone())),
        Some(_) => bad(what, key, "a string"),
    }
}

fn opt_int(meta: &Pack, what: &str, key: &str) -> Result<Option<i64>, MetadataError> {
    match meta.get(key) {
        None | Some(Pack::Null) => Ok(None),
        Some(Pack::Int(i)) => Ok(Some(*i)),
        Some(_) => bad(what, key, "an integer"),
    }
}

fn opt_bool(meta: &Pack, what: &str, key: &str) -> Result<Option<bool>, MetadataError> {
    match meta.get(key) {
        None | Some(Pack::Null) => Ok(None),
        Some(Pack::Bool(b)) => Ok(Some(*b)),
        Some(_) => bad(what, key, "a boolean"),
    }
}

fn opt_map(meta: &Pack, what: &str, key: &str) -> Result<Option<Pack>, MetadataError> {
    match meta.get(key) {
        None | Some(Pack::Null) => Ok(None),
        Some(m @ Pack::Map(_)) => Ok(Some(m.clone())),
        Some(_) => bad(what, key, "a map"),
    }
}

/// The metadata of the `SUCCESS` that answers `HELLO`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HelloSuccess {
    /// The server agent string (`server`), e.g. `CactusDB/0.1.0`.
    pub server: Option<String>,
    /// The server's identifier of this connection (`connection_id`).
    pub connection_id: Option<String>,
}

impl HelloSuccess {
    /// The metadata map. `hints` is always present and empty: the server has no hints to give.
    pub fn to_pack(&self) -> Pack {
        let mut v: Vec<(&str, Pack)> = Vec::new();
        if let Some(s) = &self.server {
            v.push(("server", Pack::str(s.clone())));
        }
        if let Some(c) = &self.connection_id {
            v.push(("connection_id", Pack::str(c.clone())));
        }
        v.push(("hints", Pack::Map(vec![])));
        Pack::map(v)
    }

    /// Reads the metadata map.
    ///
    /// # Errors
    /// [`MetadataError`] if the metadata is not a map or a known key has the wrong type.
    pub fn from_pack(meta: &Pack) -> Result<Self, MetadataError> {
        const WHAT: &str = "HELLO";
        check_map(meta, WHAT)?;
        Ok(HelloSuccess {
            server: opt_string(meta, WHAT, "server")?,
            connection_id: opt_string(meta, WHAT, "connection_id")?,
        })
    }
}

/// The metadata of the `SUCCESS` that answers `RUN`: the result is open and its columns are known.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunSuccess {
    /// The column names (`fields`).
    pub fields: Vec<String>,
    /// Milliseconds until the first record was available (`t_first`).
    pub t_first: Option<i64>,
    /// The result's query id (`qid`), present for a statement inside an explicit transaction.
    pub qid: Option<i64>,
}

impl RunSuccess {
    /// The metadata map: `fields`, then `t_first` and `qid` when set.
    pub fn to_pack(&self) -> Pack {
        let mut v: Vec<(&str, Pack)> = vec![(
            "fields",
            Pack::List(self.fields.iter().map(|f| Pack::str(f.clone())).collect()),
        )];
        if let Some(t) = self.t_first {
            v.push(("t_first", Pack::Int(t)));
        }
        if let Some(q) = self.qid {
            v.push(("qid", Pack::Int(q)));
        }
        Pack::map(v)
    }

    /// Reads the metadata map.
    ///
    /// # Errors
    /// [`MetadataError`] if `fields` is missing or is not a list of strings, or another known key
    /// has the wrong type.
    pub fn from_pack(meta: &Pack) -> Result<Self, MetadataError> {
        const WHAT: &str = "RUN";
        check_map(meta, WHAT)?;
        let Some(list) = meta.get("fields") else {
            return bad(WHAT, "fields", "present");
        };
        let Some(list) = list.as_list() else {
            return bad(WHAT, "fields", "a list of strings");
        };
        let fields = list
            .iter()
            .map(|f| match f {
                Pack::String(s) => Ok(s.clone()),
                _ => bad(WHAT, "fields", "a list of strings"),
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(RunSuccess {
            fields,
            t_first: opt_int(meta, WHAT, "t_first")?,
            qid: opt_int(meta, WHAT, "qid")?,
        })
    }
}

/// What a statement did, as Bolt's `type` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryType {
    /// `r`: only read.
    ReadOnly,
    /// `w`: wrote and did not read.
    WriteOnly,
    /// `rw`: read and wrote.
    ReadWrite,
    /// `s`: changed the schema (an index or a constraint).
    Schema,
}

impl QueryType {
    /// The wire spelling: `r`, `w`, `rw` or `s`.
    pub const fn as_str(self) -> &'static str {
        match self {
            QueryType::ReadOnly => "r",
            QueryType::WriteOnly => "w",
            QueryType::ReadWrite => "rw",
            QueryType::Schema => "s",
        }
    }

    /// Parses the wire spelling.
    pub fn parse(s: &str) -> Option<QueryType> {
        Some(match s {
            "r" => QueryType::ReadOnly,
            "w" => QueryType::WriteOnly,
            "rw" => QueryType::ReadWrite,
            "s" => QueryType::Schema,
            _ => return None,
        })
    }
}

/// The counters of a statement that changed something (Bolt's `stats`).
///
/// Only non-zero counters travel; an absent counter is zero. `contains_updates` is carried
/// separately because a statement can change something that has no counter here (the server counts
/// removed properties internally, Bolt has no key for them).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// `contains-updates`: the statement changed something.
    pub contains_updates: bool,
    /// `nodes-created`
    pub nodes_created: u64,
    /// `nodes-deleted`
    pub nodes_deleted: u64,
    /// `relationships-created`
    pub relationships_created: u64,
    /// `relationships-deleted`
    pub relationships_deleted: u64,
    /// `properties-set`
    pub properties_set: u64,
    /// `labels-added`
    pub labels_added: u64,
    /// `labels-removed`
    pub labels_removed: u64,
    /// `indexes-added`
    pub indexes_added: u64,
    /// `indexes-removed`
    pub indexes_removed: u64,
    /// `constraints-added`
    pub constraints_added: u64,
    /// `constraints-removed`
    pub constraints_removed: u64,
}

impl Stats {
    /// The counters with the keys they travel under, in wire order.
    fn counters(&self) -> [(&'static str, u64); 11] {
        [
            ("nodes-created", self.nodes_created),
            ("nodes-deleted", self.nodes_deleted),
            ("relationships-created", self.relationships_created),
            ("relationships-deleted", self.relationships_deleted),
            ("properties-set", self.properties_set),
            ("labels-added", self.labels_added),
            ("labels-removed", self.labels_removed),
            ("indexes-added", self.indexes_added),
            ("indexes-removed", self.indexes_removed),
            ("constraints-added", self.constraints_added),
            ("constraints-removed", self.constraints_removed),
        ]
    }

    /// True if every counter is zero and `contains_updates` is not set.
    pub fn is_empty(&self) -> bool {
        !self.contains_updates && self.counters().iter().all(|(_, n)| *n == 0)
    }

    /// The `stats` map: the non-zero counters, then `contains-updates` as set.
    pub fn to_pack(&self) -> Pack {
        let mut v: Vec<(&str, Pack)> = self
            .counters()
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(k, n)| (k, Pack::Int(i64::try_from(n).unwrap_or(i64::MAX))))
            .collect();
        v.push(("contains-updates", Pack::Bool(self.contains_updates)));
        Pack::map(v)
    }

    /// Reads a `stats` map. Unknown counters (for example `system-updates`) are ignored. If
    /// `contains-updates` is absent it is taken to be true when any counter is non-zero.
    ///
    /// # Errors
    /// [`MetadataError`] if a known counter is not a non-negative integer.
    pub fn from_pack(stats: &Pack) -> Result<Self, MetadataError> {
        const WHAT: &str = "PULL stats";
        check_map(stats, WHAT)?;
        let count = |key: &str| -> Result<u64, MetadataError> {
            match opt_int(stats, WHAT, key)? {
                None => Ok(0),
                Some(n) => u64::try_from(n).or_else(|_| bad(WHAT, key, "a non-negative integer")),
            }
        };
        let mut s = Stats {
            contains_updates: false,
            nodes_created: count("nodes-created")?,
            nodes_deleted: count("nodes-deleted")?,
            relationships_created: count("relationships-created")?,
            relationships_deleted: count("relationships-deleted")?,
            properties_set: count("properties-set")?,
            labels_added: count("labels-added")?,
            labels_removed: count("labels-removed")?,
            indexes_added: count("indexes-added")?,
            indexes_removed: count("indexes-removed")?,
            constraints_added: count("constraints-added")?,
            constraints_removed: count("constraints-removed")?,
        };
        s.contains_updates = match opt_bool(stats, WHAT, "contains-updates")? {
            Some(b) => b,
            None => s.counters().iter().any(|(_, n)| *n > 0),
        };
        Ok(s)
    }
}

/// The metadata of the `SUCCESS` that answers `PULL`: either "there is more" or the end of the
/// result with its summary.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PullSuccess {
    /// More records can be pulled (`has_more`). Absent on the wire means `false`.
    pub has_more: bool,
    /// Milliseconds until the last record was consumed (`t_last`), at the end of a result.
    pub t_last: Option<i64>,
    /// What the statement did (`type`), at the end of a result.
    pub query_type: Option<QueryType>,
    /// The graph the statement ran on (`db`), at the end of a result.
    pub db: Option<String>,
    /// The bookmark of the commit (`bookmark`), for an autocommit statement.
    pub bookmark: Option<String>,
    /// The counters (`stats`), when the statement changed something.
    pub stats: Option<Stats>,
    /// The plan of an `EXPLAIN` (`plan`), as sent.
    pub plan: Option<Pack>,
    /// The profiled plan of a `PROFILE` (`profile`), as sent.
    pub profile: Option<Pack>,
}

impl PullSuccess {
    /// The reply to a `PULL` that stopped with records left: only `has_more: true`.
    pub fn more() -> Self {
        PullSuccess {
            has_more: true,
            ..Default::default()
        }
    }

    /// The metadata map: `has_more`, then each key that is set, in this order: `t_last`, `type`,
    /// `db`, `bookmark`, `stats`, `plan`, `profile`.
    pub fn to_pack(&self) -> Pack {
        let mut v: Vec<(&str, Pack)> = vec![("has_more", Pack::Bool(self.has_more))];
        if let Some(t) = self.t_last {
            v.push(("t_last", Pack::Int(t)));
        }
        if let Some(t) = self.query_type {
            v.push(("type", Pack::str(t.as_str())));
        }
        if let Some(d) = &self.db {
            v.push(("db", Pack::str(d.clone())));
        }
        if let Some(b) = &self.bookmark {
            v.push(("bookmark", Pack::str(b.clone())));
        }
        if let Some(s) = &self.stats {
            v.push(("stats", s.to_pack()));
        }
        if let Some(p) = &self.plan {
            v.push(("plan", p.clone()));
        }
        if let Some(p) = &self.profile {
            v.push(("profile", p.clone()));
        }
        Pack::map(v)
    }

    /// Reads the metadata map.
    ///
    /// # Errors
    /// [`MetadataError`] if a known key has the wrong type or `type` is not `r`, `w`, `rw` or `s`.
    pub fn from_pack(meta: &Pack) -> Result<Self, MetadataError> {
        const WHAT: &str = "PULL";
        check_map(meta, WHAT)?;
        let query_type = match opt_string(meta, WHAT, "type")? {
            None => None,
            Some(t) => match QueryType::parse(&t) {
                Some(q) => Some(q),
                None => return bad(WHAT, "type", "one of r, w, rw, s"),
            },
        };
        let stats = match meta.get("stats") {
            None | Some(Pack::Null) => None,
            Some(s) => Some(Stats::from_pack(s)?),
        };
        Ok(PullSuccess {
            has_more: opt_bool(meta, WHAT, "has_more")?.unwrap_or(false),
            t_last: opt_int(meta, WHAT, "t_last")?,
            query_type,
            db: opt_string(meta, WHAT, "db")?,
            bookmark: opt_string(meta, WHAT, "bookmark")?,
            stats,
            plan: opt_map(meta, WHAT, "plan")?,
            profile: opt_map(meta, WHAT, "profile")?,
        })
    }
}

/// The metadata of the `SUCCESS` that answers `COMMIT`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommitSuccess {
    /// The bookmark of the commit (`bookmark`).
    pub bookmark: Option<String>,
}

impl CommitSuccess {
    /// The metadata map: `bookmark` when set, otherwise empty.
    pub fn to_pack(&self) -> Pack {
        match &self.bookmark {
            Some(b) => Pack::map([("bookmark", Pack::str(b.clone()))]),
            None => Pack::Map(vec![]),
        }
    }

    /// Reads the metadata map.
    ///
    /// # Errors
    /// [`MetadataError`] if the metadata is not a map or `bookmark` is not a string.
    pub fn from_pack(meta: &Pack) -> Result<Self, MetadataError> {
        const WHAT: &str = "COMMIT";
        check_map(meta, WHAT)?;
        Ok(CommitSuccess {
            bookmark: opt_string(meta, WHAT, "bookmark")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Pack {
        Pack::map([
            ("operatorType", Pack::str("ProduceResults")),
            ("args", Pack::map([("EstimatedRows", Pack::Float(1.0))])),
            ("identifiers", Pack::List(vec![])),
            ("children", Pack::List(vec![])),
        ])
    }

    #[test]
    fn hello_round_trips_and_always_carries_empty_hints() {
        let h = HelloSuccess {
            server: Some("CactusDB/0.1.0".into()),
            connection_id: Some("bolt-7".into()),
        };
        let p = h.to_pack();
        assert_eq!(
            p,
            Pack::map([
                ("server", Pack::str("CactusDB/0.1.0")),
                ("connection_id", Pack::str("bolt-7")),
                ("hints", Pack::Map(vec![])),
            ])
        );
        assert_eq!(HelloSuccess::from_pack(&p).unwrap(), h);
        assert_eq!(
            HelloSuccess::from_pack(&Pack::Map(vec![])).unwrap(),
            HelloSuccess::default()
        );
    }

    #[test]
    fn run_has_the_keys_the_server_always_sent() {
        let r = RunSuccess {
            fields: vec!["n".into(), "m".into()],
            t_first: Some(3),
            qid: None,
        };
        // the exact map the server built by hand before the typed encoder existed
        assert_eq!(
            r.to_pack(),
            Pack::map([
                ("fields", Pack::List(vec![Pack::str("n"), Pack::str("m")])),
                ("t_first", Pack::Int(3)),
            ])
        );
        let in_tx = RunSuccess { qid: Some(2), ..r };
        let p = in_tx.to_pack();
        assert_eq!(p.as_map().unwrap().last().unwrap().0, "qid");
        assert_eq!(RunSuccess::from_pack(&p).unwrap(), in_tx);
    }

    #[test]
    fn run_needs_its_fields_and_refuses_the_wrong_types() {
        for bad in [
            Pack::Map(vec![]),
            Pack::map([("fields", Pack::str("n"))]),
            Pack::map([("fields", Pack::List(vec![Pack::Int(1)]))]),
            Pack::map([("fields", Pack::List(vec![])), ("t_first", Pack::str("x"))]),
            Pack::map([("fields", Pack::List(vec![])), ("qid", Pack::Bool(true))]),
            Pack::Null,
        ] {
            assert!(RunSuccess::from_pack(&bad).is_err(), "{bad:?}");
        }
        let e = RunSuccess::from_pack(&Pack::Map(vec![])).unwrap_err();
        assert!(e.0.contains("RUN") && e.0.contains("fields"), "{e}");
        // a query with no columns (a write) is fine
        let none = RunSuccess::from_pack(&Pack::map([("fields", Pack::List(vec![]))])).unwrap();
        assert!(none.fields.is_empty() && none.t_first.is_none());
    }

    #[test]
    fn pull_that_stopped_early_says_only_has_more() {
        let p = PullSuccess::more().to_pack();
        assert_eq!(p, Pack::map([("has_more", Pack::Bool(true))]));
        assert_eq!(PullSuccess::from_pack(&p).unwrap(), PullSuccess::more());
    }

    #[test]
    fn pull_at_the_end_of_a_result_has_the_summary_in_a_fixed_order() {
        let s = PullSuccess {
            has_more: false,
            t_last: Some(12),
            query_type: Some(QueryType::WriteOnly),
            db: Some("social".into()),
            bookmark: Some("cactusdb:social:41".into()),
            stats: Some(Stats {
                contains_updates: true,
                nodes_created: 2,
                properties_set: 3,
                ..Stats::default()
            }),
            plan: None,
            profile: None,
        };
        let p = s.to_pack();
        let keys: Vec<&str> = p
            .as_map()
            .unwrap()
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(
            keys,
            ["has_more", "t_last", "type", "db", "bookmark", "stats"]
        );
        assert_eq!(p.get("type"), Some(&Pack::str("w")));
        assert_eq!(PullSuccess::from_pack(&p).unwrap(), s);
    }

    #[test]
    fn pull_carries_a_plan_or_a_profile_unchanged() {
        let explain = PullSuccess {
            plan: Some(plan()),
            ..PullSuccess::default()
        };
        let p = explain.to_pack();
        assert_eq!(p.get("plan"), Some(&plan()));
        assert_eq!(PullSuccess::from_pack(&p).unwrap(), explain);
        let profile = PullSuccess {
            profile: Some(plan()),
            ..PullSuccess::default()
        };
        assert!(profile.to_pack().get("profile").is_some());
        assert!(profile.to_pack().get("plan").is_none());
    }

    #[test]
    fn pull_ignores_unknown_keys_and_defaults_has_more_to_false() {
        let p = Pack::map([
            ("t_last", Pack::Int(1)),
            (
                "some_future_key",
                Pack::List(vec![Pack::Int(1), Pack::Int(2)]),
            ),
        ]);
        let s = PullSuccess::from_pack(&p).unwrap();
        assert!(!s.has_more);
        assert_eq!(s.t_last, Some(1));
    }

    #[test]
    fn pull_refuses_a_known_key_with_the_wrong_type() {
        for bad in [
            Pack::map([("has_more", Pack::Int(1))]),
            Pack::map([("type", Pack::str("x"))]),
            Pack::map([("type", Pack::Int(1))]),
            Pack::map([("db", Pack::Int(1))]),
            Pack::map([("bookmark", Pack::Bool(true))]),
            Pack::map([("stats", Pack::str("many"))]),
            Pack::map([("plan", Pack::str("p"))]),
            Pack::map([("t_last", Pack::Float(1.0))]),
        ] {
            assert!(PullSuccess::from_pack(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn query_types_round_trip_through_their_spelling() {
        for t in [
            QueryType::ReadOnly,
            QueryType::WriteOnly,
            QueryType::ReadWrite,
            QueryType::Schema,
        ] {
            assert_eq!(QueryType::parse(t.as_str()), Some(t));
        }
        assert_eq!(QueryType::parse("R"), None);
        assert_eq!(QueryType::parse(""), None);
    }

    #[test]
    fn stats_send_only_non_zero_counters_and_say_whether_anything_changed() {
        let s = Stats {
            contains_updates: true,
            nodes_created: 1,
            relationships_created: 2,
            labels_added: 1,
            ..Stats::default()
        };
        let p = s.to_pack();
        // the exact map the server built by hand before the typed encoder existed
        assert_eq!(
            p,
            Pack::map([
                ("nodes-created", Pack::Int(1)),
                ("relationships-created", Pack::Int(2)),
                ("labels-added", Pack::Int(1)),
                ("contains-updates", Pack::Bool(true)),
            ])
        );
        assert_eq!(Stats::from_pack(&p).unwrap(), s);
        assert!(Stats::default().is_empty());
        assert_eq!(
            Stats::default().to_pack(),
            Pack::map([("contains-updates", Pack::Bool(false))])
        );
    }

    #[test]
    fn every_counter_has_its_own_key_and_survives_the_round_trip() {
        let s = Stats {
            contains_updates: true,
            nodes_created: 1,
            nodes_deleted: 2,
            relationships_created: 3,
            relationships_deleted: 4,
            properties_set: 5,
            labels_added: 6,
            labels_removed: 7,
            indexes_added: 8,
            indexes_removed: 9,
            constraints_added: 10,
            constraints_removed: 11,
        };
        let p = s.to_pack();
        assert_eq!(
            p.as_map().unwrap().len(),
            12,
            "eleven counters and the flag"
        );
        assert_eq!(Stats::from_pack(&p).unwrap(), s);
    }

    #[test]
    fn a_change_without_a_counter_still_says_it_contains_updates() {
        // removing a property changes the graph but has no counter on the wire
        let s = Stats {
            contains_updates: true,
            ..Stats::default()
        };
        assert!(!s.is_empty());
        let p = s.to_pack();
        assert_eq!(p, Pack::map([("contains-updates", Pack::Bool(true))]));
        assert!(Stats::from_pack(&p).unwrap().contains_updates);
        // absent flag: derived from the counters
        let derived = Stats::from_pack(&Pack::map([("nodes-created", Pack::Int(1))])).unwrap();
        assert!(derived.contains_updates);
        let none = Stats::from_pack(&Pack::Map(vec![])).unwrap();
        assert!(!none.contains_updates && none.is_empty());
    }

    #[test]
    fn stats_ignore_unknown_counters_and_refuse_negative_ones() {
        let p = Pack::map([
            ("nodes-created", Pack::Int(4)),
            ("system-updates", Pack::Int(9)),
            ("contains-updates", Pack::Bool(true)),
        ]);
        assert_eq!(Stats::from_pack(&p).unwrap().nodes_created, 4);
        assert!(Stats::from_pack(&Pack::map([("nodes-created", Pack::Int(-1))])).is_err());
        assert!(Stats::from_pack(&Pack::map([("nodes-created", Pack::str("1"))])).is_err());
    }

    #[test]
    fn commit_carries_a_bookmark() {
        let c = CommitSuccess {
            bookmark: Some("cactusdb:g:7".into()),
        };
        let p = c.to_pack();
        assert_eq!(p, Pack::map([("bookmark", Pack::str("cactusdb:g:7"))]));
        assert_eq!(CommitSuccess::from_pack(&p).unwrap(), c);
        assert_eq!(CommitSuccess::default().to_pack(), Pack::Map(vec![]));
        assert!(CommitSuccess::from_pack(&Pack::map([("bookmark", Pack::Int(1))])).is_err());
    }
}
