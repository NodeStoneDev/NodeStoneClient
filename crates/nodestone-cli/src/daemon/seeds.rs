// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! The daemon's seed set: adding, pausing, removing seeds.

use std::sync::Arc;

use nodestone_core::{Client, Result, SeedState, SeedStatus, TorrentListing, TorrentMeta};
use serde_json::{json, Value};

use super::{sdk_error, Shared};
use crate::proto::{CatalogEntry, DownloadParams, RpcError, SeedView};
use crate::state::now_unix;

fn payload_bytes(meta: &TorrentMeta) -> i64 {
    meta.real_files().map(|file| file.size.max(0)).sum()
}

fn initial_status(meta: &TorrentMeta) -> SeedStatus {
    SeedStatus {
        torrenthash: meta.torrenthash.clone(),
        name: meta.name.clone(),
        state: SeedState::Checking,
        progress: 0.0,
        total_size: payload_bytes(meta),
        total_done: 0,
        total_upload: 0,
        total_download: 0,
        upload_rate: 0.0,
        download_rate: 0.0,
        num_peers: 0,
        num_seeds: 0,
        num_complete: 0,
    }
}

/// The content path handed to the SDK: the shared download directory.
pub fn content_path(shared: &Shared) -> String {
    shared.download_dir.to_string_lossy().replace('\\', "/")
}

/// Adds `meta` to the live seed set by starting it in the SDK session and
/// recording it in `core.seeds` and `catalog.json`.
pub fn seed_now(
    shared: &Arc<Shared>,
    client: &Client,
    meta: &TorrentMeta,
    source: &str,
) -> Result<SeedView> {
    let _gate = shared.client_gate();
    seed_now_locked(shared, client, meta, source)
}

/// [`seed_now`] for callers that already hold [`Shared::client_gate`].
pub fn seed_now_locked(
    shared: &Arc<Shared>,
    client: &Client,
    meta: &TorrentMeta,
    source: &str,
) -> Result<SeedView> {
    let content = content_path(shared);
    let seed_hash = client.seed_torrent(&meta.torrent_file, Some(&content))?;
    let hash = seed_hash.to_ascii_lowercase();
    let status = client
        .seed_status_for(&hash)
        .unwrap_or_else(|_| initial_status(meta));
    let now = now_unix();
    let view = {
        let mut core = shared.lock();
        core.seeds.insert(
            hash.clone(),
            super::SeedInfo {
                status: status.clone(),
                source: source.to_string(),
                added_unix: now,
            },
        );
        let mut entry = core
            .catalog
            .get(&hash)
            .cloned()
            .unwrap_or_else(|| CatalogEntry {
                hash: hash.clone(),
                name: meta.name.clone(),
                namespace: None,
                total_size: 0,
                content_path: String::new(),
                source: String::new(),
                first_seen: now,
                last_seen: now,
                present: true,
                files: Vec::new(),
            });
        if entry.first_seen == 0 {
            entry.first_seen = now;
        }
        entry.name = meta.name.clone();
        entry.total_size = payload_bytes(meta);
        entry.content_path = content.clone();
        entry.last_seen = now;
        entry.present = true;
        entry.files = meta
            .real_files()
            .map(|file| file.rel_path.clone())
            .collect();
        // A manual `seed.add` marks the entry as wanted by the user, so the
        // auto-seed rotation must never delete it.
        if source == "seed" || entry.source.is_empty() {
            entry.source = if source == "seed" {
                "seed".to_string()
            } else if source.starts_with("auto-seed") {
                "auto-seed".to_string()
            } else {
                "seed".to_string()
            };
        }
        core.catalog.insert(hash.clone(), entry);
        let catalog = core.catalog.clone();
        let views = Shared::seed_views(&core);
        drop(core);
        save_catalog(&shared.catalog_path(), &catalog);
        shared.bus.publish("seed.status", json!({"seeds": views}));
        SeedView {
            status,
            source: source.to_string(),
            added_unix: now,
        }
    };
    Ok(view)
}

/// Persists the catalog atomically (temp file + rename).
pub fn save_catalog(
    path: &std::path::Path,
    catalog: &std::collections::BTreeMap<String, CatalogEntry>,
) {
    super::save_catalog_file(path, catalog);
}

enum TargetMatch {
    Found(String),
    Ambiguous(usize),
    Missing,
}

fn match_target(listings: &[TorrentListing], target: &str) -> TargetMatch {
    let target = target.trim();
    if target.len() == 64 && target.chars().all(|c| c.is_ascii_hexdigit()) {
        return TargetMatch::Found(target.to_ascii_lowercase());
    }
    if let Some(exact) = listings
        .iter()
        .find(|l| l.name == target || l.torrenthash.eq_ignore_ascii_case(target))
    {
        return TargetMatch::Found(exact.torrenthash.to_ascii_lowercase());
    }
    let prefix = target.to_ascii_lowercase();
    if prefix.len() >= 4 {
        let matches: Vec<&TorrentListing> = listings
            .iter()
            .filter(|l| l.torrenthash.starts_with(&prefix))
            .collect();
        match matches.len() {
            1 => return TargetMatch::Found(matches[0].torrenthash.to_ascii_lowercase()),
            0 => {}
            n => return TargetMatch::Ambiguous(n),
        }
    }
    // Substring on the display name, like the old `resolve_hash`.
    let matches: Vec<&TorrentListing> = listings
        .iter()
        .filter(|l| l.name.contains(target))
        .collect();
    match matches.len() {
        1 => TargetMatch::Found(matches[0].torrenthash.to_ascii_lowercase()),
        0 => TargetMatch::Missing,
        n => TargetMatch::Ambiguous(n),
    }
}

/// `seed.add`: resolve `target`, then seed it if the files are here or submit
/// a download that seeds on completion.
pub fn seed_add(
    shared: &Arc<Shared>,
    target: &str,
    source: &str,
) -> std::result::Result<Value, RpcError> {
    let _gate = shared.client_gate();
    seed_add_locked(shared, target, source)
}

/// [`seed_add`] for callers that already hold [`Shared::client_gate`].
pub fn seed_add_locked(
    shared: &Arc<Shared>,
    target: &str,
    source: &str,
) -> std::result::Result<Value, RpcError> {
    let target = target.trim();
    if target.is_empty() {
        return Err(RpcError::invalid_argument("seed.add needs a name or hash"));
    }
    let client = shared.client()?;
    let mut listings = super::cached_listings(shared);
    let mut found = match_target(&listings, target);
    if matches!(found, TargetMatch::Missing) {
        // The cached manifest may predate the requested name; refresh once.
        super::refresh_now_locked(shared, &client).map_err(sdk_error)?;
        listings = super::cached_listings(shared);
        found = match_target(&listings, target);
    }
    let hash = match found {
        TargetMatch::Found(hash) => hash,
        TargetMatch::Ambiguous(n) => {
            return Err(RpcError::invalid_argument(format!(
                "'{target}' is ambiguous; it matches {n} torrents"
            )))
        }
        TargetMatch::Missing => {
            return Err(RpcError::not_found(format!(
                "no torrent matches '{target}' in the manifest"
            )))
        }
    };
    {
        let core = shared.lock();
        if let Some(seed) = core.seeds.get(&hash) {
            return Ok(json!({
                "hash": hash,
                "name": seed.status.name,
                "state": seed.status.state.as_str(),
                "already": true,
            }));
        }
    }
    let meta = client.get_torrent(&hash).map_err(sdk_error)?.meta;
    if meta.torrent_file.trim().is_empty() {
        return Err(RpcError::unavailable(format!(
            "torrent `{}` has no torrent metadata to seed",
            meta.name
        )));
    }
    let complete = client
        .plan_seed(&hash)
        .map(|plan| plan.complete())
        .unwrap_or(false);
    if complete {
        if source == "seed" {
            shared.lock().exclude.remove(&hash);
        }
        let view = seed_now_locked(shared, &client, &meta, source).map_err(sdk_error)?;
        Ok(json!({
            "hash": hash,
            "name": view.status.name,
            "state": view.status.state.as_str(),
            "already": false,
        }))
    } else {
        let params = DownloadParams {
            hash: Some(hash.clone()),
            seed_after: true,
            seed_source: Some(source.to_string()),
            label: Some(meta.name.clone()),
            ..DownloadParams::default()
        };
        let submitted = super::tasks::submit(
            shared,
            None,
            "download",
            serde_json::to_value(params).unwrap_or(Value::Null),
        )?;
        Ok(json!({
            "hash": hash,
            "name": meta.name,
            "state": "downloading",
            "task": submitted.get("id").cloned().unwrap_or(Value::Null),
        }))
    }
}

fn find_seed(core: &super::Core, target: &str) -> std::result::Result<Option<String>, RpcError> {
    let target = target.trim();
    if core.seeds.contains_key(&target.to_ascii_lowercase()) {
        return Ok(Some(target.to_ascii_lowercase()));
    }
    if let Some((hash, _)) = core.seeds.iter().find(|(_, s)| s.status.name == target) {
        return Ok(Some(hash.clone()));
    }
    let by_prefix: Vec<&String> = core
        .seeds
        .keys()
        .filter(|hash| hash.starts_with(target))
        .collect();
    match by_prefix.as_slice() {
        [one] => Ok(Some((*one).clone())),
        [] => Ok(None),
        many => Err(RpcError::invalid_argument(format!(
            "'{target}' is an ambiguous hash prefix ({} seeds match)",
            many.len()
        ))),
    }
}

/// `seed.remove`: stop serving a seed. The torrent stays in the exclusion set
/// for this process so auto-seed does not add it back.
pub fn seed_remove(shared: &Arc<Shared>, target: &str) -> std::result::Result<Value, RpcError> {
    let client = shared.client()?;
    let (hash, name) = {
        let core = shared.lock();
        match find_seed(&core, target)? {
            Some(hash) => (hash.clone(), core.seeds[&hash].status.name.clone()),
            None => {
                return Err(RpcError::not_found(format!(
                    "no seeded torrent matches '{target}' (see `nodestone status`)"
                )))
            }
        }
    };
    // The SDK reports TorrentUnavailable when nothing is active; removal still
    // proceeds because the seed set is ours to change.
    let _ = client.stop_seed(&hash);
    {
        let mut core = shared.lock();
        core.seeds.remove(&hash);
        core.exclude.insert(hash.clone());
        let views = Shared::seed_views(&core);
        drop(core);
        shared.bus.publish("seed.status", json!({"seeds": views}));
    }
    Ok(json!({"hash": hash, "name": name}))
}

pub fn seed_pause(shared: &Arc<Shared>, hash: &str) -> std::result::Result<Value, RpcError> {
    let client = shared.client()?;
    let hash = hash.trim().to_ascii_lowercase();
    if !shared.lock().seeds.contains_key(&hash) {
        return Err(RpcError::not_found(format!(
            "torrent is not being seeded: {hash}"
        )));
    }
    client.pause_seed(&hash).map_err(sdk_error)?;
    Ok(json!({"hash": hash, "paused": true}))
}

pub fn seed_resume(shared: &Arc<Shared>, hash: &str) -> std::result::Result<Value, RpcError> {
    let client = shared.client()?;
    let hash = hash.trim().to_ascii_lowercase();
    if !shared.lock().seeds.contains_key(&hash) {
        return Err(RpcError::not_found(format!(
            "torrent is not being seeded: {hash}"
        )));
    }
    client.resume_seed(&hash).map_err(sdk_error)?;
    Ok(json!({"hash": hash, "resumed": true}))
}
