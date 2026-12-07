//! A persistent ordered map from `(u64, u64)` to a small `Copy` value.
//!
//! The delta of a relationship type's topology ([`super::topo`]) is published with every commit and
//! shared by every reader of that version. Rebuilding it from scratch made a commit cost
//! `O(|delta|)`. This map makes the cost `O(changes * log |delta|)`: an update copies only the
//! path from the root to the changed key and shares every other node with the previous version
//! (path copying), so an old version stays valid and unchanged while a new one is built.
//!
//! It is a *treap* whose priorities are a fixed hash of the key, so the shape depends only on the
//! set of keys (not on insertion order or on a random generator), which keeps tests deterministic
//! and gives the usual expected depth of `O(log n)`.
//!
//! Keys are ordered, so a row of a topology (all cells with a given first component) is a range
//! scan: `O(log n + k)`.

use std::sync::Arc;

type Link<V> = Option<Arc<Node<V>>>;

#[derive(Debug)]
struct Node<V> {
    key: (u64, u64),
    val: V,
    prio: u64,
    left: Link<V>,
    right: Link<V>,
}

/// SplitMix64 finalizer: a cheap, well-mixed 64-bit hash.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn priority(key: (u64, u64)) -> u64 {
    mix(key.0 ^ mix(key.1))
}

fn node<V: Copy>(key: (u64, u64), val: V, prio: u64, left: Link<V>, right: Link<V>) -> Link<V> {
    Some(Arc::new(Node {
        key,
        val,
        prio,
        left,
        right,
    }))
}

/// Keys `< key` and keys `>= key`.
fn split<V: Copy>(link: &Link<V>, key: (u64, u64)) -> (Link<V>, Link<V>) {
    match link {
        None => (None, None),
        Some(n) => {
            if n.key < key {
                let (l, r) = split(&n.right, key);
                (node(n.key, n.val, n.prio, n.left.clone(), l), r)
            } else {
                let (l, r) = split(&n.left, key);
                (l, node(n.key, n.val, n.prio, r, n.right.clone()))
            }
        }
    }
}

/// Joins two maps whose keys are all ordered `a < b`.
fn merge<V: Copy>(a: &Link<V>, b: &Link<V>) -> Link<V> {
    match (a, b) {
        (None, x) | (x, None) => x.clone(),
        (Some(x), Some(y)) => {
            if x.prio >= y.prio {
                node(x.key, x.val, x.prio, x.left.clone(), merge(&x.right, b))
            } else {
                node(y.key, y.val, y.prio, merge(a, &y.left), y.right.clone())
            }
        }
    }
}

/// Returns the new subtree and whether a key was added (as opposed to its value replaced).
fn insert<V: Copy>(link: &Link<V>, key: (u64, u64), val: V, prio: u64) -> (Link<V>, bool) {
    match link {
        None => (node(key, val, prio, None, None), true),
        Some(n) => {
            if key == n.key {
                (
                    node(key, val, n.prio, n.left.clone(), n.right.clone()),
                    false,
                )
            } else if prio > n.prio {
                // The new node outranks this subtree's root. The priority is a function of the key,
                // so an equal key cannot be below a lower-priority node: it is absent here.
                let (l, r) = split(link, key);
                (node(key, val, prio, l, r), true)
            } else if key < n.key {
                let (l, added) = insert(&n.left, key, val, prio);
                (node(n.key, n.val, n.prio, l, n.right.clone()), added)
            } else {
                let (r, added) = insert(&n.right, key, val, prio);
                (node(n.key, n.val, n.prio, n.left.clone(), r), added)
            }
        }
    }
}

/// Returns the new subtree, or `None` when the key was not present (the old subtree is unchanged).
fn remove<V: Copy>(link: &Link<V>, key: (u64, u64)) -> Option<Link<V>> {
    let n = link.as_ref()?;
    if key == n.key {
        Some(merge(&n.left, &n.right))
    } else if key < n.key {
        let l = remove(&n.left, key)?;
        Some(node(n.key, n.val, n.prio, l, n.right.clone()))
    } else {
        let r = remove(&n.right, key)?;
        Some(node(n.key, n.val, n.prio, n.left.clone(), r))
    }
}

/// A persistent ordered map. Cloning is `O(1)`; updates copy one root-to-key path.
#[derive(Debug)]
pub(crate) struct PTree<V> {
    root: Link<V>,
    len: usize,
}

impl<V> Clone for PTree<V> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            len: self.len,
        }
    }
}

impl<V> Default for PTree<V> {
    fn default() -> Self {
        Self { root: None, len: 0 }
    }
}

impl<V: Copy> PTree<V> {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn get(&self, key: (u64, u64)) -> Option<V> {
        let mut cur = self.root.as_deref();
        while let Some(n) = cur {
            cur = match key.cmp(&n.key) {
                std::cmp::Ordering::Equal => return Some(n.val),
                std::cmp::Ordering::Less => n.left.as_deref(),
                std::cmp::Ordering::Greater => n.right.as_deref(),
            };
        }
        None
    }

    pub(crate) fn contains(&self, key: (u64, u64)) -> bool {
        self.get(key).is_some()
    }

    /// Sets `key` to `val`. Other clones of this map are unaffected.
    pub(crate) fn insert(&mut self, key: (u64, u64), val: V) {
        let (root, added) = insert(&self.root, key, val, priority(key));
        self.root = root;
        self.len += usize::from(added);
    }

    /// Removes `key`; returns whether it was present. Other clones are unaffected.
    pub(crate) fn remove(&mut self, key: (u64, u64)) -> bool {
        match remove(&self.root, key) {
            Some(root) => {
                self.root = root;
                self.len -= 1;
                true
            }
            None => false,
        }
    }

    /// Every entry in key order.
    pub(crate) fn iter(&self) -> Iter<'_, V> {
        self.iter_from((0, 0))
    }

    /// Entries with key `>= from`, in key order.
    pub(crate) fn iter_from(&self, from: (u64, u64)) -> Iter<'_, V> {
        let mut it = Iter { stack: Vec::new() };
        let mut cur = self.root.as_deref();
        while let Some(n) = cur {
            if n.key >= from {
                it.stack.push(n);
                cur = n.left.as_deref();
            } else {
                cur = n.right.as_deref();
            }
        }
        it
    }

    /// The entries whose first key component is `row`, as `(second component, value)` in order.
    pub(crate) fn row(&self, row: u64) -> impl Iterator<Item = (u64, V)> + '_ {
        self.iter_from((row, 0))
            .take_while(move |&((r, _), _)| r == row)
            .map(|((_, c), v)| (c, v))
    }

    /// Identity of every node, for tests that check structural sharing.
    #[cfg(test)]
    pub(crate) fn node_ids(&self) -> std::collections::HashSet<*const ()> {
        let mut out = std::collections::HashSet::new();
        let mut stack: Vec<&Arc<Node<V>>> = self.root.iter().collect();
        while let Some(n) = stack.pop() {
            out.insert(Arc::as_ptr(n).cast::<()>());
            stack.extend(n.left.iter());
            stack.extend(n.right.iter());
        }
        out
    }

    /// Depth of the deepest node, for tests.
    #[cfg(test)]
    pub(crate) fn depth(&self) -> usize {
        fn d<V>(l: &Link<V>) -> usize {
            l.as_ref().map_or(0, |n| 1 + d(&n.left).max(d(&n.right)))
        }
        d(&self.root)
    }
}

/// In-order iterator over a [`PTree`].
#[derive(Debug)]
pub(crate) struct Iter<'a, V> {
    stack: Vec<&'a Node<V>>,
}

impl<V: Copy> Iterator for Iter<'_, V> {
    type Item = ((u64, u64), V);

    fn next(&mut self) -> Option<Self::Item> {
        let n = self.stack.pop()?;
        let mut cur = n.right.as_deref();
        while let Some(c) = cur {
            self.stack.push(c);
            cur = c.left.as_deref();
        }
        Some((n.key, n.val))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    fn same(t: &PTree<u64>, m: &BTreeMap<(u64, u64), u64>) {
        assert_eq!(t.len(), m.len());
        let got: Vec<_> = t.iter().collect();
        let want: Vec<_> = m.iter().map(|(&k, &v)| (k, v)).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn matches_a_btreemap_through_random_edits() {
        let mut rng = Rng(11);
        let mut t = PTree::new();
        let mut m = BTreeMap::new();
        for step in 0..4000 {
            let key = (rng.next() % 30, rng.next() % 30);
            if rng.next().is_multiple_of(3) {
                assert_eq!(t.remove(key), m.remove(&key).is_some());
            } else {
                let v = rng.next();
                t.insert(key, v);
                m.insert(key, v);
            }
            assert_eq!(t.get(key), m.get(&key).copied());
            if step % 97 == 0 {
                same(&t, &m);
            }
        }
        same(&t, &m);
        for r in 0..30 {
            let got: Vec<_> = t.row(r).collect();
            let want: Vec<_> = m
                .range((r, 0)..=(r, u64::MAX))
                .map(|(&(_, c), &v)| (c, v))
                .collect();
            assert_eq!(got, want, "row {r}");
        }
        let from = (13, 7);
        assert_eq!(
            t.iter_from(from).collect::<Vec<_>>(),
            m.range(from..).map(|(&k, &v)| (k, v)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn extreme_keys_and_an_empty_map_work() {
        let mut t: PTree<u64> = PTree::new();
        assert!(t.is_empty() && t.get((0, 0)).is_none() && t.iter().next().is_none());
        assert!(!t.remove((1, 1)));
        t.insert((u64::MAX, u64::MAX), 1);
        t.insert((0, 0), 2);
        t.insert((0, u64::MAX), 3);
        assert_eq!(
            t.iter().collect::<Vec<_>>(),
            vec![((0, 0), 2), ((0, u64::MAX), 3), ((u64::MAX, u64::MAX), 1)]
        );
        assert_eq!(t.row(u64::MAX).collect::<Vec<_>>(), vec![(u64::MAX, 1)]);
        t.insert((0, 0), 9);
        assert_eq!(t.len(), 3);
        assert_eq!(t.get((0, 0)), Some(9));
    }

    #[test]
    fn a_clone_is_a_snapshot_that_later_updates_never_touch() {
        let mut t = PTree::new();
        for i in 0..500u64 {
            t.insert((i, i + 1), i);
        }
        let snap = t.clone();
        let before: Vec<_> = snap.iter().collect();
        for i in 0..500u64 {
            if i % 2 == 0 {
                t.remove((i, i + 1));
            } else {
                t.insert((i, i + 1), 0);
            }
            t.insert((i + 1000, 0), i);
        }
        assert_eq!(snap.iter().collect::<Vec<_>>(), before);
        assert_eq!(snap.len(), 500);
        assert_ne!(t.len(), snap.len());
    }

    #[test]
    fn the_shape_depends_only_on_the_keys_and_stays_shallow() {
        let n = 20_000u64;
        let mut asc = PTree::new();
        let mut desc = PTree::new();
        for i in 0..n {
            asc.insert((i, 0), ());
            desc.insert((n - 1 - i, 0), ());
        }
        assert_eq!(asc.node_ids().len(), n as usize);
        // Sorted insertion is the classic worst case for an unbalanced tree.
        assert!(asc.depth() < 60, "depth {}", asc.depth());
        assert!(desc.depth() < 60, "depth {}", desc.depth());
        assert_eq!(asc.depth(), desc.depth());
    }

    #[test]
    fn an_update_copies_a_path_not_the_map() {
        let mut t = PTree::new();
        for i in 0..50_000u64 {
            t.insert((i, i), i);
        }
        let old = t.node_ids();
        let before = t.clone();
        t.insert((123, 456), 1); // a new key
        t.insert((777, 777), 2); // replace
        t.remove((4_000, 4_000));
        let new = t.node_ids();
        let fresh = new.difference(&old).count();
        // three updates, each a path of expected O(log n) nodes (plus the split on insert)
        assert!(fresh < 3 * 4 * 17, "{fresh} fresh nodes for 3 updates");
        assert_eq!(before.len(), 50_000);
        assert_eq!(before.get((4_000, 4_000)), Some(4_000));
    }
}
