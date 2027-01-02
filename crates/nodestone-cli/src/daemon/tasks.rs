// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! Daemon tasks: submission, scheduling, the download and refresh tasks, and
//! the matrix task which runs its own SDK client.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nodestone_core::{CancelHandle, Client};
use nodestone_matrix::corpus::{Corpus, CorpusFile};
use nodestone_matrix::diag::Diag;
use nodestone_matrix::matrix::{Engine, Matrix, RunOutcome, Settings};
use nodestone_matrix::report::Report;
use nodestone_matrix::source::SourceFilter;
use nodestone_matrix::Error as MatrixError;
use serde_json::{json, Value};

use super::{seeds, Shared, TaskHandle};
use crate::download::{payload_bytes, run_download, TaskHooks};
use crate::logging::{self, LogSession};
use crate::proto::{
    CatalogEntry, DownloadParams, MatrixTaskParams, ProgressInfo, RpcError, TaskInfo,
    TASK_CANCELLED, TASK_DONE, TASK_FAILED, TASK_QUEUED, TASK_RUNNING,
};
use crate::state::now_unix;

/// Old finished tasks are dropped beyond this many (running ones stay).
const MAX_TASKS: usize = 60;

/// Task exit code reserved for "the task was cancelled" (also the CLI's 130).
const TASK_CANCELLED_CODE: i32 = 130;

fn new_task_handle(
    id: u64,
    kind: &str,
    label: String,
    client: Option<String>,
    resource: Option<String>,
) -> Arc<TaskHandle> {
    let flag = Arc::new(AtomicBool::new(false));
    Arc::new(TaskHandle {
        id,
        info: std::sync::Mutex::new(TaskInfo {
            id,
            kind: kind.to_string(),
            label,
            status: TASK_QUEUED.to_string(),
            progress: None,
            started_unix: now_unix(),
            finished_unix: None,
            error: None,
            result: None,
            lines: Vec::new(),
            client,
        }),
        flag: flag.clone(),
        cancel: CancelHandle::from(flag),
        resource,
        last_progress_publish: std::sync::Mutex::new(Instant::now() - Duration::from_secs(1)),
    })
}

fn label_for(kind: &str, params: &Value) -> String {
    match kind {
        "download" => params
            .get("label")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                params
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .or_else(|| {
                params
                    .get("hash")
                    .and_then(Value::as_str)
                    .map(crate::download::short_hash)
            })
            .unwrap_or_else(|| "download".to_string()),
        "refresh" => "refresh manifest".to_string(),
        "matrix" => params
            .get("run")
            .and_then(|run| run.get("torrent"))
            .and_then(Value::as_str)
            .map(|torrent| format!("matrix {torrent}"))
            .unwrap_or_else(|| "matrix".to_string()),
        other => other.to_string(),
    }
}

/// The scheduling key of a task: one active task per key, and a duplicate
/// submission of the same kind joins the task already running.
fn resource_key(shared: &Arc<Shared>, kind: &str, params: &Value) -> Option<String> {
    match kind {
        "download" => {
            let parsed: DownloadParams = serde_json::from_value(params.clone()).ok()?;
            let hash = match parsed.hash.as_deref().filter(|h| !h.trim().is_empty()) {
                Some(hash) => hash.trim().to_ascii_lowercase(),
                None => {
                    let decisions = crate::download::resolve_hash_in(
                        &shared.lock().manifest.torrents,
                        parsed.name.as_deref(),
                        None,
                    )
                    .ok()?;
                    decisions
                }
            };
            Some(format!("download:{hash}"))
        }
        "refresh" => Some("refresh".to_string()),
        "matrix" => Some(format!(
            "matrix:{}",
            params
                .get("work_dir")
                .and_then(Value::as_str)
                .unwrap_or("default")
        )),
        _ => None,
    }
}

fn find_active(core: &super::Core, resource: &str) -> Option<Arc<TaskHandle>> {
    core.tasks
        .iter()
        .rev()
        .find(|task| task.resource.as_deref() == Some(resource) && !task.is_terminal())
        .cloned()
}

fn finish_task(
    shared: &Arc<Shared>,
    handle: &Arc<TaskHandle>,
    status: &str,
    result: Option<Value>,
    error: Option<String>,
) {
    handle.update(|info| {
        info.status = status.to_string();
        info.finished_unix = Some(now_unix());
        info.result = result;
        info.error = error.clone();
    });
    let info = handle.snapshot();
    shared.bus.publish(
        "task.finished",
        json!({
            "id": info.id,
            "status": info.status,
            "result": info.result,
            "error": info.error,
            "lines": info.lines,
        }),
    );
    // Forget finished tasks once the list grows past its cap.
    let mut core = shared.lock();
    while core.tasks.len() > MAX_TASKS {
        match core.tasks.iter().position(|task| task.is_terminal()) {
            Some(index) => {
                core.tasks.remove(index);
            }
            None => break,
        }
    }
}

/// `task.submit`: validates the request, merges it into an identical active
/// task when there is one, otherwise queues it on its own thread.
pub fn submit(
    shared: &Arc<Shared>,
    client: Option<&str>,
    kind: &str,
    params: Value,
) -> std::result::Result<Value, RpcError> {
    if !matches!(kind, "download" | "refresh" | "matrix") {
        return Err(RpcError::invalid_argument(format!(
            "unknown task kind `{kind}` (expected download, refresh or matrix)"
        )));
    }
    match kind {
        "download" => {
            serde_json::from_value::<DownloadParams>(params.clone())
                .map_err(|error| RpcError::invalid_argument(format!("download params: {error}")))?;
            // Downloads need the SDK client; reject early rather than fail in
            // the worker thread.
            let _ = shared.client()?;
        }
        "matrix" => {
            serde_json::from_value::<MatrixTaskParams>(params.clone())
                .map_err(|error| RpcError::invalid_argument(format!("matrix params: {error}")))?;
        }
        _ => {}
    }
    let resource = resource_key(shared, kind, &params);
    let handle = {
        let mut core = shared.lock();
        if core.stopping {
            return Err(RpcError::unavailable("the daemon is shutting down"));
        }
        if let Some(resource) = &resource {
            if let Some(existing) = find_active(&core, resource) {
                return Ok(json!({"id": existing.id, "merged": true}));
            }
        }
        let id = core.next_task_id;
        core.next_task_id += 1;
        let label = label_for(kind, &params);
        let handle = new_task_handle(id, kind, label, client.map(str::to_string), resource);
        core.tasks.push_back(Arc::clone(&handle));
        handle
    };
    let id = handle.id;
    shared.bus.publish(
        "task.queued",
        json!({"id": id, "kind": kind, "label": handle.snapshot().label}),
    );
    let worker = Arc::clone(shared);
    let for_thread = Arc::clone(&handle);
    let kind_owned = kind.to_string();
    let spawned = std::thread::Builder::new()
        .name(format!("nodestone-task-{id}"))
        .spawn(move || run_task(&worker, &for_thread, &kind_owned, params));
    if let Err(error) = spawned {
        finish_task(
            shared,
            &handle,
            TASK_FAILED,
            None,
            Some(format!("cannot start task thread: {error}")),
        );
        return Err(RpcError::internal("cannot start task thread"));
    }
    Ok(json!({"id": id, "merged": false}))
}

fn run_task(shared: &Arc<Shared>, handle: &Arc<TaskHandle>, kind: &str, params: Value) {
    handle.update(|info| info.status = TASK_RUNNING.to_string());
    shared
        .bus
        .publish("task.running", json!({"id": handle.id, "kind": kind}));
    let outcome = match kind {
        "download" => download_task(shared, handle, params),
        "refresh" => refresh_task(shared),
        "matrix" => matrix_task(shared, handle, params),
        _ => Err((1, "unknown task kind".to_string())),
    };
    match outcome {
        Ok((code, result)) => {
            if code == 0 {
                finish_task(shared, handle, TASK_DONE, Some(result), None);
            } else {
                finish_task(
                    shared,
                    handle,
                    TASK_FAILED,
                    Some(result),
                    Some("the task reported failures".to_string()),
                );
            }
        }
        Err((code, message)) => {
            // Code 130 is the task's own "cancelled" marker; every other code
            // (including 2 = usage) is a failure the client reports.
            if code == TASK_CANCELLED_CODE {
                finish_task(shared, handle, TASK_CANCELLED, None, Some(message));
            } else {
                finish_task(
                    shared,
                    handle,
                    TASK_FAILED,
                    Some(json!({"code": code})),
                    Some(message),
                );
            }
        }
    }
}

/// Builds the hooks that forward SDK output to the task snapshot and the
/// event bus. Returns the hooks and two closures the caller keeps:
/// nothing; the hooks hold everything they need.
fn task_hooks(shared: &Arc<Shared>, handle: &Arc<TaskHandle>) -> TaskHooks {
    let shared_progress = Arc::clone(shared);
    let handle_progress = Arc::clone(handle);
    let shared_line = Arc::clone(shared);
    let handle_line = Arc::clone(handle);
    TaskHooks {
        progress: Some(Arc::new(
            move |phase: &str, p: &nodestone_core::Progress, text: &str| {
                handle_progress.update(|info| {
                    info.progress = Some(ProgressInfo {
                        phase: phase.to_string(),
                        files_done: p.files_done,
                        files_total: p.files_total,
                        bytes_done: p.bytes_done,
                        bytes_total: p.bytes_total,
                        rate: p.rate,
                        line: text.to_string(),
                    });
                });
                handle_progress.publish_progress(&shared_progress);
            },
        )),
        line: Some(Arc::new(move |text: &str| {
            handle_line.update(|info| {
                info.lines.push(text.to_string());
            });
            handle_line.publish_progress(&shared_line);
        })),
    }
}

fn download_task(
    shared: &Arc<Shared>,
    handle: &Arc<TaskHandle>,
    params: Value,
) -> std::result::Result<(i32, Value), (i32, String)> {
    let params: DownloadParams =
        serde_json::from_value(params).map_err(|error| (1, format!("download params: {error}")))?;
    let client = shared.client().map_err(|error| (1, error.message))?;
    let persistent = {
        let core = shared.lock();
        core.settings.logging.enabled
    };
    let flag: Option<Option<PathBuf>> = if let Some(path) = &params.log_path {
        Some(Some(PathBuf::from(path)))
    } else if params.log_default {
        Some(None)
    } else {
        None
    };
    let meta = logging::meta(
        "download",
        &mut serde_json::Map::from_iter([
            ("name".to_string(), json!(params.name)),
            ("hash".to_string(), json!(params.hash)),
            ("meta_only".to_string(), json!(params.meta_only)),
            (
                "peers_enabled".to_string(),
                json!(params.peers.unwrap_or(true)),
            ),
            (
                "web_seeds_enabled".to_string(),
                json!(params.web_seeds.unwrap_or(true)),
            ),
            (
                "web_seed_connections".to_string(),
                json!(params.web_seed_connections),
            ),
            ("cache_dir".to_string(), json!(shared.cache_dir)),
            ("download_dir".to_string(), json!(shared.download_dir)),
            (
                "proxy".to_string(),
                json!(shared
                    .cli
                    .proxy
                    .as_ref()
                    .map(|proxy| match proxy {
                        crate::cli::ProxyChoice::Auto => "auto",
                        crate::cli::ProxyChoice::Disabled => "disabled",
                        crate::cli::ProxyChoice::Explicit(_) => "explicit",
                    })
                    .unwrap_or("default")),
            ),
        ]),
    );
    let mut session = LogSession::start(&flag, persistent, "download", meta)
        .map_err(|error| (1, error.message))?;
    if session.is_logging() {
        handle.update(|info| info.lines.push("diagnostics log started".to_string()));
        // The SDK delivers diagnostic events synchronously on this thread;
        // register this download's recorder for the duration of the task.
        if let Some(recorder) = session.recorder() {
            shared
                .sinks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(std::thread::current().id(), recorder.clone());
        }
        let _ = client.set_engine_diagnostics(true);
    }
    let hooks = task_hooks(shared, handle);
    // Per-task overrides of the network switches are applied to a throwaway
    // option copy only while this task runs; the shared client keeps the
    // settings.json values otherwise.
    // The SDK client has one engine session: downloads run one at a time so
    // two tasks never add the same torrent hash at once or write the same
    // target file concurrently.
    let outcome = {
        // Waiting for the gate gives up on cancel, so a queued task can still
        // be cancelled while another download owns the engine.
        let Some(_gate) = shared.client_gate_cancellable(&handle.cancel) else {
            session.finish(
                TASK_CANCELLED_CODE,
                Some("cancelled before the download started"),
            );
            return Err((TASK_CANCELLED_CODE, "cancelled".to_string()));
        };
        // A seeded torrent cannot be added to the engine again: downloads of
        // another version that shares a torrent hash would fail with
        // "duplicate torrent". Suspending those seeds for the duration of the
        // download avoids that; they are restored below, whatever the outcome.
        let suspended = suspend_overlapping_seeds(shared, &client, &params, handle);
        let outcome = run_download(
            &client,
            &shared.cache_dir,
            &shared.download_dir,
            &params,
            &session,
            &handle.cancel,
            &hooks,
        );
        if session.is_logging() {
            shared
                .sinks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&std::thread::current().id());
            let _ = client.take_engine_diagnostics_events();
            let _ = client.set_engine_diagnostics(false);
        }
        resume_suspended_seeds(shared, &client, handle, suspended);
        outcome
    };
    match outcome {
        Ok(outcome) => {
            if let Some(done) = &outcome.download {
                record_download(shared, &done.meta, done.ok, done.failed, &params);
                if params.seed_after && done.failed == 0 {
                    record_seed_after(shared, &client, handle, &done.meta, &params);
                }
            }
            session.finish(outcome.code, None);
            Ok((outcome.code, outcome.result))
        }
        Err(error) => {
            let message = error.message.clone();
            if error.code == nodestone_core::ErrorCode::Cancelled
                || handle.flag.load(Ordering::SeqCst)
            {
                session.finish(130, Some(&message));
                Err((TASK_CANCELLED_CODE, message))
            } else {
                session.finish(1, Some(&message));
                Err((1, message))
            }
        }
    }
}

/// One seed suspended for the duration of a download.
struct SuspendedSeed {
    hash: String,
    source: String,
}

/// Origin URLs of the torrent `params` downloads, or `None` when the target
/// cannot be resolved here (the download itself reports that error).
fn download_urls(
    shared: &Arc<Shared>,
    client: &Client,
    params: &DownloadParams,
    handle: &Arc<TaskHandle>,
) -> Option<std::collections::HashSet<String>> {
    if client.local_revision() < 0 {
        if let Err(error) = super::refresh_now_locked(shared, client) {
            handle.update(|info| {
                info.lines.push(format!(
                    "manifest refresh before the download failed: {}",
                    error.message
                ));
            });
            return None;
        }
    }
    let listings = client.list_torrents().ok()?;
    let hash =
        crate::download::resolve_hash_in(&listings, params.name.as_deref(), params.hash.as_deref())
            .ok()?;
    // Only a listed torrent can collide with a seed in the engine. An
    // unlisted hash is a direct file, and `get_torrent` would download it
    // right here, which is the download's job, not ours.
    let listing = listings
        .iter()
        .find(|listing| listing.torrenthash.eq_ignore_ascii_case(&hash))?;
    if listing.delivery_kind == "raw_file" {
        return None;
    }
    let meta = client.get_torrent(&hash).ok()?.meta;
    Some(
        meta.real_files()
            .filter_map(|file| file.orig_url.clone())
            .collect(),
    )
}

/// Suspends the seeds whose files overlap with the torrent `params` downloads.
///
/// The download adds every torrent it touches to the engine; a hash already
/// loaded as a seed makes the engine reject the add as a duplicate. Call with
/// [`Shared::client_gate`] held.
fn suspend_overlapping_seeds(
    shared: &Arc<Shared>,
    client: &Client,
    params: &DownloadParams,
    handle: &Arc<TaskHandle>,
) -> Vec<SuspendedSeed> {
    if params.meta_only {
        return Vec::new();
    }
    let candidates: Vec<(String, String)> = {
        let core = shared.lock();
        core.seeds
            .iter()
            .map(|(hash, seed)| (hash.clone(), seed.source.clone()))
            .collect()
    };
    if candidates.is_empty() {
        // Nothing is seeded: the download cannot collide with anything.
        return Vec::new();
    }
    let Some(urls) = download_urls(shared, client, params, handle) else {
        return Vec::new();
    };
    if urls.is_empty() {
        return Vec::new();
    }
    let mut suspended = Vec::new();
    for (hash, source) in candidates {
        let overlaps = client
            .get_torrent(&hash)
            .map(|delivery| {
                delivery
                    .meta
                    .real_files()
                    .filter_map(|file| file.orig_url.as_deref())
                    .any(|url| urls.contains(url))
            })
            .unwrap_or(false);
        if !overlaps {
            continue;
        }
        if let Err(error) = client.stop_seed(&hash) {
            handle.update(|info| {
                info.lines.push(format!(
                    "could not suspend overlapping seed {hash}: {}",
                    error.message
                ));
            });
            continue;
        }
        {
            let mut core = shared.lock();
            core.seeds.remove(&hash);
            let views = Shared::seed_views(&core);
            drop(core);
            shared.bus.publish("seed.status", json!({"seeds": views}));
        }
        suspended.push(SuspendedSeed { hash, source });
    }
    suspended
}

/// Re-adds the seeds suspended by [`suspend_overlapping_seeds`], keeping their
/// original `source`. Failures are recorded on the task instead of panicking.
fn resume_suspended_seeds(
    shared: &Arc<Shared>,
    client: &Client,
    handle: &Arc<TaskHandle>,
    suspended: Vec<SuspendedSeed>,
) {
    for seed in suspended {
        let resumed = match client.get_torrent(&seed.hash) {
            Ok(delivery) => seeds::seed_now_locked(shared, client, &delivery.meta, &seed.source)
                .map(|view| view.status.name)
                .map_err(|error| error.message),
            Err(error) => Err(error.message),
        };
        match resumed {
            Ok(name) => handle.update(|info| info.lines.push(format!("resumed seed {name}"))),
            Err(message) => handle.update(|info| {
                info.lines
                    .push(format!("could not resume seed {}: {message}", seed.hash));
            }),
        }
    }
}

fn record_download(
    shared: &Arc<Shared>,
    meta: &nodestone_core::TorrentMeta,
    ok: usize,
    failed: usize,
    params: &DownloadParams,
) {
    let successful = failed == 0;
    let hash = meta.torrenthash.to_ascii_lowercase();
    {
        let mut core = shared.lock();
        if let Some(entry) = core.catalog.get_mut(&hash) {
            entry.last_seen = now_unix();
            entry.total_size = payload_bytes(meta);
            entry.present = successful;
            if entry.source.is_empty() || entry.source == "auto-seed" {
                entry.source = if params
                    .seed_source
                    .as_deref()
                    .is_some_and(|s| s.starts_with("auto-seed"))
                {
                    "auto-seed".to_string()
                } else {
                    "download".to_string()
                };
            }
            if entry.files.is_empty() {
                entry.files = meta.real_files().map(|f| f.rel_path.clone()).collect();
            }
        } else {
            core.catalog.insert(
                hash.clone(),
                CatalogEntry {
                    hash: hash.clone(),
                    name: meta.name.clone(),
                    namespace: None,
                    total_size: payload_bytes(meta),
                    content_path: shared.download_dir.to_string_lossy().into_owned(),
                    source: if params
                        .seed_source
                        .as_deref()
                        .is_some_and(|s| s.starts_with("auto-seed"))
                    {
                        "auto-seed".to_string()
                    } else {
                        "download".to_string()
                    },
                    first_seen: now_unix(),
                    last_seen: now_unix(),
                    present: successful,
                    files: meta.real_files().map(|f| f.rel_path.clone()).collect(),
                },
            );
        }
        let catalog = core.catalog.clone();
        drop(core);
        super::save_catalog_file(&shared.catalog_path(), &catalog);
    }
    let _ = ok;
}

fn record_seed_after(
    shared: &Arc<Shared>,
    client: &Client,
    handle: &Arc<TaskHandle>,
    meta: &nodestone_core::TorrentMeta,
    params: &DownloadParams,
) {
    let source = params.seed_source.as_deref().unwrap_or("seed");
    match seeds::seed_now(shared, client, meta, source) {
        Ok(view) => handle.update(|info| {
            info.lines.push(format!(
                "seeding {} ({})",
                view.status.name,
                view.status.state.as_str()
            ));
        }),
        Err(error) => handle.update(|info| {
            info.lines.push(format!(
                "could not seed {} after download: {error}",
                meta.name
            ));
        }),
    }
}

fn refresh_task(shared: &Arc<Shared>) -> std::result::Result<(i32, Value), (i32, String)> {
    let client = shared.client().map_err(|error| (1, error.message))?;
    match super::refresh_now(shared, &client) {
        Ok(view) => Ok((
            0,
            json!({"revision": view.revision, "count": view.torrents.len()}),
        )),
        Err(error) => Err((1, error.message)),
    }
}

// ---------------------------------------------------------------------------
// Matrix task
// ---------------------------------------------------------------------------

fn matrix_task(
    shared: &Arc<Shared>,
    handle: &Arc<TaskHandle>,
    params: Value,
) -> std::result::Result<(i32, Value), (i32, String)> {
    let parsed: MatrixTaskParams =
        serde_json::from_value(params).map_err(|error| (1, format!("matrix params: {error}")))?;
    let run_args = parsed.run;
    let work = PathBuf::from(&parsed.work_dir);
    let persistent = shared.lock().settings.logging.enabled;
    let meta = logging::matrix_meta(&shared.cli, &run_args);
    let mut session = LogSession::start(&run_args.log, persistent, "matrix", meta)
        .map_err(|error| (1, error.message))?;
    let outcome = matrix_run_inner(shared, handle, &parsed.work_dir, &run_args, &session);
    match &outcome {
        Ok(_) => session.finish(0, None),
        Err((code, message)) => session.finish(*code, Some(message)),
    }
    let _ = work;
    let _ = &mut session;
    outcome
}

fn matrix_sdk_error(error: nodestone_core::Error) -> MatrixError {
    MatrixError::Sdk {
        code: error.code as i32,
        message: format!("{}: {}", error.code_name(), error.message),
    }
}

fn matrix_open_client(shared: &Shared, work: &str) -> std::result::Result<Client, MatrixError> {
    let cache = Path::new(work).join("sdk-cache");
    let downloads = Path::new(work).join("sdk-files");
    std::fs::create_dir_all(&cache).map_err(|e| MatrixError::io(cache.display(), e))?;
    std::fs::create_dir_all(&downloads).map_err(|e| MatrixError::io(downloads.display(), e))?;
    let mut config = nodestone_core::Config::minecraft(cache, downloads);
    config.providers = crate::cli::load_providers(&shared.cli).map_err(matrix_sdk_error)?;
    config.options.extra_trackers = shared.cli.tracker.clone();
    crate::cli::apply_proxy_choice(
        &mut config.options.proxy,
        &shared.cli.proxy,
        &shared.cli.no_proxy,
    );
    Client::open(config).map_err(matrix_sdk_error)
}

fn matrix_resolve_hash(
    listings: &[nodestone_core::TorrentListing],
    wanted: &str,
) -> std::result::Result<String, MatrixError> {
    crate::matrix::resolve_hash_public(listings, wanted)
}

fn matrix_run_inner(
    shared: &Arc<Shared>,
    handle: &Arc<TaskHandle>,
    work_dir: &str,
    run_args: &crate::cli::MatrixRunArgs,
    log: &LogSession,
) -> std::result::Result<(i32, Value), (i32, String)> {
    let map_err = |error: MatrixError| (1, error.to_string());
    let peers_enabled = run_args
        .peers
        .map(crate::cli::Toggle::enabled)
        .unwrap_or(true);
    let web_seeds_enabled = run_args
        .web_seeds
        .map(crate::cli::Toggle::enabled)
        .unwrap_or(true);
    if !peers_enabled && !web_seeds_enabled {
        return Err((
            2,
            "--peers off and --web-seeds off would leave no download path".to_string(),
        ));
    }
    let work = PathBuf::from(work_dir);
    std::fs::create_dir_all(&work).map_err(|e| (1, e.to_string()))?;

    let client = matrix_open_client(shared, work_dir).map_err(map_err)?;
    client
        .refresh_manifest()
        .map_err(|e| (1, matrix_sdk_error(e).to_string()))?;
    let listings = client
        .list_torrents()
        .map_err(|e| (1, matrix_sdk_error(e).to_string()))?;
    let hash = matrix_resolve_hash(&listings, &run_args.torrent).map_err(|e| (2, e.to_string()))?;
    let delivery = client
        .get_torrent(&hash)
        .map_err(|e| (1, matrix_sdk_error(e).to_string()))?;

    let mut corpus_files: Vec<CorpusFile> = Vec::new();
    for f in delivery.meta.real_files() {
        corpus_files.push(CorpusFile {
            rel_path: f.rel_path.clone(),
            size: f.size,
            nsfid: f.nsfid.clone(),
            orig_url: f.orig_url.clone(),
        });
    }
    let full = Corpus::from_resolved(
        delivery.meta.name.clone(),
        delivery.meta.torrenthash.clone(),
        Path::new(&delivery.meta.torrent_file),
        corpus_files,
    )
    .map(|corpus| corpus.with_mirror_sources(client.web_seed_mirror_sources()))
    .map_err(map_err)?;
    let corpus = full.sample(run_args.max_files, run_args.max_bytes);
    if corpus.is_empty() {
        return Err((2, "the sampled corpus is empty".to_string()));
    }

    let settings = Settings {
        work_dir: work.clone(),
        sdk_dir: std::env::var_os("NODESTONE_SDK_DIR").map(PathBuf::from),
        timeout: Duration::from_secs(run_args.timeout),
        rounds: run_args.rounds.max(1),
        clean: !run_args.keep,
        diag: Arc::new(Diag::new(run_args.verbose)),
        stall_timeout_seconds: run_args
            .stall_timeout
            .map_or(0, |v| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32),
        providers: client.providers(),
        peers_enabled,
        web_seeds_enabled,
    };
    let settings = Settings {
        diag: match log.recorder() {
            Some(recorder) => Arc::new(Diag::with_recorder(run_args.verbose, recorder.clone())),
            None => Arc::new(Diag::new(run_args.verbose)),
        },
        ..settings
    };

    let mut engines: Vec<Engine> = Vec::new();
    for raw in &run_args.engine {
        engines.push(raw.parse().map_err(|e| (2, format!("{e}")))?);
    }
    let mut filters: Vec<SourceFilter> = Vec::new();
    for raw in &run_args.sources {
        filters.push(SourceFilter::parse(raw).map_err(|e| (2, format!("{e}")))?);
    }
    let mut matrix = Matrix::full(corpus.clone(), settings.clone()).narrowed_to(
        &engines,
        &filters,
        &run_args.level,
    );
    if !web_seeds_enabled {
        matrix.cells.retain(|cell| cell.engine != Engine::Plain);
    }
    if matrix.is_empty() {
        return Err((
            2,
            "no cell matches the requested engines, sources, levels, and source switches"
                .to_string(),
        ));
    }
    if log.is_logging() {
        let cells: Vec<String> = matrix.cells.iter().map(|cell| cell.id()).collect();
        log.event(
            "matrix",
            "plan",
            crate::matrix::plan_event_fields_public(
                &corpus,
                &settings,
                run_args.timeout,
                peers_enabled,
                web_seeds_enabled,
                &cells,
            ),
        );
    }

    let mut lines: Vec<String> = Vec::new();
    if run_args.dry_run {
        lines.push(format!("{} — {}", corpus.label, corpus.summary()));
        for cell in &matrix.cells {
            lines.push(format!("{cell}"));
        }
        handle.update(|info| info.lines.extend(lines.clone()));
        return Ok((
            0,
            json!({
                "dry_run": true,
                "cells": matrix.cells.iter().map(|cell| cell.id()).collect::<Vec<_>>(),
                "lines": lines,
            }),
        ));
    }

    lines.push(format!("{} — {}", corpus.label, corpus.summary()));
    lines.push(format!(
        "{} cells x {} round(s), work dir {}",
        matrix.len(),
        settings.rounds,
        work.display()
    ));
    handle.update(|info| info.lines.extend(lines.clone()));

    let cancel = handle.flag.clone();
    let mut outcomes: Vec<RunOutcome> = Vec::new();
    for round in 0..settings.rounds {
        for cell in &matrix.cells {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            let outcome = crate::matrix::run_cell_public(
                &shared.cli,
                &corpus,
                &settings,
                *cell,
                round,
                cancel.clone(),
            );
            let line = match outcome.mib_per_second() {
                Some(speed) => format!(
                    "  {:<18} {:>12}  {:>6.1}s  {}/{} files",
                    cell.id(),
                    nodestone_matrix::report::human_rate(speed),
                    outcome.elapsed.as_secs_f64(),
                    outcome.files_ok,
                    outcome.files_total
                ),
                None => format!(
                    "  {:<18} failed after {:.1}s: {}",
                    cell.id(),
                    outcome.elapsed.as_secs_f64(),
                    outcome.error.as_deref().unwrap_or("unknown")
                ),
            };
            handle.update(|info| info.lines.push(line.clone()));
            handle.update(|info| {
                info.progress = Some(ProgressInfo {
                    phase: "matrix".to_string(),
                    line: line.clone(),
                    ..info.progress.clone().unwrap_or_default()
                });
            });
            handle.publish_progress(shared);
            outcomes.push(outcome);
        }
    }

    let report = Report::from_outcomes(&corpus, &settings, outcomes);
    if let Some(path) = &run_args.out {
        let text = if path.extension().is_some_and(|e| e == "json") {
            report.to_json()
        } else {
            format!("{}\n\n{}", report.table(), report.speedups())
        };
        std::fs::write(path, text)
            .map_err(|e| (1, MatrixError::io(path.display(), e).to_string()))?;
        lines.push(format!("wrote {}", path.display()));
    }
    let json_text = report.to_json();
    let table = report.table();
    let speedups = report.speedups();
    lines.push(table.clone());
    lines.push(speedups.clone());
    handle.update(|info| info.lines.extend([table, speedups]));
    let local_running = cancel.load(Ordering::SeqCst);
    if local_running {
        return Err((TASK_CANCELLED_CODE, "matrix task was cancelled".to_string()));
    }
    Ok((
        0,
        json!({
            "json": json_text,
            "lines": lines,
            "dry_run": false,
        }),
    ))
}

/// A client's last event stream went away: cancel its unfinished tasks. Its
/// changes to seeds or settings stay, as the protocol says.
pub fn cancel_client_tasks(shared: &Arc<Shared>, client: &str) {
    let core = shared.lock();
    for task in &core.tasks {
        let info = task.snapshot();
        if crate::proto::task_terminal(&info.status) {
            continue;
        }
        if info.client.as_deref() == Some(client) {
            task.cancel.cancel();
        }
    }
}
