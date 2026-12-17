// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! Wall-clock deadlines for one matrix cell.
//!
//! Both engines already stop when an [`AtomicBool`] cancel flag is set: the
//! plain engine checks it between chunks and the SDK checks it on every
//! progress callback. A timeout reuses that path. [`Watchdog`] trips the flag
//! once the cell's deadline has passed, so a stalled source cannot hold the
//! matrix open forever, and the engine can tell afterwards whether the caller
//! cancelled or the deadline expired.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Trips a flag once a wall-clock deadline passes.
///
/// A zero `timeout` disables the deadline: the flag is never set and no timer
/// thread is started.
pub(crate) struct Watchdog {
    expired: Arc<AtomicBool>,
    deadline: Option<Instant>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl Watchdog {
    /// Starts a deadline `timeout` from now.
    pub(crate) fn start(timeout: Duration) -> Watchdog {
        let expired = Arc::new(AtomicBool::new(false));
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let deadline = if timeout.is_zero() {
            None
        } else {
            Instant::now().checked_add(timeout)
        };
        let handle = deadline.map(|deadline| {
            let flag = Arc::clone(&expired);
            let wait = Arc::clone(&stop);
            std::thread::spawn(move || {
                let (lock, wake) = &*wait;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if *stopped {
                        return;
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        flag.store(true, Ordering::Relaxed);
                        return;
                    }
                    let (next, _) = wake
                        .wait_timeout(stopped, deadline - now)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = next;
                }
            })
        });
        Watchdog {
            expired,
            deadline,
            stop,
            handle,
        }
    }

    /// The flag the engines poll; set once the deadline has passed.
    pub(crate) fn expired(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.expired)
    }

    /// Whether the deadline has passed, checking the clock as well as the flag.
    ///
    /// The flag is set by the timer thread, which can lag a fast failure path by
    /// a scheduling slice; the engine's final verdict asks this instead.
    pub(crate) fn is_expired(&self) -> bool {
        self.expired.load(Ordering::Relaxed)
            || self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        let (lock, wake) = &*self.stop;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        wake.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_deadline_trips_the_flag() {
        let watchdog = Watchdog::start(Duration::from_millis(30));
        let flag = watchdog.expired();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !flag.load(Ordering::Relaxed) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(flag.load(Ordering::Relaxed), "watchdog flag never tripped");
        assert!(watchdog.is_expired());
    }

    #[test]
    fn a_zero_timeout_never_trips() {
        let watchdog = Watchdog::start(Duration::ZERO);
        assert!(!watchdog.expired().load(Ordering::Relaxed));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!watchdog.expired().load(Ordering::Relaxed));
        assert!(!watchdog.is_expired());
    }
}
