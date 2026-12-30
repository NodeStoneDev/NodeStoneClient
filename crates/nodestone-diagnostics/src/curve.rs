//! Download speed curve shared by the TUI, the diagnostics recorder and the
//! log inspector.
//!
//! Rates are sampled as bytes per second and folded into fixed buckets (one
//! second by default). Each bucket keeps the highest instantaneous rate seen
//! inside it, so short bursts remain visible after folding.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Bucket width used when no other value is requested.
pub const DEFAULT_BUCKET_MS: u64 = 1000;
/// Upper bound on stored buckets; older history is folded when exceeded.
pub const MAX_POINTS: usize = 600;

const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// A finished speed curve, serialized into logs and inspection output.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SpeedCurve {
    /// Width of one bucket in milliseconds.
    pub bucket_ms: u64,
    /// Highest rate in each bucket, oldest first, in bytes per second.
    pub rates: Vec<f64>,
    /// Highest sampled rate, in bytes per second.
    pub max_rate: f64,
    /// Mean of the sampled rates, in bytes per second.
    pub average_rate: f64,
}

impl SpeedCurve {
    /// Rate of the most recent bucket.
    pub fn current_rate(&self) -> f64 {
        self.rates.last().copied().unwrap_or(0.0)
    }

    /// Renders the curve as unicode block characters, exactly `width` columns
    /// wide. Buckets are grouped and the group maximum is kept when the curve
    /// is wider than `width`.
    pub fn sparkline(&self, width: usize) -> String {
        if width == 0 {
            return String::new();
        }
        let mut values: Vec<f64> = Vec::new();
        if self.rates.len() <= width {
            values.extend_from_slice(&self.rates);
        } else {
            for column in 0..width {
                let start = column * self.rates.len() / width;
                let end = ((column + 1) * self.rates.len() / width).max(start + 1);
                let end = end.min(self.rates.len());
                let max = self.rates[start..end]
                    .iter()
                    .copied()
                    .fold(0.0_f64, f64::max);
                values.push(max);
            }
        }
        let max = self.max_rate.max(f64::MIN_POSITIVE);
        let mut out = String::new();
        for _ in 0..width.saturating_sub(values.len()) {
            out.push(' ');
        }
        for value in values {
            if value <= 0.0 {
                out.push(' ');
            } else {
                let level = (((value / max) * 7.0).ceil() as usize).clamp(1, 7);
                out.push(BLOCKS[level]);
            }
        }
        out
    }
}

/// Accumulates sampled rates into a [`SpeedCurve`].
#[derive(Debug, Clone)]
pub struct CurveBuilder {
    bucket_ms: u64,
    origin_ms: Option<u64>,
    rates: Vec<f64>,
    samples: u64,
    sum_rate: f64,
    max_rate: f64,
}

impl CurveBuilder {
    /// Creates a builder with the given bucket width (clamped to at least 1ms).
    pub fn new(bucket_ms: u64) -> Self {
        Self {
            bucket_ms: bucket_ms.max(1),
            origin_ms: None,
            rates: Vec::new(),
            samples: 0,
            sum_rate: 0.0,
            max_rate: 0.0,
        }
    }

    /// Adds one instantaneous rate sample (bytes per second).
    pub fn push(&mut self, elapsed_ms: u64, rate: f64) {
        if !rate.is_finite() || rate < 0.0 {
            return;
        }
        let origin = *self.origin_ms.get_or_insert(elapsed_ms);
        while (elapsed_ms.saturating_sub(origin) / self.bucket_ms) as usize >= MAX_POINTS {
            if self.rates.len() < 2 {
                return;
            }
            self.compact();
        }
        let index = (elapsed_ms.saturating_sub(origin) / self.bucket_ms) as usize;
        if self.rates.len() <= index {
            self.rates.resize(index + 1, 0.0);
        }
        self.rates[index] = self.rates[index].max(rate);
        self.samples += 1;
        self.sum_rate += rate;
        self.max_rate = self.max_rate.max(rate);
    }

    fn compact(&mut self) {
        let mut folded = Vec::with_capacity(self.rates.len().div_ceil(2));
        for pair in self.rates.chunks(2) {
            folded.push(pair.iter().copied().fold(0.0_f64, f64::max));
        }
        self.rates = folded;
        self.bucket_ms = self.bucket_ms.saturating_mul(2);
    }

    /// True when no sample has been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.samples == 0
    }

    /// Finishes the current curve, or returns `None` when nothing was sampled.
    pub fn curve(&self) -> Option<SpeedCurve> {
        if self.samples == 0 || self.rates.is_empty() {
            return None;
        }
        Some(SpeedCurve {
            bucket_ms: self.bucket_ms,
            rates: self.rates.clone(),
            max_rate: self.max_rate,
            average_rate: self.sum_rate / self.samples as f64,
        })
    }
}

/// Turns cumulative totals samples into instantaneous rates.
///
/// `bytes_done` is preferred: the delta between two samples divided by their
/// time delta is the actual rate, while the engine's own `rate` field is a
/// cumulative average. The cumulative rate is used when no delta exists yet.
#[derive(Debug, Clone, Default)]
pub struct TotalsTracker {
    last: Option<(u64, f64)>,
}

impl TotalsTracker {
    /// Creates an empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one totals sample and returns the rate to plot, if any.
    pub fn push(
        &mut self,
        elapsed_ms: u64,
        bytes_done: Option<f64>,
        cumulative_rate: Option<f64>,
    ) -> Option<f64> {
        let mut rate = None;
        if let (Some(bytes), Some((last_ms, last_bytes))) = (bytes_done, self.last) {
            if elapsed_ms > last_ms {
                let seconds = (elapsed_ms - last_ms) as f64 / 1000.0;
                let delta = (bytes - last_bytes).max(0.0);
                rate = Some(delta / seconds);
            }
        }
        if rate.is_none() {
            rate = cumulative_rate;
        }
        if let Some(bytes) = bytes_done {
            if self.last.is_none_or(|(last_ms, _)| elapsed_ms >= last_ms) {
                self.last = Some((elapsed_ms, bytes));
            }
        }
        rate.filter(|value| value.is_finite() && *value >= 0.0)
    }
}

/// Extracts `bytes_done` and the cumulative `rate` from a totals payload.
/// Both the plain engine snapshot and the SDK progress snapshot are handled.
pub fn totals_parts(payload: &Value) -> (Option<f64>, Option<f64>) {
    let progress = payload.get("progress");
    let bytes = payload
        .get("bytes_done")
        .and_then(Value::as_f64)
        .or_else(|| {
            progress
                .and_then(|p| p.get("bytes_done"))
                .and_then(Value::as_f64)
        });
    let rate = payload
        .get("rate")
        .and_then(Value::as_f64)
        .or_else(|| progress.and_then(|p| p.get("rate")).and_then(Value::as_f64));
    (bytes, rate)
}

/// Groups curves by task: a matrix cell uses `cell#r<round>`, a plain command
/// uses its name, and anything else lands under `run`.
pub fn curve_key(context: &Value) -> String {
    if let Some(cell) = context.get("cell").and_then(Value::as_str) {
        let round = context
            .get("round")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        return format!("{cell}#r{round}");
    }
    if let Some(command) = context.get("command").and_then(Value::as_str) {
        return command.to_string();
    }
    "run".to_string()
}

/// Formats a rate in bytes per second for display.
pub fn format_rate(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
        return "0 B/s".to_string();
    }
    const UNITS: [&str; 5] = ["B/s", "KiB/s", "MiB/s", "GiB/s", "TiB/s"];
    let mut value = bytes_per_sec;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 100.0 || unit == 0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_rates_into_buckets_and_keeps_peaks() {
        let mut builder = CurveBuilder::new(1000);
        builder.push(0, 100.0);
        builder.push(400, 300.0);
        builder.push(1000, 200.0);
        builder.push(2600, 50.0);
        let curve = builder.curve().unwrap();
        assert_eq!(curve.bucket_ms, 1000);
        assert_eq!(curve.rates, vec![300.0, 200.0, 50.0]);
        assert_eq!(curve.max_rate, 300.0);
        assert!((curve.average_rate - 162.5).abs() < 1e-9);
        assert_eq!(curve.current_rate(), 50.0);
        assert!(builder.curve().is_some());
    }

    #[test]
    fn compacts_when_history_exceeds_capacity() {
        let mut builder = CurveBuilder::new(1000);
        for second in 0..(MAX_POINTS as u64 + 10) {
            builder.push(second * 1000, second as f64);
        }
        let curve = builder.curve().unwrap();
        assert!(curve.bucket_ms >= 2000);
        assert!(curve.rates.len() <= MAX_POINTS);
        assert_eq!(curve.max_rate, (MAX_POINTS as u64 + 9) as f64);
    }

    #[test]
    fn sparkline_is_width_exact_and_downsamples() {
        let curve = SpeedCurve {
            bucket_ms: 1000,
            rates: vec![0.0, 100.0, 200.0, 400.0],
            max_rate: 400.0,
            average_rate: 175.0,
        };
        assert_eq!(curve.sparkline(6), "   ▃▅█");
        assert_eq!(curve.sparkline(2), "▃█");
        assert_eq!(curve.sparkline(0), "");
        assert!(curve.sparkline(4).chars().count() == 4);
    }

    #[test]
    fn totals_tracker_prefers_byte_deltas() {
        let mut tracker = TotalsTracker::new();
        assert_eq!(tracker.push(0, Some(0.0), Some(0.0)), Some(0.0));
        // 2 MiB in 500 ms.
        let rate = tracker.push(500, Some(2.0 * 1024.0 * 1024.0), Some(1024.0));
        assert_eq!(rate, Some(4.0 * 1024.0 * 1024.0));
        // Same timestamp: fall back to the cumulative rate.
        assert_eq!(
            tracker.push(500, Some(2.0 * 1024.0 * 1024.0), Some(7.0)),
            Some(7.0)
        );
    }

    #[test]
    fn totals_parts_reads_plain_and_sdk_snapshots() {
        let plain = serde_json::json!({"bytes_done": 10, "elapsed_ms": 5});
        assert_eq!(totals_parts(&plain), (Some(10.0), None));
        let sdk = serde_json::json!({"progress": {"bytes_done": 20, "rate": 4.5}});
        assert_eq!(totals_parts(&sdk), (Some(20.0), Some(4.5)));
    }

    #[test]
    fn curve_keys_group_cells_and_commands() {
        assert_eq!(
            curve_key(&serde_json::json!({"cell": "ns-t8", "round": 2})),
            "ns-t8#r2"
        );
        assert_eq!(
            curve_key(&serde_json::json!({"command": "download"})),
            "download"
        );
        assert_eq!(curve_key(&serde_json::json!({})), "run");
    }

    #[test]
    fn formats_rates() {
        assert_eq!(format_rate(0.0), "0 B/s");
        assert_eq!(format_rate(512.0), "512 B/s");
        assert_eq!(format_rate(1536.0), "1.5 KiB/s");
        assert_eq!(format_rate(20.0 * 1024.0 * 1024.0), "20.0 MiB/s");
        assert_eq!(format_rate(300.0 * 1024.0 * 1024.0), "300 MiB/s");
    }
}
