//! Argument parsing and dispatch.

use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

/// NodeStone client: download Minecraft, seed it, and keep it seeded.
#[derive(Debug, Parser)]
#[command(name = "nodestone", version, about, long_about = None)]
#[command(propagate_version = true)]
pub struct Cli {
    /// Directory for cached manifests and torrent metadata
    /// (default: <data-dir>/cache).
    #[arg(long, global = true, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    /// Directory Minecraft files are written into
    /// (default: <data-dir>/downloads).
    #[arg(long, global = true, value_name = "DIR")]
    pub download_dir: Option<PathBuf>,

    /// Where the daemon persists its seed set and manifest bookkeeping
    /// (default: <data-dir>/state.json).
    #[arg(long, global = true, value_name = "FILE")]
    pub state_file: Option<PathBuf>,

    /// Extra tracker URL to add to every torrent (repeatable).
    #[arg(long, global = true, value_name = "URL")]
    pub tracker: Vec<String>,

    /// Suppress non-essential output.
    #[arg(long, global = true, short = 'q')]
    pub quiet: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Report SDK/NCP/libtorrent versions and resolved directories.
    Version,

    /// Fetch and verify the latest manifest, printing its revision and torrents.
    Manifest(ManifestArgs),

    /// List torrents the current manifest advertises.
    List(ListArgs),

    /// Download a version (all of its files) through the SDK.
    Download(DownloadArgs),

    /// Seed a previously downloaded version and keep serving it.
    Seed(SeedArgs),

    /// Show the status of seeded torrents.
    Status(StatusArgs),

    /// Stop tracking (unenroll) a seeded torrent from the daemon's seed set.
    Remove(RemoveArgs),

    /// Run the long-lived seeder daemon (auto-download + seed the latest version).
    Daemon(DaemonArgs),
}

#[derive(Debug, Args)]
pub struct ManifestArgs {
    /// Only print the revision number.
    #[arg(long)]
    pub revision_only: bool,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Output as JSON instead of a table.
    #[arg(long)]
    pub json: bool,
    /// Only show torrents whose name contains this substring.
    #[arg(long, value_name = "TEXT")]
    pub filter: Option<String>,
}

#[derive(Debug, Args)]
pub struct DownloadArgs {
    /// Version/torrent name to download, e.g. `minecraft-1.21-full`.
    /// Mutually exclusive with --hash.
    #[arg(value_name = "NAME", conflicts_with = "hash")]
    pub name: Option<String>,
    /// Exact torrent info-hash to download.
    #[arg(long, value_name = "HEX")]
    pub hash: Option<String>,
    /// Download only metadata (resolve the torrent, do not fetch payloads).
    #[arg(long)]
    pub meta_only: bool,
    /// Write a JSON report of the download to this file.
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct SeedArgs {
    /// Version/torrent name to seed, e.g. `minecraft-1.21-full`.
    #[arg(value_name = "NAME")]
    pub name: Option<String>,
    /// Exact torrent info-hash to seed.
    #[arg(long, value_name = "HEX")]
    pub hash: Option<String>,
    /// Keep running and serving after the initial hash check (otherwise exit once
    /// seeding is confirmed).
    #[arg(long)]
    pub watch: bool,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Output as JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct RemoveArgs {
    /// Version/torrent name or info-hash to unenroll, e.g. `minecraft-1.21-full`.
    #[arg(value_name = "NAME_OR_HASH")]
    pub target: String,
}

#[derive(Debug, Args)]
pub struct DaemonArgs {
    /// Version name to keep seeded (default: latest advertised by the manifest).
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Seed every torrent the manifest advertises (overrides the default
    /// newest-only selection). Combine with `--no-download` to seed only what
    /// is already on disk.
    #[arg(long)]
    pub all: bool,
    /// Seconds between manifest refreshes while running.
    #[arg(long, default_value_t = 300, value_name = "SECS")]
    pub refresh_interval: u64,
    /// Do not download missing versions; only seed what is already on disk.
    #[arg(long)]
    pub no_download: bool,
    /// Run one iteration then exit (for testing / cron).
    #[arg(long)]
    pub once: bool,
}

/// Resolve CLI options into a concrete [`nodestone_core::Config`].
pub fn build_config(cli: &Cli) -> nodestone_core::Config {
    let data_dir = default_data_dir();
    let cache = cli
        .cache_dir
        .clone()
        .unwrap_or_else(|| data_dir.join("cache"));
    let download = cli
        .download_dir
        .clone()
        .unwrap_or_else(|| data_dir.join("downloads"));

    let mut config = nodestone_core::Config::minecraft(cache, download);
    config.options.extra_trackers = cli.tracker.clone();
    config.options.user_agent = Some(format!("nodestone-cli/{}", env!("CARGO_PKG_VERSION")));
    let state = state_path(cli).clone();
    config.options.session_state_path = Some(state.with_file_name("session"));
    config
}

/// Resolve the state file path.
pub fn state_path(cli: &Cli) -> PathBuf {
    cli.state_file
        .clone()
        .unwrap_or_else(|| default_data_dir().join("state.json"))
}

/// Best-effort per-user data directory.
fn default_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("NODESTONE_DATA_DIR") {
        return PathBuf::from(dir);
    }
    // Windows: %LOCALAPPDATA%\NodeStone ; Unix: $XDG_DATA_HOME/nodestone or ~/.local/share/nodestone
    if cfg!(windows) {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("NodeStone");
        }
    } else {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            return PathBuf::from(xdg).join("nodestone");
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".local/share/nodestone");
        }
    }
    PathBuf::from(".nodestone")
}

/// Parse arguments and run. Returns the process exit code.
pub fn run() -> i32 {
    let cli = Cli::parse();
    match crate::commands::dispatch(&cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            // Map a few well-known SDK codes to conventional exit codes.
            match err.code {
                nodestone_core::error::codes::INVALID_ARGUMENT => 2,
                nodestone_core::error::codes::NOT_FOUND => 4,
                _ => 1,
            }
        }
    }
}
