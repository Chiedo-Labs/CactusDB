//! The write latch: serializes writers, first come first served.
//!
//! Exactly one write transaction runs at a time; readers never touch the latch. Waiters queue in
//! strict arrival order. The queue is bounded (backpressure: a full queue fails immediately with a
//! retryable error), waiting has a timeout, and a holder that sits idle or runs too long can be
//! *evicted* by the writer at the head of the queue, so one stuck client cannot block everyone.
//! An evicted transaction learns about it the next time it acts and fails with a retryable error;
//! it can no longer publish anything.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::error::{Error, Result, TxErrorKind};

/// Tunables of the latch.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LatchPolicy {
    /// Waiters allowed in the queue (not counting the holder).
    pub max_queue: usize,
    /// How long `acquire` waits.
    pub acquire_timeout: Option<Duration>,
    /// A holder idle this long may be evicted when someone waits.
    pub idle_timeout: Option<Duration>,
    /// A holder older than this may be evicted when someone waits.
    pub max_duration: Option<Duration>,
}

#[derive(Debug)]
struct Holder {
    ticket: u64,
    started: Instant,
    last_touch: Instant,
    evictable: bool,
    committing: bool,
    evicted: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
struct State {
    next_ticket: u64,
    queue: VecDeque<u64>,
    holder: Option<Holder>,
    evicted_total: u64,
}

/// The latch.
#[derive(Debug, Default)]
pub(crate) struct Latch {
    state: Mutex<State>,
    cv: Condvar,
}

/// Proof of holding the latch. Release it with [`Latch::release`].
#[derive(Debug)]
pub(crate) struct Ticket {
    id: u64,
    evicted: Arc<AtomicBool>,
}

impl Ticket {
    /// `true` if another writer took the latch away.
    pub(crate) fn is_evicted(&self) -> bool {
        self.evicted.load(Ordering::SeqCst)
    }
}

impl Latch {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for the latch in arrival order. `evictable` holders (explicit transactions) may be
    /// evicted later; auto-commit statements are never evicted.
    pub(crate) fn acquire(&self, policy: &LatchPolicy, evictable: bool) -> Result<Ticket> {
        let start = Instant::now();
        let mut st = self.lock();
        if st.holder.is_some() && st.queue.len() >= policy.max_queue {
            return Err(Error::tx(
                TxErrorKind::WriteQueueFull,
                format!(
                    "{} writers are already waiting; retry later",
                    st.queue.len()
                ),
            ));
        }
        let me = st.next_ticket;
        st.next_ticket += 1;
        st.queue.push_back(me);
        loop {
            let at_head = st.queue.front() == Some(&me);
            if at_head && st.holder.is_none() {
                st.queue.pop_front();
                let evicted = Arc::new(AtomicBool::new(false));
                let now = Instant::now();
                st.holder = Some(Holder {
                    ticket: me,
                    started: now,
                    last_touch: now,
                    evictable,
                    committing: false,
                    evicted: evicted.clone(),
                });
                // The next waiter must re-check (it may now need to evict).
                self.cv.notify_all();
                return Ok(Ticket { id: me, evicted });
            }
            if at_head && let Some(h) = &st.holder {
                let now = Instant::now();
                let idle = policy
                    .idle_timeout
                    .is_some_and(|t| now.duration_since(h.last_touch) > t);
                let old = policy
                    .max_duration
                    .is_some_and(|t| now.duration_since(h.started) > t);
                if h.evictable && !h.committing && (idle || old) {
                    h.evicted.store(true, Ordering::SeqCst);
                    st.holder = None;
                    st.evicted_total += 1;
                    continue;
                }
            }
            let slice = Duration::from_millis(20);
            let wait = match policy.acquire_timeout {
                Some(t) => {
                    let elapsed = start.elapsed();
                    if elapsed >= t {
                        st.queue.retain(|&x| x != me);
                        self.cv.notify_all();
                        return Err(Error::tx(
                            TxErrorKind::WriteLockTimeout,
                            format!("could not get the write latch within {t:?}; retry later"),
                        ));
                    }
                    slice.min(t - elapsed)
                }
                None => slice,
            };
            st = self
                .cv
                .wait_timeout(st, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Records activity of the holder (resets its idle clock). Returns `false` if evicted.
    pub(crate) fn touch(&self, t: &Ticket) -> bool {
        let mut st = self.lock();
        match &mut st.holder {
            Some(h) if h.ticket == t.id => {
                h.last_touch = Instant::now();
                true
            }
            _ => false,
        }
    }

    /// Marks the holder as committing, which protects it from eviction, and checks it still holds
    /// the latch. A `false` return means the transaction was evicted and must not publish.
    pub(crate) fn begin_commit(&self, t: &Ticket) -> bool {
        let mut st = self.lock();
        match &mut st.holder {
            Some(h) if h.ticket == t.id => {
                h.committing = true;
                true
            }
            _ => false,
        }
    }

    /// `true` if `t` still holds the latch.
    pub(crate) fn holds(&self, t: &Ticket) -> bool {
        self.lock()
            .holder
            .as_ref()
            .is_some_and(|h| h.ticket == t.id)
    }

    /// Releases the latch if `t` still holds it (an evicted ticket releases nothing).
    pub(crate) fn release(&self, t: &Ticket) {
        let mut st = self.lock();
        if st.holder.as_ref().is_some_and(|h| h.ticket == t.id) {
            st.holder = None;
            self.cv.notify_all();
        }
    }

    pub(crate) fn queue_len(&self) -> usize {
        self.lock().queue.len()
    }

    pub(crate) fn evictions(&self) -> u64 {
        self.lock().evicted_total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn policy() -> LatchPolicy {
        LatchPolicy {
            max_queue: 8,
            acquire_timeout: Some(Duration::from_secs(5)),
            idle_timeout: None,
            max_duration: None,
        }
    }

    #[test]
    fn waiters_are_served_in_arrival_order() {
        let latch = Arc::new(Latch::default());
        let first = latch.acquire(&policy(), true).unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for i in 0..5 {
            let (l, o) = (latch.clone(), order.clone());
            handles.push(std::thread::spawn(move || {
                let t = l.acquire(&policy(), true).unwrap();
                o.lock().unwrap().push(i);
                std::thread::sleep(Duration::from_millis(5));
                l.release(&t);
            }));
            // Make sure thread i is queued before thread i+1 starts.
            while latch.queue_len() <= i {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        latch.release(&first);
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn a_full_queue_and_a_timeout_fail_with_retryable_errors() {
        let latch = Arc::new(Latch::default());
        let held = latch.acquire(&policy(), true).unwrap();
        let p = LatchPolicy {
            max_queue: 1,
            acquire_timeout: Some(Duration::from_millis(150)),
            ..policy()
        };
        let l2 = latch.clone();
        let waiter = std::thread::spawn(move || l2.acquire(&p, true));
        while latch.queue_len() < 1 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let full = latch.acquire(&p, true).unwrap_err();
        assert!(matches!(
            full,
            Error::Transaction {
                kind: TxErrorKind::WriteQueueFull,
                ..
            }
        ));
        assert!(full.is_transient());
        let timed_out = waiter.join().unwrap().unwrap_err();
        assert!(matches!(
            timed_out,
            Error::Transaction {
                kind: TxErrorKind::WriteLockTimeout,
                ..
            }
        ));
        assert_eq!(latch.queue_len(), 0, "a timed-out waiter leaves the queue");
        latch.release(&held);
        latch.acquire(&p, true).unwrap();
    }

    #[test]
    fn an_idle_holder_is_evicted_only_when_someone_waits() {
        let latch = Arc::new(Latch::default());
        let p = LatchPolicy {
            idle_timeout: Some(Duration::from_millis(60)),
            ..policy()
        };
        let slow = latch.acquire(&p, true).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        assert!(!slow.is_evicted(), "nobody waits, so nobody is evicted");
        assert!(latch.touch(&slow));
        let l2 = latch.clone();
        let waiter = std::thread::spawn(move || l2.acquire(&p, true).map(|t| (t, Instant::now())));
        let (t2, _) = waiter.join().unwrap().unwrap();
        assert!(slow.is_evicted());
        assert!(!latch.touch(&slow));
        assert!(
            !latch.begin_commit(&slow),
            "an evicted holder cannot commit"
        );
        latch.release(&slow); // a no-op: the new holder keeps the latch
        assert!(latch.holds(&t2));
        assert_eq!(latch.evictions(), 1);
    }

    #[test]
    fn a_committing_holder_and_an_autocommit_holder_are_never_evicted() {
        let latch = Arc::new(Latch::default());
        let p = LatchPolicy {
            idle_timeout: Some(Duration::from_millis(30)),
            max_duration: Some(Duration::from_millis(30)),
            acquire_timeout: Some(Duration::from_millis(300)),
            ..policy()
        };
        let committing = latch.acquire(&p, true).unwrap();
        assert!(latch.begin_commit(&committing));
        let l2 = latch.clone();
        let w = std::thread::spawn(move || l2.acquire(&p, true).is_err());
        assert!(
            w.join().unwrap(),
            "the waiter times out instead of evicting"
        );
        assert!(!committing.is_evicted());
        latch.release(&committing);
        let auto = latch.acquire(&p, false).unwrap();
        let l3 = latch.clone();
        assert!(
            std::thread::spawn(move || l3.acquire(&p, true).is_err())
                .join()
                .unwrap()
        );
        assert!(!auto.is_evicted());
    }

    #[test]
    fn mutual_exclusion_holds_under_contention() {
        let latch = Arc::new(Latch::default());
        let inside = Arc::new(AtomicUsize::new(0));
        let max = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let (l, i, m) = (latch.clone(), inside.clone(), max.clone());
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        let t = l.acquire(&policy(), false).unwrap();
                        let now = i.fetch_add(1, Ordering::SeqCst) + 1;
                        m.fetch_max(now, Ordering::SeqCst);
                        std::thread::yield_now();
                        i.fetch_sub(1, Ordering::SeqCst);
                        l.release(&t);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(max.load(Ordering::SeqCst), 1);
    }
}
