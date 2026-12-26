//! Persistent logging settings, per-run log sessions, and the offline log
//! inspector.

use std::path::PathBuf;

use nodestone_core::{Error, Result};
use nodestone_diagnostics::{
    default_log_path, inspect_file, inspection_json, inspection_text, Recorder,
};
use serde_json::{json, Map, Value};

use crate::cli::{data_dir, Cli, LogArgs, LogCommand};

const SETTINGS_FILE: &str = "settings.json";

fn settings_path() -> PathBuf {
    data_dir().join(SETTINGS_FILE)
}

fn load_settings() -> std::result::Result<Map<String, Value>, String> {
    let path = settings_path();
    if !path.exists() {
        return Ok(Map::new());
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| format!("{} must contain a JSON object", path.display()))
}

/// Reads the persistent logging switch. Missing settings mean off; a broken
/// settings file is reported once and treated as off so downloads still run.
fn persistent_logging_enabled() -> bool {
    match load_settings() {
        Ok(object) => object
            .get("logging")
            .and_then(|logging| logging.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        Err(error) => {
            eprintln!("warning: ignoring logging setting: {error}");
            false
        }
    }
}

/// Writes the persistent logging switch while preserving unrelated settings.
fn set_persistent_logging(enabled: bool) -> std::result::Result<PathBuf, String> {
    let path = settings_path();
    let mut object = load_settings()?;
    let logging = object
        .entry("logging".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let logging_object = logging
        .as_object_mut()
        .ok_or_else(|| format!("{}: `logging` must be an object", path.display()))?;
    logging_object.insert("enabled".to_string(), Value::Bool(enabled));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let mut text = serde_json::to_string_pretty(&Value::Object(object))
        .map_err(|error| format!("cannot serialize settings: {error}"))?;
    text.push('\n');
    std::fs::write(&path, text)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(path)
}

/// Starts the diagnostics recorder for a download or matrix run. An explicit
/// `--log` path must be writable; a persistent setting that cannot write only
/// warns and lets the run continue without a log.
pub struct LogSession {
    recorder: Option<Recorder>,
    finished: bool,
}

impl LogSession {
    pub fn start(flag: &Option<Option<PathBuf>>, command: &str, meta: Value) -> Result<Self> {
        let explicit = flag.is_some();
        let enabled = explicit || persistent_logging_enabled();
        if !enabled {
            return Ok(Self {
                recorder: None,
                finished: true,
            });
        }
        let path = match flag {
            Some(Some(path)) => path.clone(),
            _ => default_log_path(&data_dir(), command),
        };
        match Recorder::create(&path, meta) {
            Ok(recorder) => {
                eprintln!("diagnostics log: {}", path.display());
                Ok(Self {
                    recorder: Some(recorder),
                    finished: false,
                })
            }
            Err(error) if explicit => Err(Error::local(format!(
                "cannot start diagnostics log {}: {error}",
                path.display()
            ))),
            Err(error) => {
                eprintln!(
                    "warning: persistent logging is off for this run; cannot start {}: {error}",
                    path.display()
                );
                Ok(Self {
                    recorder: None,
                    finished: true,
                })
            }
        }
    }

    pub fn recorder(&self) -> Option<&Recorder> {
        self.recorder.as_ref()
    }

    pub fn is_logging(&self) -> bool {
        self.recorder.is_some()
    }

    pub fn event(&self, source: &str, name: &str, fields: Value) {
        if let Some(recorder) = &self.recorder {
            recorder.event(source, name, fields);
        }
    }

    /// Writes the footer. Recorder errors only warn: the download result stays
    /// authoritative, and a user-visible log path was already printed.
    pub fn finish(&mut self, code: i32, error: Option<&str>) {
        if self.finished {
            return;
        }
        self.finished = true;
        let Some(recorder) = self.recorder.take() else {
            return;
        };
        let footer = json!({
            "exit_code": code,
            "exit_reason": if code == 0 { "completed" } else { "failed" },
            "error": error,
        });
        if let Err(error) = recorder.finish(footer) {
            eprintln!(
                "warning: could not finish diagnostics log {}: {error}",
                recorder.path().display()
            );
        }
    }
}

impl Drop for LogSession {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(1, Some("interrupted"));
        }
    }
}

fn header_meta(command: &str, mut fields: Map<String, Value>) -> Value {
    fields.insert("command".to_string(), Value::from(command));
    fields.insert(
        "client_version".to_string(),
        Value::from(env!("CARGO_PKG_VERSION")),
    );
    fields.insert(
        "sdk_version".to_string(),
        Value::from(nodestone_core::sdk_version()),
    );
    fields.insert(
        "ncp_version".to_string(),
        Value::from(nodestone_core::ncp_version()),
    );
    fields.insert(
        "libtorrent_version".to_string(),
        Value::from(nodestone_core::libtorrent_version()),
    );
    fields.insert("os".to_string(), Value::from(std::env::consts::OS));
    fields.insert("arch".to_string(), Value::from(std::env::consts::ARCH));
    fields.insert("settings".to_string(), settings_snapshot());
    Value::Object(fields)
}

fn settings_snapshot() -> Value {
    json!({
        "logging_enabled": persistent_logging_enabled(),
        "data_dir": data_dir(),
    })
}

pub fn download_meta(cli: &Cli, args: &crate::cli::DownloadArgs) -> Value {
    header_meta(
        "download",
        Map::from_iter([
            (
                "name".to_string(),
                args.name.clone().map(Value::from).unwrap_or(Value::Null),
            ),
            (
                "hash".to_string(),
                args.hash.clone().map(Value::from).unwrap_or(Value::Null),
            ),
            ("meta_only".to_string(), Value::from(args.meta_only)),
            (
                "peers_enabled".to_string(),
                Value::from(args.peers.map(|toggle| toggle.enabled()).unwrap_or(true)),
            ),
            (
                "web_seeds_enabled".to_string(),
                Value::from(
                    args.web_seeds
                        .map(|toggle| toggle.enabled())
                        .unwrap_or(true),
                ),
            ),
            (
                "web_seed_connections".to_string(),
                args.web_seed_connections
                    .map(Value::from)
                    .unwrap_or(Value::Null),
            ),
            (
                "cache_dir".to_string(),
                cli.cache_dir
                    .as_ref()
                    .map(|path| Value::from(path.to_string_lossy().into_owned()))
                    .unwrap_or(Value::Null),
            ),
            (
                "download_dir".to_string(),
                cli.download_dir
                    .as_ref()
                    .map(|path| Value::from(path.to_string_lossy().into_owned()))
                    .unwrap_or(Value::Null),
            ),
            (
                "proxy".to_string(),
                Value::from(
                    cli.proxy
                        .as_ref()
                        .map(|proxy| match proxy {
                            crate::cli::ProxyChoice::Auto => "auto".to_string(),
                            crate::cli::ProxyChoice::Disabled => "disabled".to_string(),
                            crate::cli::ProxyChoice::Explicit(_) => "explicit".to_string(),
                        })
                        .unwrap_or_else(|| "default".to_string()),
                ),
            ),
        ]),
    )
}

pub fn matrix_meta(cli: &Cli, args: &crate::cli::MatrixRunArgs) -> Value {
    header_meta(
        "matrix",
        Map::from_iter([
            ("torrent".to_string(), Value::from(args.torrent.clone())),
            ("rounds".to_string(), Value::from(args.rounds)),
            ("engines".to_string(), Value::from(args.engine.clone())),
            ("sources".to_string(), Value::from(args.sources.clone())),
            ("levels".to_string(), Value::from(args.level.clone())),
            (
                "peers_enabled".to_string(),
                Value::from(args.peers.map(|toggle| toggle.enabled()).unwrap_or(true)),
            ),
            (
                "web_seeds_enabled".to_string(),
                Value::from(
                    args.web_seeds
                        .map(|toggle| toggle.enabled())
                        .unwrap_or(true),
                ),
            ),
            (
                "proxy".to_string(),
                Value::from(
                    cli.proxy
                        .as_ref()
                        .map(|proxy| match proxy {
                            crate::cli::ProxyChoice::Auto => "auto".to_string(),
                            crate::cli::ProxyChoice::Disabled => "disabled".to_string(),
                            crate::cli::ProxyChoice::Explicit(_) => "explicit".to_string(),
                        })
                        .unwrap_or_else(|| "default".to_string()),
                ),
            ),
        ]),
    )
}

fn cmd_log(args: &LogArgs) -> Result<i32> {
    match &args.command {
        LogCommand::On => {
            let path = set_persistent_logging(true).map_err(Error::local)?;
            println!("logging enabled (settings: {})", path.display());
            Ok(0)
        }
        LogCommand::Off => {
            let path = set_persistent_logging(false).map_err(Error::local)?;
            println!("logging disabled (settings: {})", path.display());
            Ok(0)
        }
        LogCommand::Inspect(inspect) => {
            let inspection = inspect_file(&inspect.file).map_err(|error| {
                Error::local(format!("inspect {}: {error}", inspect.file.display()))
            })?;
            if inspect.json {
                println!(
                    "{}",
                    inspection_json(&inspection).map_err(|error| Error::local(error.0))?
                );
            } else {
                print!("{}", inspection_text(&inspection));
            }
            Ok(0)
        }
    }
}

/// Entry point used by the top-level dispatcher for `nodestone log ...`.
pub fn run_log(args: &LogArgs) -> Result<i32> {
    cmd_log(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_session_writes_an_inspectable_log() {
        let dir = std::env::temp_dir().join(format!(
            "nodestone-log-session-{}-{}",
            std::process::id(),
            nodestone_diagnostics::utc_compact(nodestone_diagnostics::now_unix_ms())
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("download.nslog.gz");
        let meta = json!({
            "command": "download",
            "client_version": "test",
            "proxy": "disabled",
        });
        let mut session = LogSession::start(&Some(Some(path.clone())), "download", meta)
            .expect("start explicit logging");
        assert!(session.is_logging());
        session.event("test", "hello", json!({"number": 1}));
        session.finish(0, None);

        let inspection = inspect_file(&path).expect("inspect log");
        assert_eq!(inspection.format.as_deref(), Some("nodestone-diagnostics"));
        assert!(inspection.footer_present);
        assert!(!inspection.truncated);
        assert_eq!(inspection.events, 1);
        assert_eq!(inspection.event_counts.get("test.hello"), Some(&1));
        assert_eq!(
            inspection.header.as_ref().unwrap()["proxy"],
            json!("disabled")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
