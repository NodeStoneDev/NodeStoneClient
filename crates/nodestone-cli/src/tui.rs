//! Neovim-style terminal interface for the NodeStone client.
//!
//! Layout (top to bottom): a tab line like Neovim's bufferline, a left
//! `TREE` sidebar listing the manifest's torrents, a main editor-like pane
//! showing the selected torrent or a task result, a bottom `MESSAGES` pane,
//! and a statusline + command line. `Tab` switches focus between the tree and
//! the main pane, `/` filters the listing, `:` opens a command line with
//! completion (the same candidates as the shell completer), and `?` shows
//! keybindings.
//!
//! The whole screen is rendered from an explicit [`App`] state through
//! [`draw_ui`], which takes any [`ratatui::Frame`]: unit tests drive it with a
//! `TestBackend` at a fixed size.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use nodestone_core::{Error, Result, SeedStatus, TorrentListing, TorrentMeta};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Paragraph, Row, Sparkline, Table, TableState, Wrap,
};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use nodestone_diagnostics::{CurveBuilder, SpeedCurve, TotalsTracker, DEFAULT_BUCKET_MS};

use crate::cli::Cli;
use crate::dclient::{Daemon, Subscription};
use crate::output::{human_bytes, human_rate};
use crate::state::SeedEntry;

/// Terminal palette modelled on the default Tokyo Night scheme used by the
/// user's Neovim, so the client looks at home in the same terminal.
mod palette {
    use ratatui::style::Color;

    pub const BG: Color = Color::Rgb(0x1a, 0x1b, 0x26);
    pub const PANEL: Color = Color::Rgb(0x1e, 0x20, 0x30);
    pub const SEL: Color = Color::Rgb(0x36, 0x3c, 0x58);
    pub const FG: Color = Color::Rgb(0xc0, 0xca, 0xf5);
    pub const DIM: Color = Color::Rgb(0x56, 0x5f, 0x89);
    pub const BLUE: Color = Color::Rgb(0x7a, 0xa2, 0xf7);
    pub const GREEN: Color = Color::Rgb(0x9e, 0xce, 0x6a);
    pub const YELLOW: Color = Color::Rgb(0xe0, 0xaf, 0x68);
    pub const RED: Color = Color::Rgb(0xf7, 0x76, 0x8e);
    pub const PURPLE: Color = Color::Rgb(0xbb, 0x9a, 0xf7);
    pub const CYAN: Color = Color::Rgb(0x7d, 0xcf, 0xff);
}

/// What the main pane is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// Detail of the selected torrent in the sidebar.
    Detail,
    /// Output of the most recent command run from the TUI.
    Output,
}

/// A simple text buffer for the `:` command line.
#[derive(Debug, Clone, Default)]
pub struct CommandLine {
    pub text: String,
    pub cursor: usize,
}

impl CommandLine {
    pub fn new() -> Self {
        Self::default()
    }

    fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    fn byte_index(&self, char_index: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_index)
            .map(|(i, _)| i)
            .unwrap_or(self.text.len())
    }

    pub fn insert(&mut self, c: char) {
        let at = self.byte_index(self.cursor);
        self.text.insert(at, c);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let at = self.byte_index(self.cursor);
        let prev = self.byte_index(self.cursor - 1);
        self.text.replace_range(prev..at, "");
        self.cursor -= 1;
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.char_len() {
            return;
        }
        let at = self.byte_index(self.cursor);
        let next = self.byte_index(self.cursor + 1);
        self.text.replace_range(at..next, "");
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.char_len());
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.char_len();
    }

    /// Removes and returns the word before the cursor (Alt-Backspace).
    pub fn kill_word(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let mut start = self.cursor;
        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        let from = self.byte_index(start);
        let to = self.byte_index(self.cursor);
        self.text.replace_range(from..to, "");
        self.cursor = start;
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }
}

/// One line in the message log.
#[derive(Debug, Clone)]
pub struct Message {
    pub text: String,
    pub kind: MessageKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    Info,
    Success,
    Error,
}

/// Progress reported by a background task.
#[derive(Debug, Clone, Default)]
pub struct TaskProgress {
    pub line: String,
}

/// In-memory speed history for the current task, drawn as a curve in the
/// main pane. Rates are derived from byte deltas between progress callbacks.
#[derive(Debug, Default)]
pub struct SpeedTracker {
    tracker: TotalsTracker,
    builder: Option<CurveBuilder>,
    last_rate: f64,
}

impl SpeedTracker {
    /// Forgets the previous task's curve.
    pub fn reset(&mut self) {
        self.tracker = TotalsTracker::new();
        self.builder = None;
        self.last_rate = 0.0;
    }

    /// Feeds one progress callback.
    pub fn push(&mut self, elapsed_ms: u64, bytes_done: i64, rate: f64) {
        if let Some(rate) = self
            .tracker
            .push(elapsed_ms, Some(bytes_done as f64), Some(rate))
        {
            self.last_rate = rate;
            self.builder
                .get_or_insert_with(|| CurveBuilder::new(DEFAULT_BUCKET_MS))
                .push(elapsed_ms, rate);
        }
    }

    /// Most recent instantaneous rate, bytes per second.
    pub fn last_rate(&self) -> f64 {
        self.last_rate
    }

    /// Curve built so far, if any samples were recorded.
    pub fn curve(&self) -> Option<SpeedCurve> {
        self.builder.as_ref().and_then(CurveBuilder::curve)
    }
}

/// A running background task.
pub struct Task {
    /// The daemon-side task id.
    id: u64,
    progress: TaskProgress,
    /// A manifest refresh refreshes the listing when it completes.
    refresh: bool,
    /// When the task started, for speed curve timestamps.
    started: Instant,
}

/// Where the focus is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Tree,
    Main,
}

/// What mode the editor is in (statusline indicator).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
    Command,
    Help,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Mode::Normal => "NORMAL",
            Mode::Insert => "INSERT",
            Mode::Command => "COMMAND",
            Mode::Help => "HELP",
        }
    }

    fn color(self) -> Color {
        match self {
            Mode::Normal => palette::BLUE,
            Mode::Insert => palette::GREEN,
            Mode::Command => palette::YELLOW,
            Mode::Help => palette::PURPLE,
        }
    }
}

/// The whole TUI state. Kept free of terminal I/O so tests can drive it.
pub struct App {
    cli: Cli,
    pub listings: Vec<TorrentListing>,
    /// Indexes into `listings` after the `/` filter.
    pub visible: Vec<usize>,
    pub filter: String,
    pub table: TableState,
    pub view: View,
    pub focus: Focus,
    pub mode: Mode,
    pub command: CommandLine,
    pub completion: Vec<String>,
    pub completion_index: Option<usize>,
    pub messages: VecDeque<Message>,
    pub output: Vec<String>,
    pub output_scroll: usize,
    pub detail_scroll: usize,
    pub detail: Option<TorrentMeta>,
    pub detail_error: Option<String>,
    /// Seeds in the daemon's live seed set (the only place they exist).
    pub seeds: Vec<SeedEntry>,
    pub seed_status: Vec<SeedStatus>,
    pub manifest_revision: i64,
    pub manifest_error: Option<String>,
    pub task: Option<Task>,
    pub show_help: bool,
    pub cached_dir: PathBuf,
    /// Download speed curve of the current (or most recent) task.
    pub speed: SpeedTracker,
    /// Connection to the daemon, opened on first use.
    daemon: Option<Daemon>,
    /// The daemon's event stream, opened together with `daemon`.
    events: Option<Subscription>,
}

impl App {
    /// Builds the state and loads the manifest listing.
    ///
    /// When the daemon cannot be reached (for example a fresh install in an
    /// offline environment) the interface still opens with the error shown in
    /// the messages pane, so the command line and help remain usable.
    pub fn new(cli: Cli) -> Self {
        let cached_dir = crate::cli::data_dir();
        let mut app = App {
            cli,
            listings: Vec::new(),
            visible: Vec::new(),
            filter: String::new(),
            table: TableState::default(),
            view: View::Detail,
            focus: Focus::Tree,
            mode: Mode::Normal,
            command: CommandLine::new(),
            completion: Vec::new(),
            completion_index: None,
            messages: VecDeque::new(),
            output: Vec::new(),
            output_scroll: 0,
            detail_scroll: 0,
            detail: None,
            detail_error: None,
            seeds: Vec::new(),
            seed_status: Vec::new(),
            manifest_revision: -1,
            manifest_error: None,
            task: None,
            show_help: false,
            cached_dir,
            speed: SpeedTracker::default(),
            daemon: None,
            events: None,
        };
        app.push_message(MessageKind::Info, "press ? for keybindings, :q to quit");
        let _ = app.connect();
        app.reload();
        app
    }

    /// Ensures the daemon is up and subscribes to its event stream once.
    fn connect(&mut self) -> std::result::Result<(), String> {
        if self.daemon.is_none() {
            let mut cli = self.cli.clone();
            // A TUI is a direct user session: never keep a proxy between peers.
            if cli.proxy.is_none() {
                cli.proxy = Some(crate::cli::ProxyChoice::Disabled);
            }
            let daemon = crate::dclient::ensure(&cli).map_err(|error| error.to_string())?;
            let events = daemon.subscribe();
            self.seeds = seeds_from_snapshot(&daemon.snapshot().map_err(|e| e.to_string())?);
            self.daemon = Some(daemon);
            self.events = Some(events);
        }
        Ok(())
    }

    /// Loads the listing from the daemon's cached manifest, then spawns a
    /// background refresh when nothing is cached yet.
    fn reload(&mut self) {
        match self.manifest(false) {
            Ok(()) => {
                if self.listings.is_empty() {
                    spawn_job(self, JobKind::Refresh);
                }
            }
            Err(error) => {
                self.manifest_error = Some(error.clone());
                self.push_message(MessageKind::Error, format!("manifest: {error}"));
            }
        }
    }

    /// Fetches the manifest listing (optionally refreshing it first).
    fn manifest(&mut self, refresh: bool) -> std::result::Result<(), String> {
        self.connect()?;
        let daemon = self.daemon.as_ref().expect("connected");
        let view = daemon
            .rpc("manifest.list", serde_json::json!({ "refresh": refresh }))
            .map_err(|error| error.to_string())?;
        self.apply_manifest(&view)
    }

    fn apply_manifest(&mut self, view: &serde_json::Value) -> std::result::Result<(), String> {
        let listings: Vec<TorrentListing> =
            serde_json::from_value(view.get("torrents").cloned().unwrap_or_default())
                .map_err(|error| format!("manifest listings: {error}"))?;
        self.manifest_revision = view.get("revision").and_then(|v| v.as_i64()).unwrap_or(-1);
        self.listings = listings;
        self.manifest_error = None;
        self.apply_filter();
        Ok(())
    }

    /// Applies the `/` filter to the listing and keeps the selection in range.
    pub fn apply_filter(&mut self) {
        let needle = self.filter.to_lowercase();
        self.visible = self
            .listings
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                needle.is_empty()
                    || l.name.to_lowercase().contains(&needle)
                    || l.namespace.to_lowercase().contains(&needle)
                    || l.torrenthash.to_lowercase().contains(&needle)
            })
            .map(|(i, _)| i)
            .collect();
        if self.visible.is_empty() {
            self.table.select(None);
            self.detail = None;
        } else {
            let current = self
                .table
                .selected()
                .unwrap_or(0)
                .min(self.visible.len() - 1);
            self.table.select(Some(current));
        }
        self.detail = None;
        self.detail_error = None;
    }

    pub fn selected_listing(&self) -> Option<&TorrentListing> {
        self.table
            .selected()
            .and_then(|i| self.visible.get(i))
            .and_then(|i| self.listings.get(*i))
    }

    pub fn push_message(&mut self, kind: MessageKind, text: impl Into<String>) {
        self.messages.push_back(Message {
            kind,
            text: text.into(),
        });
        while self.messages.len() > 200 {
            self.messages.pop_front();
        }
    }

    /// Loads torrent details for the selected row through the daemon.
    pub fn refresh_detail(&mut self) {
        let Some(listing) = self.selected_listing().cloned() else {
            return;
        };
        if let Err(error) = self.connect() {
            self.detail_error = Some(error);
            return;
        }
        let daemon = self.daemon.as_ref().expect("connected");
        match daemon.rpc(
            "torrent.detail",
            serde_json::json!({ "hash_or_name": listing.torrenthash }),
        ) {
            Ok(view) => match serde_json::from_value::<TorrentMeta>(
                view.get("meta").cloned().unwrap_or_default(),
            ) {
                Ok(meta) => {
                    self.detail = Some(meta);
                    self.detail_error = None;
                }
                Err(error) => {
                    self.detail = None;
                    self.detail_error = Some(format!("torrent metadata: {error}"));
                }
            },
            Err(error) => {
                self.detail = None;
                self.detail_error = Some(error.to_string());
            }
        }
    }

    /// Refreshes seed status from the daemon's seed set.
    pub fn refresh_seeds(&mut self) {
        if self.connect().is_err() {
            return;
        }
        let daemon = self.daemon.as_ref().expect("connected");
        if let Ok(view) = daemon.rpc("seed.list", serde_json::json!({})) {
            if let Ok(seeds) = serde_json::from_value::<Vec<crate::proto::SeedView>>(
                view.get("seeds").cloned().unwrap_or_default(),
            ) {
                self.apply_seeds(&seeds);
            }
        }
    }

    fn apply_seeds(&mut self, seeds: &[crate::proto::SeedView]) {
        self.seed_status = seeds.iter().map(|seed| seed.status.clone()).collect();
        self.seeds = seeds
            .iter()
            .map(|seed| SeedEntry {
                torrenthash: seed.status.torrenthash.clone(),
                name: seed.status.name.clone(),
                torrent_file: String::new(),
                content_path: String::new(),
                added_unix: seed.added_unix,
                enabled: true,
            })
            .collect();
    }

    pub fn seed_status_for(&self, hash: &str) -> Option<&SeedStatus> {
        self.seed_status
            .iter()
            .find(|s| s.torrenthash.eq_ignore_ascii_case(hash))
    }

    pub fn seed_recorded(&self, hash: &str) -> bool {
        self.seeds
            .iter()
            .any(|s| s.torrenthash.eq_ignore_ascii_case(hash) && s.enabled)
    }

    /// Whether a background task is running (blocks new tasks).
    pub fn busy(&self) -> bool {
        self.task.is_some()
    }

    /// Drains task events from the daemon stream; returns true if anything
    /// changed. Events for other clients' tasks are ignored.
    pub fn tick_task(&mut self) -> bool {
        let task_id = self.task.as_ref().map(|task| task.id);
        let mut changed = false;
        let mut finished: Option<(bool, Vec<String>, String, bool)> = None;
        let mut events = self.events.as_ref().map(|_| Vec::new());
        if let Some(buffer) = events.as_mut() {
            if let Some(subscription) = &self.events {
                while let Some(event) = subscription.try_next() {
                    buffer.push(event);
                }
            }
        }
        for event in events.unwrap_or_default() {
            match event.topic.as_str() {
                "resync" => {
                    self.refresh_seeds();
                    let _ = self.manifest(false);
                    changed = true;
                }
                "seed.status" => {
                    if let Ok(seeds) = serde_json::from_value::<Vec<crate::proto::SeedView>>(
                        event.data.get("seeds").cloned().unwrap_or_default(),
                    ) {
                        self.apply_seeds(&seeds);
                        changed = true;
                    }
                }
                "manifest.updated" => {
                    let _ = self.manifest(false);
                    changed = true;
                }
                "task.progress" => {
                    let (Some(id), Some(task)) = (task_id, self.task.as_mut()) else {
                        continue;
                    };
                    if event.data.get("id").and_then(|v| v.as_u64()) != Some(id) {
                        continue;
                    }
                    let bytes_done = event
                        .data
                        .get("bytes_done")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    let rate = event
                        .data
                        .get("rate")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    if bytes_done > 0 {
                        let elapsed_ms = task.started.elapsed().as_millis() as u64;
                        self.speed.push(elapsed_ms, bytes_done, rate);
                    }
                    let line = event
                        .data
                        .get("line")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let phase = event
                        .data
                        .get("phase")
                        .and_then(|v| v.as_str())
                        .unwrap_or("downloading");
                    task.progress = TaskProgress {
                        line: progress_line(phase, &line),
                    };
                    changed = true;
                }
                "task.finished" => {
                    let Some(id) = task_id else { continue };
                    if event.data.get("id").and_then(|v| v.as_u64()) != Some(id) {
                        continue;
                    }
                    let status = event
                        .data
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("failed");
                    let lines: Vec<String> = event
                        .data
                        .get("lines")
                        .and_then(|v| v.as_array())
                        .map(|lines| {
                            lines
                                .iter()
                                .filter_map(|line| line.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    let error = event
                        .data
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let result = event.data.get("result").cloned().unwrap_or_default();
                    let ok = status == "done";
                    let notice = match status {
                        "done" => task_notice(&result, &lines),
                        "cancelled" => "task cancelled".to_string(),
                        _ => format!("task failed: {error}"),
                    };
                    let refresh = self.task.as_ref().is_some_and(|task| task.refresh);
                    finished = Some((ok, lines, notice, refresh));
                    break;
                }
                _ => {}
            }
        }
        if let Some((ok, mut lines, notice, refresh)) = finished {
            self.task = None;
            if lines.is_empty() {
                lines.push(notice.clone());
            }
            self.output = lines;
            self.output_scroll = 0;
            self.view = View::Output;
            self.push_message(
                if ok {
                    MessageKind::Success
                } else {
                    MessageKind::Error
                },
                notice,
            );
            if refresh && ok {
                let _ = self.manifest(false);
            }
            self.refresh_seeds();
            return true;
        }
        changed
    }
}

fn seeds_from_snapshot(snapshot: &crate::proto::Snapshot) -> Vec<SeedEntry> {
    snapshot
        .seeds
        .iter()
        .map(|seed| SeedEntry {
            torrenthash: seed.status.torrenthash.clone(),
            name: seed.status.name.clone(),
            torrent_file: String::new(),
            content_path: String::new(),
            added_unix: seed.added_unix,
            enabled: true,
        })
        .collect()
}

/// Formats a daemon progress line the way the TUI has always shown it.
fn progress_line(phase: &str, line: &str) -> String {
    if line.is_empty() {
        return String::new();
    }
    match phase {
        "preparing" => format!("preparing {line}"),
        _ => line.to_string(),
    }
}

fn task_notice(result: &serde_json::Value, lines: &[String]) -> String {
    match result.get("kind").and_then(|v| v.as_str()) {
        Some("refresh") => {
            let revision = result
                .get("revision")
                .and_then(|v| v.as_i64())
                .unwrap_or(-1);
            format!("manifest refreshed (revision {revision})")
        }
        _ => lines
            .last()
            .cloned()
            .unwrap_or_else(|| "task finished".to_string()),
    }
}

/// Kinds of background task the TUI can run.
enum JobKind {
    Download { hash: String },
    Seed { hash: String },
    Refresh,
}

/// Submits one daemon task. Progress and completion arrive through the event
/// stream subscribed in `App::connect`; there is no local worker thread.
fn spawn_job(app: &mut App, kind: JobKind) {
    if app.busy() {
        app.push_message(MessageKind::Info, "a task is already running");
        return;
    }
    let label = match &kind {
        JobKind::Download { hash } => format!("download {}", short_hash(hash)),
        JobKind::Seed { hash } => format!("seed {}", short_hash(hash)),
        JobKind::Refresh => "refresh manifest".to_string(),
    };
    if let Err(error) = app.connect() {
        app.push_message(MessageKind::Error, format!("daemon: {error}"));
        return;
    }
    let daemon = app.daemon.as_ref().expect("connected");
    let submitted = match &kind {
        JobKind::Refresh => daemon.rpc("manifest.refresh", serde_json::json!({})),
        JobKind::Download { hash } => {
            let params = crate::proto::DownloadParams {
                hash: Some(hash.clone()),
                label: Some(label.clone()),
                ..crate::proto::DownloadParams::default()
            };
            daemon.rpc(
                "task.submit",
                serde_json::json!({ "kind": "download", "params": params }),
            )
        }
        JobKind::Seed { hash } => {
            daemon.rpc("seed.add", serde_json::json!({ "name_or_hash": hash }))
        }
    };
    let result = match submitted {
        Ok(result) => result,
        Err(error) => {
            app.push_message(MessageKind::Error, error.to_string());
            return;
        }
    };
    // `manifest.refresh` and `task.submit` both answer with the task id;
    // `seed.add` returns `task` only when the files still have to download,
    // and an already-seeded or locally complete seed reports its state.
    let task_id = result
        .get("id")
        .and_then(|value| value.as_u64())
        .or_else(|| result.get("task").and_then(|value| value.as_u64()));
    let Some(id) = task_id else {
        let state = result
            .get("state")
            .and_then(|value| value.as_str())
            .unwrap_or("queued");
        let name = result
            .get("name")
            .and_then(|value| value.as_str())
            .unwrap_or(&label);
        app.push_message(MessageKind::Success, format!("seed {name}: {state}"));
        app.refresh_seeds();
        return;
    };
    app.speed.reset();
    let refresh = matches!(kind, JobKind::Refresh);
    app.task = Some(Task {
        id,
        progress: TaskProgress {
            line: format!("{label}: starting…"),
        },
        refresh,
        started: Instant::now(),
    });
}

fn short_hash(hash: &str) -> String {
    if hash.len() > 12 {
        format!("{}…{}", &hash[..8], &hash[hash.len() - 4..])
    } else {
        hash.to_string()
    }
}

fn payload_bytes(meta: &TorrentMeta) -> i64 {
    meta.real_files().map(|f| f.size.max(0)).sum()
}

fn truncate(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    if width <= 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = UnicodeWidthStr::width(c.to_string().as_str());
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Draws the complete interface for `app` onto any ratatui frame.
pub fn draw_ui(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    frame.render_widget(
        Block::default().style(Style::default().bg(palette::BG)),
        area,
    );

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // tabline
            Constraint::Min(5),    // tree + main
            Constraint::Length(4), // messages
            Constraint::Length(1), // statusline
            Constraint::Length(1), // command line
        ])
        .split(area);

    render_tabline(frame, rows[0], app);

    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(30), Constraint::Percentage(70)])
        .split(rows[1]);
    render_tree(frame, columns[0], app);
    render_main(frame, columns[1], app);
    render_messages(frame, rows[2], app);
    render_statusline(frame, rows[3], app);
    // The completion menu opens upward from the command line, nvim-style,
    // floating over the messages and statusline rows while it is visible.
    let menu_room = Rect::new(area.x, area.y, area.width, rows[4].y.saturating_sub(area.y));
    render_command_line(frame, rows[4], menu_room, app);

    if app.show_help {
        render_help_popup(frame, area, app);
    }
}

fn render_tabline(frame: &mut Frame, area: Rect, app: &App) {
    let seed_count = app.seeds.iter().filter(|s| s.enabled).count();
    let tabs = vec![
        Span::styled(
            format!(
                " {} ",
                truncate(
                    &app.selected_listing()
                        .map(|l| l.name.clone())
                        .unwrap_or_else(|| "manifest".into()),
                    28
                )
            ),
            Style::default()
                .fg(palette::BG)
                .bg(palette::BLUE)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" seeds:{seed_count} "),
            Style::default().fg(palette::DIM).bg(palette::PANEL),
        ),
        Span::styled(
            format!(
                " rev:{} ",
                if app.manifest_revision >= 0 {
                    app.manifest_revision.to_string()
                } else {
                    "?".into()
                }
            ),
            Style::default().fg(palette::DIM).bg(palette::PANEL),
        ),
        Span::styled(
            format!(" {} ", env!("CARGO_PKG_VERSION")),
            Style::default().fg(palette::DIM).bg(palette::PANEL),
        ),
    ];
    let right = Span::styled(
        format!(" {} ", app.cached_dir.display()),
        Style::default().fg(palette::DIM),
    );
    let left_width: usize = tabs.iter().map(|s| s.width()).sum();
    let space = (area.width as usize)
        .saturating_sub(left_width)
        .saturating_sub(right.width());
    let mut line = Line::from(tabs);
    line.push_span(Span::raw(" ".repeat(space)));
    line.push_span(right);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(palette::PANEL)),
        area,
    );
}

fn render_tree(frame: &mut Frame, area: Rect, app: &mut App) {
    let focused = app.focus == Focus::Tree;
    let title = if app.filter.is_empty() {
        format!(" TREE  {} ", app.visible.len())
    } else {
        format!(
            " TREE  {}/{}  /{} ",
            app.visible.len(),
            app.listings.len(),
            app.filter
        )
    };
    let border_style = if focused {
        Style::default().fg(palette::BLUE)
    } else {
        Style::default().fg(palette::DIM)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title(Span::styled(title, Style::default().fg(palette::CYAN)))
        .style(Style::default().bg(palette::PANEL).fg(palette::FG));
    let rows: Vec<Row> = app
        .visible
        .iter()
        .filter_map(|i| app.listings.get(*i))
        .map(|listing| {
            let seeded = app.seed_recorded(&listing.torrenthash);
            let icon = if seeded { "●" } else { "○" };
            let color = if listing.delivery_kind == "url" {
                palette::GREEN
            } else if listing.delivery_kind == "magnetic" {
                palette::YELLOW
            } else {
                palette::FG
            };
            Row::new(vec![
                Span::styled(icon, Style::default().fg(palette::GREEN)),
                Span::styled(listing.name.clone(), Style::default().fg(color)),
            ])
        })
        .collect();
    let table = Table::new(rows, [Constraint::Length(2), Constraint::Min(0)])
        .block(block)
        .column_spacing(1)
        .row_highlight_style(
            Style::default()
                .bg(palette::SEL)
                .fg(palette::FG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");
    frame.render_stateful_widget(table, area, &mut app.table);
}

fn render_main(frame: &mut Frame, area: Rect, app: &mut App) {
    let curve = app.speed.curve();
    let current_rate = app.speed.last_rate();
    let show_speed =
        curve.as_ref().is_some_and(|curve| !curve.rates.is_empty()) && area.height >= 12;
    let (content, speed_area) = if show_speed {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(4), Constraint::Length(5)])
            .split(area);
        (rows[0], Some(rows[1]))
    } else {
        (area, None)
    };
    match app.view {
        View::Detail => render_detail(frame, content, app),
        View::Output => render_output(frame, content, app),
    }
    if let (Some(curve), Some(speed_area)) = (curve, speed_area) {
        render_speed(frame, speed_area, &curve, current_rate);
    }
}

/// Draws the download speed curve below the main pane.
fn render_speed(frame: &mut Frame, area: Rect, curve: &SpeedCurve, current_rate: f64) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette::DIM))
        .title(Span::styled(
            format!(
                " SPEED  now {}  max {}  avg {} ",
                human_rate(current_rate),
                human_rate(curve.max_rate),
                human_rate(curve.average_rate)
            ),
            Style::default().fg(palette::CYAN),
        ))
        .style(Style::default().bg(palette::PANEL).fg(palette::FG));
    // Sparkline units are KiB/s so slow links still register a bar.
    let data: Vec<u64> = curve
        .rates
        .iter()
        .map(|rate| (*rate / 1024.0).round().max(0.0) as u64)
        .collect();
    let max = data.iter().copied().max().unwrap_or(1).max(1);
    let sparkline = Sparkline::default()
        .block(block)
        .data(data)
        .max(max)
        .style(Style::default().fg(palette::GREEN));
    frame.render_widget(sparkline, area);
}

fn render_detail(frame: &mut Frame, area: Rect, app: &mut App) {
    let focused = app.focus == Focus::Main;
    let border_style = if focused {
        Style::default().fg(palette::BLUE)
    } else {
        Style::default().fg(palette::DIM)
    };
    let Some(listing) = app.selected_listing().cloned() else {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .title(Span::styled(" DETAIL ", Style::default().fg(palette::CYAN)))
            .style(Style::default().bg(palette::PANEL).fg(palette::FG));
        let text = if app.manifest_error.is_some() {
            "cannot load the manifest — see :messages / the MESSAGES pane\n\n:refresh\tretry the manifest\n:q\tquit"
        } else {
            "no torrent selected\n\n/ to filter, :refresh to fetch the manifest"
        };
        frame.render_widget(
            Paragraph::new(text)
                .block(block)
                .style(Style::default().fg(palette::DIM))
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    };

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled("name       ", Style::default().fg(palette::DIM)),
        Span::styled(
            listing.name.clone(),
            Style::default()
                .fg(palette::CYAN)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("namespace  ", Style::default().fg(palette::DIM)),
        Span::styled(listing.namespace.clone(), Style::default().fg(palette::FG)),
    ]));
    lines.push(Line::from(vec![
        Span::styled("hash       ", Style::default().fg(palette::DIM)),
        Span::styled(
            listing.torrenthash.clone(),
            Style::default().fg(palette::FG),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("delivery   ", Style::default().fg(palette::DIM)),
        Span::styled(
            listing.delivery_kind.clone(),
            Style::default().fg(palette::GREEN),
        ),
        Span::styled("   size ", Style::default().fg(palette::DIM)),
        Span::styled(
            if listing.total_size >= 0 {
                human_bytes(listing.total_size)
            } else {
                "?".into()
            },
            Style::default().fg(palette::FG),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("seeded     ", Style::default().fg(palette::DIM)),
        if app.seed_recorded(&listing.torrenthash) {
            Span::styled("yes (in state.json)", Style::default().fg(palette::GREEN))
        } else {
            Span::styled("no", Style::default().fg(palette::DIM))
        },
    ]));

    if let Some(status) = app.seed_status_for(&listing.torrenthash) {
        lines.push(Line::from(vec![
            Span::styled("live       ", Style::default().fg(palette::DIM)),
            Span::styled(
                format!(
                    "{}  {} peers  up {}",
                    status.state.as_str(),
                    status.num_peers,
                    human_rate(status.upload_rate)
                ),
                Style::default().fg(palette::YELLOW),
            ),
        ]));
    }

    lines.push(Line::from(""));
    match (&app.detail, &app.detail_error) {
        (Some(meta), _) if meta.torrenthash.eq_ignore_ascii_case(&listing.torrenthash) => {
            lines.push(Line::from(Span::styled(
                format!(
                    "torrent metadata: {} files, {} payload",
                    meta.real_file_count,
                    human_bytes(payload_bytes(meta))
                ),
                Style::default()
                    .fg(palette::GREEN)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(Span::styled(
                "─ file list ─",
                Style::default().fg(palette::DIM),
            )));
            for file in meta.real_files().take(500) {
                let url = file.orig_url.clone().unwrap_or_default();
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{:>10}  ", human_bytes(file.size)),
                        Style::default().fg(palette::DIM),
                    ),
                    Span::styled(file.rel_path.clone(), Style::default().fg(palette::FG)),
                    Span::styled(
                        if url.is_empty() {
                            String::new()
                        } else {
                            format!("  ← {}", redact(&url))
                        },
                        Style::default().fg(palette::DIM),
                    ),
                ]));
            }
        }
        (_, Some(error)) => {
            lines.push(Line::from(Span::styled(
                format!("metadata error: {error}"),
                Style::default().fg(palette::RED),
            )));
        }
        _ => {
            lines.push(Line::from(Span::styled(
                "press Enter to load torrent metadata and file list",
                Style::default().fg(palette::DIM),
            )));
        }
    }

    let height = lines.len() as u16;
    let inner_height = area.height.saturating_sub(2);
    let max_scroll = height.saturating_sub(inner_height) as usize;
    app.detail_scroll = app.detail_scroll.min(max_scroll);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title(Span::styled(" DETAIL ", Style::default().fg(palette::CYAN)))
        .style(Style::default().bg(palette::PANEL).fg(palette::FG));
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .scroll((app.detail_scroll as u16, 0))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_output(frame: &mut Frame, area: Rect, app: &mut App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette::BLUE))
        .title(Span::styled(" OUTPUT ", Style::default().fg(palette::CYAN)))
        .style(Style::default().bg(palette::PANEL).fg(palette::FG));
    let lines: Vec<Line> = app
        .output
        .iter()
        .map(|line| {
            let style = if line.starts_with("FAIL") || line.starts_with("error") {
                Style::default().fg(palette::RED)
            } else if line.starts_with("ok") || line.starts_with("torrent") {
                Style::default().fg(palette::GREEN)
            } else {
                Style::default().fg(palette::FG)
            };
            Line::from(Span::styled(line.clone(), style))
        })
        .collect();
    let inner_height = area.height.saturating_sub(2);
    let max_scroll = (lines.len() as u16).saturating_sub(inner_height) as usize;
    app.output_scroll = app.output_scroll.min(max_scroll);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .scroll((app.output_scroll as u16, 0))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_messages(frame: &mut Frame, area: Rect, app: &App) {
    let visible_rows = area.height.saturating_sub(2) as usize;
    let start = app.messages.len().saturating_sub(visible_rows);
    let lines: Vec<Line> = app
        .messages
        .iter()
        .skip(start)
        .map(|message| {
            let (prefix, color) = match message.kind {
                MessageKind::Info => ("· ", palette::DIM),
                MessageKind::Success => ("✓ ", palette::GREEN),
                MessageKind::Error => ("✗ ", palette::RED),
            };
            Line::from(vec![
                Span::styled(prefix, Style::default().fg(color)),
                Span::styled(message.text.clone(), Style::default().fg(color)),
            ])
        })
        .collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette::DIM))
        .title(Span::styled(
            " MESSAGES ",
            Style::default().fg(palette::CYAN),
        ))
        .style(Style::default().bg(palette::BG).fg(palette::FG));
    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: true }),
        area,
    );
}

fn render_statusline(frame: &mut Frame, area: Rect, app: &App) {
    let mode = Span::styled(
        format!(" {} ", app.mode.label()),
        Style::default()
            .fg(palette::BG)
            .bg(app.mode.color())
            .add_modifier(Modifier::BOLD),
    );
    let focus_label = match app.focus {
        Focus::Tree => "TREE",
        Focus::Main => "MAIN",
    };
    let dirty = if app.filter.is_empty() {
        String::new()
    } else {
        format!("  filter:{}", app.filter)
    };
    let left = vec![
        mode,
        Span::styled(
            format!(" {focus_label}{dirty} "),
            Style::default().fg(palette::FG).bg(palette::PANEL),
        ),
    ];
    let right_text = if let Some(task) = &app.task {
        format!(" ⚙ {} ", truncate(&task.progress.line, 48))
    } else if let Some(listing) = app.selected_listing() {
        format!(" {}  {} ", listing.name, short_hash(&listing.torrenthash))
    } else {
        String::new()
    };
    let left_width: usize = left.iter().map(|s| s.width()).sum();
    let right = Span::styled(
        format!("{right_text} "),
        Style::default().fg(palette::DIM).bg(palette::PANEL),
    );
    let space = (area.width as usize)
        .saturating_sub(left_width)
        .saturating_sub(right.width());
    let mut line = Line::from(left);
    line.push_span(Span::styled(
        " ".repeat(space),
        Style::default().bg(palette::PANEL),
    ));
    line.push_span(right);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(palette::PANEL)),
        area,
    );
}

/// `area` is the command-line row; `room` is the space above it, where the
/// completion menu floats upward from the prompt without touching the
/// command line itself.
fn render_command_line(frame: &mut Frame, area: Rect, room: Rect, app: &App) {
    if app.mode == Mode::Command {
        let text = format!(":{}", app.command.text);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                text,
                Style::default().fg(palette::FG).bg(palette::BG),
            ))),
            area,
        );
        // Place the cursor at the command buffer position.
        let width = app.command.cursor as u16 + 1;
        let raw = format!(":{}", app.command.text);
        let prefix: String = raw.chars().take(app.command.cursor + 1).collect();
        let prefix_width = UnicodeWidthStr::width(prefix.as_str()) as u16;
        let x = area
            .x
            .saturating_add(width.min(prefix_width + 1).saturating_sub(1));
        frame.set_cursor_position((x.min(area.x + area.width.saturating_sub(1)), area.y));
        if !app.completion.is_empty() {
            render_completion_popup(frame, room, area, app);
        }
    } else {
        let hint = match app.mode {
            Mode::Insert => format!("/{}", app.filter),
            _ => String::new(),
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hint,
                Style::default().fg(palette::CYAN).bg(palette::BG),
            ))),
            area,
        );
    }
}

const COMMAND_HINTS: &[(&str, &str)] = &[
    ("download", "download the selected torrent"),
    ("seed", "seed the selected torrent and record it"),
    ("status", "refresh seed status of recorded torrents"),
    ("refresh", "refresh the manifest listing"),
    ("filter", "filter torrents by substring"),
    ("messages", "view the full message history"),
    ("q", "quit the interface"),
    ("wq", "quit the interface"),
    ("help", "show keybindings"),
];

/// Candidates for the `:` command line, sharing the torrent name source with
/// the shell completer.
pub fn command_candidates(cli: &Cli, text: &str) -> Vec<String> {
    let trimmed = text.trim_start();
    let has_trailing_space = text.ends_with(' ');
    let (command, rest) = match trimmed.split_once(' ') {
        Some((command, rest)) => (command, rest.trim_start()),
        None => (trimmed, ""),
    };
    if command.is_empty() {
        return COMMAND_HINTS
            .iter()
            .filter(|(name, _)| name.starts_with(trimmed))
            .map(|(name, help)| format!("{name}  {help}"))
            .collect();
    }
    if has_trailing_space || !rest.is_empty() {
        let prefix = rest;
        return completion::torrent_candidates(cli, prefix)
            .into_iter()
            .map(|(name, help)| format!("{name}  {help}"))
            .collect();
    }
    COMMAND_HINTS
        .iter()
        .filter(|(name, _)| name.starts_with(trimmed))
        .map(|(name, help)| format!("{name}  {help}"))
        .collect()
}

fn render_completion_popup(frame: &mut Frame, room: Rect, cmdline: Rect, app: &App) {
    let max = 8usize;
    let items: Vec<(&str, &str)> = app
        .completion
        .iter()
        .map(|item| match item.split_once("  ") {
            Some((name, help)) => (name, help),
            None => (item.as_str(), ""),
        })
        .collect();
    // Give torrent names enough room: every Minecraft torrent shares the
    // `minecraft-` prefix, so a fixed narrow column would hide the part that
    // actually differs.
    let widest_name = items
        .iter()
        .map(|(name, _)| UnicodeWidthStr::width(*name))
        .max()
        .unwrap_or(10);
    let widest_help = items
        .iter()
        .map(|(_, help)| UnicodeWidthStr::width(*help))
        .max()
        .unwrap_or(0);
    let natural = widest_name + 2 + widest_help + 4;
    let width = (natural as u16).clamp(24, cmdline.width.max(1));
    let height = (app.completion.len().min(max) as u16 + 2).min(room.height);
    if height <= 2 || width == 0 || room.height < 3 {
        return;
    }
    // Rest the menu directly on top of the command line, like nvim's
    // wildmenu: candidates sit next to what the user is typing.
    let rect = Rect::new(
        cmdline.x,
        room.y + room.height.saturating_sub(height),
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    let inner_width = width.saturating_sub(2) as usize;
    let name_column = widest_name.min(inner_width.saturating_sub(4)).max(4);
    let lines: Vec<Line> = items
        .iter()
        .enumerate()
        .take(max)
        .map(|(i, (name, help))| {
            let style = if Some(i) == app.completion_index {
                Style::default()
                    .bg(palette::SEL)
                    .fg(palette::FG)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(palette::FG)
            };
            let name_text = truncate(name, name_column);
            let name_pad = name_column.saturating_sub(UnicodeWidthStr::width(name_text.as_str()));
            let help_room = inner_width.saturating_sub(name_column + 1);
            let help_text = if help_room > 1 {
                truncate(help, help_room)
            } else {
                String::new()
            };
            Line::from(vec![
                Span::styled(
                    format!(" {name_text}{}", " ".repeat(name_pad)),
                    style.fg(palette::BLUE),
                ),
                Span::styled(format!(" {help_text}"), style.fg(palette::DIM)),
            ])
        })
        .collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette::DIM))
        .style(Style::default().bg(palette::PANEL));
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn render_help_popup(frame: &mut Frame, area: Rect, app: &mut App) {
    let width = area.width.saturating_sub(8).min(72);
    let height = area.height.saturating_sub(4).min(24);
    let rect = Rect::new(
        area.x + (area.width.saturating_sub(width)) / 2,
        area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(
            "Navigation (normal mode)",
            Style::default()
                .fg(palette::CYAN)
                .add_modifier(Modifier::BOLD),
        )),
        help_line("j / k ↓ ↑", "move selection"),
        help_line("g / G", "first / last torrent"),
        help_line("Ctrl-d / Ctrl-u", "half page down / up"),
        help_line("Tab", "switch focus between TREE and DETAIL"),
        help_line("Enter", "load metadata of selected torrent"),
        help_line("o", "toggle DETAIL / OUTPUT view"),
        help_line("/", "filter torrents (Enter to apply, Esc to cancel)"),
        help_line(":", "command line (Tab completes, Enter runs)"),
        help_line("d", "download the selected torrent"),
        help_line("s", "seed the selected torrent"),
        help_line("r", "refresh the manifest"),
        help_line("?", "toggle this help"),
        help_line("q", "quit"),
        Line::from(""),
        Line::from(Span::styled(
            "Commands",
            Style::default()
                .fg(palette::CYAN)
                .add_modifier(Modifier::BOLD),
        )),
        help_line(":download [name]", "download the selected or named torrent"),
        help_line(":seed [name]", "seed the selected or named torrent"),
        help_line(":status", "refresh seed status"),
        help_line(":refresh", "refresh the manifest"),
        help_line(":messages", "show the message history"),
        help_line(":q / :wq", "quit"),
        help_line("?", "close this help"),
    ];
    while lines.len() + 2 > height as usize && lines.len() > 1 {
        lines.pop();
    }
    if app.mode == Mode::Help {
        // keep the popup visible
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette::PURPLE))
        .title(Span::styled(" HELP ", Style::default().fg(palette::PURPLE)))
        .style(Style::default().bg(palette::PANEL).fg(palette::FG));
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn help_line(keys: &str, description: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("  {keys:<16}"),
            Style::default().fg(palette::YELLOW),
        ),
        Span::styled(description.to_string(), Style::default().fg(palette::FG)),
    ])
}

/// Keeps scheme, host and path while dropping userinfo and query strings that
/// may carry signed-URL credentials.
fn redact(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.split(['?', '#']).next().unwrap_or(url).to_string();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    match rest.split_once('/') {
        Some((authority, path)) => format!(
            "{scheme}://{}/{}",
            authority.rsplit('@').next().unwrap_or(authority),
            path
        ),
        None => format!("{scheme}://{}", rest.rsplit('@').next().unwrap_or(rest)),
    }
}

// ---------------------------------------------------------------------------
// Event handling
// ---------------------------------------------------------------------------

/// Processes one key event and returns whether the application should exit.
pub fn handle_key(app: &mut App, key: KeyEvent) -> bool {
    if key.kind != KeyEventKind::Press {
        return false;
    }
    match app.mode {
        Mode::Command => handle_command_key(app, key),
        Mode::Insert => handle_filter_key(app, key),
        Mode::Help => {
            match key.code {
                KeyCode::Char('?') | KeyCode::Esc | KeyCode::Char('q') => {
                    app.show_help = false;
                    app.mode = Mode::Normal;
                }
                _ => {}
            }
            false
        }
        Mode::Normal => handle_normal_key(app, key),
    }
}

fn handle_normal_key(app: &mut App, key: KeyEvent) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('c') => {
                let Some(id) = app.task.as_ref().map(|task| task.id) else {
                    return true;
                };
                if let Some(daemon) = &app.daemon {
                    let _ = daemon.rpc("task.cancel", serde_json::json!({ "id": id }));
                }
                app.push_message(MessageKind::Info, "cancelling task…");
                return false;
            }
            KeyCode::Char('d') => {
                app.scroll(1);
                return false;
            }
            KeyCode::Char('u') => {
                app.scroll(-1);
                return false;
            }
            _ => {}
        }
    }
    match key.code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('?') => {
            app.show_help = true;
            app.mode = Mode::Help;
        }
        KeyCode::Tab | KeyCode::BackTab => {
            app.focus = match app.focus {
                Focus::Tree => {
                    app.refresh_detail();
                    Focus::Main
                }
                Focus::Main => Focus::Tree,
            };
        }
        KeyCode::Char('o') => {
            app.view = match app.view {
                View::Detail => View::Output,
                View::Output => View::Detail,
            };
        }
        KeyCode::Char('/') => {
            app.mode = Mode::Insert;
            app.command.clear();
        }
        KeyCode::Char(':') => {
            app.mode = Mode::Command;
            app.command.clear();
            app.completion.clear();
            app.completion_index = None;
        }
        KeyCode::Char('j') | KeyCode::Down => app.move_selection(1),
        KeyCode::Char('k') | KeyCode::Up => app.move_selection(-1),
        KeyCode::Char('g') => app.select_first(),
        KeyCode::Char('G') => app.select_last(),
        KeyCode::PageDown => app.scroll(10),
        KeyCode::PageUp => app.scroll(-10),
        KeyCode::Enter => match app.focus {
            Focus::Tree => {
                app.refresh_detail();
                app.focus = Focus::Main;
            }
            Focus::Main => {
                app.refresh_detail();
            }
        },
        KeyCode::Char('d') => {
            if let Some(listing) = app.selected_listing().cloned() {
                spawn_job(
                    app,
                    JobKind::Download {
                        hash: listing.torrenthash,
                    },
                );
            }
        }
        KeyCode::Char('s') => {
            if let Some(listing) = app.selected_listing().cloned() {
                spawn_job(
                    app,
                    JobKind::Seed {
                        hash: listing.torrenthash,
                    },
                );
            }
        }
        KeyCode::Char('r') => spawn_job(app, JobKind::Refresh),
        KeyCode::Esc => {
            app.focus = Focus::Tree;
        }
        _ => {}
    }
    false
}

fn handle_filter_key(app: &mut App, key: KeyEvent) -> bool {
    match key.code {
        KeyCode::Enter => {
            app.mode = Mode::Normal;
            app.apply_filter();
        }
        KeyCode::Esc => {
            app.mode = Mode::Normal;
            app.command.clear();
        }
        KeyCode::Backspace => {
            app.command.backspace();
            app.filter = app.command.text.clone();
            app.apply_filter();
        }
        KeyCode::Char(c) => {
            app.command.insert(c);
            app.filter = app.command.text.clone();
            app.apply_filter();
        }
        _ => {}
    }
    false
}

fn handle_command_key(app: &mut App, key: KeyEvent) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('c') | KeyCode::Char('g') => {
                app.mode = Mode::Normal;
                app.command.clear();
                app.completion.clear();
                app.completion_index = None;
                return false;
            }
            _ => {}
        }
    }
    match key.code {
        KeyCode::Esc => {
            app.mode = Mode::Normal;
            app.command.clear();
            app.completion.clear();
            app.completion_index = None;
        }
        KeyCode::Enter => {
            let text = app.command.text.trim().to_string();
            app.mode = Mode::Normal;
            app.command.clear();
            app.completion.clear();
            app.completion_index = None;
            if text.is_empty() {
                return false;
            }
            return execute_command(app, &text);
        }
        KeyCode::Tab => {
            if app.completion.is_empty() {
                app.completion = command_candidates(&app.cli, &app.command.text);
                app.completion_index = if app.completion.is_empty() {
                    None
                } else {
                    Some(0)
                };
            } else {
                let next = app.completion_index.map(|i| i + 1).unwrap_or(0) % app.completion.len();
                app.completion_index = Some(next);
            }
            if let Some(index) = app.completion_index {
                if let Some(candidate) = app.completion.get(index).cloned() {
                    let value = candidate.split("  ").next().unwrap_or("").to_string();
                    let first_word = app.command.text.split(' ').next().unwrap_or("").to_string();
                    if app.command.text.contains(' ') {
                        // Replacing the argument: keep command + space + value.
                        app.command.text = format!("{} {}", first_word, value);
                    } else {
                        app.command.text = value;
                    }
                    app.command.cursor = app.command.text.chars().count();
                }
            }
        }
        KeyCode::BackTab => {
            if !app.completion.is_empty() {
                let len = app.completion.len();
                let prev = app
                    .completion_index
                    .map(|i| (i + len - 1) % len)
                    .unwrap_or(0);
                app.completion_index = Some(prev);
            }
        }
        KeyCode::Backspace => {
            app.command.backspace();
            app.completion.clear();
        }
        KeyCode::Delete => app.command.delete(),
        KeyCode::Left => app.command.left(),
        KeyCode::Right => app.command.right(),
        KeyCode::Home => app.command.home(),
        KeyCode::End => app.command.end(),
        KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::ALT) => {
            if c == 'b' {
                app.command.kill_word();
            }
        }
        KeyCode::Char(c) => {
            app.command.insert(c);
            app.completion.clear();
        }
        _ => {}
    }
    false
}

fn execute_command(app: &mut App, text: &str) -> bool {
    let mut parts = text.split_whitespace();
    let command = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();
    match command {
        "q" | "quit" | "wq" => return true,
        "help" => {
            app.show_help = true;
            app.mode = Mode::Help;
        }
        "refresh" | "reload" => spawn_job(app, JobKind::Refresh),
        "download" | "dl" => {
            let hash = match rest.first() {
                Some(name) => match resolve_name(&app.listings, name) {
                    Ok(listing) => listing.torrenthash.clone(),
                    Err(error) => {
                        app.push_message(MessageKind::Error, error);
                        return false;
                    }
                },
                None => match app.selected_listing() {
                    Some(listing) => listing.torrenthash.clone(),
                    None => {
                        app.push_message(MessageKind::Error, "no torrent selected");
                        return false;
                    }
                },
            };
            spawn_job(app, JobKind::Download { hash });
        }
        "seed" => {
            let hash = match rest.first() {
                Some(name) => match resolve_name(&app.listings, name) {
                    Ok(listing) => listing.torrenthash.clone(),
                    Err(error) => {
                        app.push_message(MessageKind::Error, error);
                        return false;
                    }
                },
                None => match app.selected_listing() {
                    Some(listing) => listing.torrenthash.clone(),
                    None => {
                        app.push_message(MessageKind::Error, "no torrent selected");
                        return false;
                    }
                },
            };
            spawn_job(app, JobKind::Seed { hash });
        }
        "status" => {
            app.refresh_seeds();
            app.push_message(
                MessageKind::Info,
                format!("refreshed status for {} seeds", app.seed_status.len()),
            );
        }
        "filter" => {
            app.filter = rest.join(" ");
            app.apply_filter();
            app.push_message(MessageKind::Info, format!("filter: {}", app.filter));
        }
        "messages" | "messages!" => {
            let lines: Vec<String> = app.messages.iter().map(|m| m.text.clone()).collect();
            app.output = lines;
            app.output_scroll = 0;
            app.view = View::Output;
        }
        _ => {
            app.push_message(MessageKind::Error, format!("unknown command: {command}"));
        }
    }
    false
}

fn resolve_name<'a>(
    listings: &'a [TorrentListing],
    name: &str,
) -> std::result::Result<&'a TorrentListing, String> {
    if let Some(listing) = listings.iter().find(|l| l.name == name) {
        return Ok(listing);
    }
    if let Some(listing) = listings.iter().find(|l| l.torrenthash == name) {
        return Ok(listing);
    }
    let matches: Vec<&TorrentListing> = listings.iter().filter(|l| l.name.contains(name)).collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => Err(format!("no torrent named '{name}'")),
        many => Err(format!(
            "'{name}' is ambiguous; matches: {}",
            many.iter()
                .map(|l| l.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

impl App {
    fn move_selection(&mut self, delta: i32) {
        if self.visible.is_empty() {
            return;
        }
        let current = self.table.selected().unwrap_or(0) as i32;
        let next = (current + delta).clamp(0, self.visible.len() as i32 - 1) as usize;
        self.table.select(Some(next));
        self.detail = None;
        self.detail_scroll = 0;
        if self.view == View::Output {
            self.view = View::Detail;
        }
    }

    fn select_first(&mut self) {
        if !self.visible.is_empty() {
            self.table.select(Some(0));
            self.detail = None;
            self.detail_scroll = 0;
        }
    }

    fn select_last(&mut self) {
        if !self.visible.is_empty() {
            self.table.select(Some(self.visible.len() - 1));
            self.detail = None;
            self.detail_scroll = 0;
        }
    }

    fn scroll(&mut self, amount: i32) {
        match self.view {
            View::Detail => {
                self.detail_scroll = (self.detail_scroll as i32 + amount).max(0) as usize;
            }
            View::Output => {
                self.output_scroll = (self.output_scroll as i32 + amount).max(0) as usize;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Runs the interactive interface until the user quits.
pub fn run(cli: &Cli) -> Result<i32> {
    let mut app = App::new(cli.clone());
    let mut terminal = ratatui::try_init()
        .map_err(|error| Error::local(format!("cannot initialise the terminal: {error}")))?;
    let result = run_loop(&mut terminal, &mut app);
    ratatui::try_restore()
        .map_err(|error| Error::local(format!("cannot restore the terminal: {error}")))?;
    result
}

fn run_loop(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> Result<i32> {
    loop {
        terminal
            .draw(|frame| draw_ui(frame, app))
            .map_err(|error| Error::local(format!("draw failed: {error}")))?;
        app.tick_task();
        // Poll in short slices so a running task's progress reaches the screen
        // even when the user is not pressing keys.
        let mut handled = false;
        let deadline = Instant::now() + Duration::from_millis(120);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let polled = event::poll(remaining)
                .map_err(|error| Error::local(format!("event poll failed: {error}")))?;
            if !polled {
                break;
            }
            match event::read()
                .map_err(|error| Error::local(format!("event read failed: {error}")))?
            {
                Event::Key(key) => {
                    if handle_key(app, key) {
                        return Ok(0);
                    }
                    handled = true;
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
            if handled {
                break;
            }
        }
    }
}

/// Reads the manifest listing straight from the SDK's on-disk cache without
/// any network access and without a daemon. Shell completion must stay
/// instantaneous and side-effect free, so it cannot go through `ensure()`.
pub fn local_listings(cli: &Cli) -> std::result::Result<Vec<TorrentListing>, String> {
    let mut config = crate::cli::build_config(cli).map_err(|e| e.to_string())?;
    config.options.manifest_ttl_seconds = -1;
    let client = nodestone_core::Client::open(config).map_err(|e| e.to_string())?;
    let listings = client.list_torrents().map_err(|e| e.to_string())?;
    Ok(listings)
}

/// Shell-completion bridge: the shell completer and the TUI command line share
/// the same candidate generation from the cached manifest.
pub mod completion {
    use super::*;

    /// A CLI parsed from `nodestone tui`; it carries the global options
    /// (`--cache-dir`, `--provider-config`, …) needed to open the manifest.
    pub fn completion_cli() -> Cli {
        use clap::Parser;
        Cli::try_parse_from(["nodestone", "tui"])
            .expect("the `tui` subcommand parses with no arguments")
    }

    /// Candidates for a torrent name fragment as `(value, help)` pairs.
    ///
    /// Uses only the local manifest cache: completion runs inside the shell's
    /// completion machinery, so it must not block on network I/O.
    pub fn torrent_candidates(cli: &Cli, prefix: &str) -> Vec<(String, String)> {
        let listings = match local_listings(cli) {
            Ok(listings) => listings,
            Err(_) => return Vec::new(),
        };
        listings
            .into_iter()
            .filter(|listing| {
                listing.name.starts_with(prefix) || listing.torrenthash.starts_with(prefix)
            })
            .map(|listing| {
                (
                    listing.name,
                    format!(
                        "{} · {}",
                        short_hash(&listing.torrenthash),
                        listing.delivery_kind
                    ),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn app_for_test() -> App {
        let cli = completion::completion_cli();
        App {
            cli,
            listings: vec![
                TorrentListing {
                    namespace: "minecraft".into(),
                    torrenthash: "1111111111111111111111111111111111111111111111111111111111111111"
                        .into(),
                    name: "minecraft-1.21-full".into(),
                    delivery_kind: "url".into(),
                    torrent_url: None,
                    magnet: None,
                    total_size: 123456789,
                },
                TorrentListing {
                    namespace: "minecraft".into(),
                    torrenthash: "2222222222222222222222222222222222222222222222222222222222222222"
                        .into(),
                    name: "minecraft-1.20-full".into(),
                    delivery_kind: "url".into(),
                    torrent_url: None,
                    magnet: None,
                    total_size: -1,
                },
            ],
            visible: vec![0, 1],
            filter: String::new(),
            table: TableState::default(),
            view: View::Detail,
            focus: Focus::Tree,
            mode: Mode::Normal,
            command: CommandLine::new(),
            completion: Vec::new(),
            completion_index: None,
            messages: VecDeque::new(),
            output: Vec::new(),
            output_scroll: 0,
            detail_scroll: 0,
            detail: None,
            detail_error: None,
            seeds: Vec::new(),
            seed_status: Vec::new(),
            manifest_revision: 13,
            manifest_error: None,
            task: None,
            show_help: false,
            cached_dir: PathBuf::from("/tmp/nodestone"),
            speed: SpeedTracker::default(),
            daemon: None,
            events: None,
        }
    }

    fn render(app: &mut App) -> String {
        let backend = TestBackend::new(110, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw_ui(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn renders_the_tree_and_messages_panels() {
        let mut app = app_for_test();
        app.table.select(Some(0));
        app.push_message(MessageKind::Info, "ready");
        let text = render(&mut app);
        assert!(text.contains("TREE"), "{text}");
        assert!(text.contains("minecraft-1.21-full"), "{text}");
        assert!(text.contains("MESSAGES"), "{text}");
        assert!(text.contains("ready"), "{text}");
        assert!(text.contains("NORMAL"), "{text}");
    }

    #[test]
    fn filter_narrows_the_visible_rows() {
        let mut app = app_for_test();
        app.filter = "1.20".into();
        app.apply_filter();
        assert_eq!(app.visible, vec![1]);
        assert_eq!(app.selected_listing().unwrap().name, "minecraft-1.20-full");
    }

    #[test]
    fn command_line_completion_lists_commands() {
        let candidates = command_candidates(&app_for_test().cli, "do");
        assert!(
            candidates.iter().any(|c| c.starts_with("download")),
            "{candidates:?}"
        );
    }

    #[test]
    fn statusline_shows_mode_and_focus() {
        let mut app = app_for_test();
        app.mode = Mode::Command;
        app.focus = Focus::Main;
        let text = render(&mut app);
        assert!(text.contains("COMMAND"), "{text}");
        assert!(text.contains("MAIN"), "{text}");
    }

    #[test]
    fn completion_popup_shows_candidates_above_command_line() {
        let mut app = app_for_test();
        app.mode = Mode::Command;
        app.command.text = "download minecraft-1.".into();
        // Seed candidates directly so the test never reads a manifest cache.
        app.completion = vec![
            "minecraft-1.21-full  abcdef12…78ij · url".into(),
            "minecraft-1.20-full  12345678…90ab · url".into(),
        ];
        app.completion_index = Some(0);
        let text = render(&mut app);
        assert!(text.contains("minecraft-1.21-full"), "{text}");
        assert!(text.contains("minecraft-1.20-full"), "{text}");
        // Candidates are listed right above the prompt, command line intact.
        assert!(text.contains(":download minecraft-1."), "{text}");
    }

    #[test]
    fn speed_curve_panel_renders_in_main_pane() {
        let mut app = app_for_test();
        app.table.select(Some(0));
        app.speed.push(0, 0, 0.0);
        app.speed.push(1000, 1024 * 1024, 1024.0 * 1024.0);
        app.speed.push(2000, 3 * 1024 * 1024, 2.0 * 1024.0 * 1024.0);
        let text = render(&mut app);
        assert!(text.contains("SPEED"), "{text}");
        assert!(text.contains("max 2.0 MiB/s"), "{text}");
        assert!(text.contains("avg 1.0 MiB/s"), "{text}");
        assert!(text.contains("now 2.0 MiB/s"), "{text}");
    }

    #[test]
    fn help_popup_renders_bindings() {
        let mut app = app_for_test();
        app.show_help = true;
        app.mode = Mode::Help;
        let text = render(&mut app);
        assert!(text.contains("HELP"), "{text}");
        assert!(text.contains("switch focus"), "{text}");
    }
}
