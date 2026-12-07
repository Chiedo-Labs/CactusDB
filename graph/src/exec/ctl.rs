//! Query control: cancellation, deadlines and memory accounting.
//!
//! GraphBLAS kernels cannot be interrupted, so the executor bounds the size of every kernel call
//! instead (a frontier is at most one batch of rows) and checks for cancellation, the deadline and
//! the memory budget between calls and inside every tuple-at-a-time loop.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use super::profile::Profiler;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// A handle that cancels a running query from another thread.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<TokenInner>);

#[derive(Debug, Default)]
struct TokenInner {
    flag: AtomicBool,
    /// Tokens whose cancellation also cancels this one (see [`CancelToken::linked`]).
    parents: Vec<CancelToken>,
}

impl CancelToken {
    /// Creates a token that is not cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// A token that is cancelled when it is itself cancelled *or* when `a` or `b` is. The engine
    /// uses this to combine a caller's token with the one that kills a runaway reader.
    pub fn linked(a: &CancelToken, b: &CancelToken) -> Self {
        Self(Arc::new(TokenInner {
            flag: AtomicBool::new(false),
            parents: vec![a.clone(), b.clone()],
        }))
    }

    /// Requests cancellation. The query stops at its next check, which is at most one batch (or
    /// a few thousand tuple-at-a-time steps) away.
    pub fn cancel(&self) {
        self.0.flag.store(true, Ordering::Relaxed);
    }

    /// `true` once [`CancelToken::cancel`] was called on this token or a token it is linked to.
    pub fn is_cancelled(&self) -> bool {
        self.0.flag.load(Ordering::Relaxed) || self.0.parents.iter().any(CancelToken::is_cancelled)
    }
}

/// Per-query limits.
#[derive(Debug, Clone, Default)]
pub struct QueryOptions {
    /// Abort with [`Error::Timeout`] after this long.
    pub timeout: Option<Duration>,
    /// Abort with [`Error::MemoryLimit`] when operators hold more than this many bytes (an
    /// estimate that covers sort buffers, hash tables, intermediate result sets and the result).
    pub memory_limit: Option<usize>,
    /// Cancellation handle.
    pub cancel: Option<CancelToken>,
    /// Refuse schema commands (`CREATE INDEX`, `DROP CONSTRAINT`, ...) with a permission
    /// error. A server sets this for every role that is not an administrator.
    pub deny_schema: bool,
}

/// Runtime state behind [`QueryOptions`].
#[derive(Debug)]
pub(crate) struct QueryCtl {
    deadline: Option<Instant>,
    cancel: Option<CancelToken>,
    limit: Option<usize>,
    used: Cell<usize>,
    ticks: Cell<u32>,
    /// Store accesses (rows scanned, relationships visited, index entries read) for `PROFILE`.
    hits: Cell<u64>,
    profiler: Option<Rc<Profiler>>,
}

impl QueryCtl {
    pub(crate) fn new(o: &QueryOptions) -> Self {
        Self {
            deadline: o.timeout.map(|t| Instant::now() + t),
            cancel: o.cancel.clone(),
            limit: o.memory_limit,
            used: Cell::new(0),
            ticks: Cell::new(0),
            hits: Cell::new(0),
            profiler: None,
        }
    }

    /// Turns on per-operator accounting.
    pub(crate) fn with_profiler(mut self, p: Rc<Profiler>) -> Self {
        self.profiler = Some(p);
        self
    }

    pub(crate) fn profiler(&self) -> Option<&Rc<Profiler>> {
        self.profiler.as_ref()
    }

    /// Counts `n` database hits.
    pub(crate) fn hit(&self, n: usize) {
        self.hits.set(self.hits.get() + n as u64);
    }

    pub(crate) fn hits(&self) -> u64 {
        self.hits.get()
    }

    /// Checks cancellation and the deadline. Cheap enough to call once per batch.
    pub(crate) fn check(&self) -> Result<()> {
        if let Some(c) = &self.cancel
            && c.is_cancelled()
        {
            return Err(Error::Cancelled);
        }
        if let Some(d) = self.deadline
            && Instant::now() >= d
        {
            return Err(Error::Timeout);
        }
        Ok(())
    }

    /// Like [`QueryCtl::check`] but only every 1024th call: for inner loops.
    pub(crate) fn tick(&self) -> Result<()> {
        let t = self.ticks.get().wrapping_add(1);
        self.ticks.set(t);
        if t & 1023 == 0 { self.check() } else { Ok(()) }
    }

    /// Accounts `bytes` more held memory.
    pub(crate) fn reserve(&self, bytes: usize) -> Result<()> {
        let used = self.used.get().saturating_add(bytes);
        self.used.set(used);
        match self.limit {
            Some(limit) if used > limit => Err(Error::MemoryLimit { limit }),
            _ => Ok(()),
        }
    }

    /// Fails if holding `bytes` more *temporarily* would exceed the budget (nothing is kept).
    pub(crate) fn check_transient(&self, bytes: usize) -> Result<()> {
        match self.limit {
            Some(limit) if self.used.get().saturating_add(bytes) > limit => {
                Err(Error::MemoryLimit { limit })
            }
            _ => Ok(()),
        }
    }

    /// Returns memory to the budget.
    pub(crate) fn release(&self, bytes: usize) {
        self.used.set(self.used.get().saturating_sub(bytes));
    }

    #[allow(dead_code)]
    pub(crate) fn used(&self) -> usize {
        self.used.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_timeout_and_memory() {
        let t = CancelToken::new();
        let ctl = QueryCtl::new(&QueryOptions {
            cancel: Some(t.clone()),
            ..Default::default()
        });
        assert!(ctl.check().is_ok());
        t.cancel();
        assert_eq!(ctl.check(), Err(Error::Cancelled));

        let ctl = QueryCtl::new(&QueryOptions {
            timeout: Some(Duration::ZERO),
            ..Default::default()
        });
        assert_eq!(ctl.check(), Err(Error::Timeout));

        let ctl = QueryCtl::new(&QueryOptions {
            memory_limit: Some(100),
            ..Default::default()
        });
        assert!(ctl.reserve(60).is_ok());
        ctl.release(30);
        assert!(ctl.reserve(60).is_ok());
        assert_eq!(ctl.reserve(60), Err(Error::MemoryLimit { limit: 100 }));
    }

    #[test]
    fn tick_checks_periodically() {
        let t = CancelToken::new();
        t.cancel();
        let ctl = QueryCtl::new(&QueryOptions {
            cancel: Some(t),
            ..Default::default()
        });
        let first_err = (0..2048).find(|_| ctl.tick().is_err());
        assert!(first_err.is_some());
    }
}
