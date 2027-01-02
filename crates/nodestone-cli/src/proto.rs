// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! Wire types shared by the daemon and its clients (docs/daemon.md §3).

use std::cmp::Ordering;
use std::collections::BTreeMap;

use nodestone_core::{SeedStatus, TorrentListing};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Protocol version reported by `hello`; clients refuse a mismatch.
pub const PROTOCOL: u32 = 1;

/// Error object of an RPC response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: String,
    pub message: String,
}

impl RpcError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new("invalid_argument", message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message)
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new("unavailable", message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }
    pub fn restart_required(message: impl Into<String>) -> Self {
        Self::new("restart_required", message)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    #[serde(default)]
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    #[serde(default)]
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

/// `<data-dir>/run/daemon.json`: how clients find the running daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonFile {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub protocol: u32,
    pub version: String,
    pub started_unix: i64,
}

impl DaemonFile {
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

/// `hello` result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    pub version: String,
    pub pid: u32,
    /// `starting` until the SDK client is open, then `ready`.
    pub state: String,
    pub started_unix: i64,
    pub data_dir: String,
    pub cache_dir: String,
    pub download_dir: String,
    /// Loopback port the HTTP API listens on (also recorded in daemon.json).
    pub port: u16,
    /// Base URL of the embedded web UI (without the token).
    pub webui: String,
}

/// A task's progress line, from the client's point of view.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProgressInfo {
    pub phase: String,
    pub files_done: i32,
    pub files_total: i32,
    pub bytes_done: i64,
    pub bytes_total: i64,
    pub rate: f64,
    pub line: String,
}

pub const TASK_QUEUED: &str = "queued";
pub const TASK_RUNNING: &str = "running";
pub const TASK_DONE: &str = "done";
pub const TASK_FAILED: &str = "failed";
pub const TASK_CANCELLED: &str = "cancelled";

pub fn task_terminal(status: &str) -> bool {
    matches!(status, TASK_DONE | TASK_FAILED | TASK_CANCELLED)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskInfo {
    pub id: u64,
    pub kind: String,
    pub label: String,
    pub status: String,
    #[serde(default)]
    pub progress: Option<ProgressInfo>,
    pub started_unix: i64,
    #[serde(default)]
    pub finished_unix: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub lines: Vec<String>,
    /// Client that submitted the task; `None` for daemon-owned work.
    #[serde(default)]
    pub client: Option<String>,
}

/// A seed in the daemon's seed set, with its live status when available.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedView {
    pub status: SeedStatus,
    /// `manual`, `startup` or `auto-seed:<preset>`.
    pub source: String,
    pub added_unix: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ManifestView {
    pub revision: i64,
    #[serde(default)]
    pub torrents: Vec<TorrentListing>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatsPoint {
    pub t_unix: i64,
    pub up_rate: f64,
    pub down_rate: f64,
    pub num_peers: i32,
    pub uploaded_today: i64,
    pub remaining_daily_upload: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatsView {
    pub current: StatsPoint,
    #[serde(default)]
    pub history: Vec<StatsPoint>,
}

/// One entry of `catalog.json`: a fact about a torrent known locally.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub hash: String,
    pub name: String,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub total_size: i64,
    #[serde(default)]
    pub content_path: String,
    /// `download`, `seed`, `auto-seed` or `scan`.
    pub source: String,
    pub first_seen: i64,
    pub last_seen: i64,
    pub present: bool,
    /// Real file paths (relative to the download dir) when known.
    #[serde(default)]
    pub files: Vec<String>,
}

/// `GET /api/snapshot`: everything a fresh client needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub daemon: Hello,
    pub manifest: ManifestView,
    pub seeds: Vec<SeedView>,
    pub tasks: Vec<TaskInfo>,
    pub settings: Value,
    pub stats: StatsView,
    pub catalog: Vec<CatalogEntry>,
}

/// Parameters of a `download` task (`task.submit{kind:"download"}`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloadParams {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub hash: Option<String>,
    #[serde(default)]
    pub meta_only: bool,
    #[serde(default)]
    pub report: Option<String>,
    #[serde(default)]
    pub web_seed_connections: Option<i32>,
    #[serde(default)]
    pub peers: Option<bool>,
    #[serde(default)]
    pub web_seeds: Option<bool>,
    /// `--log` without a path: write under `<data-dir>/logs`.
    #[serde(default)]
    pub log_default: bool,
    /// `--log=FILE`.
    #[serde(default)]
    pub log_path: Option<String>,
    /// Internal: seed this torrent after a successful download.
    #[serde(default)]
    pub seed_after: bool,
    /// `seed` or `auto-seed:<preset>`, recorded with the seed and catalog.
    #[serde(default)]
    pub seed_source: Option<String>,
    /// Display label override.
    #[serde(default)]
    pub label: Option<String>,
}

/// Parameters of a `matrix` task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixTaskParams {
    pub work_dir: String,
    pub run: crate::cli::MatrixRunArgs,
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingSettings {
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UploadPolicySettings {
    pub seed_on_metered: bool,
    pub upload_while_downloading: bool,
    pub detect_network_cost: bool,
}

impl Default for UploadPolicySettings {
    fn default() -> Self {
        Self {
            seed_on_metered: false,
            upload_while_downloading: true,
            detect_network_cost: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct UploadSettings {
    /// Bytes per second; 0 is unlimited.
    pub rate_limit: i64,
    /// Bytes per UTC day; 0 is unlimited.
    pub daily_limit: i64,
    pub policy: UploadPolicySettings,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkSettings {
    pub download_rate_limit: i64,
    pub peers_enabled: bool,
    pub web_seeds_enabled: bool,
    pub trackers_enabled: bool,
    pub max_web_seed_connections: i32,
    pub max_parallel_torrents: i32,
    pub dht: bool,
    pub lsd: bool,
    pub stall_timeout_seconds: i32,
}

impl Default for NetworkSettings {
    fn default() -> Self {
        Self {
            download_rate_limit: 0,
            peers_enabled: true,
            web_seeds_enabled: true,
            trackers_enabled: true,
            max_web_seed_connections: 64,
            max_parallel_torrents: 8,
            dht: true,
            lsd: false,
            stall_timeout_seconds: 30,
        }
    }
}

/// The hot-applicable settings (`settings.get` -> `settings`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HotSettings {
    pub logging: LoggingSettings,
    pub upload: UploadSettings,
    pub network: NetworkSettings,
}

/// One auto-seed rule (docs/daemon.md §6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoSeedPreset {
    pub namespace: String,
    pub stable_only: bool,
    /// Cap on the summed size of the window; 0 means no cap.
    pub max_total_bytes: i64,
    pub auto_download: bool,
    pub auto_delete: bool,
}

impl Default for AutoSeedPreset {
    fn default() -> Self {
        Self {
            namespace: "minecraft".to_string(),
            stable_only: true,
            max_total_bytes: 429_496_729_600,
            auto_download: true,
            auto_delete: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoSeedSettings {
    pub presets: BTreeMap<String, AutoSeedPreset>,
    /// Presets evaluated by the daemon right now.
    pub active: Vec<String>,
}

fn default_presets() -> BTreeMap<String, AutoSeedPreset> {
    let mut map = BTreeMap::new();
    map.insert("default".to_string(), AutoSeedPreset::default());
    map
}

impl Default for AutoSeedSettings {
    fn default() -> Self {
        Self {
            presets: default_presets(),
            active: Vec::new(),
        }
    }
}

/// The full contents of `settings.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsDoc {
    pub logging: LoggingSettings,
    pub upload: UploadSettings,
    pub network: NetworkSettings,
    pub auto_seed: AutoSeedSettings,
}

// Keep `yes()` referenced for defaults documented as "true" in older files.
#[allow(dead_code)]
fn _defaults_marker() -> bool {
    yes()
}

// ---------------------------------------------------------------------------
// Auto-seed version selection (pure helpers, unit-tested)
// ---------------------------------------------------------------------------

/// Name prefix a namespace's listings use: `minecraft-*`, and for
/// `modloader_<x>` the listings are named `<x>-*`.
pub fn namespace_prefix(namespace: &str) -> String {
    namespace
        .strip_prefix("modloader_")
        .unwrap_or(namespace)
        .to_string()
}

/// The version segment of a listing name: `<prefix>-<version>-release` for
/// current Minecraft seeds, the legacy `<prefix>-<version>-full`, or
/// `<prefix>-<mc version>-<loader version>` for modloader seeds. Anything
/// else after the prefix (snapshots, legacy quarters) is returned as is, so
/// `is_stable_version` can reject it.
pub fn version_of<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = name.strip_prefix(prefix)?.strip_prefix('-')?;
    let version = rest
        .strip_suffix("-release")
        .or_else(|| rest.strip_suffix("-full"))
        .unwrap_or(rest);
    if version.is_empty() {
        None
    } else {
        Some(version)
    }
}

/// A stable version: numeric dot-separated components, optionally a second
/// numeric group after a dash for modloader seeds (`<mc>-<loader>`).
/// Pre-releases, snapshots and legacy quarters contain letters and fail.
pub fn is_stable_version(version: &str) -> bool {
    !version.is_empty()
        && version
            .split('-')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn numeric_parts(version: &str) -> Vec<u64> {
    version
        .split(['.', '-'])
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

/// Orders version strings: numeric components first, then the raw string.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    numeric_parts(a)
        .cmp(&numeric_parts(b))
        .then_with(|| a.cmp(b))
}

/// Picks the auto-seed window for one preset: the newest matching torrents
/// whose summed size fits `max_total_bytes` (0 means no cap).
pub fn select_window<'a>(
    listings: &'a [TorrentListing],
    preset: &AutoSeedPreset,
    size_of: impl Fn(&TorrentListing) -> i64,
) -> Vec<&'a TorrentListing> {
    let prefix = namespace_prefix(&preset.namespace);
    let mut candidates: Vec<(&TorrentListing, &str)> = listings
        .iter()
        .filter(|listing| listing.namespace == preset.namespace)
        .filter(|listing| listing.delivery_kind != "raw_file")
        .filter_map(|listing| version_of(&listing.name, &prefix).map(|version| (listing, version)))
        .filter(|(_, version)| !preset.stable_only || is_stable_version(version))
        .collect();
    candidates
        .sort_by(|(a, av), (b, bv)| compare_versions(bv, av).then_with(|| b.name.cmp(&a.name)));
    let mut window = Vec::new();
    let mut total = 0i64;
    for (listing, _) in candidates {
        let size = size_of(listing).max(0);
        if preset.max_total_bytes > 0 && total.saturating_add(size) > preset.max_total_bytes {
            break;
        }
        total = total.saturating_add(size);
        window.push(listing);
    }
    window
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(name: &str, kind: &str) -> TorrentListing {
        TorrentListing {
            namespace: "minecraft".to_string(),
            torrenthash: "0".repeat(64),
            name: name.to_string(),
            delivery_kind: kind.to_string(),
            torrent_url: None,
            magnet: None,
            total_size: -1,
        }
    }

    fn in_namespace(mut listing: TorrentListing, namespace: &str) -> TorrentListing {
        listing.namespace = namespace.to_string();
        listing
    }

    #[test]
    fn stable_window_is_newest_first_and_caps_bytes() {
        let listings = vec![
            listing("minecraft-1.9-full", "url"),
            listing("minecraft-1.10-full", "url"),
            listing("minecraft-1.21.4-full", "url"),
            listing("minecraft-1.21.4-pre1-full", "url"),
            listing("minecraft-1.20-full", "raw_file"),
            listing("fabric-1.21-full", "url"),
        ];
        let mut preset = AutoSeedPreset::default();
        let all = select_window(&listings, &preset, |_| 100);
        let names: Vec<&str> = all.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "minecraft-1.21.4-full",
                "minecraft-1.10-full",
                "minecraft-1.9-full"
            ]
        );
        preset.max_total_bytes = 200;
        let capped = select_window(&listings, &preset, |_| 100);
        let names: Vec<&str> = capped.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["minecraft-1.21.4-full", "minecraft-1.10-full"]);
        preset.max_total_bytes = 0;
        preset.stable_only = false;
        let all_versions = select_window(&listings, &preset, |_| 100);
        let names: Vec<&str> = all_versions.iter().map(|l| l.name.as_str()).collect();
        assert!(names.contains(&"minecraft-1.21.4-pre1-full"));
        assert!(names.contains(&"minecraft-1.21.4-full"));
        assert!(names.contains(&"minecraft-1.9-full"));
        assert_eq!(names.len(), 4);
    }

    #[test]
    fn modloader_namespace_maps_to_loader_prefix() {
        assert_eq!(namespace_prefix("modloader_fabric"), "fabric");
        assert_eq!(namespace_prefix("minecraft"), "minecraft");
        assert_eq!(version_of("fabric-0.16.0-full", "fabric"), Some("0.16.0"));
        assert_eq!(
            version_of("fabric-0.16.0-beta-full", "fabric"),
            Some("0.16.0-beta")
        );
        assert!(!is_stable_version("0.16.0-beta"));
        assert!(is_stable_version("1.21.4"));
        let preset = AutoSeedPreset {
            namespace: "modloader_fabric".into(),
            ..AutoSeedPreset::default()
        };
        let listings = vec![
            listing("minecraft-1.21.4-release", "url"),
            in_namespace(listing("fabric-1.21.4-0.20.1", "url"), "modloader_fabric"),
            in_namespace(
                listing("fabric-1.21.4-0.20.2-beta", "url"),
                "modloader_fabric",
            ),
        ];
        let window = select_window(&listings, &preset, |_| 1);
        assert_eq!(window.len(), 1);
        assert_eq!(window[0].name, "fabric-1.21.4-0.20.1");
    }

    #[test]
    fn release_names_select_and_snapshots_are_not_stable() {
        // Names as the real compass manifests publish them.
        let listings = vec![
            listing("minecraft-1.0-release", "url"),
            listing("minecraft-26.4-release", "url"),
            listing("minecraft-26.3-release", "url"),
            listing("minecraft-snapshots-2026Q4", "url"),
            listing("minecraft-legacy-2009Q2", "url"),
            listing("minecraft-1.21.4-pre1", "url"),
        ];
        let mut preset = AutoSeedPreset::default();
        let window = select_window(&listings, &preset, |_| 100);
        let names: Vec<&str> = window.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "minecraft-26.4-release",
                "minecraft-26.3-release",
                "minecraft-1.0-release"
            ]
        );
        preset.stable_only = false;
        preset.max_total_bytes = 0;
        let all = select_window(&listings, &preset, |_| 100);
        let names: Vec<&str> = all.iter().map(|l| l.name.as_str()).collect();
        assert!(names.contains(&"minecraft-snapshots-2026Q4"));
        assert!(names.contains(&"minecraft-legacy-2009Q2"));
        assert!(names.contains(&"minecraft-1.21.4-pre1"));
        assert_eq!(names.len(), 6);
    }

    #[test]
    fn modloader_real_names_order_by_minecraft_version() {
        let listings = vec![
            in_namespace(listing("fabric-1.21-0.20.1", "url"), "modloader_fabric"),
            in_namespace(listing("fabric-1.21.10-0.20.1", "url"), "modloader_fabric"),
            in_namespace(listing("fabric-26.4.1-0.20.1", "url"), "modloader_fabric"),
            in_namespace(listing("fabric-26.4-0.20.1", "url"), "modloader_fabric"),
            in_namespace(
                listing("neoforge-26.4.1-26.4.1.11-beta", "url"),
                "modloader_neoforge",
            ),
            in_namespace(
                listing("neoforge-26.3-26.3.0.122", "url"),
                "modloader_neoforge",
            ),
            listing("minecraft-26.4-release", "url"),
        ];
        let preset = AutoSeedPreset {
            namespace: "modloader_fabric".into(),
            ..AutoSeedPreset::default()
        };
        let window = select_window(&listings, &preset, |_| 1);
        let names: Vec<&str> = window.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "fabric-26.4.1-0.20.1",
                "fabric-26.4-0.20.1",
                "fabric-1.21.10-0.20.1",
                "fabric-1.21-0.20.1"
            ]
        );
        let neoforge = AutoSeedPreset {
            namespace: "modloader_neoforge".into(),
            ..AutoSeedPreset::default()
        };
        let window = select_window(&listings, &neoforge, |_| 1);
        let names: Vec<&str> = window.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["neoforge-26.3-26.3.0.122"]);
    }

    #[test]
    fn preset_and_settings_round_trip_with_defaults() {
        let doc: SettingsDoc = serde_json::from_str("{}").expect("defaults");
        assert_eq!(doc, SettingsDoc::default());
        assert!(doc.auto_seed.presets.contains_key("default"));
        assert!(doc.auto_seed.active.is_empty());
        let partial: SettingsDoc = serde_json::from_str(
            r#"{"logging":{"enabled":true},"auto_seed":{"active":["default"]}}"#,
        )
        .expect("partial");
        assert!(partial.logging.enabled);
        assert_eq!(partial.network.max_web_seed_connections, 64);
        assert_eq!(partial.auto_seed.active, vec!["default".to_string()]);
        let bad = serde_json::from_str::<HotSettings>(r#"{"network":{"bogus":1}}"#);
        assert!(bad.is_err());
    }
}
