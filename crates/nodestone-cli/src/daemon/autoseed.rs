// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! auto-seed: pick a window of torrents per active preset and keep them
//! seeded, downloading what is missing and rotating out what leaves the window.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use nodestone_core::{Client, TorrentListing};
use serde_json::json;

use super::{seeds, Shared};
use crate::proto::{AutoSeedPreset, CatalogEntry, DownloadParams};
use crate::state::now_unix;

fn source_prefix(preset: &str) -> String {
    format!("auto-seed:{preset}")
}

/// Resolves one catalog `rel_path` under `content_path`, refusing any path
/// that is absolute or walks upwards.
fn catalog_file_path(content_path: &std::path::Path, rel_path: &str) -> Option<std::path::PathBuf> {
    if rel_path.is_empty() {
        return None;
    }
    let mut path = content_path.to_path_buf();
    for segment in rel_path.split(['/', '\\']) {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        path.push(segment);
    }
    Some(path)
}

/// Removes directories left empty after deleting a file, stopping at `root`
/// and never touching it.
fn prune_empty_dirs(file: &std::path::Path, root: &std::path::Path) {
    let mut current = file.parent();
    while let Some(directory) = current {
        if directory == root || !directory.starts_with(root) {
            break;
        }
        if std::fs::remove_dir(directory).is_err() {
            break;
        }
        current = directory.parent();
    }
}

/// Payload size for a listing, resolved through the catalog, the size cache,
/// or (last resort) the torrent metadata. Unknown sizes count as 0 so a
/// preset with a cap never removes a torrent just because metadata was slow.
fn size_of(shared: &Arc<Shared>, client: &Client, listing: &TorrentListing) -> i64 {
    let hash = listing.torrenthash.to_ascii_lowercase();
    if let Some(size) = shared
        .size_cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&hash)
        .copied()
    {
        return size;
    }
    if let Some(entry) = shared.lock().catalog.get(&hash) {
        if entry.total_size > 0 {
            return entry.total_size;
        }
    }
    match client.get_torrent(&hash) {
        Ok(delivery) => {
            let size: i64 = delivery
                .meta
                .real_files()
                .map(|file| file.size.max(0))
                .sum();
            shared
                .size_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(hash, size);
            size
        }
        Err(_) => 0,
    }
}

/// Registers torrents whose top-level download directory already exists.
/// Only records facts; it never starts a seed.
pub fn scan_catalog(shared: &Arc<Shared>, client: &Client) {
    let listings = shared.lock().manifest.torrents.clone();
    if listings.is_empty() {
        return;
    }
    let names: HashMap<String, &TorrentListing> =
        listings.iter().map(|l| (l.name.clone(), l)).collect();
    let entries = match std::fs::read_dir(&shared.download_dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    let mut found: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if names.contains_key(name) {
            found.push((name.to_string(), path));
        }
    }
    if found.is_empty() {
        return;
    }
    for (name, _path) in found {
        let listing = names[&name];
        let hash = listing.torrenthash.to_ascii_lowercase();
        let complete = client
            .plan_seed(&hash)
            .map(|plan| plan.complete())
            .unwrap_or(false);
        let mut core = shared.lock();
        let now = now_unix();
        let entry = core
            .catalog
            .entry(hash.clone())
            .or_insert_with(|| CatalogEntry {
                hash: hash.clone(),
                name: name.clone(),
                namespace: None,
                total_size: 0,
                content_path: shared.download_dir.to_string_lossy().into_owned(),
                source: "scan".to_string(),
                first_seen: now,
                last_seen: now,
                present: complete,
                files: Vec::new(),
            });
        entry.last_seen = now;
        entry.present = complete;
        if entry.content_path.is_empty() {
            entry.content_path = shared.download_dir.to_string_lossy().into_owned();
        }
    }
    let catalog = shared.lock().catalog.clone();
    super::save_catalog_file(&shared.catalog_path(), &catalog);
}

/// Runs one evaluation pass over every active preset.
pub fn evaluate(shared: &Arc<Shared>, client: &Client) {
    let _gate = shared.client_gate();
    evaluate_locked(shared, client);
}

/// [`evaluate`] for callers that already hold [`Shared::client_gate`].
pub(super) fn evaluate_locked(shared: &Arc<Shared>, client: &Client) {
    let (active, presets, exclude, manifest) = {
        let core = shared.lock();
        let active = core.settings.auto_seed.active.clone();
        let presets = core.settings.auto_seed.presets.clone();
        let exclude = core.exclude.clone();
        let manifest = core.manifest.torrents.clone();
        (active, presets, exclude, manifest)
    };
    if active.is_empty() || manifest.is_empty() {
        return;
    }
    let mut wanted: HashMap<String, (String, &TorrentListing)> = HashMap::new();
    let mut presets_by_source: HashMap<String, AutoSeedPreset> = HashMap::new();
    for name in &active {
        let Some(preset) = presets.get(name) else {
            continue;
        };
        let window = crate::proto::select_window(&manifest, preset, |listing| {
            size_of(shared, client, listing)
        });
        let source = source_prefix(name);
        for listing in window {
            let hash = listing.torrenthash.to_ascii_lowercase();
            if exclude.contains(&hash) {
                continue;
            }
            wanted.entry(hash).or_insert((source.clone(), listing));
        }
        presets_by_source.insert(source, preset.clone());
    }

    // 1. Retire auto-seeded torrents that left every active window.
    let evicted: Vec<(String, String)> = {
        let core = shared.lock();
        core.seeds
            .iter()
            .filter(|(hash, seed)| {
                seed.source.starts_with("auto-seed") && !wanted.contains_key(*hash)
            })
            .map(|(hash, seed)| (hash.clone(), seed.source.clone()))
            .collect()
    };
    for (hash, _source) in &evicted {
        let _ = client.stop_seed(hash);
        let mut core = shared.lock();
        core.seeds.remove(hash);
    }
    if !evicted.is_empty() {
        let views = {
            let core = shared.lock();
            Shared::seed_views(&core)
        };
        shared.bus.publish("seed.status", json!({"seeds": views}));
    }

    // 2. Bring new window members in.
    for (hash, (source, listing)) in &wanted {
        let already_seeded = shared.lock().seeds.contains_key(hash);
        if already_seeded {
            continue;
        }
        let preset = presets_by_source.get(source).cloned().unwrap_or_default();
        let present = {
            let core = shared.lock();
            core.catalog.get(hash).is_some_and(|entry| entry.present)
        };
        let complete = present
            && client
                .plan_seed(hash)
                .map(|plan| plan.complete())
                .unwrap_or(false);
        if complete {
            if let Ok(delivery) = client.get_torrent(hash) {
                let _ = seeds::seed_now_locked(shared, client, &delivery.meta, source);
            }
            continue;
        }
        if !preset.auto_download {
            continue;
        }
        // Skip when a download for this torrent is already active.
        let busy = shared.lock().tasks.iter().any(|task| {
            !task.is_terminal() && task.resource.as_deref() == Some(&format!("download:{hash}"))
        });
        if busy {
            continue;
        }
        let params = DownloadParams {
            hash: Some(hash.clone()),
            seed_after: true,
            seed_source: Some(source.clone()),
            label: Some(listing.name.clone()),
            ..DownloadParams::default()
        };
        let _ = super::tasks::submit(
            shared,
            None,
            "download",
            serde_json::to_value(params).unwrap_or(serde_json::Value::Null),
        );
    }

    // 3. auto_delete for presets that ask for it: only torrents that
    //    auto-seed itself downloaded, never manually seeded or kept entries.
    let delete_sources: HashSet<String> = presets_by_source
        .iter()
        .filter(|(_, preset)| preset.auto_delete)
        .map(|(source, _)| source.clone())
        .collect();
    if delete_sources.is_empty() {
        return;
    }
    for (hash, _source) in &evicted {
        let files = {
            let core = shared.lock();
            match core.catalog.get(hash) {
                Some(entry) if entry.source == "auto-seed" && entry.present => {
                    let root = std::path::PathBuf::from(&entry.content_path);
                    Some(
                        entry
                            .files
                            .iter()
                            .filter_map(|rel_path| catalog_file_path(&root, rel_path))
                            // Refuse to touch anything outside the download directory.
                            .filter(|path| path.starts_with(&shared.download_dir))
                            .collect::<Vec<_>>(),
                    )
                }
                _ => None,
            }
        };
        let Some(files) = files else {
            continue;
        };
        if files.is_empty() {
            continue;
        }
        let mut removed = 0usize;
        let mut failures = 0usize;
        for path in &files {
            match std::fs::remove_file(path) {
                Ok(()) => {
                    removed += 1;
                    prune_empty_dirs(path, &shared.download_dir);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    removed += 1;
                }
                Err(error) => {
                    failures += 1;
                    eprintln!("auto-seed: cannot remove {}: {error}", path.display());
                }
            }
        }
        if failures > 0 {
            eprintln!(
                "auto-seed: kept {hash} in the catalog, {failures} file(s) could not be removed"
            );
            continue;
        }
        {
            let mut core = shared.lock();
            if let Some(entry) = core.catalog.get_mut(hash) {
                entry.present = false;
                entry.last_seen = now_unix();
            }
            let catalog = core.catalog.clone();
            drop(core);
            super::save_catalog_file(&shared.catalog_path(), &catalog);
        }
        eprintln!("auto-seed: removed {removed} file(s) of evicted torrent {hash}");
    }
}
