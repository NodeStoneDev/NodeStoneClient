// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! The NodeStone daemon (docs/daemon.md).
//!
//! One daemon per data directory is the only process that opens the SDK
//! [`Client`]. The CLI, TUI and the embedded WebUI talk to it over loopback
//! HTTP (see [`crate::dclient`] and [`crate::proto`]).

mod autoseed;
mod http;
mod rpc;
mod seeds;
mod tasks;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use nodestone_core::{
    CancelHandle, Client, Error, ErrorCode, Result, SeedStatus, TorrentListing, UploadLimits,
    UploadPolicy,
};
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::bus::Bus;
use crate::cli::Cli;
use crate::proto::{
    CatalogEntry, DaemonFile, Hello, HotSettings, ManifestView, SeedView, SettingsDoc, StatsPoint,
    StatsView, TaskInfo, PROTOCOL,
};
use crate::state::now_unix;

/// Grace period before an ephemeral daemon exits while idle.
pub const IDLE_GRACE: Duration = Duration::from_secs(10);

/// Startup-only options that are not part of `settings.json`.
#[derive(Debug, Clone, Default)]
pub struct StartupOptions {
    /// Names passed with `--seed`.
    pub seeds: Vec<String>,
    /// Preset names passed with `--auto-seed`.
    pub auto_seed: Vec<String>,
    /// `--upload-rate` override for this process only.
    pub upload_rate: Option<i64>,
    /// Seconds between manifest refreshes.
    pub refresh_interval: u64,
    /// `--namespace` filter applied when `--seed all` expands to listings.
    pub namespace: Option<String>,
}

/// A seed in the live seed set.
#[derive(Debug, Clone)]
pub struct SeedInfo {
    pub status: SeedStatus,
    /// `manual`, `startup` or `auto-seed:<preset>`.
    pub source: String,
    pub added_unix: i64,
}

/// A background task whose state is readable without the core lock.
pub struct TaskHandle {
    pub id: u64,
    pub info: Mutex<TaskInfo>,
    pub flag: Arc<AtomicBool>,
    pub cancel: CancelHandle,
    pub resource: Option<String>,
    last_progress_publish: Mutex<Instant>,
}

impl TaskHandle {
    pub fn is_terminal(&self) -> bool {
        crate::proto::task_terminal(&self.snapshot().status)
    }

    pub fn snapshot(&self) -> TaskInfo {
        self.info
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn update(&self, change: impl FnOnce(&mut TaskInfo)) {
        let mut info = self
            .info
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        change(&mut info);
    }

    /// Publishes a progress event at most every ~90 ms.
    pub fn publish_progress(&self, shared: &Shared) {
        let mut last = self
            .last_progress_publish
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.elapsed() < Duration::from_millis(90) {
            return;
        }
        *last = Instant::now();
        drop(last);
        let info = self.snapshot();
        let progress = info.progress.unwrap_or_default();
        shared.bus.publish(
            "task.progress",
            json!({
                "id": info.id,
                "phase": progress.phase,
                "files_done": progress.files_done,
                "files_total": progress.files_total,
                "bytes_done": progress.bytes_done,
                "bytes_total": progress.bytes_total,
                "rate": progress.rate,
                "line": progress.line,
            }),
        );
    }
}

/// Mutable daemon state; never locked across SDK calls.
pub struct Core {
    pub tasks: VecDeque<Arc<TaskHandle>>,
    pub next_task_id: u64,
    pub seeds: BTreeMap<String, SeedInfo>,
    pub settings: SettingsDoc,
    pub manifest: ManifestView,
    pub catalog: BTreeMap<String, CatalogEntry>,
    pub stats_history: VecDeque<StatsPoint>,
    pub stats_current: StatsPoint,
    /// Torrents removed by hand this process; auto-seed will not add them back.
    pub exclude: HashSet<String>,
    pub idle_since: Option<Instant>,
    pub stopping: bool,
}

/// Shared daemon state.
pub struct Shared {
    pub cli: Cli,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub download_dir: PathBuf,
    pub ephemeral: bool,
    pub started_unix: i64,
    pub pid: u32,
    pub token: String,
    pub port: u16,
    pub bus: Bus,
    pub core: Mutex<Core>,
    pub client: RwLock<Option<Arc<Client>>>,
    pub ready: AtomicBool,
    pub shutdown: CancelHandle,
    pub refresh_lock: Mutex<()>,
    /// Serializes SDK engine work (downloads, seeding) across tasks: the SDK
    /// client has one libtorrent session, so two tasks adding the same
    /// torrent hash at once make the engine reject the second add and write
    /// the same target file concurrently.
    pub client_gate: Mutex<()>,
    pub disconnect_tx: UnboundedSender<String>,
    /// Torrent payload sizes resolved so far (auto-seed window math).
    pub size_cache: Mutex<HashMap<String, i64>>,
    /// Per-thread diagnostic log sink: the SDK delivers log and diagnostic
    /// events synchronously on the calling thread, so the worker thread that
    /// runs a logged download registers its own recorder here while it runs.
    pub sinks: Arc<Mutex<HashMap<std::thread::ThreadId, nodestone_diagnostics::Recorder>>>,
    pub startup: StartupOptions,
}

impl Shared {
    pub fn lock(&self) -> std::sync::MutexGuard<'_, Core> {
        self.core
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Locks the SDK engine gate; see [`Shared::client_gate`].
    pub fn client_gate(&self) -> std::sync::MutexGuard<'_, ()> {
        self.client_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Like [`Shared::client_gate`], but `None` while a task is using the
    /// engine, so background loops can skip a round instead of stalling.
    pub fn try_client_gate(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        match self.client_gate.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Waits for the SDK engine gate, giving up when `cancel` fires so a
    /// queued task can be cancelled while another download holds the engine.
    pub fn client_gate_cancellable(
        &self,
        cancel: &CancelHandle,
    ) -> Option<std::sync::MutexGuard<'_, ()>> {
        loop {
            if cancel.is_cancelled() {
                return None;
            }
            match self.client_gate.try_lock() {
                Ok(guard) => return Some(guard),
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    return Some(poisoned.into_inner())
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
            }
        }
    }

    pub fn client(&self) -> std::result::Result<Arc<Client>, crate::proto::RpcError> {
        self.client
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| {
                crate::proto::RpcError::unavailable("the daemon client is not ready yet")
            })
    }

    pub fn catalog_path(&self) -> PathBuf {
        self.data_dir.join("catalog.json")
    }

    pub fn hello(&self) -> Hello {
        Hello {
            protocol: PROTOCOL,
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: self.pid,
            state: if self.ready.load(Ordering::SeqCst) {
                "ready".to_string()
            } else {
                "starting".to_string()
            },
            started_unix: self.started_unix,
            data_dir: self.data_dir.display().to_string(),
            cache_dir: self.cache_dir.display().to_string(),
            download_dir: self.download_dir.display().to_string(),
            port: self.port,
            webui: format!("http://127.0.0.1:{}/", self.port),
        }
    }

    pub fn seed_views(core: &Core) -> Vec<SeedView> {
        core.seeds
            .values()
            .map(|seed| SeedView {
                status: seed.status.clone(),
                source: seed.source.clone(),
                added_unix: seed.added_unix,
            })
            .collect()
    }

    pub fn stats_view(core: &Core) -> StatsView {
        StatsView {
            current: core.stats_current.clone(),
            history: core.stats_history.iter().cloned().collect(),
        }
    }

    pub fn task_list(core: &Core) -> Vec<TaskInfo> {
        let all: Vec<TaskInfo> = core.tasks.iter().map(|task| task.snapshot()).collect();
        let start = all.len().saturating_sub(50);
        all[start..].to_vec()
    }

    pub fn snapshot(&self) -> crate::proto::Snapshot {
        let core = self.lock();
        crate::proto::Snapshot {
            daemon: self.hello(),
            manifest: core.manifest.clone(),
            seeds: Self::seed_views(&core),
            tasks: Self::task_list(&core),
            settings: serde_json::to_value(self.settings_view(&core)).unwrap_or(Value::Null),
            stats: Self::stats_view(&core),
            catalog: core.catalog.values().cloned().collect(),
        }
    }

    pub fn settings_view(&self, core: &Core) -> Value {
        let hot = HotSettings {
            logging: core.settings.logging.clone(),
            upload: core.settings.upload.clone(),
            network: core.settings.network.clone(),
        };
        json!({
            "settings": hot,
            "auto_seed": core.settings.auto_seed,
            "daemon": self.daemon_doc(),
        })
    }

    /// Read-only process facts shown alongside the hot settings.
    pub fn daemon_doc(&self) -> Value {
        json!({
            "pid": self.pid,
            "port": self.port,
            "protocol": PROTOCOL,
            "version": env!("CARGO_PKG_VERSION"),
            "started_unix": self.started_unix,
            "ephemeral": self.ephemeral,
            "data_dir": self.data_dir,
            "cache_dir": self.cache_dir,
            "download_dir": self.download_dir,
            "provider_config": self.cli.provider_config,
            "trackers": self.cli.tracker,
            "proxy": self.cli.proxy.as_ref().map(|proxy| proxy.to_string()),
            "no_proxy": self.cli.no_proxy,
            "refresh_interval": self.startup.refresh_interval,
            "webui": format!("http://127.0.0.1:{}/?token={}", self.port, self.token),
        })
    }
}

/// Maps an SDK error onto an RPC error, keeping the message.
pub fn sdk_error(error: Error) -> crate::proto::RpcError {
    let code = match error.code {
        ErrorCode::InvalidArgument => "invalid_argument",
        ErrorCode::NotFound => "not_found",
        ErrorCode::TorrentUnavailable => "unavailable",
        ErrorCode::Cancelled => "cancelled",
        _ => "internal",
    };
    crate::proto::RpcError::new(code, error.message)
}

fn random_token() -> String {
    let mut bytes = [0u8; 24];
    if getrandom::fill(&mut bytes).is_err() {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ ((std::process::id() as u64) << 32);
        bytes[..8].copy_from_slice(&seed.to_le_bytes());
        bytes[8..16].copy_from_slice(&(seed.wrapping_mul(6364136223846793005)).to_le_bytes());
    }
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Aggregate hot settings applied to the live SDK client.
pub fn apply_hot(client: &Client, hot: &HotSettings) -> std::result::Result<(), String> {
    client
        .set_upload_limits(UploadLimits {
            rate_limit: hot.upload.rate_limit,
            daily_limit: hot.upload.daily_limit,
        })
        .map_err(|error| error.message)?;
    client
        .set_upload_policy(UploadPolicy {
            seed_on_metered: hot.upload.policy.seed_on_metered,
            upload_while_downloading: hot.upload.policy.upload_while_downloading,
            detect_network_cost: hot.upload.policy.detect_network_cost,
        })
        .map_err(|error| error.message)?;
    let mut options = client.options();
    options.download_rate_limit = hot.network.download_rate_limit;
    options.enable_peers = hot.network.peers_enabled;
    options.enable_web_seeds = hot.network.web_seeds_enabled;
    options.enable_trackers = hot.network.trackers_enabled;
    options.max_web_seed_connections = hot.network.max_web_seed_connections;
    options.max_parallel_torrents = hot.network.max_parallel_torrents;
    options.enable_dht = Some(hot.network.dht);
    options.enable_lsd = Some(hot.network.lsd);
    options.stall_timeout_seconds = hot.network.stall_timeout_seconds;
    client.set_options(options).map_err(|error| error.message)?;
    Ok(())
}

fn hot_of(doc: &SettingsDoc) -> HotSettings {
    HotSettings {
        logging: doc.logging.clone(),
        upload: doc.upload.clone(),
        network: doc.network.clone(),
    }
}

fn load_catalog(path: &Path) -> BTreeMap<String, CatalogEntry> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn save_catalog_file(path: &Path, catalog: &BTreeMap<String, CatalogEntry>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(catalog) {
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Runs the daemon in the current process. Returns when it exits.
pub fn serve(cli: Cli, startup: StartupOptions, ephemeral: bool) -> Result<i32> {
    let data_dir = crate::cli::data_dir();
    let config = crate::cli::build_config(&cli)?;
    let cache_dir = config.cache_dir.clone();
    let download_dir = config.download_dir.clone();
    let run_dir = data_dir.join("run");
    std::fs::create_dir_all(&run_dir)
        .map_err(|error| Error::local(format!("cannot create {}: {error}", run_dir.display())))?;

    // Single instance: an exclusive lock on run/daemon.lock.
    let lock_path = run_dir.join("daemon.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| Error::local(format!("cannot open {}: {error}", lock_path.display())))?;
    {
        use fs2::FileExt;
        if lock_file.try_lock_exclusive().is_err() {
            // Another daemon owns the lock. If it answers, this process simply
            // yields; that is the normal outcome of a spawn race.
            return Err(Error::new(
                ErrorCode::InvalidArgument,
                "another nodestone daemon is already running for this data directory".to_string(),
            ));
        }
    }

    // Load settings and apply startup-only overrides in memory.
    let settings_path = crate::settings::settings_path();
    let mut settings = match crate::settings::load_doc(&settings_path) {
        Ok(doc) => doc,
        Err(error) => {
            eprintln!("warning: {error}; using default settings");
            SettingsDoc::default()
        }
    };
    if let Some(rate) = startup.upload_rate {
        settings.upload.rate_limit = rate.max(0);
    }
    for preset in &startup.auto_seed {
        if !settings.auto_seed.active.iter().any(|name| name == preset) {
            settings.auto_seed.active.push(preset.clone());
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .map_err(|error| Error::local(format!("tokio runtime: {error}")))?;
    let listener = rt
        .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
        .map_err(|error| Error::local(format!("cannot bind a loopback port: {error}")))?;
    let port = listener
        .local_addr()
        .map_err(|error| Error::local(format!("local_addr: {error}")))?
        .port();

    let token = random_token();
    let (disconnect_tx, mut disconnect_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();

    let shared = Arc::new(Shared {
        cli: cli.clone(),
        data_dir: data_dir.clone(),
        cache_dir: cache_dir.clone(),
        download_dir: download_dir.clone(),
        ephemeral,
        started_unix: now_unix(),
        pid: std::process::id(),
        token: token.clone(),
        port,
        bus: Bus::new(),
        core: Mutex::new(Core {
            tasks: VecDeque::new(),
            next_task_id: 1,
            seeds: BTreeMap::new(),
            settings,
            manifest: ManifestView {
                revision: -1,
                torrents: Vec::new(),
            },
            catalog: load_catalog(&data_dir.join("catalog.json")),
            stats_history: VecDeque::new(),
            stats_current: StatsPoint {
                t_unix: now_unix(),
                ..Default::default()
            },
            exclude: HashSet::new(),
            idle_since: None,
            stopping: false,
        }),
        client: RwLock::new(None),
        ready: AtomicBool::new(false),
        shutdown: CancelHandle::new(),
        refresh_lock: Mutex::new(()),
        client_gate: Mutex::new(()),
        disconnect_tx,
        size_cache: Mutex::new(HashMap::new()),
        sinks: Arc::new(Mutex::new(HashMap::new())),
        startup,
    });

    // Write daemon.json (owner-readable) before any slow work so clients can
    // discover the port while the SDK client is still opening.
    let daemon_file = DaemonFile {
        pid: shared.pid,
        port,
        token: token.clone(),
        protocol: PROTOCOL,
        version: env!("CARGO_PKG_VERSION").to_string(),
        started_unix: shared.started_unix,
    };
    write_daemon_file(&run_dir.join("daemon.json"), &daemon_file)?;

    // HTTP server on the runtime.
    let app = http::router(Arc::clone(&shared));
    let server_handle = rt.spawn(async move {
        let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = stop_rx.await;
        });
        let _ = serve.await;
    });

    // Background handler for SSE disconnects: cancel the client's tasks.
    let disconnect_shared = Arc::clone(&shared);
    rt.spawn(async move {
        while let Some(client) = disconnect_rx.recv().await {
            tasks::cancel_client_tasks(&disconnect_shared, &client);
        }
    });

    // Open the SDK client.
    let mut config = config;
    // The daemon refreshes the manifest explicitly; lists never hit the network.
    config.options.manifest_ttl_seconds = -1;
    let client = match Client::open(config) {
        Ok(client) => Arc::new(client),
        Err(error) => {
            let _ = std::fs::remove_file(run_dir.join("daemon.json"));
            eprintln!("error: cannot open the NodeStone client: {error}");
            let _ = stop_tx.send(());
            drop(server_handle);
            rt.shutdown_timeout(Duration::from_millis(200));
            return Err(error);
        }
    };
    install_diagnostic_sinks(&client, &shared);
    {
        let hot = hot_of(&shared.lock().settings);
        if let Err(error) = apply_hot(&client, &hot) {
            eprintln!("warning: cannot apply settings: {error}");
        }
    }
    *shared
        .client
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&client));
    shared.ready.store(true, Ordering::SeqCst);

    // Ticker: seed statuses, stats, idle detection.
    let ticker_shared = Arc::clone(&shared);
    let ticker_client = Arc::clone(&client);
    let ticker = std::thread::Builder::new()
        .name("nodestone-ticker".to_string())
        .spawn(move || ticker_loop(&ticker_shared, &ticker_client));

    // Manifest maintenance + startup seeds + auto-seed evaluation.
    let refresh_shared = Arc::clone(&shared);
    let refresh_client = Arc::clone(&client);
    let refresher = std::thread::Builder::new()
        .name("nodestone-refresh".to_string())
        .spawn(move || refresh_loop(&refresh_shared, &refresh_client));

    // Wait for shutdown or (ephemeral only) an idle timeout.
    loop {
        if shared.shutdown.is_cancelled() {
            break;
        }
        if shared.ephemeral {
            let expired = {
                let core = shared.lock();
                core.idle_since
                    .is_some_and(|since| since.elapsed() >= IDLE_GRACE)
            };
            if expired {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // Stop the loops, then the SDK.
    shared.shutdown.cancel();
    if let Ok(ticker) = ticker {
        let _ = ticker.join();
    }
    if let Ok(refresher) = refresher {
        let _ = refresher.join();
    }
    {
        let mut core = shared.lock();
        core.stopping = true;
        core.seeds.clear();
    }
    client.shutdown();
    let _ = std::fs::remove_file(run_dir.join("daemon.json"));
    let _ = stop_tx.send(());
    rt.shutdown_timeout(Duration::from_millis(300));
    let _ = lock_file.unlock();
    Ok(0)
}

/// Routes the SDK's log and structured diagnostic events to the recorder the
/// current worker thread registered (see `Shared::sinks`). Events are only
/// produced while a sink is installed; with no recorder registered for the
/// thread they are dropped.
fn install_diagnostic_sinks(client: &Client, shared: &Arc<Shared>) {
    let log_sinks = Arc::clone(&shared.sinks);
    client.set_log_sink(Some(Arc::new(move |event: nodestone_core::LogEvent| {
        let recorder = log_sinks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&std::thread::current().id())
            .cloned();
        if let Some(recorder) = recorder {
            recorder.event(
                "sdk",
                "log",
                json!({"level": event.level, "message": event.message}),
            );
        }
    })));
    let event_sinks = Arc::clone(&shared.sinks);
    client.set_diagnostic_sink(Some(Arc::new(
        move |event: nodestone_core::DiagnosticEvent| {
            let recorder = event_sinks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&std::thread::current().id())
                .cloned();
            if let Some(recorder) = recorder {
                recorder.event("sdk", &event.name, event.detail);
            }
        },
    )));
}

fn write_daemon_file(path: &Path, file: &DaemonFile) -> Result<()> {
    let text = serde_json::to_string_pretty(file)
        .map_err(|error| Error::local(format!("serialize daemon.json: {error}")))?;
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    std::fs::write(&tmp, text)
        .map_err(|error| Error::local(format!("write {}: {error}", Path::new(&tmp).display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)
        .map_err(|error| Error::local(format!("rename {}: {error}", path.display())))?;
    Ok(())
}

fn ticker_loop(shared: &Arc<Shared>, client: &Arc<Client>) {
    while !shared.shutdown.is_cancelled() {
        let mut point = StatsPoint {
            t_unix: now_unix(),
            ..Default::default()
        };
        let statuses = client.seed_status().unwrap_or_default();
        for status in &statuses {
            point.up_rate += status.upload_rate;
            point.down_rate += status.download_rate;
            point.num_peers += status.num_peers;
        }
        point.uploaded_today = client.uploaded_today();
        point.remaining_daily_upload = client.remaining_daily_upload();
        {
            let mut core = shared.lock();
            for status in statuses {
                if let Some(seed) = core.seeds.get_mut(&status.torrenthash) {
                    seed.status = status;
                }
            }
            core.stats_history.push_back(point.clone());
            while core.stats_history.len() > 3600 {
                core.stats_history.pop_front();
            }
            core.stats_current = point.clone();
            // Idle detection for ephemeral daemons.
            if shared.ephemeral {
                let active_tasks = core
                    .tasks
                    .iter()
                    .any(|task| !crate::proto::task_terminal(&task.snapshot().status));
                let idle =
                    shared.bus.subscriber_count() == 0 && !active_tasks && core.seeds.is_empty();
                if idle {
                    if core.idle_since.is_none() {
                        core.idle_since = Some(Instant::now());
                    }
                } else {
                    core.idle_since = None;
                }
            }
        }
        shared.bus.publish(
            "stats.tick",
            serde_json::to_value(&point).unwrap_or(Value::Null),
        );
        {
            let core = shared.lock();
            if !core.seeds.is_empty() || !core.stats_history.is_empty() {
                let views = Shared::seed_views(&core);
                drop(core);
                shared.bus.publish("seed.status", json!({"seeds": views}));
            }
        }
        sleep_interruptible(&shared.shutdown, Duration::from_secs(1));
    }
}

pub fn sleep_interruptible(cancel: &CancelHandle, total: Duration) {
    let deadline = Instant::now() + total;
    while Instant::now() < deadline && !cancel.is_cancelled() {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Refreshes the manifest and updates the cached view. Serialized.
pub fn refresh_now(
    shared: &Shared,
    client: &Client,
) -> std::result::Result<ManifestView, nodestone_core::Error> {
    refresh_now_locked(shared, client)
}

/// [`refresh_now`] body; safe to call with [`Shared::client_gate`] held.
pub fn refresh_now_locked(
    shared: &Shared,
    client: &Client,
) -> std::result::Result<ManifestView, nodestone_core::Error> {
    let _guard = shared
        .refresh_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let revision = client.refresh_manifest()?;
    let torrents = client.list_torrents()?;
    let view = ManifestView { revision, torrents };
    {
        let mut core = shared.lock();
        core.manifest = view.clone();
    }
    shared.bus.publish(
        "manifest.updated",
        json!({"revision": revision, "count": view.torrents.len()}),
    );
    Ok(view)
}

fn refresh_loop(shared: &Arc<Shared>, client: &Arc<Client>) {
    let interval = Duration::from_secs(shared.startup.refresh_interval.max(1));
    let mut first = true;
    loop {
        if shared.shutdown.is_cancelled() {
            return;
        }
        match refresh_now(shared, client) {
            Ok(view) => {
                if first {
                    first = false;
                    // Register local torrents and process `--seed` requests.
                    autoseed::scan_catalog(shared, client);
                    let seeds = shared.startup.seeds.clone();
                    for target in seeds {
                        if target == "all" {
                            // `--seed all`: every seedable torrent in the
                            // manifest, optionally narrowed by `--namespace`.
                            let listings = cached_listings(shared);
                            let namespace = shared.startup.namespace.clone();
                            for listing in listings.iter().filter(|l| {
                                l.delivery_kind != "raw_file"
                                    && namespace.as_deref().is_none_or(|want| l.namespace == want)
                            }) {
                                let _ = seeds::seed_add(shared, &listing.name, "startup");
                            }
                        } else {
                            let _ = seeds::seed_add(shared, &target, "startup");
                        }
                    }
                    let _ = view;
                }
                // Seeding waits for the engine gate; while a download holds it
                // this round is skipped so the refresh loop keeps ticking.
                if let Some(_gate) = shared.try_client_gate() {
                    autoseed::evaluate_locked(shared, client);
                }
            }
            Err(error) if error.code == ErrorCode::Cancelled => return,
            Err(error) => {
                let core = shared.lock();
                drop(core);
                let _ = error;
            }
        }
        sleep_interruptible(&shared.shutdown, interval);
    }
}

/// Stops everything for `shutdown`.
pub fn request_shutdown(shared: &Shared) {
    {
        let mut core = shared.lock();
        core.stopping = true;
    }
    shared.shutdown.cancel();
}

/// Cheap listing snapshot used by `manifest.list`.
pub fn cached_listings(shared: &Shared) -> Vec<TorrentListing> {
    shared.lock().manifest.torrents.clone()
}
