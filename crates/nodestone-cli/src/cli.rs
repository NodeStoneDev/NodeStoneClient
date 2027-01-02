//! Argument parsing and dispatch.

use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use std::str::FromStr;

/// HTTP proxy selection for the SDK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyChoice {
    /// Follow proxy environment variables and the operating-system proxy.
    Auto,
    /// Never use a proxy (needed for direct peer-to-peer seeding).
    Disabled,
    /// Use exactly this `http://`, `socks5://` or `socks5h://` URL.
    Explicit(String),
}

/// Boolean command-line switch with an explicit `on`/`off` spelling.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Toggle {
    On,
    Off,
}

impl Toggle {
    pub fn enabled(self) -> bool {
        matches!(self, Toggle::On)
    }
}

impl FromStr for ProxyChoice {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        match value.to_ascii_lowercase().as_str() {
            "auto" => Ok(ProxyChoice::Auto),
            "disabled" | "off" | "none" => Ok(ProxyChoice::Disabled),
            _ if value.starts_with("http://")
                || value.starts_with("socks5://")
                || value.starts_with("socks5h://") =>
            {
                Ok(ProxyChoice::Explicit(value.to_string()))
            }
            _ => Err(
                "proxy must be `auto`, `disabled`, or an http://, socks5:// or socks5h:// URL"
                    .to_string(),
            ),
        }
    }
}

impl std::fmt::Display for ProxyChoice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProxyChoice::Auto => formatter.write_str("auto"),
            ProxyChoice::Disabled => formatter.write_str("disabled"),
            ProxyChoice::Explicit(url) => formatter.write_str(url),
        }
    }
}

/// NodeStone client: download Minecraft, seed it, and keep it seeded.
#[derive(Debug, Clone, Parser)]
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

    /// JSON file with the manifest providers to serve, one entry per
    /// namespace (`minecraft`, `modloader_fabric`, `modloader_forge`,
    /// `modloader_neoforge`). Defaults to <data-dir>/providers.json when that
    /// file exists; otherwise all four official Compass namespaces are used.
    /// See docs/providers.md.
    #[arg(
        long,
        global = true,
        value_name = "FILE",
        env = "NODESTONE_PROVIDER_CONFIG"
    )]
    pub provider_config: Option<PathBuf>,

    /// Extra tracker URL to add to every torrent (repeatable).
    #[arg(long, global = true, value_name = "URL")]
    pub tracker: Vec<String>,

    /// HTTP proxy selection: `auto` (default), `disabled`, or an http://,
    /// socks5:// or socks5h:// URL. Seeding requires direct peer connections,
    /// so `seed` defaults to `disabled` when this flag is omitted.
    #[arg(long, global = true, value_name = "MODE|URL")]
    pub proxy: Option<ProxyChoice>,

    /// Comma-separated hosts that bypass an explicit `--proxy` URL.
    #[arg(long, global = true, value_name = "LIST")]
    pub no_proxy: Option<String>,

    /// Suppress non-essential output.
    #[arg(long, global = true, short = 'q')]
    pub quiet: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Subcommand)]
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

    /// Persistent logging settings and offline diagnostics-log inspection.
    Log(LogArgs),

    /// Benchmark download throughput across engines and source filters.
    Matrix(MatrixArgs),

    /// Open the interactive terminal interface (Neovim-style TUI).
    #[command(alias = "ui")]
    Tui,

    /// Generate shell completion setup or explain how to enable it.
    Completion(CompletionArgs),
}

#[derive(Debug, Clone, Args)]
pub struct ManifestArgs {
    /// Only print the revision number.
    #[arg(long)]
    pub revision_only: bool,
}

#[derive(Debug, Clone, Args)]
pub struct ListArgs {
    /// Output as JSON instead of a table.
    #[arg(long)]
    pub json: bool,
    /// Only show torrents whose name contains this substring.
    #[arg(long, value_name = "TEXT")]
    pub filter: Option<String>,
    /// Only show torrents from this namespace (e.g. `modloader_fabric`).
    #[arg(long, value_name = "NAMESPACE")]
    pub namespace: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct DownloadArgs {
    /// Version/torrent name to download, e.g. `minecraft-1.21-full`.
    /// Mutually exclusive with --hash.
    #[arg(
        value_name = "NAME",
        conflicts_with = "hash",
        add = clap_complete::engine::ArgValueCompleter::new(complete_torrent_name)
    )]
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
    /// Concurrent web-seed connections (0 uses the SDK default of 64).
    #[arg(long, value_name = "N")]
    pub web_seed_connections: Option<i32>,
    /// Allow BitTorrent peer traffic (default: on).
    #[arg(long, value_enum, value_name = "on|off")]
    pub peers: Option<Toggle>,
    /// Allow web-seed downloads (default: on).
    #[arg(long, value_enum, value_name = "on|off")]
    pub web_seeds: Option<Toggle>,
    /// Enable diagnostics logging for this run. Without a value, write under
    /// <data-dir>/logs/. Use `--log=FILE` to choose the file.
    #[arg(long, num_args = 0..=1, require_equals = true, value_name = "FILE")]
    pub log: Option<Option<PathBuf>>,
}

#[derive(Debug, Clone, Args)]
pub struct LogArgs {
    #[command(subcommand)]
    pub command: LogCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum LogCommand {
    /// Enable diagnostics logging for every download and matrix run.
    On,
    /// Disable persistent diagnostics logging.
    Off,
    /// Summarize a diagnostics log file offline.
    Inspect(LogInspectArgs),
}

#[derive(Debug, Clone, Args)]
pub struct LogInspectArgs {
    /// Path to an .nslog.gz file.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,
    /// Print the inspection as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct SeedArgs {
    /// Version/torrent name to seed, e.g. `minecraft-1.21-full`.
    #[arg(
        value_name = "NAME",
        add = clap_complete::engine::ArgValueCompleter::new(complete_torrent_name)
    )]
    pub name: Option<String>,
    /// Exact torrent info-hash to seed.
    #[arg(long, value_name = "HEX")]
    pub hash: Option<String>,
    /// Keep running and serving after the initial hash check (otherwise exit once
    /// seeding is confirmed).
    #[arg(long)]
    pub watch: bool,
}

#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    /// Output as JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct RemoveArgs {
    /// Version/torrent name or info-hash to unenroll, e.g. `minecraft-1.21-full`.
    #[arg(value_name = "NAME_OR_HASH")]
    pub target: String,
}

#[derive(Debug, Clone, Args)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub command: Option<DaemonCommand>,
    /// Version name to seed at startup (repeatable). `all` seeds every
    /// torrent in the manifest that has torrent metadata.
    #[arg(long, global = true, value_name = "NAME")]
    pub seed: Vec<String>,
    /// Evaluate this auto-seed preset at startup (repeatable).
    #[arg(long, global = true, value_name = "PRESET")]
    pub auto_seed: Vec<String>,
    /// Upload rate limit for this process only, bytes/second (0 = unlimited).
    #[arg(long, global = true, value_name = "BYTES")]
    pub upload_rate: Option<i64>,
    /// Only consider torrents from this namespace when expanding `--seed all`
    /// (e.g. `modloader_fabric`). Other startup seeds are matched by name or
    /// hash, which already pins a single torrent.
    #[arg(long, global = true, value_name = "NAMESPACE")]
    pub namespace: Option<String>,
    /// Seconds between manifest refreshes.
    #[arg(long, global = true, default_value_t = 300, value_name = "SECS")]
    pub refresh_interval: u64,
    /// Run as an ephemeral daemon: exit after the idle grace period once no
    /// client is connected, no task runs and nothing is seeded.
    #[arg(long, hide = true)]
    pub ephemeral: bool,
}

#[derive(Debug, Clone, Subcommand)]
pub enum DaemonCommand {
    /// Start a resident daemon in the background and wait until it is ready.
    Start,
    /// Stop the running daemon.
    Stop,
    /// Stop and start again (picks up changed startup-only settings).
    Restart,
    /// Show whether a daemon is running, its pid, port and task counts.
    Status {
        /// Output as JSON instead of a short summary.
        #[arg(long)]
        json: bool,
    },
    /// Re-read settings.json and apply what can change without a restart.
    Reload,
}

#[derive(Debug, Clone, Args)]
pub struct CompletionArgs {
    /// Shell to print the completion setup for (bash, zsh, fish, elvish,
    /// powershell). Omit to print the dynamic-completion instructions.
    #[arg(value_name = "SHELL")]
    pub shell: Option<String>,
}

#[derive(Debug, Clone, Args)]
#[command(about = "Benchmark download throughput across engines and source filters")]
pub struct MatrixArgs {
    /// Directory for caches, downloads and reports.
    #[arg(
        long,
        global = true,
        env = "NODESTONE_MATRIX_WORK",
        default_value = "nodestone-matrix-work",
        value_name = "DIR"
    )]
    pub work_dir: PathBuf,

    /// Print machine-readable JSON instead of tables.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: MatrixCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum MatrixCommand {
    /// Report the linked SDK versions, which is the first thing to check.
    Info,

    /// List the torrents in the signed manifest.
    List(MatrixListArgs),

    /// Show the files a torrent contains, and how they map to sources.
    Files(MatrixFilesArgs),

    /// Run the throughput matrix.
    Run(MatrixRunArgs),
}

#[derive(Debug, Clone, Args)]
pub struct MatrixListArgs {
    /// Also print each torrent's delivery kind and size.
    #[arg(long)]
    pub long: bool,
}

#[derive(Debug, Clone, Args)]
pub struct MatrixFilesArgs {
    /// Torrent hash, or a name as printed by `list`.
    pub torrent: String,

    /// Maximum files to print.
    #[arg(long, default_value_t = 20, value_name = "N")]
    pub limit: usize,
}

// MatrixRunArgs travels to the daemon as JSON inside a matrix task.
#[derive(Debug, Clone, clap::Args, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MatrixRunArgs {
    /// Torrent hash or name to measure.
    #[arg(default_value = "minecraft-1.20-full")]
    pub torrent: String,

    /// Rounds per cell; the report keeps the best round.
    #[arg(long, default_value_t = 1, value_name = "N")]
    pub rounds: usize,

    /// Restrict to these engines (plain, ns). Repeatable.
    #[arg(long, value_name = "ENGINE")]
    pub engine: Vec<String>,

    /// Restrict to these source filters (origin, mirror, both). Repeatable.
    #[arg(long, value_name = "FILTER")]
    pub sources: Vec<String>,

    /// Restrict to these parallelism levels. Repeatable.
    #[arg(long, value_name = "N")]
    pub level: Vec<usize>,

    /// Measure at most this many files, spread across the torrent.
    #[arg(long, value_name = "N")]
    pub max_files: Option<usize>,

    /// Measure at most this many bytes.
    #[arg(long, value_name = "BYTES")]
    pub max_bytes: Option<i64>,

    /// Wall-clock seconds before a cell is abandoned (0 disables the deadline).
    #[arg(long, default_value_t = 600, value_name = "SECONDS")]
    pub timeout: u64,

    /// Keep each cell's downloaded files instead of deleting them.
    #[arg(long)]
    pub keep: bool,

    /// Write the full report to this file (JSON when it ends in .json).
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,

    /// Only print the cell ids that would run, then exit.
    #[arg(long)]
    pub dry_run: bool,

    /// Explain what each cell did instead of only reporting its number.
    /// Repeat for more detail: -v adds failures and the SDK's own log, -vv adds
    /// every URL attempt.
    #[arg(short, long, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Payload-stall window for `ns` cells, in seconds: unset or 0 uses the
    /// SDK's default (30), a negative value disables the check.
    #[arg(long, allow_hyphen_values = true, value_name = "SECONDS")]
    pub stall_timeout: Option<i64>,

    /// Allow BitTorrent peer traffic for `ns` cells (default: on). Plain HTTP
    /// cells are unaffected.
    #[arg(long, value_enum, value_name = "on|off")]
    pub peers: Option<Toggle>,

    /// Allow web-seed downloads (default: on). `off` excludes plain HTTP cells.
    #[arg(long, value_enum, value_name = "on|off")]
    pub web_seeds: Option<Toggle>,

    /// Enable diagnostics logging for this run. Without a value, write under
    /// <data-dir>/logs/. Use `--log=FILE` to choose the file.
    #[serde(skip)]
    #[arg(long, num_args = 0..=1, require_equals = true, value_name = "FILE")]
    pub log: Option<Option<PathBuf>>,
}

impl Default for MatrixRunArgs {
    fn default() -> Self {
        Self {
            torrent: "minecraft-1.20-full".to_string(),
            rounds: 1,
            engine: Vec::new(),
            sources: Vec::new(),
            level: Vec::new(),
            max_files: None,
            max_bytes: None,
            timeout: 600,
            keep: false,
            out: None,
            dry_run: false,
            verbose: 0,
            stall_timeout: None,
            peers: None,
            web_seeds: None,
            log: None,
        }
    }
}

/// Resolve CLI options into a concrete [`nodestone_core::Config`].
pub fn build_config(cli: &Cli) -> nodestone_core::Result<nodestone_core::Config> {
    let root = data_dir();
    let cache = cli.cache_dir.clone().unwrap_or_else(|| root.join("cache"));
    let download = cli
        .download_dir
        .clone()
        .unwrap_or_else(|| root.join("downloads"));
    build_config_with_dirs(cli, cache, download)
}

/// Resolve CLI options into an SDK config with explicit cache and download
/// directories. The provider list still comes from [`load_providers`].
pub fn build_config_with_dirs(
    cli: &Cli,
    cache: PathBuf,
    download: PathBuf,
) -> nodestone_core::Result<nodestone_core::Config> {
    let mut config = nodestone_core::Config::minecraft(cache, download);
    config.providers = load_providers(cli)?;
    config.options.extra_trackers = cli.tracker.clone();
    config.options.user_agent = Some(format!("nodestone-cli/{}", env!("CARGO_PKG_VERSION")));
    let state = state_path(cli).clone();
    config.options.session_state_path = Some(state.with_file_name("session"));
    apply_proxy_choice(&mut config.options.proxy, &cli.proxy, &cli.no_proxy);
    Ok(config)
}

/// Resolve the provider list from `--provider-config` or the per-user
/// `providers.json`, falling back to the official providers (all four
/// namespaces).
pub fn load_providers(cli: &Cli) -> nodestone_core::Result<Vec<nodestone_core::Provider>> {
    if let Some(path) = &cli.provider_config {
        return crate::providers::load_file(path);
    }
    let path = data_dir().join("providers.json");
    if path.exists() {
        crate::providers::load_file(&path)
    } else {
        Ok(crate::providers::default_providers())
    }
}

/// Apply the CLI's proxy choice to an SDK proxy configuration.
pub fn apply_proxy_choice(
    proxy: &mut nodestone_core::ProxyConfig,
    choice: &Option<ProxyChoice>,
    no_proxy: &Option<String>,
) {
    match choice {
        Some(ProxyChoice::Auto) => {
            proxy.mode = nodestone_core::ProxyMode::Auto;
            proxy.url = None;
            proxy.no_proxy = None;
        }
        Some(ProxyChoice::Disabled) => {
            proxy.mode = nodestone_core::ProxyMode::Disabled;
            proxy.url = None;
            proxy.no_proxy = None;
        }
        Some(ProxyChoice::Explicit(url)) => {
            proxy.mode = nodestone_core::ProxyMode::Explicit;
            proxy.url = Some(url.clone());
            proxy.no_proxy = no_proxy.clone();
        }
        None => {}
    }
}

/// Resolve the state file path.
pub fn state_path(cli: &Cli) -> PathBuf {
    cli.state_file
        .clone()
        .unwrap_or_else(|| data_dir().join("state.json"))
}

/// Best-effort per-user data directory.
pub fn data_dir() -> PathBuf {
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

/// Live completion for torrent names, backed by the cached manifest (no
/// network access during completion).
fn complete_torrent_name(current: &std::ffi::OsStr) -> Vec<clap_complete::CompletionCandidate> {
    let current = current.to_string_lossy();
    crate::tui::completion::torrent_candidates(
        &crate::tui::completion::completion_cli(),
        current.as_ref(),
    )
    .into_iter()
    .map(|(value, help)| clap_complete::CompletionCandidate::new(value).help(Some(help.into())))
    .collect()
}

/// The full clap command, used both for parsing and for dynamic completion.
pub fn command() -> clap::Command {
    use clap::CommandFactory;
    Cli::command()
}

/// `nodestone completion [shell]`: print how to enable dynamic completions.
pub fn cmd_completion(args: &CompletionArgs) -> i32 {
    let shell = match args.shell.as_deref().map(str::to_ascii_lowercase) {
        None => None,
        Some(shell)
            if matches!(
                shell.as_str(),
                "bash" | "zsh" | "fish" | "elvish" | "powershell"
            ) =>
        {
            Some(shell)
        }
        Some(other) => {
            eprintln!(
                "error: unsupported shell '{other}' (expected bash, zsh, fish, elvish or powershell)"
            );
            return 2;
        }
    };
    let instructions: &[(&str, &str)] = &[
        ("bash", "source <(COMPLETE=bash nodestone)"),
        ("zsh", "source <(COMPLETE=zsh nodestone)"),
        ("fish", "COMPLETE=fish nodestone | source"),
        ("elvish", "eval (E:COMPLETE=elvish nodestone | slurp)"),
        ("powershell", "$env:COMPLETE = \"powershell\"; nodestone | Out-String | Invoke-Expression; Remove-Item Env:COMPLETE"),
    ];
    let shown: Vec<(&str, &str)> = match &shell {
        Some(shell) => instructions
            .iter()
            .filter(|(name, _)| *name == shell.as_str())
            .copied()
            .collect(),
        None => instructions.to_vec(),
    };
    println!(
        "nodestone dynamic completions (candidates come from the live CLI, not a static script):"
    );
    for (name, line) in shown {
        println!("  {name:<10} {line}");
    }
    println!();
    println!("Enable once in your shell startup file. `nodestone download <Tab>` and");
    println!("`nodestone seed <Tab>` then complete version names, and the interactive TUI's");
    println!("`:` command line uses the same candidate source.");
    0
}

/// Parse arguments and run. Returns the process exit code.
pub fn run() -> i32 {
    // `COMPLETE=<shell> nodestone ...` asks the binary for live completions.
    // This must run before clap parses the command line.
    clap_complete::CompleteEnv::with_factory(crate::cli::command)
        .bin("nodestone")
        .complete();
    let cli = Cli::parse();
    match crate::commands::dispatch(&cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            // Map a few well-known SDK codes to conventional exit codes.
            match err.code {
                nodestone_core::ErrorCode::InvalidArgument => 2,
                nodestone_core::ErrorCode::NotFound => 4,
                _ => 1,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use std::path::PathBuf;

    fn parse(argv: &[&str]) -> Cli {
        Cli::try_parse_from(argv).expect("arguments should parse")
    }

    fn matrix(args: Cli) -> MatrixArgs {
        match args.command {
            Command::Matrix(matrix) => matrix,
            other => panic!("expected matrix, got {other:?}"),
        }
    }

    #[test]
    fn matrix_info_uses_the_work_dir_default() {
        let args = matrix(parse(&["nodestone", "matrix", "info"]));
        assert_eq!(args.work_dir, PathBuf::from("nodestone-matrix-work"));
        assert!(!args.json);
        assert!(matches!(args.command, MatrixCommand::Info));
    }

    #[test]
    fn matrix_list_accepts_global_options_anywhere() {
        let before = matrix(parse(&[
            "nodestone",
            "matrix",
            "--work-dir",
            "w",
            "--json",
            "list",
            "--long",
        ]));
        assert_eq!(before.work_dir, PathBuf::from("w"));
        assert!(before.json);
        assert!(matches!(
            before.command,
            MatrixCommand::List(MatrixListArgs { long: true })
        ));

        let after = matrix(parse(&[
            "nodestone",
            "matrix",
            "list",
            "--json",
            "--work-dir",
            "w",
        ]));
        assert_eq!(after.work_dir, PathBuf::from("w"));
        assert!(after.json);
    }

    #[test]
    fn matrix_files_defaults_to_twenty_entries() {
        let args = matrix(parse(&["nodestone", "matrix", "files", "abc"]));
        match args.command {
            MatrixCommand::Files(files) => {
                assert_eq!(files.torrent, "abc");
                assert_eq!(files.limit, 20);
            }
            other => panic!("expected files, got {other:?}"),
        }
    }

    #[test]
    fn matrix_run_defaults_match_the_published_matrix() {
        let args = matrix(parse(&["nodestone", "matrix", "run"]));
        match args.command {
            MatrixCommand::Run(run) => {
                assert_eq!(run.torrent, "minecraft-1.20-full");
                assert_eq!(run.rounds, 1);
                assert!(run.engine.is_empty());
                assert!(run.sources.is_empty());
                assert_eq!(run.max_files, None);
                assert_eq!(run.max_bytes, None);
                assert_eq!(run.timeout, 600);
                assert!(!run.keep);
                assert_eq!(run.out, None);
                assert!(!run.dry_run);
                assert_eq!(run.verbose, 0);
                assert_eq!(run.stall_timeout, None);
            }
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn matrix_run_parses_every_flag() {
        let args = matrix(parse(&[
            "nodestone",
            "matrix",
            "run",
            "minecraft-1.21-full",
            "--rounds",
            "2",
            "--engine",
            "plain",
            "--engine",
            "ns",
            "--sources",
            "origin",
            "--sources",
            "mirror",
            "--max-files",
            "3",
            "--max-bytes",
            "1024",
            "--timeout",
            "5",
            "--keep",
            "--out",
            "report.json",
            "--dry-run",
            "-vv",
            "--stall-timeout",
            "-1",
        ]));
        match args.command {
            MatrixCommand::Run(run) => {
                assert_eq!(run.torrent, "minecraft-1.21-full");
                assert_eq!(run.rounds, 2);
                assert_eq!(run.engine, ["plain", "ns"]);
                assert_eq!(run.sources, ["origin", "mirror"]);
                assert_eq!(run.max_files, Some(3));
                assert_eq!(run.max_bytes, Some(1024));
                assert_eq!(run.timeout, 5);
                assert!(run.keep);
                assert_eq!(run.out, Some(PathBuf::from("report.json")));
                assert!(run.dry_run);
                assert_eq!(run.verbose, 2);
                assert_eq!(run.stall_timeout, Some(-1));
            }
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn stall_timeout_zero_is_distinct_from_unset() {
        let args = matrix(parse(&[
            "nodestone",
            "matrix",
            "run",
            "--stall-timeout",
            "0",
        ]));
        match args.command {
            MatrixCommand::Run(run) => assert_eq!(run.stall_timeout, Some(0)),
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn download_accepts_source_switches_and_both_log_forms() {
        let args = parse(&[
            "nodestone",
            "download",
            "minecraft-1.21-full",
            "--peers",
            "off",
            "--web-seeds",
            "off",
            "--log",
        ]);
        match args.command {
            Command::Download(download) => {
                assert_eq!(download.peers, Some(Toggle::Off));
                assert_eq!(download.web_seeds, Some(Toggle::Off));
                assert_eq!(download.log, Some(None));
            }
            other => panic!("expected download, got {other:?}"),
        }

        let args = parse(&[
            "nodestone",
            "download",
            "minecraft-1.21-full",
            "--log=run.nslog.gz",
        ]);
        match args.command {
            Command::Download(download) => {
                assert_eq!(download.log, Some(Some(PathBuf::from("run.nslog.gz"))));
            }
            other => panic!("expected download, got {other:?}"),
        }
    }

    #[test]
    fn log_commands_parse_on_off_and_inspect() {
        for argv in [
            vec!["nodestone", "log", "on"],
            vec!["nodestone", "log", "off"],
        ] {
            assert!(matches!(parse(&argv).command, Command::Log(_)));
        }
        match parse(&["nodestone", "log", "inspect", "x.nslog.gz", "--json"]).command {
            Command::Log(log) => match log.command {
                LogCommand::Inspect(inspect) => {
                    assert_eq!(inspect.file, PathBuf::from("x.nslog.gz"));
                    assert!(inspect.json);
                }
                other => panic!("expected inspect, got {other:?}"),
            },
            other => panic!("expected log, got {other:?}"),
        }
    }

    #[test]
    fn run_help_describes_timeout_and_stall_semantics() {
        let mut command = Cli::command();
        let matrix = command.find_subcommand_mut("matrix").unwrap();
        let run = matrix.find_subcommand_mut("run").unwrap();

        let timeout = run
            .get_arguments()
            .find(|arg| arg.get_id() == "timeout")
            .and_then(|arg| arg.get_help())
            .expect("timeout help")
            .to_string();
        assert!(timeout.contains("Wall-clock"), "{timeout}");
        assert!(timeout.contains("0 disables"), "{timeout}");

        let stall = run
            .get_arguments()
            .find(|arg| arg.get_id() == "stall_timeout")
            .and_then(|arg| arg.get_help())
            .expect("stall-timeout help")
            .to_string();
        assert!(stall.contains("unset or 0 uses"), "{stall}");
        assert!(stall.contains("SDK's default (30)"), "{stall}");
        assert!(stall.contains("negative value disables"), "{stall}");
        assert!(!stall.contains("0 or negative disables"), "{stall}");
    }

    #[test]
    fn proxy_choice_parses_auto_disabled_and_explicit_urls() {
        assert_eq!("auto".parse::<ProxyChoice>().unwrap(), ProxyChoice::Auto);
        assert_eq!(
            "disabled".parse::<ProxyChoice>().unwrap(),
            ProxyChoice::Disabled
        );
        assert_eq!("off".parse::<ProxyChoice>().unwrap(), ProxyChoice::Disabled);
        assert_eq!(
            "socks5h://127.0.0.1:1080".parse::<ProxyChoice>().unwrap(),
            ProxyChoice::Explicit("socks5h://127.0.0.1:1080".to_string())
        );
        assert!("https://proxy.example".parse::<ProxyChoice>().is_err());
        assert!("not-a-url".parse::<ProxyChoice>().is_err());
    }

    #[test]
    fn proxy_flags_are_global_and_apply_to_sdk_options() {
        let cli = parse(&[
            "nodestone",
            "--proxy",
            "disabled",
            "--tracker",
            "http://tracker.invalid:6969/announce",
            "seed",
            "minecraft-1.21-full",
        ]);
        assert_eq!(cli.proxy, Some(ProxyChoice::Disabled));
        assert_eq!(cli.tracker, ["http://tracker.invalid:6969/announce"]);

        let mut proxy = nodestone_core::ProxyConfig::default();
        apply_proxy_choice(&mut proxy, &cli.proxy, &cli.no_proxy);
        assert_eq!(proxy.mode, nodestone_core::ProxyMode::Disabled);
        assert_eq!(proxy.url, None);

        let explicit = Some(ProxyChoice::Explicit("http://127.0.0.1:7897".to_string()));
        let no_proxy = Some("localhost,127.0.0.1".to_string());
        apply_proxy_choice(&mut proxy, &explicit, &no_proxy);
        assert_eq!(proxy.mode, nodestone_core::ProxyMode::Explicit);
        assert_eq!(proxy.url.as_deref(), Some("http://127.0.0.1:7897"));
        assert_eq!(proxy.no_proxy.as_deref(), Some("localhost,127.0.0.1"));
    }

    #[test]
    fn provider_config_flag_builds_a_multi_provider_client() {
        let path = std::env::temp_dir().join(format!(
            "nodestone-cli-providers-{}.json",
            std::process::id()
        ));
        std::fs::write(
            &path,
            r#"{
                "providers": [
                    { "namespace": "minecraft", "urls": ["https://compass.nodest.one"] },
                    {
                        "namespace": "modloader_fabric",
                        "urls": ["https://compass.nodest.one", "https://mirror.example/fabric"],
                        "allow_legacy_signatures": true
                    },
                    { "namespace": "modloader_forge", "urls": ["https://compass.nodest.one"] },
                    { "namespace": "modloader_neoforge", "urls": ["https://compass.nodest.one"] }
                ]
            }"#,
        )
        .unwrap();
        let cli = parse(&[
            "nodestone",
            "--provider-config",
            path.to_str().unwrap(),
            "version",
        ]);
        assert_eq!(cli.provider_config.as_deref(), Some(path.as_path()));

        let config = build_config_with_dirs(
            &cli,
            PathBuf::from("cache-dir"),
            PathBuf::from("download-dir"),
        )
        .unwrap();
        let namespaces: Vec<&str> = config
            .providers
            .iter()
            .map(|p| p.namespace.as_str())
            .collect();
        assert_eq!(
            namespaces,
            [
                "minecraft",
                "modloader_fabric",
                "modloader_forge",
                "modloader_neoforge"
            ]
        );
        assert_eq!(
            config.providers[1].urls,
            [
                "https://compass.nodest.one",
                "https://mirror.example/fabric"
            ]
        );
        assert!(config.providers[1].allow_legacy_signatures);
        assert!(!config.providers[0].allow_legacy_signatures);
        assert_eq!(config.cache_dir, PathBuf::from("cache-dir"));
        assert_eq!(config.download_dir, PathBuf::from("download-dir"));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tui_subcommand_parses_with_alias() {
        assert!(matches!(parse(&["nodestone", "tui"]).command, Command::Tui));
        assert!(matches!(parse(&["nodestone", "ui"]).command, Command::Tui));
    }

    #[test]
    fn completion_accepts_known_shells_and_rejects_unknown() {
        match parse(&["nodestone", "completion", "zsh"]).command {
            Command::Completion(args) => assert_eq!(args.shell.as_deref(), Some("zsh")),
            other => panic!("expected completion, got {other:?}"),
        }
        assert_eq!(cmd_completion(&CompletionArgs { shell: None }), 0);
        assert_eq!(
            cmd_completion(&CompletionArgs {
                shell: Some("bash".into())
            }),
            0
        );
        assert_eq!(
            cmd_completion(&CompletionArgs {
                shell: Some("tcsh".into())
            }),
            2
        );
    }

    #[test]
    fn default_config_is_the_official_providers() {
        let cli = parse(&["nodestone", "version"]);
        assert!(cli.provider_config.is_none());
        let config = build_config_with_dirs(
            &cli,
            PathBuf::from("cache-dir"),
            PathBuf::from("download-dir"),
        )
        .unwrap();
        assert_eq!(config.providers, nodestone_core::Provider::official());
    }

    #[test]
    fn invalid_provider_config_is_an_invalid_argument_error() {
        let path = std::env::temp_dir().join(format!(
            "nodestone-cli-bad-providers-{}.json",
            std::process::id()
        ));
        std::fs::write(
            &path,
            r#"{"providers":[{"namespace":"modloader_quilt","urls":["https://compass.nodest.one"]}]}"#,
        )
        .unwrap();
        let cli = parse(&[
            "nodestone",
            "--provider-config",
            path.to_str().unwrap(),
            "version",
        ]);
        let error = build_config_with_dirs(
            &cli,
            PathBuf::from("cache-dir"),
            PathBuf::from("download-dir"),
        )
        .unwrap_err();
        assert_eq!(error.code, nodestone_core::ErrorCode::InvalidArgument);
        assert!(
            error.message.contains("modloader_quilt"),
            "{}",
            error.message
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn daemon_start_accepts_startup_flags() {
        let cli = parse(&[
            "nodestone",
            "daemon",
            "start",
            "--seed",
            "minecraft-1.0-release",
            "--seed",
            "all",
            "--auto-seed",
            "default",
            "--upload-rate",
            "1024",
            "--namespace",
            "modloader_fabric",
            "--refresh-interval",
            "30",
        ]);
        let Command::Daemon(args) = cli.command else {
            panic!("expected daemon");
        };
        assert!(matches!(args.command, Some(DaemonCommand::Start)));
        assert_eq!(args.seed, vec!["minecraft-1.0-release", "all"]);
        assert_eq!(args.auto_seed, vec!["default"]);
        assert_eq!(args.upload_rate, Some(1024));
        assert_eq!(args.namespace.as_deref(), Some("modloader_fabric"));
        assert_eq!(args.refresh_interval, 30);

        // The flags also stay valid before the subcommand.
        let cli = parse(&["nodestone", "daemon", "--seed", "all", "start"]);
        let Command::Daemon(args) = cli.command else {
            panic!("expected daemon");
        };
        assert_eq!(args.seed, vec!["all"]);
        assert!(matches!(args.command, Some(DaemonCommand::Start)));
    }
}
