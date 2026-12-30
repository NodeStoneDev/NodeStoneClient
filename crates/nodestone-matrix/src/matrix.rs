// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! One matrix cell, and the loop that runs all of them.
//!
//! The matrix is the cross product of two engines, four parallelism settings
//! each, and three source filters — 24 cells — which is the shape the request
//! asked for. A cell is one measurement; a [`Matrix`] is a list of cells plus
//! the settings they share.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::corpus::Corpus;
use crate::diag::Diag;
use crate::error::Result;
use crate::source::SourceFilter;

/// Which downloader a cell uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    /// Plain parallel HTTP; the parallelism knob is the thread count.
    Plain,
    /// The Nodestone SDK; the knob is concurrent web-seed connections.
    Nodestone,
}

impl Engine {
    /// The label used in reports and by `--engines`.
    pub fn label(self) -> &'static str {
        match self {
            Engine::Plain => "plain",
            Engine::Nodestone => "ns",
        }
    }

    /// Parallelism values this engine runs.
    ///
    /// Plain HTTP is measured at 1/32/64/128 threads and Nodestone at 3/32/64/128
    /// web-seed connections; 3 is kept as a low-parallelism reference point,
    /// not as the SDK default (the SDK default is 64).
    pub fn levels(self) -> &'static [usize] {
        match self {
            Engine::Plain => &[1, 32, 64, 128],
            Engine::Nodestone => &[3, 32, 64, 128],
        }
    }
}

impl std::fmt::Display for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl std::str::FromStr for Engine {
    type Err = crate::error::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "plain" | "http" => Ok(Engine::Plain),
            "ns" | "nodestone" | "libtorrent" | "libtorrent-ns" => Ok(Engine::Nodestone),
            other => Err(crate::error::Error::Usage(format!(
                "unknown engine {other:?}; expected plain or ns"
            ))),
        }
    }
}

/// Settings shared by every cell in a run.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Root directory for per-cell download output and SDK caches.
    pub work_dir: PathBuf,
    /// Directory holding the prebuilt native SDK (headers + library + closure).
    pub sdk_dir: Option<PathBuf>,
    /// Wall-clock deadline for one cell; zero disables the deadline.
    pub timeout: Duration,
    /// Rounds to run each cell; the report keeps the best round.
    pub rounds: usize,
    /// Delete each cell's output directory when the cell finishes.
    pub clean: bool,
    /// Verbosity sink the engines narrate into when it is enabled.
    pub diag: Arc<Diag>,
    /// Payload-stall window for `ns` cells (0 = SDK default 30s, negative
    /// disables). Diagnostic only; the matrix never varies it between cells.
    pub stall_timeout_seconds: i32,
    /// Manifest providers (one per namespace) the `ns` cells use.
    pub providers: Vec<nodestone_core::Provider>,
    /// Allow BitTorrent peer traffic in `ns` cells.
    pub peers_enabled: bool,
    /// Allow web-seed traffic; when false the CLI excludes `plain` cells.
    pub web_seeds_enabled: bool,
}

impl Settings {
    /// Payload-stall window actually handed to the SDK for `ns` cells:
    /// `0` resolves to the SDK default of 30 seconds, negative values disable
    /// the check, and positive values are kept as seconds.
    pub fn effective_stall_timeout_seconds(&self) -> i32 {
        crate::nodestone::effective_stall_timeout_seconds(self.stall_timeout_seconds)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            work_dir: std::env::temp_dir().join("nodestone-matrix"),
            sdk_dir: None,
            timeout: Duration::from_secs(600),
            rounds: 1,
            clean: true,
            diag: Arc::new(Diag::off()),
            stall_timeout_seconds: 0,
            providers: Vec::new(),
            peers_enabled: true,
            web_seeds_enabled: true,
        }
    }
}

/// The outcome of one cell.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunOutcome {
    /// Which engine ran.
    pub engine: Engine,
    /// Parallelism used, when the engine has one.
    pub threads: Option<usize>,
    /// Source filter applied.
    pub filter: SourceFilter,
    /// Bytes actually transferred.
    pub bytes: u64,
    /// Files delivered.
    pub files_ok: usize,
    /// Files that failed.
    pub files_failed: usize,
    /// Files attempted (after dropping ones the filter cannot reach).
    pub files_total: usize,
    /// Files dropped because the filter gives them no URL at all.
    pub skipped_uncovered: usize,
    /// Wall-clock time for the transfer.
    pub elapsed: Duration,
    /// Set when the cell produced no usable number.
    pub error: Option<String>,
}

impl RunOutcome {
    /// Throughput in MiB/s, or `None` when the cell failed.
    pub fn mib_per_second(&self) -> Option<f64> {
        let secs = self.elapsed.as_secs_f64();
        if self.error.is_some() || secs <= 0.0 || self.bytes == 0 {
            return None;
        }
        Some(self.bytes as f64 / 1024.0 / 1024.0 / secs)
    }

    /// True when every attempted file arrived.
    pub fn complete(&self) -> bool {
        self.error.is_none() && self.files_failed == 0 && self.files_ok == self.files_total
    }
}

/// One cell of the matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cell {
    /// The engine.
    pub engine: Engine,
    /// Parallelism for that engine.
    pub threads: usize,
    /// Source filter.
    pub filter: SourceFilter,
}

impl Cell {
    /// A stable identifier such as `ns-32-mirror`.
    pub fn id(&self) -> String {
        format!(
            "{}-{}-{}",
            self.engine.label(),
            self.threads,
            self.filter.label()
        )
    }
}

impl std::fmt::Display for Cell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.id())
    }
}

/// The full matrix: which cells to run, over which corpus.
#[derive(Debug, Clone)]
pub struct Matrix {
    /// Files every cell downloads.
    pub corpus: Corpus,
    /// Cells to run, in execution order.
    pub cells: Vec<Cell>,
    /// Shared settings.
    pub settings: Settings,
    /// Cancellation flag; set it to stop after the current cell.
    pub cancel: Arc<AtomicBool>,
}

impl Matrix {
    /// Builds the full 24-cell matrix for `corpus`.
    pub fn full(corpus: Corpus, settings: Settings) -> Matrix {
        let mut cells = Vec::new();
        for engine in [Engine::Plain, Engine::Nodestone] {
            for &threads in engine.levels() {
                for filter in SourceFilter::ALL {
                    cells.push(Cell {
                        engine,
                        threads,
                        filter,
                    });
                }
            }
        }
        Matrix {
            corpus,
            cells,
            settings,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Restricts the matrix to the given engines and filters.
    pub fn narrowed(self, engines: &[Engine], filters: &[SourceFilter]) -> Self {
        self.narrowed_to(engines, filters, &[])
    }

    /// Restricts the matrix to the given engines, filters, and parallelism
    /// levels. Empty slices leave that dimension unrestricted.
    pub fn narrowed_to(
        mut self,
        engines: &[Engine],
        filters: &[SourceFilter],
        levels: &[usize],
    ) -> Self {
        self.cells.retain(|c| {
            (engines.is_empty() || engines.contains(&c.engine))
                && (filters.is_empty() || filters.contains(&c.filter))
                && (levels.is_empty() || levels.contains(&c.threads))
        });
        self
    }

    /// How many cells are queued.
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// True when no cells are queued.
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }
}
