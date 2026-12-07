//! Property indexes and constraint definitions.
//!
//! An index maps the values of one or more node properties to the nodes that carry them. Both
//! kinds are *persistent* structures, so they follow the snapshot model like every
//! other part of a [`Graph`](super::Graph) version:
//!
//! * a **range** index is an ordered persistent set ([`PSet`], a path-copying treap) of
//!   `(key, node)` entries: equality, range, prefix and full scans;
//! * a **hash** index is a fixed number of shards, each a copy-on-write hash map from key to
//!   node ids: equality only, and cheaper to maintain.
//!
//! A fork shares every node or shard with the published version; a write copies the path or the
//! shard it touches. Index maintenance happens on the writer's private fork, so index changes
//! become visible to readers only when the commit publishes the version, together with the data
//! they describe ("deferred updates").
//!
//! Only nodes that carry the indexed label *and* a non-null value for every indexed property
//! have an entry.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Bound;
use std::sync::Arc;

use super::column::PropValue;

/// The kind of an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum IndexKind {
    Range,
    Hash,
}

impl IndexKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            IndexKind::Range => "RANGE",
            IndexKind::Hash => "HASH",
        }
    }
}

/// An index definition. Labels and property keys are catalog ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexDef {
    pub(crate) name: String,
    pub(crate) kind: IndexKind,
    pub(crate) label: u32,
    pub(crate) props: Vec<u32>,
    /// The constraint this index backs, if any (such an index cannot be dropped on its own).
    pub(crate) owner: Option<String>,
}

/// The kind of a constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ConstraintKind {
    Unique,
    NotNull,
}

impl ConstraintKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            ConstraintKind::Unique => "UNIQUENESS",
            ConstraintKind::NotNull => "NODE_PROPERTY_EXISTENCE",
        }
    }
}

/// A constraint definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConstraintDef {
    pub(crate) name: String,
    pub(crate) kind: ConstraintKind,
    pub(crate) label: u32,
    pub(crate) props: Vec<u32>,
}

/// One component of an index key.
///
/// Integers and floats form one numeric class and compare by mathematical value, so `3` and
/// `3.0` are the same key, as they are for Cypher's `=`. Values without a useful order here
/// (temporals, points, lists) are keyed by a canonical text form: equal values map to the same
/// key, but they cannot be range-scanned.
#[derive(Debug, Clone)]
pub(crate) enum KeyPart {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    Other(Arc<str>),
}

/// The class of a key part; classes are ordered among themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum KeyClass {
    Bool,
    Num,
    Str,
    Other,
}

impl KeyPart {
    pub(crate) fn of(v: &PropValue) -> KeyPart {
        match v {
            PropValue::Bool(b) => KeyPart::Bool(*b),
            PropValue::Int(i) => KeyPart::Int(*i),
            PropValue::Float(f) => KeyPart::Float(*f),
            PropValue::Str(s) => KeyPart::Str(s.clone()),
            other => KeyPart::Other(format!("{other:?}").into()),
        }
    }

    pub(crate) fn class(&self) -> KeyClass {
        match self {
            KeyPart::Bool(_) => KeyClass::Bool,
            KeyPart::Int(_) | KeyPart::Float(_) => KeyClass::Num,
            KeyPart::Str(_) => KeyClass::Str,
            KeyPart::Other(_) => KeyClass::Other,
        }
    }

    pub(crate) fn is_nan(&self) -> bool {
        matches!(self, KeyPart::Float(f) if f.is_nan())
    }
}

fn cmp_int_float(i: i64, f: f64) -> Ordering {
    if f.is_nan() {
        return Ordering::Less;
    }
    // 2^63, exactly representable
    let two63 = i64::MAX as f64;
    if f >= two63 {
        return Ordering::Less;
    }
    if f < -two63 {
        return Ordering::Greater;
    }
    let t = f.trunc();
    match i.cmp(&(t as i64)) {
        Ordering::Equal => {
            let frac = f - t;
            if frac > 0.0 {
                Ordering::Less
            } else if frac < 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
        o => o,
    }
}

impl Ord for KeyPart {
    fn cmp(&self, other: &Self) -> Ordering {
        use KeyPart::{Bool, Float, Int, Other, Str};
        match (self, other) {
            (Bool(a), Bool(b)) => a.cmp(b),
            (Int(a), Int(b)) => a.cmp(b),
            (Float(a), Float(b)) => {
                // -0.0 and 0.0 are the same number here; total_cmp would separate them.
                if a == b {
                    Ordering::Equal
                } else {
                    a.total_cmp(b)
                }
            }
            (Int(a), Float(b)) => cmp_int_float(*a, *b),
            (Float(a), Int(b)) => cmp_int_float(*b, *a).reverse(),
            (Str(a), Str(b)) => a.cmp(b),
            (Other(a), Other(b)) => a.cmp(b),
            _ => self.class().cmp(&other.class()),
        }
    }
}

impl PartialOrd for KeyPart {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for KeyPart {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for KeyPart {}

impl Hash for KeyPart {
    fn hash<H: Hasher>(&self, h: &mut H) {
        match self {
            KeyPart::Bool(b) => (0u8, b).hash(h),
            KeyPart::Int(i) => (1u8, i).hash(h),
            KeyPart::Float(f) => {
                if f.fract() == 0.0 && f.abs() < 9.0e18 {
                    (1u8, *f as i64).hash(h);
                } else if f.is_nan() {
                    (1u8, u64::MAX).hash(h);
                } else {
                    (1u8, f.to_bits()).hash(h);
                }
            }
            KeyPart::Str(s) => (2u8, s).hash(h),
            KeyPart::Other(s) => (3u8, s).hash(h),
        }
    }
}

/// A full index key: one part per indexed property.
pub(crate) type Key = Arc<[KeyPart]>;

fn cmp_keys(a: &[KeyPart], b: &[KeyPart]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        let o = x.cmp(y);
        if o != Ordering::Equal {
            return o;
        }
    }
    a.len().cmp(&b.len())
}

/// A map key wrapper so [`Key`] can be hashed and compared as a whole.
#[derive(Debug, Clone)]
struct HKey(Key);

impl PartialEq for HKey {
    fn eq(&self, other: &Self) -> bool {
        cmp_keys(&self.0, &other.0) == Ordering::Equal
    }
}
impl Eq for HKey {}
impl Hash for HKey {
    fn hash<H: Hasher>(&self, h: &mut H) {
        for p in self.0.iter() {
            p.hash(h);
        }
    }
}

type Entry = (Key, u64);

fn cmp_entry(a: &Entry, b: &Entry) -> Ordering {
    cmp_keys(&a.0, &b.0).then(a.1.cmp(&b.1))
}

#[derive(Debug)]
struct TNode {
    entry: Entry,
    prio: u64,
    left: Option<Arc<TNode>>,
    right: Option<Arc<TNode>>,
}

fn split(t: &Option<Arc<TNode>>, at: &Entry) -> (Option<Arc<TNode>>, Option<Arc<TNode>>) {
    // (< at, >= at)
    match t {
        None => (None, None),
        Some(n) => {
            if cmp_entry(&n.entry, at) == Ordering::Less {
                let (l, r) = split(&n.right, at);
                (
                    Some(Arc::new(TNode {
                        entry: n.entry.clone(),
                        prio: n.prio,
                        left: n.left.clone(),
                        right: l,
                    })),
                    r,
                )
            } else {
                let (l, r) = split(&n.left, at);
                (
                    l,
                    Some(Arc::new(TNode {
                        entry: n.entry.clone(),
                        prio: n.prio,
                        left: r,
                        right: n.right.clone(),
                    })),
                )
            }
        }
    }
}

fn merge(a: Option<Arc<TNode>>, b: Option<Arc<TNode>>) -> Option<Arc<TNode>> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(x), Some(y)) => {
            if x.prio >= y.prio {
                let r = merge(x.right.clone(), Some(y));
                Some(Arc::new(TNode {
                    entry: x.entry.clone(),
                    prio: x.prio,
                    left: x.left.clone(),
                    right: r,
                }))
            } else {
                let l = merge(Some(x), y.left.clone());
                Some(Arc::new(TNode {
                    entry: y.entry.clone(),
                    prio: y.prio,
                    left: l,
                    right: y.right.clone(),
                }))
            }
        }
    }
}

fn contains(t: &Option<Arc<TNode>>, e: &Entry) -> bool {
    let mut cur = t;
    while let Some(n) = cur {
        match cmp_entry(e, &n.entry) {
            Ordering::Equal => return true,
            Ordering::Less => cur = &n.left,
            Ordering::Greater => cur = &n.right,
        }
    }
    false
}

/// A persistent ordered set of `(key, node)` entries (path-copying treap).
#[derive(Debug, Clone, Default)]
pub(crate) struct PSet {
    root: Option<Arc<TNode>>,
    len: usize,
    seed: u64,
}

impl PSet {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    fn next_prio(&mut self) -> u64 {
        // splitmix64: cheap, good enough to balance a treap
        self.seed = self.seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn insert(&mut self, key: Key, node: u64) {
        let e = (key, node);
        if contains(&self.root, &e) {
            return;
        }
        let prio = self.next_prio();
        let (l, r) = split(&self.root, &e);
        let n = Some(Arc::new(TNode {
            entry: e,
            prio,
            left: None,
            right: None,
        }));
        self.root = merge(merge(l, n), r);
        self.len += 1;
    }

    pub(crate) fn remove(&mut self, key: &Key, node: u64) {
        let e = (key.clone(), node);
        if !contains(&self.root, &e) {
            return;
        }
        let (l, r) = split(&self.root, &e);
        // `r` starts with `e`; drop its minimum.
        let (_, rest) = split_first(r);
        self.root = merge(l, rest);
        self.len -= 1;
    }

    /// Entries at or after `from` (all entries when `None`), in order.
    pub(crate) fn iter_from(&self, from: Option<&Entry>) -> PIter {
        let mut stack = Vec::new();
        let mut cur = self.root.clone();
        while let Some(n) = cur {
            let go_left = match from {
                None => true,
                Some(f) => cmp_entry(&n.entry, f) != Ordering::Less,
            };
            if go_left {
                cur = n.left.clone();
                stack.push(n);
            } else {
                cur = n.right.clone();
            }
        }
        PIter { stack }
    }
}

fn split_first(t: Option<Arc<TNode>>) -> (Option<Entry>, Option<Arc<TNode>>) {
    match t {
        None => (None, None),
        Some(n) => {
            if n.left.is_none() {
                (Some(n.entry.clone()), n.right.clone())
            } else {
                let (first, rest) = split_first(n.left.clone());
                (
                    first,
                    Some(Arc::new(TNode {
                        entry: n.entry.clone(),
                        prio: n.prio,
                        left: rest,
                        right: n.right.clone(),
                    })),
                )
            }
        }
    }
}

/// In-order iterator over a [`PSet`] snapshot.
pub(crate) struct PIter {
    stack: Vec<Arc<TNode>>,
}

impl Iterator for PIter {
    type Item = Entry;

    fn next(&mut self) -> Option<Entry> {
        let n = self.stack.pop()?;
        let mut cur = n.right.clone();
        while let Some(c) = cur {
            cur = c.left.clone();
            self.stack.push(c);
        }
        Some(n.entry.clone())
    }
}

const SHARDS: usize = 1024;

type Shard = HashMap<HKey, Vec<u64>>;

#[derive(Debug, Clone)]
pub(crate) struct HashIdx {
    shards: Vec<Arc<Shard>>,
    len: usize,
}

impl Default for HashIdx {
    fn default() -> Self {
        let empty: Arc<Shard> = Arc::new(HashMap::new());
        Self {
            shards: vec![empty; SHARDS],
            len: 0,
        }
    }
}

fn shard_of(k: &HKey) -> usize {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    k.hash(&mut h);
    (h.finish() as usize) % SHARDS
}

impl HashIdx {
    fn insert(&mut self, key: Key, node: u64) {
        let hk = HKey(key);
        let s = shard_of(&hk);
        let shard = Arc::make_mut(&mut self.shards[s]);
        let ids = shard.entry(hk).or_default();
        if !ids.contains(&node) {
            ids.push(node);
            self.len += 1;
        }
    }

    fn remove(&mut self, key: &Key, node: u64) {
        let hk = HKey(key.clone());
        let s = shard_of(&hk);
        if !self.shards[s].contains_key(&hk) {
            return;
        }
        let shard = Arc::make_mut(&mut self.shards[s]);
        if let Some(ids) = shard.get_mut(&hk)
            && let Some(p) = ids.iter().position(|&x| x == node)
        {
            ids.swap_remove(p);
            self.len -= 1;
            if ids.is_empty() {
                shard.remove(&hk);
            }
        }
    }

    fn get(&self, key: &Key) -> Vec<u64> {
        let hk = HKey(key.clone());
        let mut v = self.shards[shard_of(&hk)]
            .get(&hk)
            .cloned()
            .unwrap_or_default();
        v.sort_unstable();
        v
    }
}

/// The data of one index.
#[derive(Debug, Clone)]
pub(crate) enum IndexData {
    Range(PSet),
    Hash(HashIdx),
}

impl IndexData {
    pub(crate) fn new(kind: IndexKind) -> Self {
        match kind {
            IndexKind::Range => IndexData::Range(PSet::default()),
            IndexKind::Hash => IndexData::Hash(HashIdx::default()),
        }
    }

    pub(crate) fn insert(&mut self, key: Key, node: u64) {
        match self {
            IndexData::Range(s) => s.insert(key, node),
            IndexData::Hash(h) => h.insert(key, node),
        }
    }

    pub(crate) fn remove(&mut self, key: &Key, node: u64) {
        match self {
            IndexData::Range(s) => s.remove(key, node),
            IndexData::Hash(h) => h.remove(key, node),
        }
    }

    /// Number of entries.
    pub(crate) fn len(&self) -> usize {
        match self {
            IndexData::Range(s) => s.len(),
            IndexData::Hash(h) => h.len,
        }
    }

    /// Nodes whose key starts with `prefix` (numeric-aware equality), ascending by node id.
    /// An empty prefix is a full scan.
    pub(crate) fn seek_prefix(&self, prefix: &[KeyPart]) -> Vec<u64> {
        match self {
            IndexData::Hash(h) => {
                // A hash index is only used with a full-key lookup.
                h.get(&Arc::from(prefix.to_vec()))
            }
            IndexData::Range(s) => {
                let from: Entry = (Arc::from(prefix.to_vec()), 0);
                let mut out: Vec<u64> = s
                    .iter_from(Some(&from))
                    .take_while(|(k, _)| {
                        k.len() >= prefix.len()
                            && cmp_keys(&k[..prefix.len()], prefix) == Ordering::Equal
                    })
                    .map(|(_, n)| n)
                    .collect();
                out.sort_unstable();
                out
            }
        }
    }

    /// Nodes whose key starts with `prefix` and whose next component lies in the given bounds
    /// (same class as the bounds; NaN never matches). Range indexes only.
    pub(crate) fn seek_range(
        &self,
        prefix: &[KeyPart],
        lo: Bound<&KeyPart>,
        hi: Bound<&KeyPart>,
    ) -> Vec<u64> {
        let IndexData::Range(s) = self else {
            return Vec::new();
        };
        let class = match (lo, hi) {
            (Bound::Included(k) | Bound::Excluded(k), _)
            | (_, Bound::Included(k) | Bound::Excluded(k)) => Some(k.class()),
            _ => None,
        };
        let mut start: Vec<KeyPart> = prefix.to_vec();
        if let Bound::Included(k) | Bound::Excluded(k) = lo {
            start.push(k.clone());
        }
        let from: Entry = (Arc::from(start), 0);
        let p = prefix.len();
        let mut out = Vec::new();
        for (k, n) in s.iter_from(Some(&from)) {
            if k.len() <= p || cmp_keys(&k[..p], prefix) != Ordering::Equal {
                break;
            }
            let part = &k[p];
            if let Some(c) = class
                && part.class() != c
            {
                if part.class() > c {
                    break;
                }
                continue;
            }
            if part.is_nan() {
                continue;
            }
            match lo {
                Bound::Included(l) if part < l => continue,
                Bound::Excluded(l) if part <= l => continue,
                _ => {}
            }
            match hi {
                Bound::Included(h) if part > h => break,
                Bound::Excluded(h) if part >= h => break,
                _ => {}
            }
            out.push(n);
        }
        out.sort_unstable();
        out
    }

    /// Nodes whose key's next component is a string starting with `prefix`.
    pub(crate) fn seek_str_prefix(&self, eq_prefix: &[KeyPart], text: &str) -> Vec<u64> {
        let IndexData::Range(s) = self else {
            return Vec::new();
        };
        let mut start: Vec<KeyPart> = eq_prefix.to_vec();
        start.push(KeyPart::Str(text.into()));
        let from: Entry = (Arc::from(start), 0);
        let p = eq_prefix.len();
        let mut out = Vec::new();
        for (k, n) in s.iter_from(Some(&from)) {
            if k.len() <= p || cmp_keys(&k[..p], eq_prefix) != Ordering::Equal {
                break;
            }
            match &k[p] {
                KeyPart::Str(v) if v.starts_with(text) => out.push(n),
                _ => break,
            }
        }
        out.sort_unstable();
        out
    }

    /// The first node other than `except` holding exactly `key`, if any.
    pub(crate) fn other_holder(&self, key: &Key, except: u64) -> Option<u64> {
        self.seek_prefix(key).into_iter().find(|&n| n != except)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(v: i64) -> Key {
        Arc::from(vec![KeyPart::Int(v)])
    }

    #[test]
    fn numeric_keys_compare_by_value() {
        assert_eq!(KeyPart::Int(3), KeyPart::Float(3.0));
        assert!(KeyPart::Int(3) < KeyPart::Float(3.5));
        assert!(KeyPart::Float(-0.5) < KeyPart::Int(0));
        assert!(KeyPart::Int(i64::MAX) < KeyPart::Float(9.3e18));
        assert!(KeyPart::Float(f64::NAN) > KeyPart::Float(f64::INFINITY));
        assert!(KeyPart::Bool(true) < KeyPart::Int(0));
        assert!(KeyPart::Int(i64::MAX) < KeyPart::Str("a".into()));
    }

    #[test]
    fn treap_orders_and_shares() {
        let mut s = PSet::default();
        for i in [5, 1, 9, 3, 7, 3] {
            s.insert(k(i), i as u64);
        }
        assert_eq!(s.len(), 5);
        let fork = s.clone();
        s.remove(&k(3), 3);
        s.insert(k(4), 4);
        let a: Vec<u64> = s.iter_from(None).map(|(_, n)| n).collect();
        let b: Vec<u64> = fork.iter_from(None).map(|(_, n)| n).collect();
        assert_eq!(a, [1, 4, 5, 7, 9]);
        assert_eq!(b, [1, 3, 5, 7, 9], "the fork is untouched");
    }

    #[test]
    fn range_prefix_and_hash_agree_on_equality() {
        let mut r = IndexData::new(IndexKind::Range);
        let mut h = IndexData::new(IndexKind::Hash);
        for i in 0..100u64 {
            let key: Key = Arc::from(vec![KeyPart::Int((i % 10) as i64)]);
            r.insert(key.clone(), i);
            h.insert(key, i);
        }
        let p = [KeyPart::Float(3.0)];
        assert_eq!(r.seek_prefix(&p), h.seek_prefix(&p));
        assert_eq!(r.seek_prefix(&p).len(), 10);
        let got = r.seek_range(&[], Bound::Excluded(&KeyPart::Int(7)), Bound::Unbounded);
        assert_eq!(got.len(), 20);
        r.remove(&Arc::from(vec![KeyPart::Int(8)]), 8);
        assert_eq!(r.len(), 99);
    }

    #[test]
    fn composite_prefix_range() {
        let mut r = IndexData::new(IndexKind::Range);
        for (a, b, n) in [(1, 10, 1u64), (1, 20, 2), (1, 30, 3), (2, 10, 4)] {
            r.insert(Arc::from(vec![KeyPart::Int(a), KeyPart::Int(b)]), n);
        }
        let got = r.seek_range(
            &[KeyPart::Int(1)],
            Bound::Included(&KeyPart::Int(20)),
            Bound::Unbounded,
        );
        assert_eq!(got, [2, 3]);
        assert_eq!(r.seek_prefix(&[KeyPart::Int(2)]), [4]);
    }

    #[test]
    fn string_prefix() {
        let mut r = IndexData::new(IndexKind::Range);
        for (s, n) in [("apple", 1u64), ("apricot", 2), ("banana", 3), ("ap", 4)] {
            r.insert(Arc::from(vec![KeyPart::Str(s.into())]), n);
        }
        assert_eq!(r.seek_str_prefix(&[], "ap"), [1, 2, 4]);
        assert_eq!(r.seek_str_prefix(&[], "b"), [3]);
    }
}
