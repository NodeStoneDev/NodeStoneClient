//! Terminal output helpers: byte formatting, progress lines, and a tiny table
//! printer. Deliberately dependency-free so the CLI stays light.

use std::io::{self, IsTerminal, Write};

/// Format a byte count as a human-readable string (`1.5 GiB`, `870 KiB`, ...).
pub fn human_bytes(bytes: i64) -> String {
    let bytes = bytes as f64;
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024.0 {
        return format!("{:.0} B", bytes);
    }
    let mut value = bytes;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Format a rate in bytes/second as `x.y MiB/s`.
pub fn human_rate(bytes_per_sec: f64) -> String {
    if bytes_per_sec <= 0.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", human_bytes(bytes_per_sec as i64))
}

/// Format a 0.0..=1.0 fraction as a percentage.
pub fn percent(fraction: f64) -> String {
    format!("{:>5.1}%", (fraction * 100.0).clamp(0.0, 100.0))
}

/// True when stdout is an interactive terminal (so we can emit `\r` progress).
pub fn is_tty() -> bool {
    io::stdout().is_terminal()
}

/// A carriage-return progress line that overwrites itself on a TTY and prints a
/// plain line otherwise. Call [`ProgressLine::finish`] when done.
pub struct ProgressLine {
    tty: bool,
    last_len: usize,
}

impl ProgressLine {
    pub fn new() -> Self {
        ProgressLine {
            tty: is_tty(),
            last_len: 0,
        }
    }

    /// Print/overwrite the current status line.
    pub fn update(&mut self, text: &str) {
        if self.tty {
            let mut out = io::stdout();
            let pad = self.last_len.saturating_sub(text.len());
            let _ = write!(out, "\r{text}{}", " ".repeat(pad));
            let _ = out.flush();
            self.last_len = text.len();
        }
    }

    /// Finish the line, moving to a fresh row.
    pub fn finish(&mut self, text: &str) {
        if self.tty {
            let mut out = io::stdout();
            let pad = self.last_len.saturating_sub(text.len());
            let _ = writeln!(out, "\r{text}{}", " ".repeat(pad));
            let _ = out.flush();
            self.last_len = 0;
        } else {
            println!("{text}");
        }
    }
}

impl Default for ProgressLine {
    fn default() -> Self {
        Self::new()
    }
}

/// Print an aligned table. Columns are padded to their widest cell; the last
/// column is not padded.
pub fn table(headers: &[&str], rows: &[Vec<String>]) {
    if rows.is_empty() {
        println!("(no rows)");
        return;
    }
    let cols = headers.len();
    let mut widths = vec![0usize; cols];
    for (i, h) in headers.iter().enumerate() {
        widths[i] = h.chars().count();
    }
    for row in rows {
        for (i, cell) in row.iter().enumerate().take(cols) {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let print_row = |cells: &[String]| {
        let mut line = String::new();
        for (i, cell) in cells.iter().enumerate().take(cols) {
            if i + 1 == cols {
                line.push_str(cell);
            } else {
                let pad = widths[i].saturating_sub(cell.chars().count());
                line.push_str(cell);
                line.push_str(&" ".repeat(pad + 2));
            }
        }
        println!("{line}");
    };
    let header_cells: Vec<String> = headers.iter().map(|h| h.to_string()).collect();
    print_row(&header_cells);
    let sep: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
    print_row(&sep);
    for row in rows {
        print_row(row);
    }
}
