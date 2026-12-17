// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! Opt-in tracing for a matrix run.
//!
//! A benchmark that only prints one number per cell cannot say *why* a cell
//! failed: "no progress and no connected peers" is a verdict, not a diagnosis.
//! [`Diag`] carries a verbosity level into the engines so they can say, on
//! demand, which URL they tried, what the SDK logged, and which error each file
//! ended with. Level 0 costs a comparison per message and prints nothing.

use std::fmt;
use std::io::Write;
use std::sync::Mutex;

/// A verbosity setting plus the lock that keeps concurrent writers apart.
///
/// The engines write from their own threads (the SDK calls the log callback
/// from libtorrent's thread), so every message is serialised through one lock;
/// otherwise a 128-thread cell shreds its own output.
#[derive(Debug)]
pub struct Diag {
    level: u8,
    lock: Mutex<()>,
}

impl Diag {
    /// A sink that prints messages up to `level` (0 prints nothing).
    pub fn new(level: u8) -> Diag {
        Diag {
            level,
            lock: Mutex::new(()),
        }
    }

    /// A sink that prints nothing.
    pub fn off() -> Diag {
        Diag::new(0)
    }

    /// How verbose this run is: 0 quiet, 1 failures, 2 per-file detail.
    pub fn level(&self) -> u8 {
        self.level
    }

    /// True when anything will be printed at all.
    pub fn is_enabled(&self) -> bool {
        self.level > 0
    }

    /// True when `level` is verbose enough to print `needed`.
    pub fn wants(&self, needed: u8) -> bool {
        self.level >= needed
    }

    /// Prints one `[scope] message` line to stderr when the level allows it.
    ///
    /// stderr, not stdout: the tables on stdout stay a clean, comparable
    /// artifact that can be redirected to a file without the narration.
    pub fn note(&self, needed: u8, scope: &str, message: impl fmt::Display) {
        if self.level < needed {
            return;
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let stderr = std::io::stderr();
        let mut err = stderr.lock();
        let _ = writeln!(err, "[{scope}] {message}");
    }
}
