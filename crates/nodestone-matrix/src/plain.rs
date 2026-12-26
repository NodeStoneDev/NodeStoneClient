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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::corpus::Corpus;
use crate::diag::Diag;
use crate::error::{Error, Result};
use crate::matrix::{Engine, RunOutcome};
use crate::source::SourceFilter;
use crate::watchdog::Watchdog;

#[derive(Clone, Default)]
struct SourceStats {
    role: String,
    requests: u64,
    ok: u64,
    failed: u64,
    bytes: u64,
    active: u64,
    last_error: Option<String>,
}

struct ActiveRequest {
    id: u64,
    host: String,
    role: String,
    rel_path: String,
    url: String,
    started_ms: u64,
}

struct PlainStats {
    sources: Mutex<std::collections::BTreeMap<String, SourceStats>>,
    active: Mutex<std::collections::BTreeMap<u64, ActiveRequest>>,
    next_id: AtomicU64,
}

impl PlainStats {
    fn new() -> Self {
        Self {
            sources: Mutex::new(std::collections::BTreeMap::new()),
            active: Mutex::new(std::collections::BTreeMap::new()),
            next_id: AtomicU64::new(0),
        }
    }

    fn start(&self, host: &str, role: &str, rel_path: &str, url: &str) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut sources) = self.sources.lock() {
            let entry = sources
                .entry(host.to_string())
                .or_insert_with(|| SourceStats {
                    role: role.to_string(),
                    ..SourceStats::default()
                });
            entry.requests += 1;
            entry.active += 1;
        }
        if let Ok(mut active) = self.active.lock() {
            active.insert(
                id,
                ActiveRequest {
                    id,
                    host: host.to_string(),
                    role: role.to_string(),
                    rel_path: rel_path.to_string(),
                    url: url.to_string(),
                    started_ms: unix_ms(),
                },
            );
        }
        id
    }

    fn add_bytes(&self, host: &str, bytes: u64) {
        if let Ok(mut sources) = self.sources.lock() {
            if let Some(entry) = sources.get_mut(host) {
                entry.bytes += bytes;
            }
        }
    }

    fn finish(&self, id: u64, host: &str, ok: bool, error: Option<&str>) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&id);
        }
        if let Ok(mut sources) = self.sources.lock() {
            if let Some(entry) = sources.get_mut(host) {
                entry.active = entry.active.saturating_sub(1);
                if ok {
                    entry.ok += 1;
                } else {
                    entry.failed += 1;
                }
                if let Some(error) = error {
                    entry.last_error = Some(error.to_string());
                }
            }
        }
    }

    fn snapshot(&self) -> Value {
        let mut sources = Vec::new();
        if let Ok(entries) = self.sources.lock() {
            for (host, stats) in entries.iter() {
                sources.push(json!({
                    "host": host,
                    "role": stats.role,
                    "requests": stats.requests,
                    "ok": stats.ok,
                    "failed": stats.failed,
                    "bytes": stats.bytes,
                    "active": stats.active,
                    "last_error": stats.last_error,
                }));
            }
        }
        let mut active = Vec::new();
        if let Ok(entries) = self.active.lock() {
            for request in entries.values() {
                active.push(json!({
                    "id": request.id,
                    "host": request.host,
                    "role": request.role,
                    "rel_path": request.rel_path,
                    "url": request.url,
                    "started_ms": request.started_ms,
                }));
            }
        }
        json!({"sources": sources, "active_requests": active})
    }
}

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
    let diag = Arc::new(diag.extend_context(json!({
        "engine": "plain",
        "threads": threads,
        "filter": filter.label(),
    })));
    let logging = diag.is_logging();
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
    let stats = logging.then(|| Arc::new(PlainStats::new()));
    let started = Instant::now();
    let sampler = if let Some(recorder) = diag.recorder() {
        let recorder = recorder.clone();
        let context = diag.context();
        let totals_bytes = Arc::clone(&bytes_done);
        let totals_failures = Arc::clone(&failures);
        let totals_files = Arc::clone(&files_done);
        let totals_started = started;
        let files_total = reachable.files.len() as u64;
        let detail_stats = stats.clone();
        Some(
            recorder
                .start_sampler(
                    context,
                    move || {
                        json!({
                            "engine": "plain",
                            "phase": "running",
                            "elapsed_ms": totals_started.elapsed().as_millis() as u64,
                            "bytes_done": totals_bytes.load(Ordering::Relaxed),
                            "total_bytes": total_bytes,
                            "files_done": totals_files.load(Ordering::Relaxed),
                            "files_failed": totals_failures.load(Ordering::Relaxed),
                            "files_total": files_total,
                            "threads": threads,
                        })
                    },
                    move || match &detail_stats {
                        Some(stats) => stats.snapshot(),
                        None => json!({"sources": [], "active_requests": []}),
                    },
                )
                .map_err(|error| Error::Data(format!("start diagnostics sampler: {}", error.0)))?,
        )
    } else {
        None
    };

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

    let mut handles = Vec::with_capacity(threads);

    if logging {
        diag.event(
            "plain",
            "start",
            json!({
                "files": reachable.files.len(),
                "total_bytes": total_bytes,
                "timeout_seconds": timeout.as_secs_f64(),
            }),
        );
    }

    for worker in 0..threads {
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
        let stats = stats.clone();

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
                    if logging {
                        diag.event(
                            "plain",
                            "file",
                            json!({
                                "outcome": "failed",
                                "rel_path": file.rel_path,
                                "size": file.size,
                                "urls_tried": 0,
                                "error": "no url for this filter",
                                "worker": worker,
                            }),
                        );
                    }
                    continue;
                }

                let dest = out_dir.join(&file.rel_path);
                if let Some(parent) = dest.parent() {
                    if std::fs::create_dir_all(parent).is_err() {
                        failures.fetch_add(1, Ordering::Relaxed);
                        if logging {
                            diag.event(
                                "plain",
                                "file",
                                json!({
                                    "outcome": "failed",
                                    "rel_path": file.rel_path,
                                    "size": file.size,
                                    "urls_tried": 0,
                                    "error": "cannot create destination directory",
                                    "worker": worker,
                                }),
                            );
                        }
                        continue;
                    }
                }

                let (origins, mirrors) = if logging {
                    (
                        sources.origin_urls(&file.rel_path),
                        sources.mirror_urls(&file.rel_path),
                    )
                } else {
                    (Vec::new(), Vec::new())
                };
                if logging {
                    diag.event(
                        "plain",
                        "file_start",
                        json!({
                            "rel_path": file.rel_path,
                            "size": file.size,
                            "urls": urls.iter().map(|url| redact_url(url)).collect::<Vec<_>>(),
                            "worker": worker,
                        }),
                    );
                }

                let mut written = 0u64;
                let mut ok = false;
                let mut last_error = None;
                let mut last_error_sanitized = None;
                let mut tried = 0usize;
                for url in &urls {
                    if cancel.load(Ordering::Relaxed) || expired.load(Ordering::Relaxed) {
                        return;
                    }
                    tried += 1;
                    let started = Instant::now();
                    let (role, host, redacted, request_id) = if logging {
                        let role = if origins.iter().any(|origin| origin == url) {
                            "origin"
                        } else if mirrors.iter().any(|mirror| mirror == url) {
                            "mirror"
                        } else {
                            "unknown"
                        };
                        let host = url_host(url);
                        let redacted = redact_url(url);
                        let request_id = stats
                            .as_ref()
                            .map(|stats| stats.start(&host, role, &file.rel_path, url));
                        (role.to_string(), host, redacted, request_id)
                    } else {
                        (String::new(), String::new(), String::new(), None)
                    };
                    if logging {
                        diag.event(
                            "plain",
                            "request_start",
                            json!({
                                "request_id": request_id,
                                "worker": worker,
                                "url": redacted,
                                "host": host,
                                "role": role,
                                "rel_path": file.rel_path,
                                "size": file.size,
                            }),
                        );
                    }
                    diag.note(2, "plain", format_args!("GET {redacted}"));
                    let result = fetch_to(
                        &agent,
                        url,
                        &dest,
                        &bytes_done,
                        &cancel,
                        &expired,
                        if logging {
                            stats.as_deref().map(|stats| (stats, host.as_str()))
                        } else {
                            None
                        },
                    );
                    let duration_ms = started.elapsed().as_millis() as u64;
                    match result {
                        Ok(n) => {
                            if let (Some(stats), Some(request_id)) = (stats.as_deref(), request_id)
                            {
                                stats.finish(request_id, &host, true, None);
                            }
                            if logging {
                                diag.event(
                                    "plain",
                                    "request_end",
                                    json!({
                                        "request_id": request_id,
                                        "worker": worker,
                                        "url": redacted,
                                        "host": host,
                                        "role": role,
                                        "rel_path": file.rel_path,
                                        "ok": true,
                                        "bytes": n,
                                        "duration_ms": duration_ms,
                                    }),
                                );
                            }
                            diag.note(
                                2,
                                "plain",
                                format_args!("ok {n} bytes <- {redacted} ({})", file.rel_path),
                            );
                            written = n;
                            ok = true;
                            break;
                        }
                        Err(error) => {
                            let error_text = error.to_string();
                            let sanitized = error_text.replace(url, &redacted);
                            if let (Some(stats), Some(request_id)) = (stats.as_deref(), request_id)
                            {
                                stats.finish(request_id, &host, false, Some(&sanitized));
                            }
                            if logging {
                                diag.event(
                                    "plain",
                                    "request_end",
                                    json!({
                                        "request_id": request_id,
                                        "worker": worker,
                                        "url": redacted,
                                        "host": host,
                                        "role": role,
                                        "rel_path": file.rel_path,
                                        "ok": false,
                                        "duration_ms": duration_ms,
                                        "error": sanitized,
                                    }),
                                );
                            }
                            diag.note(2, "plain", format_args!("{redacted}: {error}"));
                            last_error = Some(error_text);
                            last_error_sanitized = Some(sanitized);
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
                if logging {
                    diag.event(
                        "plain",
                        "file",
                        json!({
                            "outcome": if ok { "ok" } else { "failed" },
                            "rel_path": file.rel_path,
                            "size": file.size,
                            "bytes": written,
                            "urls_tried": tried,
                            "error": last_error_sanitized,
                            "worker": worker,
                        }),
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
    if let Some(sampler) = sampler {
        sampler.stop();
    }

    let elapsed = started.elapsed();
    let done = bytes_done.load(Ordering::Relaxed).min(total_bytes);

    if !cancel.load(Ordering::Relaxed) && watchdog.is_expired() {
        if logging {
            diag.event(
                "plain",
                "timeout",
                json!({"timeout_seconds": timeout.as_secs_f64()}),
            );
        }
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
    stats: Option<(&PlainStats, &str)>,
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
        if let Some((stats, host)) = stats {
            stats.add_bytes(host, n as u64);
        }
    }
    drop(file);
    std::fs::rename(&tmp, dest).map_err(|e| Error::io(dest.display(), e))?;
    Ok(written)
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Extracts a host for source aggregation without pulling in a URL parser.
fn url_host(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .unwrap_or(authority)
            .trim_start_matches('[')
            .to_ascii_lowercase()
    } else {
        authority
            .split(':')
            .next()
            .unwrap_or(authority)
            .to_ascii_lowercase()
    }
}

/// Drops query, fragment and userinfo before a URL goes into a diagnostics log.
fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.split(['?', '#']).next().unwrap_or(url).to_string();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    match rest.split_once('/') {
        Some((authority, path)) => {
            format!(
                "{scheme}://{authority}/{path}",
                authority = authority.rsplit('@').next().unwrap_or(authority)
            )
        }
        None => format!("{scheme}://{}", rest.rsplit('@').next().unwrap_or(rest)),
    }
}
