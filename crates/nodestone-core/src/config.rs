//! Configuration for a Nodestone [`Client`](crate::Client).

use std::path::PathBuf;

/// A manifest provider: a namespace, the HTTPS endpoints serving its signed
/// manifest, and the minisign public keys that must verify it.
#[derive(Debug, Clone)]
pub struct Provider {
    /// Namespace id, e.g. `"minecraft"`.
    pub namespace: String,
    /// Manifest source URLs, tried in order.
    pub urls: Vec<String>,
    /// Base64 minisign public keys; a manifest is accepted only if one verifies.
    pub keys: Vec<String>,
}

impl Provider {
    /// The canonical Minecraft provider served by the public Compass endpoint.
    pub fn minecraft() -> Self {
        Provider {
            namespace: "minecraft".to_string(),
            urls: vec!["https://compass.nodestone.asxz.one".to_string()],
            keys: vec!["RWSDsxUzF3dwx5sVM6sxlIE1S2HzTJtaOtEOSKQiX6ArWc7u3hcDcaTk".to_string()],
        }
    }
}

/// Which HTTP sources a torrent may use as web seeds.
///
/// A Nodestone torrent maps every file to its origin URL and, through the
/// torrent's `ns-mirrors` metadata, to mirror prefixes serving the same bytes.
/// Pinning the filter is how a caller prefers one delivery path without making
/// the other one unreachable at the network layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SourceFilter {
    /// Origin and mirrors both compete, which is what a normal download wants.
    #[default]
    Both,
    /// Only the mirror prefixes; origin hosts are never contacted.
    MirrorOnly,
    /// Only origin hosts; mirror prefixes are never contacted.
    OriginOnly,
}

impl SourceFilter {
    /// The value the SDK's C ABI expects.
    pub fn as_abi(self) -> i32 {
        match self {
            SourceFilter::Both => 0,
            SourceFilter::MirrorOnly => 1,
            SourceFilter::OriginOnly => 2,
        }
    }

    /// A short label used in reports and logs.
    pub fn label(self) -> &'static str {
        match self {
            SourceFilter::Both => "both",
            SourceFilter::MirrorOnly => "mirror",
            SourceFilter::OriginOnly => "origin",
        }
    }
}

/// Tunables passed to the SDK. Unset fields keep the SDK defaults.
///
/// The three tri-state switches (`enable_dht`, `enable_lsd`, `fail_fast`) default
/// to `None`, meaning "let the SDK decide" (its own default). `Some(true)` forces
/// the feature on and `Some(false)` forces it off.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Enable the DHT for trackerless peer discovery (magnet links).
    pub enable_dht: Option<bool>,
    /// Enable local service discovery (LAN peers).
    pub enable_lsd: Option<bool>,
    /// Stop at the first usable source instead of racing all of them.
    pub fail_fast: Option<bool>,
    /// First port to try for the libtorrent listen socket (0 = SDK default).
    pub listen_port_start: i32,
    /// Last port to try for the libtorrent listen socket (0 = SDK default).
    pub listen_port_end: i32,
    /// Extra trackers appended to every torrent (e.g. the Nodestone tracker).
    pub extra_trackers: Vec<String>,
    /// HTTP user agent for manifest/torrent/webseed requests.
    pub user_agent: Option<String>,
    /// Path to persist the libtorrent session resume data between runs.
    pub session_state_path: Option<PathBuf>,
    /// Optional client id string forwarded to the SDK.
    pub client_id: Option<String>,
    /// Max concurrent HTTP web-seed connections per torrent (0 = SDK default).
    ///
    /// Nodestone torrents are pure HTTP and expose one URL seed per host,
    /// scheme and mirror, so this is the main lever on download throughput.
    pub max_web_seed_connections: i32,
    /// Which delivery paths torrents may use.
    pub source_filter: SourceFilter,
}

/// Everything needed to construct a [`Client`](crate::Client).
#[derive(Debug, Clone)]
pub struct Config {
    /// Manifest provider.
    pub provider: Provider,
    /// Directory for cached manifests, torrent verdicts, and metadata.
    pub cache_dir: PathBuf,
    /// Directory files are written into (per-file relative paths preserved).
    pub download_dir: PathBuf,
    /// Session/engine tunables.
    pub options: Options,
}

impl Config {
    /// A config for the public Minecraft provider with the given directories.
    pub fn minecraft(cache_dir: impl Into<PathBuf>, download_dir: impl Into<PathBuf>) -> Self {
        Config {
            provider: Provider::minecraft(),
            cache_dir: cache_dir.into(),
            download_dir: download_dir.into(),
            options: Options::default(),
        }
    }
}
