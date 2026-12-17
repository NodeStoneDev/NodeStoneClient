// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! The `plain` engine: parallel HTTP GETs with no BitTorrent involved.
//!
//! This is the baseline a user would get from an ordinary downloader, kept as
//! simple as possible so the comparison is fair: `threads` worker threads, each
//! pulling files off a shared queue, one connection per file, no retries beyond
//! a fallback URL.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::corpus::Corpus;
use crate::diag::Diag;
use crate::error::{Error, Result};
use crate::matrix::{Engine, RunOutcome};
use crate::source::SourceFilter;
use crate::watchdog::Watchdog;

/// Everything one plain-engine cell needs to run.
pub struct PlainCell<'a> {
    /// The file set every worker draws from.
    pub corpus: &'a Corpus,
    /// Worker threads pulling from the shared queue.
    pub threads: usize,
    /// Which URLs each worker may use for its file.
    pub filter: SourceFilter,
    /// Directory the payloads are written under.
    pub out_dir: &'a Path,
    /// Set by the caller (Ctrl-C or the cell deadline) to stop between chunks.
    pub cancel: Arc<AtomicBool>,
    /// Narrates per-file attempts at verbosity 2 and exhausted files at 1,
    /// which is what turns "N files failed" into a cause.
    pub diag: Arc<Diag>,
    /// Wall-clock deadline for the whole cell (zero disables it). The socket
    /// read timeout is capped by it, and workers stop between chunks once it
    /// passes; an in-flight read can therefore overrun the deadline by at most
    /// that read timeout (60 s, or `timeout` itself when shorter).
    pub timeout: Duration,
}

/// Runs the plain-HTTP arm of one matrix cell.
///
/// Returns throughput and failure counts for the bytes moved before the cell
/// finished, or [`Error::Timeout`] when the deadline stopped it.
pub fn run(cell: &PlainCell<'_>, mut on_tick: impl FnMut(u64, u64)) -> Result<RunOutcome> {
    let corpus = cell.corpus;
    let threads = cell.threads.max(1);
    let filter = cell.filter;
    let out_dir = cell.out_dir;
    let timeout = cell.timeout;
    let cancel = Arc::clone(&cell.cancel);
    let diag = Arc::clone(&cell.diag);
    let reachable = corpus.reachable(filter);
    let total_bytes: u64 = reachable.files.iter().map(|f| f.size.max(0) as u64).sum();

    std::fs::create_dir_all(out_dir).map_err(|e| Error::io(out_dir.display(), e))?;

    let watchdog = Watchdog::start(timeout);
    let expired = watchdog.expired();

    let queue: Arc<Mutex<Vec<crate::corpus::CorpusFile>>> =
        Arc::new(Mutex::new(reachable.files.clone()));
    let bytes_done = Arc::new(AtomicU64::new(0));
    let failures = Arc::new(AtomicU64::new(0));
    let files_done = Arc::new(AtomicU64::new(0));

    let read_timeout = if timeout.is_zero() {
        Duration::from_secs(60)
    } else {
        Duration::from_secs(60).min(timeout)
    };
    let connect_timeout = if timeout.is_zero() {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(15).min(timeout)
    };
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(connect_timeout)
        .timeout_read(read_timeout)
        .user_agent(concat!("nodestone-matrix/", env!("CARGO_PKG_VERSION")))
        .build();

    let started = Instant::now();
    let mut handles = Vec::with_capacity(threads);

    for _ in 0..threads {
        let queue = Arc::clone(&queue);
        let bytes_done = Arc::clone(&bytes_done);
        let failures = Arc::clone(&failures);
        let files_done = Arc::clone(&files_done);
        let cancel = Arc::clone(&cancel);
        let expired = Arc::clone(&expired);
        let agent = agent.clone();
        let sources = reachable.sources.clone();
        let out_dir = out_dir.to_path_buf();
        let diag = Arc::clone(&diag);

        handles.push(std::thread::spawn(move || {
            loop {
                if cancel.load(Ordering::Relaxed) || expired.load(Ordering::Relaxed) {
                    return;
                }
                let Some(file) = queue.lock().map(|mut q| q.pop()).unwrap_or(None) else {
                    return;
                };

                let urls = sources.urls_for(&file.rel_path, filter);
                if urls.is_empty() {
                    failures.fetch_add(1, Ordering::Relaxed);
                    continue;
                }

                let dest = out_dir.join(&file.rel_path);
                if let Some(parent) = dest.parent() {
                    if std::fs::create_dir_all(parent).is_err() {
                        failures.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }

                let mut written = 0u64;
                let mut ok = false;
                let mut last_error = None;
                for url in &urls {
                    if cancel.load(Ordering::Relaxed) || expired.load(Ordering::Relaxed) {
                        return;
                    }
                    diag.note(2, "plain", format_args!("GET {url}"));
                    match fetch_to(&agent, url, &dest, &bytes_done, &cancel, &expired) {
                        Ok(n) => {
                            diag.note(
                                2,
                                "plain",
                                format_args!("ok {n} bytes <- {url} ({})", file.rel_path),
                            );
                            written = n;
                            ok = true;
                            break;
                        }
                        Err(error) => {
                            diag.note(2, "plain", format_args!("{url}: {error}"));
                            last_error = Some(error.to_string());
                        }
                    }
                }

                if ok {
                    files_done.fetch_add(1, Ordering::Relaxed);
                    // The incremental counter already accounted for the bytes as
                    // they arrived; correct it to the real size in case the
                    // server sent a shortened body.
                    let declared = file.size.max(0) as u64;
                    if written != declared {
                        if written < declared {
                            bytes_done.fetch_add(declared - written, Ordering::Relaxed);
                        } else {
                            bytes_done.fetch_sub(written - declared, Ordering::Relaxed);
                        }
                    }
                } else {
                    failures.fetch_add(1, Ordering::Relaxed);
                    diag.note(
                        1,
                        "plain",
                        format_args!(
                            "failed {} ({} urls tried): {}",
                            file.rel_path,
                            urls.len(),
                            last_error.as_deref().unwrap_or("no url for this filter")
                        ),
                    );
                }
            }
        }));
    }

    // Report progress from this thread while the workers run: the callback
    // stays local, and the idle wait is also the join point.
    while !handles.iter().all(|h| h.is_finished()) {
        on_tick(bytes_done.load(Ordering::Relaxed), total_bytes);
        std::thread::sleep(Duration::from_millis(200));
    }
    on_tick(bytes_done.load(Ordering::Relaxed), total_bytes);

    for handle in handles {
        let _ = handle.join();
    }

    let elapsed = started.elapsed();
    let done = bytes_done.load(Ordering::Relaxed).min(total_bytes);

    if !cancel.load(Ordering::Relaxed) && watchdog.is_expired() {
        return Err(Error::Timeout(timeout));
    }

    Ok(RunOutcome {
        engine: Engine::Plain,
        threads: Some(threads),
        filter,
        bytes: done,
        files_ok: files_done.load(Ordering::Relaxed) as usize,
        files_failed: failures.load(Ordering::Relaxed) as usize,
        files_total: reachable.len(),
        skipped_uncovered: corpus.len() - reachable.len(),
        elapsed,
        error: None,
    })
}

fn fetch_to(
    agent: &ureq::Agent,
    url: &str,
    dest: &PathBuf,
    bytes_done: &AtomicU64,
    cancel: &AtomicBool,
    expired: &AtomicBool,
) -> Result<u64> {
    let response = agent
        .get(url)
        .call()
        .map_err(|e| Error::Http(e.to_string()))?;
    let mut reader = response.into_reader();

    let tmp = dest.with_extension("nodestone-part");
    let mut file = std::fs::File::create(&tmp).map_err(|e| Error::io(tmp.display(), e))?;
    let mut buffer = vec![0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) || expired.load(Ordering::Relaxed) {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::Cancelled);
        }
        let n = reader
            .read(&mut buffer)
            .map_err(|e| Error::Http(format!("reading {url}: {e}")))?;
        if n == 0 {
            break;
        }
        std::io::Write::write_all(&mut file, &buffer[..n])
            .map_err(|e| Error::io(tmp.display(), e))?;
        written += n as u64;
        bytes_done.fetch_add(n as u64, Ordering::Relaxed);
    }
    drop(file);
    std::fs::rename(&tmp, dest).map_err(|e| Error::io(dest.display(), e))?;
    Ok(written)
}
