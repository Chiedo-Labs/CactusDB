//! Crash-injection hooks for tests.
//!
//! Durable code calls [`hit`] at the moments where a crash would be interesting (between a log
//! append and the publish, in the middle of a frame, before and after a snapshot rename). A test
//! arms a point with [`arm`]; the n-th hit then returns `true` and the caller turns that into an
//! error that abandons the operation, leaving the files exactly as a crash at that instant would
//! (short of power loss, which the truncation tests cover). With nothing armed a hit costs one
//! relaxed atomic load.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

static ARMED: AtomicBool = AtomicBool::new(false);
static POINTS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Arms `name` to fire on its `nth` hit from now (1 = the next one). Hidden: for tests only.
#[doc(hidden)]
pub fn arm(name: &str, nth: u64) {
    let mut p = POINTS.lock().unwrap_or_else(|e| e.into_inner());
    p.get_or_insert_with(HashMap::new)
        .insert(name.to_string(), nth.max(1));
    ARMED.store(true, Ordering::SeqCst);
}

/// Disarms every point. Hidden: for tests only.
#[doc(hidden)]
pub fn disarm_all() {
    let mut p = POINTS.lock().unwrap_or_else(|e| e.into_inner());
    *p = None;
    *DELAYS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    ARMED.store(false, Ordering::SeqCst);
}

static DELAYS: Mutex<Option<HashMap<String, (u64, std::time::Duration)>>> = Mutex::new(None);

/// Makes the next `times` hits of the delay point `name` sleep for `d`, simulating a slow disk.
/// Hidden: for tests only.
#[doc(hidden)]
pub fn arm_delay(name: &str, d: std::time::Duration, times: u64) {
    let mut p = DELAYS.lock().unwrap_or_else(|e| e.into_inner());
    p.get_or_insert_with(HashMap::new)
        .insert(name.to_string(), (times, d));
    ARMED.store(true, Ordering::SeqCst);
}

/// Sleeps if `name` is armed with a delay.
pub(crate) fn delay(name: &str) {
    if !ARMED.load(Ordering::Relaxed) {
        return;
    }
    let d = {
        let mut p = DELAYS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(map) = p.as_mut() else { return };
        match map.get_mut(name) {
            Some((n, d)) if *n > 0 => {
                *n -= 1;
                Some(*d)
            }
            _ => None,
        }
    };
    if let Some(d) = d {
        std::thread::sleep(d);
    }
}

/// `true` exactly once, on the armed hit of `name`.
pub(crate) fn hit(name: &str) -> bool {
    if !ARMED.load(Ordering::Relaxed) {
        return false;
    }
    let mut p = POINTS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = p.as_mut() else { return false };
    match map.get_mut(name) {
        Some(n) if *n <= 1 => {
            map.remove(name);
            true
        }
        Some(n) => {
            *n -= 1;
            false
        }
        None => false,
    }
}

pub(crate) fn crash(name: &str) -> crate::error::Error {
    crate::error::Error::Io(format!("injected crash at `{name}`"))
}
