//! Persistent logging settings, per-run log sessions, and the offline log
//! inspector.

use std::path::PathBuf;

use nodestone_core::{Error, Result};
use nodestone_diagnostics::{
    default_log_path, inspect_file, inspection_json, inspection_text, Recorder,
};
use serde_json::{json, Map, Value};

use crate::cli::{data_dir, Cli, LogArgs, LogCommand};

/// Reads the persistent logging switch for the diagnostics header. A broken
/// settings file is reported once and treated as off so tasks still run.
fn persistent_logging_enabled() -> bool {
    let path = crate::settings::settings_path();
    match crate::settings::load_doc(&path) {
        Ok(doc) => doc.logging.enabled,
        Err(error) => {
            eprintln!("warning: ignoring logging setting: {error}");
            false
        }
    }
}

/// Starts the diagnostics recorder for a download or matrix run. An explicit
/// `--log` path must be writable; a persistent setting that cannot write only
/// warns and lets the run continue without a log.
pub struct LogSession {
    recorder: Option<Recorder>,
    finished: bool,
}

impl LogSession {
    /// `persistent` is the daemon's `logging.enabled` setting: it turns on a
    /// diagnostics log for tasks that did not pass `--log` themselves.
    pub fn start(
        flag: &Option<Option<PathBuf>>,
        persistent: bool,
        command: &str,
        meta: Value,
    ) -> Result<Self> {
        let explicit = flag.is_some();
        let enabled = explicit || persistent;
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

/// Builds the diagnostics header for a command (`download`, `matrix`, ...).
pub fn meta(command: &str, fields: &mut Map<String, Value>) -> Value {
    header_meta(command, fields)
}

fn header_meta(command: &str, fields: &mut Map<String, Value>) -> Value {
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
    Value::Object(std::mem::take(fields))
}

fn settings_snapshot() -> Value {
    json!({
        "logging_enabled": persistent_logging_enabled(),
        "data_dir": data_dir(),
    })
}

pub fn matrix_meta(cli: &Cli, args: &crate::cli::MatrixRunArgs) -> Value {
    header_meta(
        "matrix",
        &mut Map::from_iter([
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

fn cmd_log(cli: &Cli, args: &LogArgs) -> Result<i32> {
    match &args.command {
        LogCommand::On => {
            let path = crate::settings::set_logging_pref(cli, true)?;
            println!("logging enabled (settings: {})", path.display());
            Ok(0)
        }
        LogCommand::Off => {
            let path = crate::settings::set_logging_pref(cli, false)?;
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
pub fn run_log(cli: &Cli, args: &LogArgs) -> Result<i32> {
    cmd_log(cli, args)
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
        let mut session = LogSession::start(&Some(Some(path.clone())), false, "download", meta)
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
