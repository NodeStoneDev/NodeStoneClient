//! Local, opt-in download diagnostics for the NodeStone client.
//!
//! A diagnostics run writes gzip-compressed NDJSON containing a header,
//! sampled snapshots, discrete events and a footer. Nothing is uploaded; users
//! share the file themselves. Logging code is only invoked when a recorder is
//! active, so normal commands pay no sampling or GeoIP cost.

mod curve;
mod format;
mod geoip;
mod inspect;

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Map, Value};

pub use curve::{
    curve_key, format_rate, totals_parts, CurveBuilder, SpeedCurve, TotalsTracker,
    DEFAULT_BUCKET_MS, MAX_POINTS,
};
pub use format::{now_unix_ms, utc_compact, utc_timestamp};
pub use geoip::{GeoInfo, GeoResolver};
pub use inspect::{inspect_file, inspection_json, inspection_text, Inspection};

/// Diagnostics schema version written into every header.
pub const SCHEMA_VERSION: u32 = 1;
/// Stored format marker.
pub const FORMAT: &str = "nodestone-diagnostics";

/// Error returned by diagnostics setup, inspection or finalization.
#[derive(Debug, Clone)]
pub struct DiagError(pub String);

impl std::fmt::Display for DiagError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DiagError {}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, DiagError>;

fn err<T>(message: impl Into<String>) -> Result<T> {
    Err(DiagError(message.into()))
}

/// Default log path for a command under `<data-dir>/logs/`.
pub fn default_log_path(data_dir: &Path, command: &str) -> PathBuf {
    let safe: String = command
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = if safe.is_empty() {
        "run".to_string()
    } else {
        safe
    };
    data_dir.join("logs").join(format!(
        "{}-{}-{}.nslog.gz",
        utc_compact(now_unix_ms()),
        safe,
        std::process::id()
    ))
}

/// Cloneable handle shared by CLI commands, matrix cells and sampler threads.
#[derive(Clone)]
pub struct Recorder {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    started: Instant,
    tx: Mutex<Option<Sender<Vec<u8>>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    writer_error: Arc<Mutex<Option<String>>>,
    finished: AtomicBool,
    seq: AtomicU64,
    events: AtomicU64,
    samples: AtomicU64,
    dropped: AtomicU64,
    geo: Option<GeoResolver>,
    curves: Mutex<BTreeMap<String, CurveState>>,
}

/// Instantaneous-rate tracker and curve builder for one diagnostics context.
#[derive(Default)]
struct CurveState {
    tracker: TotalsTracker,
    builder: Option<CurveBuilder>,
}

impl CurveState {
    fn push(&mut self, elapsed_ms: u64, payload: &Value) {
        let (bytes, cumulative) = totals_parts(payload);
        let Some(rate) = self.tracker.push(elapsed_ms, bytes, cumulative) else {
            return;
        };
        self.builder
            .get_or_insert_with(|| CurveBuilder::new(DEFAULT_BUCKET_MS))
            .push(elapsed_ms, rate);
    }

    fn curve(&self) -> Option<SpeedCurve> {
        self.builder.as_ref().and_then(CurveBuilder::curve)
    }
}

impl Recorder {
    /// Creates a gzip log file, loads the CN GeoIP subset and starts the
    /// background writer thread. `meta` is merged into the header object.
    pub fn create(path: impl Into<PathBuf>, meta: Value) -> Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    DiagError(format!("cannot create {}: {error}", parent.display()))
                })?;
            }
        }
        let file = File::create(&path)
            .map_err(|error| DiagError(format!("cannot create {}: {error}", path.display())))?;

        let (geo, geo_error) = match GeoResolver::load() {
            Ok(resolver) => (Some(resolver), None),
            Err(error) => (None, Some(error)),
        };

        let started_ms = now_unix_ms();
        let mut header = Map::new();
        if let Some(object) = meta.as_object() {
            for (key, value) in object {
                let mut value = value.clone();
                redact_value(&mut value);
                header.insert(key.clone(), value);
            }
        }
        header.insert("t".to_string(), Value::from("header"));
        header.insert("format".to_string(), Value::from(FORMAT));
        header.insert("schema".to_string(), Value::from(SCHEMA_VERSION));
        header.insert(
            "created_at".to_string(),
            Value::from(utc_timestamp(started_ms)),
        );
        header.insert("created_at_ms".to_string(), Value::from(started_ms));
        header.insert(
            "geoip".to_string(),
            json!({
                "enabled": geo.is_some(),
                "scope": "CN",
                "datasets": ["ip2region_v4_cn.xdb", "ip2region_v6_cn.xdb"],
                "error": geo_error,
            }),
        );

        let encoder = GzEncoder::new(BufWriter::new(file), Compression::default());
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let writer_error = Arc::new(Mutex::new(None));
        let writer_error_thread = Arc::clone(&writer_error);
        let join = thread::Builder::new()
            .name("nodestone-diag-writer".to_string())
            .spawn(move || {
                let result = (|| -> std::io::Result<()> {
                    let mut encoder = encoder;
                    while let Ok(line) = rx.recv() {
                        encoder.write_all(&line)?;
                    }
                    let mut inner = encoder.finish()?;
                    inner.flush()?;
                    Ok(())
                })();
                if let Err(error) = result {
                    if let Ok(mut slot) = writer_error_thread.lock() {
                        *slot = Some(error.to_string());
                    }
                }
            })
            .map_err(|error| DiagError(format!("cannot start diagnostics writer: {error}")))?;

        let inner = Arc::new(Inner {
            path,
            started: Instant::now(),
            tx: Mutex::new(Some(tx)),
            join: Mutex::new(Some(join)),
            writer_error,
            finished: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            events: AtomicU64::new(0),
            samples: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            geo,
            curves: Mutex::new(BTreeMap::new()),
        });
        let recorder = Self { inner };
        recorder.send_value(&Value::Object(header));
        Ok(recorder)
    }

    /// Path of the log being written.
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Milliseconds elapsed since this recorder was created.
    pub fn elapsed_ms(&self) -> u64 {
        self.inner.started.elapsed().as_millis() as u64
    }

    /// True while the recorder accepts records.
    pub fn is_active(&self) -> bool {
        !self.inner.finished.load(Ordering::Acquire)
    }

    /// Adds one discrete event. `fields` should be a JSON object; non-object
    /// values are stored under `data`.
    pub fn event(&self, source: &str, name: &str, fields: Value) {
        if !self.is_active() {
            return;
        }
        let mut object = Map::new();
        object.insert("t".to_string(), Value::from("event"));
        object.insert(
            "seq".to_string(),
            Value::from(self.inner.seq.fetch_add(1, Ordering::Relaxed) + 1),
        );
        object.insert("ts".to_string(), Value::from(now_unix_ms()));
        object.insert("elapsed_ms".to_string(), Value::from(self.elapsed_ms()));
        object.insert("source".to_string(), Value::from(source));
        object.insert("name".to_string(), Value::from(name));
        match fields {
            Value::Object(extra) => {
                for (key, value) in extra {
                    let mut value = value;
                    redact_value(&mut value);
                    if !object.contains_key(&key) {
                        object.insert(key, value);
                    }
                }
            }
            Value::Null => {}
            mut other => {
                redact_value(&mut other);
                object.insert("data".to_string(), other);
            }
        }
        self.inner.events.fetch_add(1, Ordering::Relaxed);
        self.send_value(&Value::Object(object));
    }

    /// Writes a sample record with explicit kind (`totals`, `detail`, ...).
    fn sample(&self, kind: &str, context: &Value, key: &str, mut payload: Value) {
        if !self.is_active() {
            return;
        }
        if kind == "detail" {
            self.enrich_detail(&mut payload);
        }
        let elapsed_ms = self.elapsed_ms();
        if kind == "totals" {
            let key = curve_key(context);
            if let Ok(mut curves) = self.inner.curves.lock() {
                curves.entry(key).or_default().push(elapsed_ms, &payload);
            }
        }
        let mut object = Map::new();
        object.insert("t".to_string(), Value::from("sample"));
        object.insert("kind".to_string(), Value::from(kind));
        object.insert(
            "seq".to_string(),
            Value::from(self.inner.seq.fetch_add(1, Ordering::Relaxed) + 1),
        );
        object.insert("ts".to_string(), Value::from(now_unix_ms()));
        object.insert("elapsed_ms".to_string(), Value::from(elapsed_ms));
        if let Some(extra) = context.as_object() {
            for (key, value) in extra {
                if !object.contains_key(key) {
                    object.insert(key.clone(), value.clone());
                }
            }
        }
        object.insert(key.to_string(), payload);
        self.inner.samples.fetch_add(1, Ordering::Relaxed);
        self.send_value(&Value::Object(object));
    }

    fn enrich_detail(&self, payload: &mut Value) {
        if let Some(engine) = payload.get_mut("engine") {
            if let Some(geo) = &self.inner.geo {
                geo.enrich_engine_snapshot(engine);
            }
            redact_engine_urls(engine);
        }
    }

    /// Records one totals snapshot outside the sampler thread, for example the
    /// final progress snapshot after a short download that ended before the
    /// sampler produced a tick. The snapshot also feeds the speed curve.
    pub fn totals_sample(&self, context: &Value, payload: Value) {
        self.sample("totals", context, "totals", payload);
    }

    /// Starts a 20 Hz totals / 10 Hz detail sampler using the supplied
    /// closures. Each record carries `context` fields (for example a cell id).
    pub fn start_sampler<T, D>(
        &self,
        context: Value,
        mut totals: T,
        mut detail: D,
    ) -> Result<SamplerHandle>
    where
        T: FnMut() -> Value + Send + 'static,
        D: FnMut() -> Value + Send + 'static,
    {
        let recorder = self.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let join = thread::Builder::new()
            .name("nodestone-diag-sampler".to_string())
            .spawn(move || {
                let mut tick = 0u64;
                while !stop_thread.load(Ordering::Relaxed) {
                    if !recorder.is_active() {
                        break;
                    }
                    let totals_value =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut totals))
                            .unwrap_or_else(
                                |_| json!({"error": "sampler totals closure panicked"}),
                            );
                    recorder.sample("totals", &context, "totals", totals_value);
                    tick = tick.wrapping_add(1);
                    if tick.is_multiple_of(2) {
                        let detail_value =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut detail))
                                .unwrap_or_else(
                                    |_| json!({"error": "sampler detail closure panicked"}),
                                );
                        recorder.sample("detail", &context, "detail", detail_value);
                    }
                    thread::sleep(std::time::Duration::from_millis(50));
                }
            })
            .map_err(|error| DiagError(format!("cannot start diagnostics sampler: {error}")))?;
        Ok(SamplerHandle {
            stop,
            join: Some(join),
        })
    }

    /// Writes a footer, flushes the gzip stream and joins the writer thread.
    /// Must be called once; dropping the recorder also flushes but does not
    /// write a footer.
    pub fn finish(&self, mut footer: Value) -> Result<()> {
        if self.inner.finished.swap(true, Ordering::AcqRel) {
            return err("diagnostics recorder already finished");
        }
        let mut object = match footer.take() {
            Value::Object(object) => object,
            _ => Map::new(),
        };
        for value in object.values_mut() {
            redact_value(value);
        }
        let curves: BTreeMap<String, SpeedCurve> = self
            .inner
            .curves
            .lock()
            .map(|states| {
                states
                    .iter()
                    .filter_map(|(key, state)| state.curve().map(|curve| (key.clone(), curve)))
                    .collect()
            })
            .unwrap_or_default();
        if !curves.is_empty() {
            if let Ok(value) = serde_json::to_value(&curves) {
                object.insert("speed_curves".to_string(), value);
            }
        }
        object.insert("t".to_string(), Value::from("footer"));
        object.insert(
            "seq".to_string(),
            Value::from(self.inner.seq.fetch_add(1, Ordering::Relaxed) + 1),
        );
        object.insert("ts".to_string(), Value::from(now_unix_ms()));
        object.insert("elapsed_ms".to_string(), Value::from(self.elapsed_ms()));
        object.insert(
            "events".to_string(),
            Value::from(self.inner.events.load(Ordering::Relaxed)),
        );
        object.insert(
            "samples".to_string(),
            Value::from(self.inner.samples.load(Ordering::Relaxed)),
        );
        object.insert(
            "dropped".to_string(),
            Value::from(self.inner.dropped.load(Ordering::Relaxed)),
        );
        self.send_value(&Value::Object(object));

        if let Ok(mut slot) = self.inner.tx.lock() {
            let _ = slot.take();
        }
        let join = self.inner.join.lock().ok().and_then(|mut slot| slot.take());
        if let Some(join) = join {
            if join.join().is_err() {
                return err("diagnostics writer thread panicked");
            }
        }
        if let Some(error) = self
            .inner
            .writer_error
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
        {
            return err(format!("diagnostics writer failed: {error}"));
        }
        Ok(())
    }

    fn send_value(&self, value: &Value) {
        match serde_json::to_vec(value) {
            Ok(mut line) => {
                line.push(b'\n');
                let slot = match self.inner.tx.lock() {
                    Ok(slot) => slot,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if let Some(tx) = slot.as_ref() {
                    if tx.send(line).is_err() {
                        self.inner.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                } else {
                    self.inner.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(_) => {
                self.inner.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Removes signed-query credentials and userinfo from web-seed URLs that the
/// engine snapshot exposes; diagnostics must be safe to share.
fn redact_engine_urls(snapshot: &mut Value) {
    let Some(torrents) = snapshot.get_mut("torrents").and_then(Value::as_array_mut) else {
        return;
    };
    for torrent in torrents {
        let Some(seeds) = torrent.get_mut("web_seeds").and_then(Value::as_array_mut) else {
            continue;
        };
        for seed in seeds {
            let Some(object) = seed.as_object_mut() else {
                continue;
            };
            let Some(url) = object.get("url").and_then(Value::as_str) else {
                continue;
            };
            let redacted = redact_url(url);
            object.insert("url".to_string(), Value::from(redacted));
        }
    }
}

fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.split(['?', '#']).next().unwrap_or(url).to_string();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    match rest.split_once('/') {
        Some((authority, path)) => format!(
            "{scheme}://{authority}/{path}",
            authority = authority.rsplit('@').next().unwrap_or(authority)
        ),
        None => format!("{scheme}://{}", rest.rsplit('@').next().unwrap_or(rest)),
    }
}

/// Redacts http(s) URLs embedded in arbitrary diagnostic text. This is the
/// last line of defense for SDK messages and error strings that may contain
/// signed URLs; structured URLs are also redacted when they are recorded.
pub fn redact_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        let next_http = rest.find("http://");
        let next_https = rest.find("https://");
        let found = match (next_http, next_https) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let Some(offset) = found else {
            out.push_str(rest);
            break;
        };
        let start = cursor + offset;
        out.push_str(&text[cursor..start]);
        let tail = &text[start..];
        let end = tail
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | ')' | ']' | '}')
            })
            .unwrap_or(tail.len());
        out.push_str(&redact_url(&tail[..end]));
        cursor = start + end;
    }
    out
}

fn redact_value(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact_text(text),
        Value::Array(items) => {
            for item in items {
                redact_value(item);
            }
        }
        Value::Object(object) => {
            for item in object.values_mut() {
                redact_value(item);
            }
        }
        _ => {}
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.tx.lock() {
            let _ = slot.take();
        }
        let join = self.join.lock().ok().and_then(|mut slot| slot.take());
        if let Some(join) = join {
            let _ = join.join();
        }
    }
}

/// Handle to a running sampler thread. Stopping is idempotent and joins the
/// thread so no records are written after [`Recorder::finish`].
pub struct SamplerHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl SamplerHandle {
    /// Stops and joins the sampler thread.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for SamplerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_urls_and_credentials_in_text() {
        assert_eq!(
            redact_text(
                "failed https://user:secret@example.com/path/file?token=abc#frag: timed out"
            ),
            "failed https://example.com/path/file timed out"
        );
        assert_eq!(
            redact_text("plain message with no url"),
            "plain message with no url"
        );
        assert_eq!(redact_text("http://example.com?x=1"), "http://example.com");
    }

    #[test]
    fn records_speed_curve_in_footer_and_inspection() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join(format!("diag-curve-test-{}", std::process::id()));
        let path = dir.join("curve.nslog.gz");
        let _ = std::fs::remove_dir_all(&dir);
        let recorder = Recorder::create(&path, json!({"command": "download"})).unwrap();
        let context = json!({"command": "download"});
        recorder.sample(
            "totals",
            &context,
            "totals",
            json!({"bytes_done": 0, "rate": 0.0}),
        );
        std::thread::sleep(std::time::Duration::from_millis(30));
        recorder.sample(
            "totals",
            &context,
            "totals",
            json!({"bytes_done": 1_000_000, "rate": 100.0}),
        );
        recorder.finish(json!({})).unwrap();

        let inspection = inspect_file(&path).unwrap();
        let curve = inspection
            .speed_curves
            .get("download")
            .expect("speed curve for download");
        assert_eq!(curve.rates.len(), 1);
        assert!(curve.max_rate > 1_000_000.0);
        assert!(inspection
            .footer
            .as_ref()
            .and_then(|footer| footer.get("speed_curves"))
            .and_then(|curves| curves.get("download"))
            .is_some());
        let text = inspection_text(&inspection);
        assert!(text.contains("speed curve download"));
        assert!(inspection_json(&inspection)
            .unwrap()
            .contains("speed_curves"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redacts_nested_event_fields() {
        let mut value =
            json!({"message": "go https://x.test/a?k=v", "list": ["http://u:p@y.test/b?q=1"]});
        redact_value(&mut value);
        assert_eq!(value["message"], "go https://x.test/a");
        assert_eq!(value["list"][0], "http://y.test/b");
    }
}
