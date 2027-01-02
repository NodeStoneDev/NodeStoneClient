// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! Daemon-owned downloads: the work behind a `download` task.
//!
//! This moved out of the old per-command `cmd_download`, and now runs inside
//! the daemon: one SDK client, tasks on worker threads, optional diagnostics
//! recording and an optional seed-after-download step for auto-seed.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use nodestone_core::{
    BatchItem, BatchOutcome, CancelHandle, Client, Error, Progress, Result, TorrentMeta,
};
use serde_json::{json, Value};

use crate::logging::LogSession;
use crate::output::{human_bytes, human_rate, percent};
use crate::proto::DownloadParams;

/// Callback for every SDK progress update: `(phase, progress, text line)`.
pub type ProgressHook = Arc<dyn Fn(&str, &Progress, &str) + Send + Sync>;
/// Callback for free-form output lines (resolving, summary, failures).
pub type LineHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Callbacks the task runner installs to forward progress into the event bus.
#[derive(Clone, Default)]
pub struct TaskHooks {
    pub progress: Option<ProgressHook>,
    pub line: Option<LineHook>,
}

/// Summary of a finished download, used for the task result and catalog.
#[derive(Debug, Clone)]
pub struct DownloadDone {
    pub meta: TorrentMeta,
    pub ok: usize,
    pub failed: usize,
}

pub fn redact_maybe_url(value: &str) -> String {
    if value.contains("://") {
        redact_url(value)
    } else {
        value.to_string()
    }
}

/// Keeps scheme, host and path for diagnostics while dropping userinfo, query
/// strings and fragments that may carry signed-URL credentials.
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.split(['?', '#']).next().unwrap_or(url).to_string();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    match rest.split_once('/') {
        Some((authority, path)) => format!(
            "{scheme}://{authority}/{path}",
            authority = authority.rsplit('@').next().unwrap_or(authority)
        ),
        None => format!("{scheme}://{}", rest.rsplit('@').next().unwrap_or(rest)),
    }
}

pub fn progress_snapshot(p: &Progress, phase: &str) -> Value {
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

/// Sum of real file sizes; BitTorrent padding files are not part of the
/// download the user sees on disk.
pub fn payload_bytes(meta: &TorrentMeta) -> i64 {
    meta.real_files().map(|file| file.size.max(0)).sum()
}

pub fn short_hash(hash: &str) -> String {
    if hash.len() > 12 {
        format!("{}…{}", &hash[..8], &hash[hash.len() - 4..])
    } else {
        hash.to_string()
    }
}

/// Resolves `name` or `hash` against the listings the way the CLI always did.
pub fn resolve_hash_in(
    listings: &[nodestone_core::TorrentListing],
    name: Option<&str>,
    hash: Option<&str>,
) -> Result<String> {
    if let Some(h) = hash {
        return Ok(h.trim().to_ascii_lowercase());
    }
    let Some(name) = name else {
        return Err(Error::new(
            nodestone_core::ErrorCode::InvalidArgument,
            "specify a version name or --hash",
        ));
    };
    let name = name.trim();
    if name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(name.to_ascii_lowercase());
    }
    if let Some(found) = listings.iter().find(|l| l.name == name) {
        return Ok(found.torrenthash.clone());
    }
    let matches: Vec<&nodestone_core::TorrentListing> =
        listings.iter().filter(|l| l.name.contains(name)).collect();
    match matches.as_slice() {
        [one] => Ok(one.torrenthash.clone()),
        [] => Err(Error::new(
            nodestone_core::ErrorCode::NotFound,
            format!("no torrent named '{name}' in the manifest"),
        )),
        many => {
            let names: Vec<&str> = many.iter().map(|l| l.name.as_str()).collect();
            Err(Error::new(
                nodestone_core::ErrorCode::InvalidArgument,
                format!("'{name}' is ambiguous; matches: {}", names.join(", ")),
            ))
        }
    }
}

/// What a finished (or failed) download should report to its caller.
pub struct DownloadOutcome {
    pub code: i32,
    pub result: Value,
    pub download: Option<DownloadDone>,
}

/// Runs one download from start to finish with an already-open SDK client.
///
/// `label` is the human name used for diagnostics logs and progress lines.
#[allow(clippy::too_many_arguments)]
pub fn run_download(
    client: &std::sync::Arc<Client>,
    cache_dir: &std::path::Path,
    download_dir: &std::path::Path,
    params: &DownloadParams,
    log: &LogSession,
    cancel: &CancelHandle,
    hooks: &TaskHooks,
) -> Result<DownloadOutcome> {
    let logging = log.is_logging();
    if logging {
        log.event(
            "client",
            "options",
            json!({
                "max_web_seed_connections": params.web_seed_connections,
                "download_rate_limit": client.options().download_rate_limit,
                "enable_peers": params.peers,
                "enable_web_seeds": params.web_seeds,
                "source_filter": client.options().source_filter.label(),
                "cache_dir": cache_dir,
                "download_dir": download_dir,
                "session_state_path": client.options().session_state_path,
                "proxy_mode": format!("{:?}", client.options().proxy.mode),
            }),
        );
    }
    if client.local_revision() < 0 {
        if logging {
            log.event("client", "manifest_refresh_start", json!({}));
        }
        client.refresh_manifest_with_cancel(cancel)?;
        if logging {
            log.event(
                "client",
                "manifest_refresh_end",
                json!({"revision": client.local_revision()}),
            );
        }
    }
    let listings = client.list_torrents()?;
    let hash = resolve_hash_in(&listings, params.name.as_deref(), params.hash.as_deref())?;
    if logging {
        log.event("download", "torrent_selected", json!({"hash": hash}));
    }
    line(hooks, &format!("resolving {hash} ..."));
    // Direct files are fetched inside get_torrent, so the cancel handle must
    // reach it; otherwise a running direct-file task cannot be cancelled.
    let delivery = client.get_torrent_with_cancel(&hash, cancel)?;
    let meta = delivery.meta;
    line(
        hooks,
        &format!(
            "{} — {} files, {} total ({})",
            meta.name,
            meta.real_file_count,
            human_bytes(payload_bytes(&meta)),
            meta.delivery_kind.as_str()
        ),
    );
    if params.meta_only {
        if let Some(path) = &params.report {
            write_meta_report(&PathBuf::from(path), &meta)?;
        }
        if logging {
            log.event("download", "meta_only_done", json!({"torrent": meta.name}));
        }
        line(
            hooks,
            &format!("meta-only: {} ({} files)", meta.name, meta.real_file_count),
        );
        return Ok(DownloadOutcome {
            code: 0,
            result: json!({
                "meta_only": true,
                "name": meta.name,
                "hash": meta.torrenthash,
                "files": meta.real_file_count,
                "payload_bytes": payload_bytes(&meta),
            }),
            download: None,
        });
    }
    let urls: Vec<String> = meta
        .real_files()
        .filter_map(|f| f.orig_url.clone())
        .collect();
    if urls.is_empty() {
        if logging {
            log.event(
                "download",
                "error",
                json!({"message": "torrent has no resolvable origin URLs"}),
            );
        }
        return Err(Error::local("torrent has no resolvable origin URLs"));
    }
    if logging {
        log.event(
            "download",
            "meta",
            json!({
                "name": meta.name,
                "torrenthash": meta.torrenthash,
                "real_file_count": meta.real_file_count,
                "payload_bytes": payload_bytes(&meta),
                "delivery_kind": meta.delivery_kind.as_str(),
                "url_count": urls.len(),
                "urls": urls.iter().map(|url| redact_url(url)).collect::<Vec<_>>(),
            }),
        );
    }

    let state = Arc::new(Mutex::new(json!({"phase": "preparing"})));
    let progress_line = Rc::new(RefCell::new(crate::output::ProgressLine::new()));
    let mut on_prepare = {
        let state = Arc::clone(&state);
        let line = Rc::clone(&progress_line);
        let hooks = hooks.clone();
        move |p: Progress| {
            if logging {
                if let Ok(mut current) = state.lock() {
                    *current = progress_snapshot(&p, "preparing");
                }
            }
            let text = format!(
                "preparing  {}/{} files  {}",
                p.files_done,
                p.files_total,
                human_bytes(p.bytes_total)
            );
            line.borrow_mut().update(&text);
            report_progress(&hooks, "preparing", &p, &text);
        }
    };
    let mut last_pct = -1i64;
    let mut last_files_done = -1i32;
    let mut last_bytes_total = -1i64;
    let progress_started = Instant::now();
    let speed_curve = Rc::new(RefCell::new((
        nodestone_diagnostics::TotalsTracker::new(),
        nodestone_diagnostics::CurveBuilder::new(nodestone_diagnostics::DEFAULT_BUCKET_MS),
    )));
    let mut on_progress = {
        let state = Arc::clone(&state);
        let line = Rc::clone(&progress_line);
        let speed_curve = Rc::clone(&speed_curve);
        let hooks = hooks.clone();
        move |p: Progress| {
            let elapsed_ms = progress_started.elapsed().as_millis() as u64;
            let mut speed = speed_curve.borrow_mut();
            if let Some(rate) = speed
                .0
                .push(elapsed_ms, Some(p.bytes_done as f64), Some(p.rate))
            {
                speed.1.push(elapsed_ms, rate);
            }
            if logging {
                if let Ok(mut current) = state.lock() {
                    *current = progress_snapshot(&p, "downloading");
                }
            }
            let pct = (p.fraction() * 100.0) as i64;
            let changed = pct != last_pct
                || p.files_done != last_files_done
                || p.bytes_total != last_bytes_total;
            if changed {
                last_pct = pct;
                last_files_done = p.files_done;
                last_bytes_total = p.bytes_total;
            }
            let text = format!(
                "{}  {}/{} files  {}  {}",
                percent(p.fraction()),
                p.files_done,
                p.files_total,
                human_bytes(p.bytes_done),
                human_rate(p.rate)
            );
            if changed {
                line.borrow_mut().update(&text);
            }
            report_progress(&hooks, "downloading", &p, &text);
        }
    };

    let sampler = if let Some(recorder) = log.recorder() {
        let recorder = recorder.clone();
        let client_for_detail = std::sync::Arc::clone(client);
        let client_for_events = std::sync::Arc::clone(client);
        let recorder_for_events = recorder.clone();
        let totals_state = Arc::clone(&state);
        let detail_state = Arc::clone(&state);
        Some(
            recorder
                .start_sampler(
                    json!({"command": "download"}),
                    move || {
                        if let Ok(events) = client_for_events.take_engine_diagnostics_events() {
                            for event in events {
                                let name = event
                                    .get("type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("alert")
                                    .to_owned();
                                recorder_for_events.event("engine", &name, event);
                            }
                        }
                        totals_state
                            .lock()
                            .map(|value| value.clone())
                            .unwrap_or(Value::Null)
                    },
                    move || {
                        let progress = detail_state
                            .lock()
                            .map(|value| value.clone())
                            .unwrap_or(Value::Null);
                        let active_http = client_for_detail.active_http_requests();
                        match client_for_detail.live_diagnostics() {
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
                .map_err(|error| Error::local(format!("start diagnostics sampler: {error}")))?,
        )
    } else {
        None
    };

    let outcome = client.fetch_files_with_prepare_progress(
        &urls,
        Some(&mut on_progress),
        Some(&mut on_prepare),
        Some(cancel.clone()),
    );
    if let Some(sampler) = sampler {
        sampler.stop();
    }
    let outcome = outcome?;
    if logging {
        // A download can finish before the 50 ms sampler ticks; record the
        // final snapshot so the log and its speed curve never miss the task.
        if let Some(recorder) = log.recorder() {
            let snapshot = state
                .lock()
                .map(|value| value.clone())
                .unwrap_or(Value::Null);
            recorder.totals_sample(&json!({"command": "download"}), snapshot);
        }
    }
    let summary = format!(
        "downloaded {} files ({}), {} failed",
        outcome.ok_count(),
        human_bytes(payload_bytes(&meta)),
        outcome.failure_count()
    );
    progress_line.borrow_mut().finish(&summary);
    if let Some(curve) = speed_curve.borrow().1.curve() {
        line(
            hooks,
            &format!(
                "speed curve  {}  max {}  avg {}",
                curve.sparkline(48),
                human_rate(curve.max_rate),
                human_rate(curve.average_rate)
            ),
        );
    }
    if logging {
        if let Ok(mut current) = state.lock() {
            *current = json!({
                "phase": "finished",
                "files_ok": outcome.ok_count(),
                "files_failed": outcome.failure_count(),
                "files_verified": outcome.files_verified,
                "files_unverifiable": outcome.files_unverifiable,
            });
        }
        log_batch(log, &outcome);
    }
    if let Some(report) = &params.report {
        write_download_report(&PathBuf::from(report), &meta, &outcome)?;
    }
    let mut lines = vec![format!("torrent  {} ({})", meta.name, meta.torrenthash)];
    lines.push(format!(
        "files    {} ok, {} failed, {} verified, {} unverifiable",
        outcome.ok_count(),
        outcome.failure_count(),
        outcome.files_verified,
        outcome.files_unverifiable
    ));
    lines.push(format!("payload  {}", human_bytes(payload_bytes(&meta))));
    for item in &outcome.results {
        match item {
            BatchItem::File(file) => {
                lines.push(format!("ok    {}", file.local_path));
            }
            BatchItem::Failure(failure) => {
                lines.push(format!(
                    "FAIL  {} : {} ({})",
                    redact_maybe_url(&failure.nsfid_or_url),
                    failure.message,
                    failure.code_name
                ));
            }
        }
    }
    for failure in outcome.failures() {
        line(
            hooks,
            &format!(
                "  failed {} : {}",
                redact_maybe_url(&failure.nsfid_or_url),
                failure.code_name
            ),
        );
    }
    let ok = outcome.is_total_success();
    line(hooks, &summary);
    Ok(DownloadOutcome {
        code: if ok { 0 } else { 1 },
        result: json!({
            "name": meta.name,
            "hash": meta.torrenthash,
            "ok": outcome.ok_count(),
            "failed": outcome.failure_count(),
            "files_verified": outcome.files_verified,
            "files_unverifiable": outcome.files_unverifiable,
            "payload_bytes": payload_bytes(&meta),
            "meta_only": false,
        }),
        download: Some(DownloadDone {
            meta: meta.clone(),
            ok: outcome.ok_count(),
            failed: outcome.failure_count(),
        }),
    })
}

fn log_batch(log: &LogSession, outcome: &BatchOutcome) {
    for item in &outcome.results {
        match item {
            BatchItem::File(file) => log.event(
                "download",
                "file",
                json!({
                    "outcome": "ok",
                    "nsfid": file.nsfid,
                    "local_path": file.local_path,
                    "orig_url": file.orig_url.as_deref().map(redact_url),
                    "torrenthash": file.torrenthash,
                }),
            ),
            BatchItem::Failure(failure) => log.event(
                "download",
                "file",
                json!({
                    "outcome": "failed",
                    "input": redact_maybe_url(&failure.input),
                    "nsfid_or_url": redact_maybe_url(&failure.nsfid_or_url),
                    "code": failure.code,
                    "code_name": failure.code_name,
                    "message": failure.message,
                    "phase": failure.phase,
                }),
            ),
        }
    }
    log.event(
        "download",
        "complete",
        json!({
            "ok": outcome.ok_count(),
            "failed": outcome.failure_count(),
            "files_verified": outcome.files_verified,
            "files_unverifiable": outcome.files_unverifiable,
        }),
    );
}

fn report_progress(hooks: &TaskHooks, phase: &str, progress: &Progress, text: &str) {
    if let Some(callback) = &hooks.progress {
        callback(phase, progress, text);
    }
}

fn line(hooks: &TaskHooks, text: &str) {
    if let Some(callback) = &hooks.line {
        callback(text);
    }
}

pub fn write_meta_report(path: &PathBuf, meta: &TorrentMeta) -> Result<()> {
    let json = serde_json::to_string_pretty(meta)
        .map_err(|e| Error::local(format!("serialize meta: {e}")))?;
    std::fs::write(path, json)
        .map_err(|e| Error::local(format!("write {}: {e}", path.display())))?;
    Ok(())
}

pub fn write_download_report(
    path: &PathBuf,
    meta: &TorrentMeta,
    outcome: &BatchOutcome,
) -> Result<()> {
    let failures: Vec<&nodestone_core::FileFailure> = outcome.failures().collect();
    let report = json!({
        "torrent": {
            "hash": meta.torrenthash,
            "name": meta.name,
            "total_size": payload_bytes(meta),
            "torrent_total_size": meta.total_size,
            "real_file_count": meta.real_file_count,
        },
        "ok": outcome.ok_count(),
        "failed": outcome.failure_count(),
        "failures": failures,
    });
    let text = serde_json::to_string_pretty(&report)
        .map_err(|e| Error::local(format!("serialize report: {e}")))?;
    std::fs::write(path, text)
        .map_err(|e| Error::local(format!("write {}: {e}", path.display())))?;
    Ok(())
}
