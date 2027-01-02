// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! Client side of the local daemon protocol (docs/daemon.md §2–§3).
//!
//! Every CLI/TUI command that needs the SDK goes through this module: it
//! discovers the daemon from `<data-dir>/run/daemon.json`, starts one when
//! none is running, sends `POST /api/rpc` requests and follows the event
//! stream. No command opens an SDK client itself.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nodestone_core::{Error, ErrorCode, Result};
use serde_json::{json, Value};

use crate::cli::Cli;
use crate::proto::{DaemonFile, Hello, RpcError, RpcResponse, Snapshot, PROTOCOL};

/// Directory holding the runtime files (`daemon.json`, `daemon.lock`, log).
pub fn run_dir() -> PathBuf {
    crate::cli::data_dir().join("run")
}

pub fn daemon_file_path() -> PathBuf {
    run_dir().join("daemon.json")
}

fn unreachable(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::SourceUnreachable, message)
}

/// Maps a protocol error onto the SDK error type so the top-level exit-code
/// mapping (invalid argument → 2, not found → 4, else 1) keeps working.
pub fn to_sdk_error(error: &RpcError) -> Error {
    let code = match error.code.as_str() {
        "invalid_argument" => ErrorCode::InvalidArgument,
        "not_found" => ErrorCode::NotFound,
        "unavailable" => ErrorCode::TorrentUnavailable,
        "cancelled" => ErrorCode::Cancelled,
        "unauthorized" => ErrorCode::NotInitialised,
        _ => ErrorCode::InternalError,
    };
    Error::new(code, error.message.clone())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// A per-process client identifier sent as `X-NodeStone-Client` / `client=`.
pub fn new_client_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let _ = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut seed = [0u8; 16];
    if getrandom::fill(&mut seed).is_ok() {
        return hex(&seed);
    }
    // Fallback mixing of clock and pid; only used if the OS RNG is missing.
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ ((std::process::id() as u64) << 32);
    let mut out = String::new();
    for _ in 0..4 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let bytes = (state >> 16).to_be_bytes();
        out.push_str(&hex(&bytes[..4]));
    }
    out
}

fn next_request_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(3))
        .timeout(Duration::from_secs(180))
        .try_proxy_from_env(false)
        .build()
}

fn quick_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(800))
        .timeout(Duration::from_secs(2))
        .try_proxy_from_env(false)
        .build()
}

/// A live connection to the daemon for one client process.
#[derive(Clone)]
pub struct Daemon {
    base: String,
    token: String,
    pub client_id: String,
    quick: ureq::Agent,
    agent: ureq::Agent,
}

impl Daemon {
    /// `hello`: protocol check + daemon state.
    pub fn hello(&self) -> Result<Hello> {
        let value = self.rpc("hello", json!({}))?;
        let hello: Hello = serde_json::from_value(value)
            .map_err(|error| Error::local(format!("daemon hello: {error}")))?;
        if hello.protocol != PROTOCOL {
            return Err(Error::local(format!(
                "daemon protocol {} does not match this client ({}); restart it with `nodestone daemon restart`",
                hello.protocol, PROTOCOL
            )));
        }
        Ok(hello)
    }

    /// Sends one RPC and returns its `result`.
    pub fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let id = next_request_id();
        let body = json!({"id": id, "method": method, "params": params});
        let response = self
            .agent
            .post(&format!("{}/api/rpc", self.base))
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("X-NodeStone-Client", &self.client_id)
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        match response {
            Ok(response) => {
                let text = response
                    .into_string()
                    .map_err(|error| unreachable(format!("read daemon response: {error}")))?;
                let parsed: RpcResponse = serde_json::from_str(&text).map_err(|error| {
                    unreachable(format!("daemon returned invalid JSON: {error}"))
                })?;
                if let Some(error) = parsed.error {
                    return Err(to_sdk_error(&error));
                }
                Ok(parsed.result.unwrap_or(Value::Null))
            }
            Err(ureq::Error::Status(status, response)) => {
                let text = response.into_string().unwrap_or_default();
                if let Ok(parsed) = serde_json::from_str::<RpcResponse>(&text) {
                    if let Some(error) = parsed.error {
                        if status == 401 && error.code != "unauthorized" {
                            return Err(to_sdk_error(&error));
                        }
                        return Err(to_sdk_error(&error));
                    }
                }
                Err(unreachable(format!(
                    "daemon returned HTTP {status} for `{method}`: {text}"
                )))
            }
            Err(error) => Err(unreachable(format!(
                "cannot reach the nodestone daemon at {}: {error}",
                self.base
            ))),
        }
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let response = self
            .quick
            .get(&format!("{}/api/snapshot", self.base))
            .set("Authorization", &format!("Bearer {}", self.token))
            .call();
        match response {
            Ok(response) => {
                let text = response
                    .into_string()
                    .map_err(|error| unreachable(format!("read snapshot: {error}")))?;
                serde_json::from_str(&text)
                    .map_err(|error| unreachable(format!("daemon snapshot is invalid: {error}")))
            }
            Err(error) => Err(unreachable(format!(
                "cannot reach the nodestone daemon at {}: {error}",
                self.base
            ))),
        }
    }

    /// Opens the SSE event stream in a background thread.
    pub fn subscribe(&self) -> Subscription {
        Subscription::start(
            self.base.clone(),
            self.token.clone(),
            self.client_id.clone(),
        )
    }
}

/// One server-sent event.
#[derive(Debug, Clone)]
pub struct Event {
    pub topic: String,
    pub data: Value,
}

/// Live event subscription; stops when dropped.
pub struct Subscription {
    rx: Receiver<Event>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Subscription {
    fn start(base: String, token: String, client_id: String) -> Self {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("nodestone-events".to_string())
            .spawn(move || event_loop(&base, &token, &client_id, &flag, &tx))
            .ok();
        Self { rx, stop, thread }
    }

    /// Next event if one is already buffered.
    pub fn try_next(&self) -> Option<Event> {
        match self.rx.try_recv() {
            Ok(event) => Some(event),
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => None,
        }
    }

    /// Waits up to `timeout` for the next event.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Event> {
        self.rx.recv_timeout(timeout).ok()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            // Do not block on a read in progress: the stream uses a read
            // timeout, so the thread exits on its own shortly after `stop`.
            let _ = thread;
        }
    }
}

fn event_loop(
    base: &str,
    token: &str,
    client_id: &str,
    stop: &AtomicBool,
    tx: &mpsc::Sender<Event>,
) {
    let stream_agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(3))
        .timeout_read(Duration::from_secs(6))
        .timeout_write(Duration::from_secs(10))
        .try_proxy_from_env(false)
        .build();
    let mut since = 0u64;
    while !stop.load(Ordering::Relaxed) {
        let url = format!("{base}/api/events?since={since}&token={token}&client={client_id}");
        let response = stream_agent.get(&url).call();
        let Ok(response) = response else {
            sleep_interruptible(stop, Duration::from_millis(300));
            continue;
        };
        let reader = BufReader::new(response.into_reader());
        let mut id = 0u64;
        let mut topic = String::new();
        let mut data = String::new();
        for line in reader.lines() {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let Ok(line) = line else {
                break;
            };
            let line = line.strip_suffix('\r').unwrap_or(&line);
            if line.is_empty() {
                if !topic.is_empty() && !data.is_empty() {
                    let value: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
                    if id > since {
                        since = id;
                    }
                    let _ = tx.send(Event {
                        topic: std::mem::take(&mut topic),
                        data: value,
                    });
                    data.clear();
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("id:") {
                id = rest.trim().parse().unwrap_or(id);
            } else if let Some(rest) = line.strip_prefix("event:") {
                topic = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.trim_start());
            }
        }
        if stop.load(Ordering::Relaxed) {
            return;
        }
        sleep_interruptible(stop, Duration::from_millis(200));
    }
}

fn sleep_interruptible(stop: &AtomicBool, total: Duration) {
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn absolutize(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(path) => path,
        Err(_) => {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(path)
            }
        }
    }
}

fn read_daemon_file() -> Option<DaemonFile> {
    let text = std::fs::read_to_string(daemon_file_path()).ok()?;
    serde_json::from_str(&text).ok()
}

/// Probes an existing daemon (no spawning). Returns `None` when no healthy
/// daemon answers; a stale `daemon.json` is removed.
pub fn connect_existing(cli: &Cli) -> Result<Option<Daemon>> {
    let Some(file) = read_daemon_file() else {
        return Ok(None);
    };
    let probe = Daemon {
        base: file.base_url(),
        token: file.token.clone(),
        client_id: new_client_id(),
        quick: quick_agent(),
        agent: agent(),
    };
    let hello = match probe.quick_rpc("hello", json!({})) {
        Ok(value) => match serde_json::from_value::<Hello>(value) {
            Ok(hello) => hello,
            Err(_) => return Ok(None),
        },
        Err(QuickError::Unreachable) => {
            // Dead or stale: remove the file so a new daemon can start.
            let _ = std::fs::remove_file(daemon_file_path());
            return Ok(None);
        }
        Err(QuickError::Rpc(error)) => {
            return Err(to_sdk_error(&error));
        }
    };
    if hello.protocol != PROTOCOL {
        return Err(Error::local(format!(
            "a daemon with protocol {} is running (this client speaks {}); restart it with `nodestone daemon restart`",
            hello.protocol, PROTOCOL
        )));
    }
    check_dirs(cli, &hello)?;
    Ok(Some(Daemon {
        base: probe.base,
        token: probe.token,
        client_id: probe.client_id,
        quick: probe.quick,
        agent: probe.agent,
    }))
}

fn check_dirs(cli: &Cli, hello: &Hello) -> Result<()> {
    let config = crate::cli::build_config(cli)?;
    let cache = absolutize(&config.cache_dir);
    let download = absolutize(&config.download_dir);
    let daemon_cache = absolutize(Path::new(&hello.cache_dir));
    let daemon_download = absolutize(Path::new(&hello.download_dir));
    if cache != daemon_cache || download != daemon_download {
        return Err(Error::new(
            ErrorCode::InvalidArgument,
            format!(
                "the running daemon uses different directories (cache {}, download {}); this command asked for cache {}, download {} — stop it with `nodestone daemon stop` or use the same flags",
                hello.cache_dir,
                hello.download_dir,
                cache.display(),
                download.display()
            ),
        ));
    }
    Ok(())
}

enum QuickError {
    Unreachable,
    Rpc(RpcError),
}

impl Daemon {
    fn quick_rpc(&self, method: &str, params: Value) -> std::result::Result<Value, QuickError> {
        let body = json!({"id": next_request_id(), "method": method, "params": params});
        let response = self
            .quick
            .post(&format!("{}/api/rpc", self.base))
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("X-NodeStone-Client", &self.client_id)
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        match response {
            Ok(response) => {
                let text = response
                    .into_string()
                    .map_err(|_| QuickError::Unreachable)?;
                let parsed: RpcResponse =
                    serde_json::from_str(&text).map_err(|_| QuickError::Unreachable)?;
                match parsed.error {
                    Some(error) => Err(QuickError::Rpc(error)),
                    None => Ok(parsed.result.unwrap_or(Value::Null)),
                }
            }
            Err(ureq::Error::Status(_, response)) => {
                let text = response.into_string().unwrap_or_default();
                match serde_json::from_str::<RpcResponse>(&text) {
                    Ok(parsed) => match parsed.error {
                        Some(error) => Err(QuickError::Rpc(error)),
                        None => Err(QuickError::Unreachable),
                    },
                    Err(_) => Err(QuickError::Unreachable),
                }
            }
            Err(_) => Err(QuickError::Unreachable),
        }
    }
}

/// Global flags that define the daemon's process spec; passed again when the
/// CLI starts a daemon on demand.
fn spec_args(cli: &Cli) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    let mut push = |flag: &str, value: Option<&std::path::Path>| {
        if let Some(value) = value {
            args.push(flag.into());
            args.push(value.as_os_str().to_os_string());
        }
    };
    push("--cache-dir", cli.cache_dir.as_deref());
    push("--download-dir", cli.download_dir.as_deref());
    push("--state-file", cli.state_file.as_deref());
    push("--provider-config", cli.provider_config.as_deref());
    for tracker in &cli.tracker {
        args.push("--tracker".into());
        args.push(tracker.into());
    }
    if let Some(proxy) = &cli.proxy {
        args.push("--proxy".into());
        args.push(proxy.to_string().into());
    }
    if let Some(no_proxy) = &cli.no_proxy {
        args.push("--no-proxy".into());
        args.push(no_proxy.into());
    }
    args
}

/// Spawns `nodestone <global flags> daemon ...` detached from this process.
fn spawn_process(cli: &Cli, extra: &[std::ffi::OsString]) -> Result<()> {
    let exe = std::env::current_exe()
        .map_err(|error| Error::local(format!("cannot find the current executable: {error}")))?;
    std::fs::create_dir_all(run_dir())
        .map_err(|error| Error::local(format!("cannot create {}: {error}", run_dir().display())))?;
    let log_path = run_dir().join("daemon.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();
    let mut command = Command::new(exe);
    command.args(spec_args(cli));
    command.args(extra);
    command.stdin(Stdio::null());
    match log {
        Some(log) => {
            let err = log
                .try_clone()
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null());
            command.stdout(Stdio::from(log)).stderr(err);
        }
        None => {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | DETACHED_PROCESS
        command.creation_flags(0x0800_0000 | 0x0000_0008);
    }
    command
        .spawn()
        .map_err(|error| Error::local(format!("cannot start the nodestone daemon: {error}")))?;
    Ok(())
}

/// `nodestone daemon --ephemeral` for the on-demand process.
fn spawn_daemon(cli: &Cli) -> Result<()> {
    spawn_process(cli, &["daemon".into(), "--ephemeral".into()])
}

/// `nodestone daemon start` / `restart` in the background: a resident daemon
/// carrying the seed and auto-seed options given on the command line.
pub fn spawn_resident(cli: &Cli, args: &crate::cli::DaemonArgs, ephemeral: bool) -> Result<()> {
    let mut extra: Vec<std::ffi::OsString> = vec!["daemon".into()];
    for name in &args.seed {
        extra.push("--seed".into());
        extra.push(name.into());
    }
    for preset in &args.auto_seed {
        extra.push("--auto-seed".into());
        extra.push(preset.into());
    }
    if let Some(rate) = args.upload_rate {
        extra.push("--upload-rate".into());
        extra.push(rate.to_string().into());
    }
    extra.push("--refresh-interval".into());
    extra.push(args.refresh_interval.to_string().into());
    if let Some(namespace) = &args.namespace {
        extra.push("--namespace".into());
        extra.push(namespace.into());
    }
    if ephemeral {
        extra.push("--ephemeral".into());
    }
    spawn_process(cli, &extra)
}

/// Waits until a daemon started by [`spawn_resident`] answers and its SDK is
/// ready.
pub fn wait_for_daemon(cli: &Cli) -> Result<Daemon> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(daemon) = connect_existing(cli)? {
            wait_ready(&daemon)?;
            return Ok(daemon);
        }
        if Instant::now() >= deadline {
            return Err(Error::local(format!(
                "the nodestone daemon did not start within 60s (see {})",
                run_dir().join("daemon.log").display()
            )));
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// Returns a connection to the daemon, starting one when none is running, and
/// waits until the SDK client is ready.
pub fn ensure(cli: &Cli) -> Result<Daemon> {
    if let Some(daemon) = connect_existing(cli)? {
        let hello = wait_ready(&daemon)?;
        check_dirs(cli, &hello)?;
        return Ok(daemon);
    }
    spawn_daemon(cli)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(daemon) = connect_existing(cli)? {
            let hello = wait_ready(&daemon)?;
            check_dirs(cli, &hello)?;
            return Ok(daemon);
        }
        if Instant::now() >= deadline {
            return Err(Error::local(format!(
                "the nodestone daemon did not start within 60s (see {})",
                run_dir().join("daemon.log").display()
            )));
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

fn wait_ready(daemon: &Daemon) -> Result<Hello> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match daemon.quick_rpc("hello", json!({})) {
            Ok(value) => {
                if let Ok(hello) = serde_json::from_value::<Hello>(value) {
                    if hello.protocol != PROTOCOL {
                        return Err(Error::local(format!(
                            "daemon protocol {} does not match this client ({}); restart it with `nodestone daemon restart`",
                            hello.protocol, PROTOCOL
                        )));
                    }
                    if hello.state == "ready" {
                        return Ok(hello);
                    }
                }
            }
            Err(QuickError::Rpc(error)) => return Err(to_sdk_error(&error)),
            Err(QuickError::Unreachable) => {}
        }
        if Instant::now() >= deadline {
            return Err(Error::local(
                "the nodestone daemon is still starting; try again shortly".to_string(),
            ));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Sends a task submit request and returns the task id plus whether it was
/// merged into an already running task.
pub fn submit_task(daemon: &Daemon, kind: &str, params: Value) -> Result<(u64, bool)> {
    let value = daemon.rpc("task.submit", json!({"kind": kind, "params": params}))?;
    let id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
    let merged = value
        .get("merged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if id == 0 {
        return Err(Error::local("daemon task.submit returned no task id"));
    }
    Ok((id, merged))
}
