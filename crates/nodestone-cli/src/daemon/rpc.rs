// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! The RPC method table (docs/daemon.md §3).

use std::sync::Arc;

use nodestone_core::{Client, TorrentListing};
use nodestone_matrix::corpus::{Corpus, CorpusFile};
use nodestone_matrix::source::SourceFilter;
use serde_json::{json, Value};

use super::{sdk_error, seeds, Shared};
use crate::proto::RpcError;

/// Dispatches one RPC. Runs on a blocking thread.
pub fn call(
    shared: &Arc<Shared>,
    client_id: Option<&str>,
    method: &str,
    params: Value,
) -> std::result::Result<Value, RpcError> {
    match method {
        "hello" => Ok(serde_json::to_value(shared.hello()).unwrap_or(Value::Null)),
        "status" => Ok(serde_json::to_value(shared.snapshot()).unwrap_or(Value::Null)),
        "shutdown" => {
            super::request_shutdown(shared);
            Ok(json!({"stopping": true}))
        }
        "reload" => reload(shared),
        "manifest.list" => manifest_list(shared, &params),
        "manifest.refresh" => super::tasks::submit(shared, client_id, "refresh", json!({})),
        "torrent.detail" => torrent_detail(shared, &params),
        "task.submit" => {
            let kind = params
                .get("kind")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::invalid_argument("task.submit needs `kind`"))?;
            let inner = params.get("params").cloned().unwrap_or(json!({}));
            super::tasks::submit(shared, client_id, kind, inner)
        }
        "task.list" => {
            let core = shared.lock();
            Ok(serde_json::to_value(Shared::task_list(&core)).unwrap_or(Value::Null))
        }
        "task.get" => {
            let id = require_id(&params)?;
            let core = shared.lock();
            let task = core.tasks.iter().find(|task| task.id == id);
            match task {
                Some(task) => Ok(serde_json::to_value(task.snapshot()).unwrap_or(Value::Null)),
                None => Err(RpcError::not_found(format!("no task {id}"))),
            }
        }
        "task.cancel" => task_cancel(shared, &params),
        "seed.list" => {
            let core = shared.lock();
            Ok(json!({"seeds": Shared::seed_views(&core)}))
        }
        "seed.add" => {
            let target = params
                .get("name_or_hash")
                .and_then(Value::as_str)
                .unwrap_or_default();
            seeds::seed_add(shared, target, "seed")
        }
        "seed.remove" => {
            let hash = params
                .get("hash")
                .or_else(|| params.get("name_or_hash"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            seeds::seed_remove(shared, hash)
        }
        "seed.pause" => {
            let hash = params
                .get("hash")
                .and_then(Value::as_str)
                .unwrap_or_default();
            seeds::seed_pause(shared, hash)
        }
        "seed.resume" => {
            let hash = params
                .get("hash")
                .and_then(Value::as_str)
                .unwrap_or_default();
            seeds::seed_resume(shared, hash)
        }
        "catalog.list" => {
            let core = shared.lock();
            Ok(json!({"catalog": core.catalog.values().cloned().collect::<Vec<_>>()}))
        }
        "settings.get" => {
            let core = shared.lock();
            Ok(shared.settings_view(&core))
        }
        "settings.patch" => settings_patch(shared, &params),
        "stats.get" => {
            let core = shared.lock();
            Ok(serde_json::to_value(Shared::stats_view(&core)).unwrap_or(Value::Null))
        }
        "autoseed.evaluate" => {
            let client = shared.client()?;
            super::autoseed::evaluate(shared, &client);
            Ok(json!({"evaluated": true}))
        }
        "autoseed.presets" => {
            let core = shared.lock();
            Ok(shared.settings_view(&core)["auto_seed"].clone())
        }
        "matrix.corpus" => matrix_corpus(shared, &params),
        other => Err(RpcError::new(
            "unknown_method",
            format!("unknown method `{other}`"),
        )),
    }
}

fn require_id(params: &Value) -> std::result::Result<u64, RpcError> {
    params
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_argument("this method needs a numeric `id`"))
}

fn task_cancel(shared: &Arc<Shared>, params: &Value) -> std::result::Result<Value, RpcError> {
    let id = require_id(params)?;
    let core = shared.lock();
    let task = core
        .tasks
        .iter()
        .find(|task| task.id == id)
        .ok_or_else(|| RpcError::not_found(format!("no task {id}")))?;
    if task.is_terminal() {
        return Ok(json!({"id": id, "status": task.snapshot().status}));
    }
    task.cancel.cancel();
    Ok(json!({"id": id, "cancelling": true}))
}

fn reload(shared: &Arc<Shared>) -> std::result::Result<Value, RpcError> {
    let path = crate::settings::settings_path();
    let doc = crate::settings::load_doc(&path).map_err(RpcError::internal)?;
    let hot = crate::proto::HotSettings {
        logging: doc.logging.clone(),
        upload: doc.upload.clone(),
        network: doc.network.clone(),
    };
    if let Ok(client) = shared.client() {
        super::apply_hot(&client, &hot).map_err(RpcError::internal)?;
    }
    let mut core = shared.lock();
    core.settings.logging = doc.logging;
    core.settings.upload = doc.upload;
    core.settings.network = doc.network;
    core.settings.auto_seed = doc.auto_seed;
    Ok(json!({"reloaded": true}))
}

fn settings_patch(shared: &Arc<Shared>, params: &Value) -> std::result::Result<Value, RpcError> {
    let patch = if let Some(inner) = params.get("patch") {
        inner.clone()
    } else {
        params.clone()
    };
    if patch.is_null()
        || patch
            .as_object()
            .map(|object| object.is_empty())
            .unwrap_or(false)
    {
        return Err(RpcError::invalid_argument(
            "settings.patch needs a patch object",
        ));
    }
    // Read-only daemon fields in the patch are the common mistake; name them.
    if let Some(daemon) = patch.get("daemon") {
        let _ = daemon;
        return Err(RpcError::restart_required(
            "daemon fields (directories, proxy, providers, trackers, listen ports) are fixed at startup; restart the daemon to change them",
        ));
    }
    if patch
        .get("auto_seed")
        .and_then(|v| v.get("presets"))
        .is_some()
    {
        // Presets are merged by settings::apply_patch below.
    }
    let path = crate::settings::settings_path();
    let current = crate::settings::load_doc(&path).map_err(RpcError::internal)?;
    let next = crate::settings::apply_patch(&current, &patch)?;
    let hot = crate::proto::HotSettings {
        logging: next.logging.clone(),
        upload: next.upload.clone(),
        network: next.network.clone(),
    };
    if let Ok(client) = shared.client() {
        super::apply_hot(&client, &hot).map_err(RpcError::internal)?;
    }
    crate::settings::save_doc(&path, &next).map_err(RpcError::internal)?;
    let active_changed = {
        let core = shared.lock();
        core.settings.auto_seed.active != next.auto_seed.active
    };
    {
        let mut core = shared.lock();
        core.settings = next;
    }
    if active_changed {
        if let Ok(client) = shared.client() {
            super::autoseed::evaluate(shared, &client);
        }
    }
    let core = shared.lock();
    Ok(shared.settings_view(&core))
}

fn manifest_list(shared: &Arc<Shared>, params: &Value) -> std::result::Result<Value, RpcError> {
    let refresh = params
        .get("refresh")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let client = shared.client()?;
    if refresh || shared.lock().manifest.revision < 0 {
        super::refresh_now(shared, &client).map_err(sdk_error)?;
    }
    let core = shared.lock();
    Ok(serde_json::to_value(core.manifest.clone()).unwrap_or(Value::Null))
}

fn torrent_detail(shared: &Arc<Shared>, params: &Value) -> std::result::Result<Value, RpcError> {
    let wanted = params
        .get("hash_or_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if wanted.is_empty() {
        return Err(RpcError::invalid_argument(
            "torrent.detail needs hash_or_name",
        ));
    }
    let client = shared.client()?;
    let hash = resolve_listing(shared, &client, &wanted)?;
    let delivery = client.get_torrent(&hash).map_err(sdk_error)?;
    Ok(json!({
        "meta": delivery.meta,
        "local_path": delivery.local_path,
    }))
}

fn resolve_listing(
    shared: &Arc<Shared>,
    client: &Client,
    wanted: &str,
) -> std::result::Result<String, RpcError> {
    let mut listings: Vec<TorrentListing> = shared.lock().manifest.torrents.clone();
    let mut resolved = crate::download::resolve_hash_in(&listings, Some(wanted), None);
    if resolved.is_err() && listings.is_empty() {
        super::refresh_now(shared, client).map_err(sdk_error)?;
        listings = shared.lock().manifest.torrents.clone();
        resolved = crate::download::resolve_hash_in(&listings, Some(wanted), None);
    }
    resolved.map_err(|error| {
        let code = if error.code == nodestone_core::ErrorCode::NotFound {
            "not_found"
        } else {
            "invalid_argument"
        };
        RpcError::new(code, error.message)
    })
}

fn matrix_corpus(shared: &Arc<Shared>, params: &Value) -> std::result::Result<Value, RpcError> {
    let wanted = params
        .get("torrent")
        .or_else(|| params.get("hash"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if wanted.is_empty() {
        return Err(RpcError::invalid_argument("matrix.corpus needs `torrent`"));
    }
    let client = shared.client()?;
    let hash = resolve_listing(shared, &client, &wanted)?;
    let delivery = client.get_torrent(&hash).map_err(sdk_error)?;
    let mut files: Vec<CorpusFile> = Vec::new();
    for file in delivery.meta.real_files() {
        files.push(CorpusFile {
            rel_path: file.rel_path.clone(),
            size: file.size,
            nsfid: file.nsfid.clone(),
            orig_url: file.orig_url.clone(),
        });
    }
    let corpus: Corpus = Corpus::from_resolved(
        delivery.meta.name.clone(),
        delivery.meta.torrenthash.clone(),
        std::path::Path::new(&delivery.meta.torrent_file),
        files,
    )
    .map_err(|error| RpcError::internal(error.to_string()))?
    .with_mirror_sources(client.web_seed_mirror_sources());

    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("{} — {}", corpus.label, corpus.summary()));
    lines.push(format!(
        "schemes: {}",
        corpus.sources.effective_schemes().join(", ")
    ));
    for source in &corpus.sources.mirror_sources {
        let hosts: Vec<&str> = source
            .mirrors
            .host_entries()
            .map(|(host, _)| host)
            .collect();
        lines.push(format!(
            "mirror source  {} rev {}: {}",
            source.vars.namespace(),
            source.vars.revision(),
            if hosts.is_empty() {
                "(no usable mount)".to_string()
            } else {
                hosts.join(", ")
            }
        ));
    }
    if corpus.sources.mirror_sources.is_empty() {
        lines.push("mirror source  (none in the verified manifests)".to_string());
    }
    lines.push(String::new());
    for filter in SourceFilter::ALL {
        lines.push(format!(
            "{:<7} reachable {}, uncovered {}",
            filter.label(),
            corpus.len() - corpus.uncovered(filter),
            corpus.uncovered(filter)
        ));
    }
    lines.push(String::new());
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(20);
    for file in corpus.files.iter().take(limit) {
        lines.push(format!(
            "{:>10}  {}",
            file.size,
            crate::matrix::truncate_public(&file.rel_path, 60)
        ));
        let origins = corpus.sources.origin_urls(&file.rel_path);
        let mirrors = corpus.sources.mirror_urls(&file.rel_path);
        if origins.is_empty() && mirrors.is_empty() {
            lines.push("            (no source URL)".to_string());
        }
        for origin in origins {
            lines.push(format!("            origin  {origin}"));
        }
        for mirror in mirrors {
            lines.push(format!("            mirror  {mirror}"));
        }
    }
    if corpus.files.len() > limit {
        lines.push(format!("... {} more", corpus.files.len() - limit));
    }
    Ok(json!({
        "files": corpus.files.iter().map(|f| json!({"rel_path": f.rel_path, "size": f.size, "nsfid": f.nsfid})).collect::<Vec<_>>(),
        "lines": lines,
    }))
}
