//! Memory governance for pinned versions.
//!
//! A reader pins the version it started on. As long as it lives, that version, and whatever
//! storage the newer versions no longer share with it, stays in memory: a slow or forgotten
//! reader under write load is the main way the snapshot model grows without bound. The registry
//! knows every live pin, so the engine can report the age of the oldest snapshot, and a policy
//! can *kill* a runaway reader: its running statement is cancelled at the next check, and every
//! later statement fails with a distinct error until the owner drops it. Dropping the pin is what
//! actually frees the memory.
//!
//! Pins are spread over shards so that registering and releasing one does not serialize
//! point-read workloads on a single lock.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::exec::ctl::CancelToken;

const SHARDS: usize = 16;

/// Why a pin was killed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KillReason {
    /// Older than `read_snapshot_max_age`.
    Age,
    /// More than `read_snapshot_max_lag` commits behind the head.
    Lag,
}

#[derive(Debug)]
struct Entry {
    since: Instant,
    lsn: u64,
    token: CancelToken,
    killed: Arc<Mutex<Option<KillReason>>>,
}

/// All live pins of one database.
#[derive(Debug, Default)]
pub(crate) struct PinRegistry {
    next: AtomicU64,
    shards: [Mutex<HashMap<u64, Entry>>; SHARDS],
    killed_total: AtomicU64,
}

/// What the registry reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PinStats {
    /// Pins alive now.
    pub(crate) active: usize,
    /// Age of the oldest pin.
    pub(crate) oldest_age: Duration,
    /// Commits the oldest pin is behind the head.
    pub(crate) oldest_lag: u64,
    /// Pins killed by the policy since open.
    pub(crate) killed_total: u64,
}

/// A registered pin; dropping it unregisters it.
#[derive(Debug)]
pub(crate) struct Pin {
    registry: Arc<PinRegistry>,
    id: u64,
    token: CancelToken,
    killed: Arc<Mutex<Option<KillReason>>>,
}

impl PinRegistry {
    /// Registers a reader that pinned the version `lsn`.
    pub(crate) fn register(self: &Arc<Self>, lsn: u64) -> Pin {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let token = CancelToken::new();
        let killed = Arc::new(Mutex::new(None));
        self.shards[(id as usize) % SHARDS]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                Entry {
                    since: Instant::now(),
                    lsn,
                    token: token.clone(),
                    killed: killed.clone(),
                },
            );
        Pin {
            registry: self.clone(),
            id,
            token,
            killed,
        }
    }

    /// Counters for monitoring; `head_lsn` is the newest published version.
    pub(crate) fn stats(&self, head_lsn: u64) -> PinStats {
        let now = Instant::now();
        let mut s = PinStats {
            killed_total: self.killed_total.load(Ordering::Relaxed),
            ..PinStats::default()
        };
        let mut oldest: Option<(Instant, u64)> = None;
        for shard in &self.shards {
            let g = shard.lock().unwrap_or_else(|e| e.into_inner());
            s.active += g.len();
            for e in g.values() {
                if oldest.is_none_or(|(t, _)| e.since < t) {
                    oldest = Some((e.since, e.lsn));
                }
            }
        }
        if let Some((since, lsn)) = oldest {
            s.oldest_age = now.duration_since(since);
            s.oldest_lag = head_lsn.saturating_sub(lsn);
        }
        s
    }

    /// Kills every pin older than `max_age` or more than `max_lag` commits behind `head_lsn`.
    /// Returns how many were newly killed.
    pub(crate) fn reap(
        &self,
        head_lsn: u64,
        max_age: Option<Duration>,
        max_lag: Option<u64>,
    ) -> usize {
        let now = Instant::now();
        let mut n = 0;
        for shard in &self.shards {
            let g = shard.lock().unwrap_or_else(|e| e.into_inner());
            for e in g.values() {
                let reason = if max_age.is_some_and(|m| now.duration_since(e.since) > m) {
                    Some(KillReason::Age)
                } else if max_lag.is_some_and(|m| head_lsn.saturating_sub(e.lsn) > m) {
                    Some(KillReason::Lag)
                } else {
                    None
                };
                let Some(reason) = reason else { continue };
                let mut k = e.killed.lock().unwrap_or_else(|e| e.into_inner());
                if k.is_none() {
                    *k = Some(reason);
                    e.token.cancel();
                    n += 1;
                }
            }
        }
        self.killed_total.fetch_add(n as u64, Ordering::Relaxed);
        n
    }
}

impl Pin {
    /// The token the reaper cancels; link it into every statement run on this pin.
    pub(crate) fn token(&self) -> &CancelToken {
        &self.token
    }

    /// Why this pin was killed, if it was.
    pub(crate) fn killed(&self) -> Option<KillReason> {
        *self.killed.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        self.registry.shards[(self.id as usize) % SHARDS]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_track_the_oldest_pin_and_dropping_unregisters() {
        let r = Arc::new(PinRegistry::default());
        assert_eq!(r.stats(10).active, 0);
        let a = r.register(3);
        let b = r.register(8);
        let s = r.stats(10);
        assert_eq!((s.active, s.oldest_lag), (2, 7));
        drop(a);
        assert_eq!(r.stats(10).oldest_lag, 2);
        drop(b);
        assert_eq!(r.stats(10).active, 0);
    }

    #[test]
    fn reaping_kills_by_lag_once_and_cancels_the_token() {
        let r = Arc::new(PinRegistry::default());
        let a = r.register(1);
        let b = r.register(95);
        assert_eq!(r.reap(100, None, Some(50)), 1);
        assert_eq!(a.killed(), Some(KillReason::Lag));
        assert!(a.token().is_cancelled());
        assert_eq!(b.killed(), None);
        assert_eq!(r.reap(100, None, Some(50)), 0, "already killed");
        assert_eq!(r.stats(100).killed_total, 1);
    }

    #[test]
    fn reaping_by_age() {
        let r = Arc::new(PinRegistry::default());
        let a = r.register(1);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(r.reap(1, Some(Duration::from_millis(5)), None), 1);
        assert_eq!(a.killed(), Some(KillReason::Age));
    }
}
