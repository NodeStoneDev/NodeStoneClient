//! Streaming inspection of `.nslog.gz` files.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use serde::Serialize;
use serde_json::Value;

use crate::curve::{
    curve_key, format_rate, totals_parts, CurveBuilder, SpeedCurve, TotalsTracker,
    DEFAULT_BUCKET_MS,
};
use crate::format::utc_timestamp;
use crate::{DiagError, Result};

/// Summary produced by [`inspect_file`]. Unknown records are counted but do
/// not fail inspection, so files from newer schema versions remain readable.
#[derive(Debug, Clone, Serialize)]
pub struct Inspection {
    pub path: PathBuf,
    pub compressed_bytes: u64,
    pub format: Option<String>,
    pub schema: Option<u32>,
    pub header: Option<Value>,
    pub footer: Option<Value>,
    pub records: u64,
    pub samples: u64,
    pub events: u64,
    pub malformed: u64,
    pub sample_kinds: BTreeMap<String, u64>,
    pub event_counts: BTreeMap<String, u64>,
    pub warnings: Vec<String>,
    pub first_elapsed_ms: Option<u64>,
    pub last_elapsed_ms: Option<u64>,
    pub footer_present: bool,
    pub truncated: bool,
    pub read_error: Option<String>,
    /// Download speed curves, one per task or matrix cell, derived from the
    /// totals samples (or copied from the footer when no samples are present).
    pub speed_curves: BTreeMap<String, SpeedCurve>,
}

/// Reads a gzip NDJSON log file and validates its basic structure. A truncated
/// or damaged gzip stream is reported in the summary rather than rejected.
pub fn inspect_file(path: &Path) -> Result<Inspection> {
    let file = File::open(path)
        .map_err(|error| DiagError(format!("cannot open {}: {error}", path.display())))?;
    let compressed_bytes = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let mut reader = BufReader::new(GzDecoder::new(BufReader::new(file)));

    let mut inspection = Inspection {
        path: path.to_path_buf(),
        compressed_bytes,
        format: None,
        schema: None,
        header: None,
        footer: None,
        records: 0,
        samples: 0,
        events: 0,
        malformed: 0,
        sample_kinds: BTreeMap::new(),
        event_counts: BTreeMap::new(),
        warnings: Vec::new(),
        first_elapsed_ms: None,
        last_elapsed_ms: None,
        footer_present: false,
        truncated: false,
        read_error: None,
        speed_curves: BTreeMap::new(),
    };

    let mut curve_states: BTreeMap<String, (TotalsTracker, CurveBuilder)> = BTreeMap::new();

    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let line = &buf[..];
                if line.iter().all(|byte| byte.is_ascii_whitespace()) {
                    continue;
                }
                let text = match std::str::from_utf8(line) {
                    Ok(text) => text.trim_end_matches(['\r', '\n']),
                    Err(_) => {
                        inspection.malformed += 1;
                        continue;
                    }
                };
                let value: Value = match serde_json::from_str(text) {
                    Ok(value) => value,
                    Err(_) => {
                        inspection.malformed += 1;
                        continue;
                    }
                };
                inspection.records += 1;
                if let Some(elapsed) = value.get("elapsed_ms").and_then(Value::as_u64) {
                    inspection.first_elapsed_ms.get_or_insert(elapsed);
                    inspection.last_elapsed_ms = Some(elapsed);
                }
                match value.get("t").and_then(Value::as_str) {
                    Some("header") => {
                        if inspection.header.is_none() {
                            inspection.format = value
                                .get("format")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            inspection.schema = value
                                .get("schema")
                                .and_then(Value::as_u64)
                                .map(|v| v as u32);
                            inspection.header = Some(value);
                        } else {
                            inspection
                                .warnings
                                .push("multiple header records".to_string());
                        }
                    }
                    Some("footer") => {
                        if inspection.footer.is_some() {
                            inspection
                                .warnings
                                .push("multiple footer records".to_string());
                        }
                        inspection.footer_present = true;
                        inspection.footer = Some(value);
                    }
                    Some("sample") => {
                        inspection.samples += 1;
                        if let Some(kind) = value.get("kind").and_then(Value::as_str) {
                            *inspection.sample_kinds.entry(kind.to_string()).or_default() += 1;
                            if kind == "totals" {
                                if let (Some(elapsed), Some(payload)) = (
                                    value.get("elapsed_ms").and_then(Value::as_u64),
                                    value.get("totals"),
                                ) {
                                    let mut context = value.clone();
                                    if context.get("cell").is_none() {
                                        if let Some(command) = inspection
                                            .header
                                            .as_ref()
                                            .and_then(|header| header.get("command"))
                                            .and_then(Value::as_str)
                                        {
                                            context["command"] = Value::from(command);
                                        }
                                    }
                                    let key = curve_key(&context);
                                    let (bytes, cumulative) = totals_parts(payload);
                                    let state = curve_states.entry(key).or_insert_with(|| {
                                        (TotalsTracker::new(), CurveBuilder::new(DEFAULT_BUCKET_MS))
                                    });
                                    if let Some(rate) = state.0.push(elapsed, bytes, cumulative) {
                                        state.1.push(elapsed, rate);
                                    }
                                }
                            }
                        }
                    }
                    Some("event") => {
                        inspection.events += 1;
                        let source = value.get("source").and_then(Value::as_str).unwrap_or("?");
                        let name = value.get("name").and_then(Value::as_str).unwrap_or("?");
                        *inspection
                            .event_counts
                            .entry(format!("{source}.{name}"))
                            .or_default() += 1;
                        let level = value.get("level").and_then(Value::as_str).unwrap_or("");
                        let is_warning = matches!(level, "warn" | "warning" | "error")
                            || name.contains("error")
                            || name.contains("failed");
                        if is_warning && inspection.warnings.len() < 20 {
                            let message = value
                                .get("message")
                                .or_else(|| value.get("error"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            inspection
                                .warnings
                                .push(format!("event {source}.{name}: {message}"));
                        }
                    }
                    Some(_) => {
                        inspection.warnings.push(format!(
                            "{} event/sample type",
                            value.get("t").and_then(Value::as_str).unwrap_or("unknown")
                        ));
                    }
                    None => {
                        inspection.warnings.push("record without type".to_string());
                    }
                }
            }
            Err(error) => {
                inspection.truncated = true;
                inspection.read_error = Some(error.to_string());
                break;
            }
        }
    }
    for (key, (_, builder)) in curve_states {
        if let Some(curve) = builder.curve() {
            inspection.speed_curves.insert(key, curve);
        }
    }
    if inspection.speed_curves.is_empty() {
        if let Some(curves) = inspection
            .footer
            .as_ref()
            .and_then(|footer| footer.get("speed_curves"))
            .cloned()
        {
            if let Ok(parsed) = serde_json::from_value::<BTreeMap<String, SpeedCurve>>(curves) {
                inspection.speed_curves = parsed;
            }
        }
    }
    if !inspection.footer_present {
        inspection.truncated = true;
    }
    if inspection.records == 0 {
        return Err(DiagError(format!(
            "{} contains no diagnostics records",
            path.display()
        )));
    }
    Ok(inspection)
}

/// Formats an inspection as short human-readable text.
pub fn inspection_text(inspection: &Inspection) -> String {
    let mut out = String::new();
    out.push_str(&format!("file: {}\n", inspection.path.display()));
    out.push_str(&format!(
        "compressed: {} bytes, records: {}, samples: {}, events: {}\n",
        inspection.compressed_bytes, inspection.records, inspection.samples, inspection.events
    ));
    if let Some(header) = &inspection.header {
        let command = header.get("command").and_then(Value::as_str).unwrap_or("?");
        let version = header
            .get("client_version")
            .or_else(|| header.get("version"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        out.push_str(&format!("command: {command}, version: {version}\n"));
        if let Some(created) = header.get("created_at_ms").and_then(Value::as_u64) {
            out.push_str(&format!("started: {}\n", utc_timestamp(created)));
        }
        if let Some(geoip) = header.get("geoip") {
            out.push_str(&format!("geoip: {geoip}\n"));
        }
    }
    if let (Some(first), Some(last)) = (inspection.first_elapsed_ms, inspection.last_elapsed_ms) {
        out.push_str(&format!(
            "duration: {:.1}s\n",
            last.saturating_sub(first) as f64 / 1000.0
        ));
    }
    if !inspection.sample_kinds.is_empty() {
        out.push_str("samples:");
        for (kind, count) in &inspection.sample_kinds {
            out.push_str(&format!(" {kind}={count}"));
        }
        out.push('\n');
    }
    if !inspection.speed_curves.is_empty() {
        for (key, curve) in &inspection.speed_curves {
            out.push_str(&format!(
                "speed curve {key} ({:.1}s buckets, {} points): max {}, avg {}\n",
                curve.bucket_ms as f64 / 1000.0,
                curve.rates.len(),
                format_rate(curve.max_rate),
                format_rate(curve.average_rate),
            ));
            out.push_str(&format!("  {}\n", curve.sparkline(60)));
        }
    }
    if !inspection.event_counts.is_empty() {
        out.push_str("events:\n");
        for (name, count) in &inspection.event_counts {
            out.push_str(&format!("  {name}: {count}\n"));
        }
    }
    if let Some(footer) = &inspection.footer {
        for key in [
            "exit_reason",
            "exit_code",
            "result",
            "dropped",
            "events",
            "samples",
        ] {
            if let Some(value) = footer.get(key) {
                out.push_str(&format!("footer.{key}: {value}\n"));
            }
        }
    }
    if !inspection.warnings.is_empty() {
        out.push_str("warnings:\n");
        for warning in &inspection.warnings {
            out.push_str(&format!("  {warning}\n"));
        }
    }
    if inspection.malformed > 0 {
        out.push_str(&format!("malformed lines: {}\n", inspection.malformed));
    }
    if inspection.truncated {
        out.push_str("WARNING: log is incomplete or its gzip stream is damaged\n");
    }
    if let Some(error) = &inspection.read_error {
        out.push_str(&format!("read error: {error}\n"));
    }
    out
}

/// Formats an inspection as pretty JSON.
pub fn inspection_json(inspection: &Inspection) -> Result<String> {
    serde_json::to_string_pretty(inspection)
        .map_err(|error| DiagError(format!("cannot serialize inspection: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Recorder;
    use serde_json::json;

    #[test]
    fn inspects_complete_and_truncated_logs() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join(format!("diag-inspect-test-{}", std::process::id()));
        let path = dir.join("test.nslog.gz");
        let _ = std::fs::remove_dir_all(&dir);
        let recorder = Recorder::create(&path, json!({"command": "test"})).unwrap();
        recorder.event("client", "started", json!({"level": "info"}));
        recorder.event(
            "client",
            "failed",
            json!({"level": "error", "message": "boom"}),
        );
        recorder.finish(json!({"exit_reason": "test"})).unwrap();

        let inspection = inspect_file(&path).unwrap();
        assert_eq!(inspection.events, 2);
        assert!(inspection.footer_present);
        assert!(!inspection.truncated);
        assert!(inspection.warnings.iter().any(|line| line.contains("boom")));
        let text = inspection_text(&inspection);
        assert!(text.contains("client.failed: 1"));
        assert!(!inspection_json(&inspection).unwrap().is_empty());

        let bytes = std::fs::read(&path).unwrap();
        let cut = dir.join("cut.nslog.gz");
        std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        let damaged = inspect_file(&cut);
        if let Ok(damaged) = damaged {
            assert!(damaged.truncated);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
