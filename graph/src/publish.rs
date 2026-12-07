//! The version-publish protocol, isolated so that it can be model-checked.
//!
//! A commit produces a new immutable version of the graph. With `FsyncPolicy::Always` the version
//! is first *staged* (its log record is appended but not yet known to be on stable storage),
//! then *published* once the shared `fsync` that covers it returns. Readers only ever see the
//! published `head`. The rules this module guarantees, and that the `loom` model below checks over
//! every interleaving of its small scenarios:
//!
//! 1. `head` never regresses: a later publish of an older version is a no-op.
//! 2. Publishing version `n` also discards staged versions older than `n` (a later commit's
//!    `fsync` covered them), so `pending` cannot grow without bound.
//! 3. A staged version that is [`Versions::unstage`]d (its `fsync` failed) is never published.
//! 4. A reader's `head()` is always a complete version that some commit published.
//!
//! Run the model with `RUSTFLAGS="--cfg loom" cargo test -p cactusdb-graph --lib publish --release`
//! (plus the native features, see `scripts/loom.sh`).

use std::collections::BTreeMap;

// Only the locks are swapped for loom's: `Arc` just carries versions to readers, and the model is
// about the order in which they are swapped in.
use std::sync::Arc;

#[cfg(loom)]
use loom::sync::{Mutex, RwLock};
#[cfg(not(loom))]
use std::sync::{Mutex, RwLock};

/// Something with a position in the commit order.
pub(crate) trait Versioned {
    /// The sequence number of the newest transaction the version contains.
    fn lsn(&self) -> u64;
}

/// The published head and the staged versions waiting for their `fsync`.
pub(crate) struct Versions<T> {
    head: RwLock<Arc<T>>,
    pending: Mutex<BTreeMap<u64, Arc<T>>>,
}

impl<T: Versioned> Versions<T> {
    pub(crate) fn new(head: Arc<T>) -> Self {
        Self {
            head: RwLock::new(head),
            pending: Mutex::new(BTreeMap::new()),
        }
    }

    /// The newest published version. Never waits for a writer (the lock is held only for the
    /// swap of an `Arc`).
    pub(crate) fn head(&self) -> Arc<T> {
        self.head.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Records a version whose log record is appended but not yet durable.
    pub(crate) fn stage(&self, lsn: u64, version: Arc<T>) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(lsn, version);
    }

    /// Publishes a version that needs no `fsync` (in-memory, `Interval`, `Never`). Never regresses.
    pub(crate) fn publish_now(&self, version: Arc<T>) {
        let mut head = self.head.write().unwrap_or_else(|e| e.into_inner());
        if version.lsn() > head.lsn() {
            *head = version;
        }
    }

    /// Publishes the staged version `lsn`, whose `fsync` has returned. If a later commit already
    /// published past it there is nothing to do.
    pub(crate) fn publish_staged(&self, lsn: u64) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let Some(version) = pending.remove(&lsn) else {
            return;
        };
        // Everything older is covered by this version.
        let keep = pending.split_off(&lsn);
        *pending = keep;
        let mut head = self.head.write().unwrap_or_else(|e| e.into_inner());
        if version.lsn() > head.lsn() {
            *head = version;
        }
    }

    /// Forgets a staged version whose `fsync` failed.
    pub(crate) fn unstage(&self, lsn: u64) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&lsn);
    }

    /// Staged versions right now (diagnostics and tests).
    #[cfg_attr(loom, allow(dead_code))]
    pub(crate) fn staged_len(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    struct V(u64);
    impl Versioned for V {
        fn lsn(&self) -> u64 {
            self.0
        }
    }

    #[test]
    fn head_never_regresses_and_staged_versions_are_pruned() {
        let v = Versions::new(Arc::new(V(0)));
        for lsn in 1..=3 {
            v.stage(lsn, Arc::new(V(lsn)));
        }
        v.publish_staged(3); // the fsync of 3 covers 1 and 2
        assert_eq!(v.head().lsn(), 3);
        assert_eq!(v.staged_len(), 0);
        v.publish_staged(1); // nothing left to publish
        v.publish_now(Arc::new(V(2))); // older: ignored
        assert_eq!(v.head().lsn(), 3);
    }

    #[test]
    fn an_unstaged_version_is_never_published() {
        let v = Versions::new(Arc::new(V(0)));
        v.stage(1, Arc::new(V(1)));
        v.unstage(1);
        v.publish_staged(1);
        assert_eq!(v.head().lsn(), 0);
    }
}

/// Model checks. `loom` replaces the standard synchronization primitives and explores every
/// interleaving of the threads below, so a lost publish, a regressing head or a leaked staged
/// version fails the run deterministically instead of once in a million production commits.
#[cfg(all(test, loom))]
mod loom_models {
    use super::*;
    use loom::sync::atomic::{AtomicU64, Ordering};
    use loom::thread;

    struct V(u64);
    impl Versioned for V {
        fn lsn(&self) -> u64 {
            self.0
        }
    }

    /// The commit path as `Shared` runs it: under the write latch a writer takes the next lsn and
    /// stages its version; after the latch is released it waits for the shared fsync (modelled as
    /// a monotone `synced` mark that a leader advances to everything appended so far) and then
    /// publishes its own version.
    struct Model {
        versions: Versions<V>,
        latch: Mutex<u64>,   // next lsn, guarded by the write latch
        synced: AtomicU64,   // the durable mark
        appended: AtomicU64, // the newest appended lsn
    }

    impl Model {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                versions: Versions::new(Arc::new(V(0))),
                latch: Mutex::new(1),
                synced: AtomicU64::new(0),
                appended: AtomicU64::new(0),
            })
        }

        fn commit(&self) -> u64 {
            let lsn = {
                let mut next = self.latch.lock().unwrap();
                let lsn = *next;
                *next += 1;
                self.appended.store(lsn, Ordering::SeqCst);
                self.versions.stage(lsn, Arc::new(V(lsn)));
                lsn
            }; // latch released: the next writer may stage while this one waits for the fsync
            // group commit: whoever syncs covers everything appended so far
            let target = self.appended.load(Ordering::SeqCst);
            let mut cur = self.synced.load(Ordering::SeqCst);
            while cur < target {
                match self
                    .synced
                    .compare_exchange(cur, target, Ordering::SeqCst, Ordering::SeqCst)
                {
                    Ok(_) => break,
                    Err(seen) => cur = seen,
                }
            }
            assert!(self.synced.load(Ordering::SeqCst) >= lsn);
            self.versions.publish_staged(lsn);
            lsn
        }
    }

    #[test]
    fn concurrent_commits_publish_in_order_and_nothing_is_lost() {
        loom::model(|| {
            let m = Model::new();
            let reader = {
                let m = m.clone();
                thread::spawn(move || {
                    let a = m.versions.head().lsn();
                    let b = m.versions.head().lsn();
                    assert!(b >= a, "a reader saw the head go backwards");
                    // visible implies durable
                    assert!(b <= m.synced.load(Ordering::SeqCst));
                })
            };
            let w1 = {
                let m = m.clone();
                thread::spawn(move || m.commit())
            };
            let w2 = {
                let m = m.clone();
                thread::spawn(move || m.commit())
            };
            let (a, b) = (w1.join().unwrap(), w2.join().unwrap());
            reader.join().unwrap();
            assert_eq!(
                m.versions.head().lsn(),
                a.max(b),
                "the newest commit is visible"
            );
            assert_eq!(m.versions.staged_len(), 0, "no staged version leaked");
        });
    }

    #[test]
    fn an_unstaged_version_never_becomes_head_and_nothing_leaks() {
        loom::model(|| {
            let m = Model::new();
            m.versions.stage(1, Arc::new(V(1)));
            m.versions.stage(2, Arc::new(V(2)));
            // commit 1's fsync failed; commit 2's succeeded (and covers 1's record, but the engine
            // has stopped taking writes by then; the version must still not be exposed as 1).
            let failing = {
                let m = m.clone();
                thread::spawn(move || m.versions.unstage(1))
            };
            let ok = {
                let m = m.clone();
                thread::spawn(move || m.versions.publish_staged(2))
            };
            failing.join().unwrap();
            ok.join().unwrap();
            assert_eq!(m.versions.head().lsn(), 2);
            assert_eq!(m.versions.staged_len(), 0);
        });
    }
}
