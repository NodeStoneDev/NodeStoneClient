//! Persistent daemon/seeder state.
//!
//! The SDK keeps seeding torrents only in memory and does not reload them on
//! restart, so the daemon owns the durable record of what should be seeded and
//! re-seeds it at startup. State is a small JSON document next to the config.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One torrent the daemon should keep seeded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedEntry {
    /// v2 info-hash (64 hex).
    pub torrenthash: String,
    /// Display name, e.g. `minecraft-1.21-full`.
    pub name: String,
    /// Local path of the `.torrent` file used to (re)add it.
    pub torrent_file: String,
    /// Directory holding the payload (`content_path` for seeding).
    pub content_path: String,
    /// When this entry was first added (RFC 3339-ish Unix seconds).
    pub added_unix: i64,
    /// Whether the operator wants it actively served.
    pub enabled: bool,
}

/// Durable daemon state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DaemonState {
    /// Torrents to keep seeded.
    #[serde(default)]
    pub seeds: Vec<SeedEntry>,
    /// The manifest revision last observed, for auto-update diffing.
    #[serde(default)]
    pub last_revision: i64,
    /// Torrent hashes last seen in the manifest, for change detection.
    #[serde(default)]
    pub known_hashes: Vec<String>,
}

impl DaemonState {
    /// Load state from `path`, returning defaults if the file is absent.
    pub fn load(path: &Path) -> std::io::Result<DaemonState> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("state file {} is not valid JSON: {e}", path.display()),
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DaemonState::default()),
            Err(e) => Err(e),
        }
    }

    /// Persist state to `path` atomically (write temp, then rename).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = tmp_sibling(path);
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Insert or update a seed entry (matched by info-hash).
    pub fn upsert(&mut self, entry: SeedEntry) {
        if let Some(existing) = self
            .seeds
            .iter_mut()
            .find(|e| e.torrenthash == entry.torrenthash)
        {
            *existing = entry;
        } else {
            self.seeds.push(entry);
        }
    }

    /// Remove a seed entry by hash; returns whether it existed.
    pub fn remove(&mut self, torrenthash: &str) -> bool {
        let before = self.seeds.len();
        self.seeds.retain(|e| e.torrenthash != torrenthash);
        self.seeds.len() != before
    }

    /// The enabled seed entries.
    pub fn enabled(&self) -> impl Iterator<Item = &SeedEntry> {
        self.seeds.iter().filter(|e| e.enabled)
    }
}

fn tmp_sibling(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state.json".to_string());
    name.push_str(".tmp");
    match path.parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

/// Current Unix time in seconds (best effort; 0 only if the clock is pre-epoch).
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
