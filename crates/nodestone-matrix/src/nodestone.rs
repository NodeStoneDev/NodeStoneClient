// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! The `ns` engine: the Nodestone SDK, i.e. libtorrent with the NCP web-seed
//! extension.
//!
//! Everything BitTorrent-shaped lives in the SDK; this module only translates a
//! [`Corpus`] into an SDK batch, sets the two knobs the matrix varies
//! (concurrent web seeds and the source filter), and times the result. That is
//! the whole point of reusing the client crates instead of writing a downloader
//! from scratch: the engine under test is the one that ships.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nodestone_core::{
    CancelHandle, Client, Config, DiagnosticEvent, FileRequest, Options, Provider, ProxyConfig,
};
use serde_json::{json, Value};

use crate::corpus::Corpus;
use crate::diag::Diag;
use crate::error::{Error, Result};
use crate::matrix::{Engine, RunOutcome};
use crate::source::SourceFilter;
use crate::watchdog::Watchdog;

/// How one `ns` cell is set up.
#[derive(Debug, Clone)]
pub struct NsSetup {
    /// Directory for the SDK's manifest/torrent cache.
    pub cache_dir: std::path::PathBuf,
    /// Directory files are written into.
    pub download_dir: std::path::PathBuf,
    /// Concurrent web-seed connections, the engine's parallelism knob.
    pub web_seeds: usize,
    /// Which delivery paths the torrent may use.
    pub filter: SourceFilter,
    /// Payload-stall window (0 = its own default of 30s, negative disables the
    /// check). Resolved with [`effective_stall_timeout_seconds`] before it is
    /// handed to the SDK. Only a diagnostic knob: a cell that reports
    /// `no progress` can be re-run with a longer window to tell a slow source
    /// apart from a dead one.
    pub stall_timeout_seconds: i32,
    /// Trackers added to the SDK configuration (for private test swarms).
    pub extra_trackers: Vec<String>,
    /// Proxy configuration for the SDK's HTTP/tracker/peer connections.
    pub proxy: ProxyConfig,
    /// Manifest providers (one per namespace) the SDK client serves.
    pub providers: Vec<Provider>,
    /// Allow BitTorrent peer traffic.
    pub peers_enabled: bool,
    /// Allow web-seed downloads.
    pub web_seeds_enabled: bool,
}

/// Resolves the payload-stall window to the value the SDK actually receives.
///
/// The SDK treats `0` (and negative values) as "check disabled", while the
/// matrix interface documents `0` / unset as the SDK default of 30 seconds.
/// Keep that contract at the boundary: `0` becomes `30`; every other value,
/// including negative values, is passed through unchanged.
pub fn effective_stall_timeout_seconds(value: i32) -> i32 {
    if value == 0 {
        30
    } else {
        value
    }
}

fn start_event_fields(setup: &NsSetup, timeout: Duration, files: usize) -> Value {
    json!({
        "peers_enabled": setup.peers_enabled,
        "web_seeds_enabled": setup.web_seeds_enabled,
        "stall_timeout_seconds": effective_stall_timeout_seconds(setup.stall_timeout_seconds),
        "timeout_seconds": timeout.as_secs_f64(),
        "files": files,
    })
}

/// Translates the matrix filter into the client crate's equivalent.
fn to_core_filter(filter: SourceFilter) -> nodestone_core::SourceFilter {
    match filter {
        SourceFilter::Both => nodestone_core::SourceFilter::Both,
        SourceFilter::MirrorOnly => nodestone_core::SourceFilter::MirrorOnly,
        SourceFilter::OriginOnly => nodestone_core::SourceFilter::OriginOnly,
    }
}

/// Runs the Nodestone arm of one matrix cell.
///
/// `timeout` is the wall-clock deadline for the whole cell (zero disables it).
/// When it passes, the engine trips the SDK's cancel flag through a watcher
/// thread and reports [`Error::Timeout`] even though the SDK itself saw a
/// cancellation.
pub fn run(
    corpus: &Corpus,
    setup: &NsSetup,
    cancel: Arc<AtomicBool>,
    diag: Arc<Diag>,
    timeout: Duration,
    mut on_tick: impl FnMut(u64, u64),
) -> Result<RunOutcome> {
    let diag = Arc::new(diag.extend_context(json!({
        "engine": "ns",
        "threads": setup.web_seeds,
        "filter": setup.filter.label(),
    })));
    let stall_timeout_seconds = effective_stall_timeout_seconds(setup.stall_timeout_seconds);
    let reachable = corpus.reachable(setup.filter);
    if diag.is_logging() {
        diag.event(
            "ns",
            "start",
            start_event_fields(setup, timeout, reachable.len()),
        );
    }
    let skipped = corpus.len() - reachable.len();
    let total: u64 = reachable.files.iter().map(|f| f.size.max(0) as u64).sum();

    if reachable.is_empty() {
        return Err(Error::Usage(format!(
            "every file is unreachable under {}; there is nothing to measure",
            setup.filter
        )));
    }

    let watchdog = Watchdog::start(timeout);
    let expired = watchdog.expired();

    std::fs::create_dir_all(&setup.download_dir)
        .map_err(|e| Error::io(setup.download_dir.display(), e))?;
    std::fs::create_dir_all(&setup.cache_dir)
        .map_err(|e| Error::io(setup.cache_dir.display(), e))?;

    let mut config = Config::minecraft(&setup.cache_dir, &setup.download_dir);
    config.providers = setup.providers.clone();
    config.options = Options {
        enable_dht: Some(false),
        max_web_seed_connections: setup.web_seeds as i32,
        source_filter: to_core_filter(setup.filter),
        stall_timeout_seconds,
        extra_trackers: setup.extra_trackers.clone(),
        proxy: setup.proxy.clone(),
        enable_peers: setup.peers_enabled,
        enable_web_seeds: setup.web_seeds_enabled,
        ..Options::default()
    };

    let client = Arc::new(Client::open(config).map_err(|error| map_error(error, &diag))?);
    if diag.is_logging() {
        client
            .set_engine_diagnostics(true)
            .map_err(|error| map_error(error, &diag))?;
    }
    let sink = Arc::clone(&diag);
    client.set_log_sink(Some(Arc::new(move |event| {
        let level = event.level;
        let message = event.message;
        if sink.is_logging() {
            sink.event(
                "sdk",
                "log",
                json!({"level": level, "message": message.clone()}),
            );
        }
        let scope = match level {
            2 => "ns!error",
            1 => "ns!warn",
            _ => "ns",
        };
        sink.note(1, scope, message);
    })));
    if diag.is_logging() {
        let sink = Arc::clone(&diag);
        client.set_diagnostic_sink(Some(Arc::new(move |event: DiagnosticEvent| {
            if sink.is_logging() {
                sink.event("sdk", &event.name, event.detail);
            }
        })));
    }

    let snapshot = Arc::new(Mutex::new(json!({"phase": "initializing"})));
    let sampler = if let Some(recorder) = diag.recorder() {
        let recorder = recorder.clone();
        let detail_client = Arc::clone(&client);
        let event_client = Arc::clone(&client);
        let event_recorder = recorder.clone();
        let totals_state = Arc::clone(&snapshot);
        let detail_state = Arc::clone(&snapshot);
        let sampler_started = Instant::now();
        Some(
            recorder
                .start_sampler(
                    diag.context(),
                    move || {
                        if let Ok(events) = event_client.take_engine_diagnostics_events() {
                            for event in events {
                                let name = event
                                    .get("type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("alert")
                                    .to_owned();
                                event_recorder.event("engine", &name, event);
                            }
                        }
                        let progress = totals_state
                            .lock()
                            .map(|value| value.clone())
                            .unwrap_or(Value::Null);
                        json!({
                            "elapsed_ms": sampler_started.elapsed().as_millis() as u64,
                            "progress": progress,
                        })
                    },
                    move || {
                        let progress = detail_state
                            .lock()
                            .map(|value| value.clone())
                            .unwrap_or(Value::Null);
                        let active_http = detail_client.active_http_requests();
                        match detail_client.live_diagnostics() {
                            Ok(engine) => json!({
                                "progress": progress,
                                "active_http": active_http,
                                "engine": engine,
                            }),
                            Err(error) => {
                                json!({
                                    "progress": progress,
                                    "active_http": active_http,
                                    "engine_error": error.to_string(),
                                })
                            }
                        }
                    },
                )
                .map_err(|error| Error::Data(format!("start diagnostics sampler: {}", error.0)))?,
        )
    } else {
        None
    };

    let manifest = client
        .refresh_manifest()
        .map_err(|error| map_error(error, &diag));
    if watchdog.is_expired() {
        if diag.is_logging() {
            diag.event("ns", "timeout", json!({"phase": "manifest"}));
        }
        return Err(Error::Timeout(timeout));
    }
    let manifest_revision = manifest?;
    if diag.is_logging() {
        diag.event("ns", "manifest", json!({"revision": manifest_revision}));
    }

    let delivery = client
        .get_torrent(&corpus.torrenthash)
        .map_err(|error| map_error(error, &diag))?;
    if delivery.meta.torrenthash != corpus.torrenthash {
        if diag.is_logging() {
            diag.event(
                "ns",
                "error",
                json!({
                    "message": "SDK resolved a different info-hash",
                    "expected": corpus.torrenthash,
                    "actual": delivery.meta.torrenthash,
                }),
            );
        }
        return Err(Error::Data(format!(
            "SDK resolved {} instead of {}",
            delivery.meta.torrenthash, corpus.torrenthash
        )));
    }
    if watchdog.is_expired() {
        if diag.is_logging() {
            diag.event("ns", "timeout", json!({"phase": "metadata"}));
        }
        return Err(Error::Timeout(timeout));
    }
    if diag.is_logging() {
        diag.event(
            "ns",
            "torrent",
            json!({
                "name": delivery.meta.name,
                "torrenthash": delivery.meta.torrenthash,
                "real_file_count": delivery.meta.real_file_count,
                "total_size": delivery.meta.total_size,
            }),
        );
    }

    let requests: Vec<FileRequest> = reachable
        .files
        .iter()
        .filter_map(|f| {
            let id = f.nsfid.clone().or_else(|| f.orig_url.clone())?;
            Some(FileRequest {
                nsfid_or_url: id,
                target_path: None,
            })
        })
        .collect();
    if diag.is_logging() {
        diag.event(
            "ns",
            "download_start",
            json!({"requests": requests.len(), "total_bytes": total}),
        );
    }

    let started = Instant::now();
    let mut last_report = Instant::now();
    let reported = Arc::new(AtomicU64::new(0));
    let reported_in_progress = Arc::clone(&reported);
    let progress_snapshot = Arc::clone(&snapshot);
    let mut progress = move |p: nodestone_core::Progress| {
        if let Ok(mut current) = progress_snapshot.lock() {
            *current = engine_progress_snapshot(&p, "downloading");
        }
        if last_report.elapsed() >= Duration::from_millis(500) {
            last_report = Instant::now();
            let current = p.bytes_done.max(0) as u64;
            reported_in_progress.store(current, Ordering::Relaxed);
            on_tick(current, total);
        }
    };

    // The SDK takes one cancel flag; mirror both the caller's cancellation
    // and our deadline into it so either one aborts the batch cleanly.
    let stop = CancelHandle::new();
    let done = Arc::new(AtomicBool::new(false));
    let bridge = {
        let stop = stop.clone();
        let done = Arc::clone(&done);
        let cancel = Arc::clone(&cancel);
        let expired = Arc::clone(&expired);
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) || expired.load(Ordering::Relaxed) {
                    stop.cancel();
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };

    let outcome = client.download_files(&requests, Some(&mut progress), Some(stop.clone()));
    if let Some(sampler) = sampler {
        sampler.stop();
    }
    done.store(true, Ordering::Relaxed);
    let _ = bridge.join();
    if watchdog.is_expired() && !cancel.load(Ordering::Relaxed) {
        if diag.is_logging() {
            diag.event("ns", "timeout", json!({"phase": "download"}));
        }
        return Err(Error::Timeout(timeout));
    }
    let outcome = outcome.map_err(|error| map_error(error, &diag))?;

    let elapsed = started.elapsed();
    // Trust the on-disk sizes over the SDK's running counter: a resumed or
    // partly cached file still counts as bytes moved for the plain engine, so
    // it has to for this one too.
    let bytes: u64 = outcome
        .files()
        .map(|f| std::fs::metadata(&f.local_path).map_or(0, |m| m.len()))
        .sum();
    let reported = reported.load(Ordering::Relaxed);

    if let Ok(mut current) = snapshot.lock() {
        *current = json!({
            "phase": "finished",
            "bytes": bytes,
            "files_ok": outcome.ok_count(),
            "files_failed": outcome.failure_count(),
            "files_total": reachable.len(),
            "elapsed_ms": elapsed.as_millis() as u64,
        });
    }
    if diag.is_logging() {
        for file in outcome.files() {
            diag.event(
                "ns",
                "file",
                json!({
                    "outcome": "ok",
                    "nsfid": file.nsfid,
                    "local_path": file.local_path,
                    "orig_url": file.orig_url,
                    "torrenthash": file.torrenthash,
                }),
            );
        }
        for failure in outcome.failures() {
            diag.event(
                "ns",
                "file",
                json!({
                    "outcome": "failed",
                    "input": failure.input,
                    "nsfid_or_url": failure.nsfid_or_url,
                    "code": failure.code,
                    "code_name": failure.code_name,
                    "message": failure.message,
                    "phase": failure.phase,
                }),
            );
        }
    }
    for failure in outcome.failures() {
        diag.note(
            1,
            "ns",
            format_args!(
                "failed {}: sdk error {} ({})",
                failure.nsfid_or_url, failure.code, failure.code_name
            ),
        );
    }
    if diag.is_logging() {
        diag.event(
            "ns",
            "complete",
            json!({
                "bytes": bytes,
                "files_ok": outcome.ok_count(),
                "files_failed": outcome.failure_count(),
                "files_total": reachable.len(),
                "elapsed_ms": elapsed.as_millis() as u64,
            }),
        );
    }

    Ok(RunOutcome {
        engine: Engine::Nodestone,
        threads: Some(setup.web_seeds),
        filter: setup.filter,
        bytes: if bytes == 0 { reported } else { bytes },
        files_ok: outcome.ok_count(),
        files_failed: outcome.failure_count(),
        files_total: reachable.len(),
        skipped_uncovered: skipped,
        elapsed,
        error: None,
    })
}

fn engine_progress_snapshot(p: &nodestone_core::Progress, phase: &str) -> Value {
    json!({
        "phase": phase,
        "files_done": p.files_done,
        "files_total": p.files_total,
        "bytes_done": p.bytes_done,
        "bytes_total": p.bytes_total,
        "fraction": p.fraction(),
        "rate": p.rate,
        "upload_rate": p.upload_rate,
        "download_rate": p.download_rate,
        "num_peers": p.num_peers,
        "num_seeds": p.num_seeds,
        "torrent_count": p.torrent_count,
        "total_upload": p.total_upload,
        "total_download": p.total_download,
    })
}

fn map_error(error: nodestone_core::Error, diag: &Diag) -> Error {
    if diag.is_logging() {
        diag.event(
            "ns",
            "error",
            json!({
                "code": error.code as i32,
                "code_name": error.code_name(),
                "message": error.message,
            }),
        );
    }
    Error::Sdk {
        code: error.code as i32,
        message: format!("{}: {}", error.code_name(), error.message),
    }
}

/// Reports what the linked SDK is, for `nodestone matrix info`.
pub fn describe_sdk(sdk_dir: Option<&Path>) -> Vec<(String, String)> {
    vec![
        (
            "sdk version".to_string(),
            nodestone_core::sdk_version().to_string(),
        ),
        (
            "ncp version".to_string(),
            nodestone_core::ncp_version().to_string(),
        ),
        (
            "libtorrent".to_string(),
            nodestone_core::libtorrent_version().to_string(),
        ),
        (
            "sdk dir".to_string(),
            sdk_dir
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(from the build)".to_string()),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(stall_timeout_seconds: i32) -> NsSetup {
        NsSetup {
            cache_dir: std::path::PathBuf::from("cache"),
            download_dir: std::path::PathBuf::from("downloads"),
            web_seeds: 1,
            filter: SourceFilter::Both,
            stall_timeout_seconds,
            extra_trackers: Vec::new(),
            proxy: ProxyConfig::default(),
            providers: Vec::new(),
            peers_enabled: true,
            web_seeds_enabled: true,
        }
    }

    #[test]
    fn effective_stall_timeout_maps_zero_to_the_sdk_default() {
        assert_eq!(effective_stall_timeout_seconds(0), 30);
        assert_eq!(effective_stall_timeout_seconds(-1), -1);
        assert_eq!(effective_stall_timeout_seconds(7), 7);
    }

    #[test]
    fn ns_start_event_reports_the_effective_stall_timeout() {
        for (raw, expected) in [(0, 30), (-1, -1), (7, 7)] {
            let fields = start_event_fields(&setup(raw), Duration::from_secs(5), 2);
            assert_eq!(fields["stall_timeout_seconds"], expected, "raw {raw}");
        }
    }
}
