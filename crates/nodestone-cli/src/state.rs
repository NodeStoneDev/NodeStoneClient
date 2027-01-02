//! Small shared state types.

use serde::{Deserialize, Serialize};

/// One seeded torrent, as shown in the TUI (the daemon's `seed.list` view).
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
    /// When this entry was first added (Unix seconds).
    pub added_unix: i64,
    /// Whether the operator wants it actively served.
    pub enabled: bool,
}

/// Current Unix time in seconds (best effort; 0 only if the clock is pre-epoch).
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
