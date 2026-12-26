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
use std::sync::{Arc, Mutex};

use nodestone_diagnostics::Recorder;
use serde_json::{json, Map, Value};

/// A verbosity setting plus the lock that keeps concurrent writers apart.
///
/// The engines write from their own threads (the SDK calls the log callback
/// from libtorrent's thread), so every message is serialised through one lock;
/// otherwise a 128-thread cell shreds its own output.
pub struct Diag {
    level: u8,
    lock: Arc<Mutex<()>>,
    recorder: Option<Recorder>,
    context: Value,
}

impl fmt::Debug for Diag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Diag")
            .field("level", &self.level)
            .field(
                "recorder",
                &self
                    .recorder
                    .as_ref()
                    .map(|r| r.path().display().to_string()),
            )
            .field("context", &self.context)
            .finish()
    }
}

impl Diag {
    /// A sink that prints messages up to `level` (0 prints nothing).
    pub fn new(level: u8) -> Diag {
        Diag {
            level,
            lock: Arc::new(Mutex::new(())),
            recorder: None,
            context: json!({}),
        }
    }

    /// A sink that prints nothing.
    pub fn off() -> Diag {
        Diag::new(0)
    }

    /// A sink that prints messages and also records diagnostics to a file.
    pub fn with_recorder(level: u8, recorder: Recorder) -> Diag {
        Diag {
            level,
            lock: Arc::new(Mutex::new(())),
            recorder: Some(recorder),
            context: json!({}),
        }
    }

    /// A copy sharing the same recorder with extra structured context.
    pub fn extend_context(&self, fields: Value) -> Diag {
        let mut context = self.context.clone();
        if let (Value::Object(existing), Value::Object(extra)) = (&mut context, fields) {
            for (key, value) in extra {
                existing.insert(key, value);
            }
        }
        Diag {
            level: self.level,
            lock: Arc::clone(&self.lock),
            recorder: self.recorder.clone(),
            context,
        }
    }

    /// True when diagnostics sampling/events are recorded to a file.
    pub fn is_logging(&self) -> bool {
        self.recorder.is_some()
    }

    /// The active diagnostics recorder, if logging is enabled.
    pub fn recorder(&self) -> Option<&Recorder> {
        self.recorder.as_ref()
    }

    /// Structured context carried into sampler records and events.
    pub fn context(&self) -> Value {
        self.context.clone()
    }

    /// Records a structured event when a recorder is active.
    pub fn event(&self, source: &str, name: &str, fields: Value) {
        let Some(recorder) = &self.recorder else {
            return;
        };
        let mut merged = match self.context.clone() {
            Value::Object(object) => object,
            _ => Map::new(),
        };
        if let Value::Object(fields) = fields {
            for (key, value) in fields {
                merged.insert(key, value);
            }
        } else {
            merged.insert("message".to_string(), fields);
        }
        recorder.event(source, name, Value::Object(merged));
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
