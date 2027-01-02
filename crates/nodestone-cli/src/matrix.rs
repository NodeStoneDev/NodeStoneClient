// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! `nodestone matrix` — throughput matrix benchmark for Nodestone delivery.
//!
//! The tool exists to answer one question with numbers instead of a hunch:
//! does letting the Mojang origin and the bmclapi mirror compete actually make
//! downloads faster, and at what parallelism? `nodestone matrix run` measures
//! the whole grid; `nodestone matrix list` shows what is in the manifest
//! without measuring anything.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use nodestone_matrix::corpus::Corpus;
use nodestone_matrix::matrix::{Engine, RunOutcome, Settings};
use nodestone_matrix::nodestone::{self, NsSetup};
use nodestone_matrix::{plain, Error, Result};
use serde_json::{json, Value};

use crate::cli::{Cli, MatrixArgs, MatrixCommand, MatrixFilesArgs, MatrixListArgs, MatrixRunArgs};

/// Runs one `nodestone matrix` invocation. Returns the process exit code.
pub fn run(cli: &Cli, args: &MatrixArgs) -> i32 {
    match dispatch(cli, args) {
        Ok(code) => code,
        Err(Failure { code, message }) => {
            eprintln!("error: {message}");
            code
        }
    }
}

/// A CLI-facing failure: the message plus the process exit code (2 = usage).
pub struct Failure {
    pub code: i32,
    pub message: String,
}

impl Failure {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
        }
    }
    fn other(message: impl Into<String>) -> Self {
        Self {
            code: 1,
            message: message.into(),
        }
    }
}

fn dispatch(cli: &Cli, args: &MatrixArgs) -> std::result::Result<i32, Failure> {
    match &args.command {
        MatrixCommand::Info => cmd_info(args),
        MatrixCommand::List(list_args) => cmd_list(cli, args, list_args),
        MatrixCommand::Files(files_args) => cmd_files(cli, args, files_args),
        MatrixCommand::Run(run_args) => cmd_run(cli, args, run_args),
    }
}

fn cmd_info(args: &MatrixArgs) -> std::result::Result<i32, Failure> {
    let sdk_dir = std::env::var_os("NODESTONE_SDK_DIR").map(PathBuf::from);
    let rows = nodestone::describe_sdk(sdk_dir.as_deref());
    if args.json {
        let map: std::collections::BTreeMap<_, _> = rows.into_iter().collect();
        println!("{}", serde_json::to_string_pretty(&map).unwrap_or_default());
        return Ok(0);
    }
    for (key, value) in rows {
        println!("{key:<14} {value}");
    }
    println!("{:<14} {}", "work dir", args.work_dir.display());
    Ok(0)
}

fn cmd_list(
    cli: &Cli,
    args: &MatrixArgs,
    list_args: &MatrixListArgs,
) -> std::result::Result<i32, Failure> {
    let daemon = crate::dclient::ensure(cli).map_err(|e| Failure::other(e.to_string()))?;
    let view = daemon
        .rpc("manifest.list", json!({"refresh": true}))
        .map_err(|e| Failure::other(e.to_string()))?;
    let listings: Vec<nodestone_core::TorrentListing> = serde_json::from_value(
        view.get("torrents")
            .cloned()
            .unwrap_or(Value::Array(Vec::new())),
    )
    .map_err(|e| Failure::other(format!("manifest listings: {e}")))?;
    let revision = view.get("revision").and_then(Value::as_i64).unwrap_or(-1);

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&listings).unwrap_or_default()
        );
        return Ok(0);
    }

    println!("manifest revision {revision}, {} torrents", listings.len());
    for listing in &listings {
        if list_args.long {
            println!(
                "{:<24} {:<12} {:>10}  {}",
                listing.name,
                listing.delivery_kind,
                if listing.total_size > 0 {
                    nodestone_matrix::report::human_bytes(listing.total_size)
                } else {
                    "-".to_string()
                },
                short(&listing.torrenthash)
            );
        } else {
            println!("{:<24} {}", listing.name, short(&listing.torrenthash));
        }
    }
    Ok(0)
}

fn cmd_files(
    cli: &Cli,
    args: &MatrixArgs,
    files_args: &MatrixFilesArgs,
) -> std::result::Result<i32, Failure> {
    let daemon = crate::dclient::ensure(cli).map_err(|e| Failure::other(e.to_string()))?;
    let view = daemon
        .rpc(
            "matrix.corpus",
            json!({"torrent": files_args.torrent, "limit": files_args.limit}),
        )
        .map_err(|error| {
            let code = failure_code(&error);
            if code == 2 {
                Failure::usage(error.message)
            } else {
                Failure::other(error.message)
            }
        })?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&view.get("files").cloned().unwrap_or(Value::Null))
                .unwrap_or_default()
        );
        return Ok(0);
    }
    for line in view
        .get("lines")
        .and_then(Value::as_array)
        .map(|lines| lines.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default()
    {
        println!("{line}");
    }
    Ok(0)
}

/// Process exit code for a daemon RPC error: 2 = usage / not found, else 1.
fn failure_code(error: &nodestone_core::Error) -> i32 {
    match error.code {
        nodestone_core::ErrorCode::InvalidArgument | nodestone_core::ErrorCode::NotFound => 2,
        _ => 1,
    }
}

fn cmd_run(
    cli: &Cli,
    args: &MatrixArgs,
    run_args: &MatrixRunArgs,
) -> std::result::Result<i32, Failure> {
    let daemon = crate::dclient::ensure(cli).map_err(|e| Failure::other(e.to_string()))?;
    let params = crate::proto::MatrixTaskParams {
        work_dir: args.work_dir.to_string_lossy().into_owned(),
        run: run_args.clone(),
    };
    let params = serde_json::to_value(params).map_err(|e| Failure::other(e.to_string()))?;
    let subscription = daemon.subscribe();
    let (id, _merged) = crate::dclient::submit_task(&daemon, "matrix", params)
        .map_err(|e| Failure::other(e.to_string()))?;
    loop {
        let Some(event) = subscription.recv_timeout(Duration::from_millis(500)) else {
            continue;
        };
        if event.topic != "task.finished" {
            continue;
        }
        if event.data.get("id").and_then(Value::as_u64) != Some(id) {
            continue;
        }
        let status = event
            .data
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("failed");
        let result = event.data.get("result").cloned().unwrap_or(Value::Null);
        let error = event.data.get("error").cloned().unwrap_or(Value::Null);
        let lines: Vec<&str> = event
            .data
            .get("lines")
            .and_then(Value::as_array)
            .map(|lines| lines.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if status == "done" {
            if args.json {
                if let Some(text) = result.get("json").and_then(Value::as_str) {
                    println!("{text}");
                }
            } else {
                for line in lines {
                    println!("{line}");
                }
            }
            return Ok(0);
        }
        if status == "cancelled" {
            return Err(Failure {
                code: 130,
                message: "matrix task was cancelled".to_string(),
            });
        }
        // The daemon records the task's exit code; matrix usage errors (2) are
        // what `matrix run` has always returned for bad flags or torrent names.
        let code = result.get("code").and_then(Value::as_i64).unwrap_or(1) as i32;
        let message = match &error {
            Value::String(text) => text.clone(),
            Value::Object(map) => map
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| "matrix task failed".to_string()),
            _ => "matrix task failed".to_string(),
        };
        return Err(Failure { code, message });
    }
}

fn plan_event_fields(
    corpus: &Corpus,
    settings: &Settings,
    timeout_seconds: u64,
    peers_enabled: bool,
    web_seeds_enabled: bool,
    cells: &[String],
) -> serde_json::Value {
    json!({
        "torrent": corpus.torrenthash,
        "name": corpus.label,
        "rounds": settings.rounds,
        "timeout_seconds": timeout_seconds,
        "clean": settings.clean,
        "stall_timeout_seconds": settings.effective_stall_timeout_seconds(),
        "peers_enabled": peers_enabled,
        "web_seeds_enabled": web_seeds_enabled,
        "cells": cells,
        "files": corpus.files.len(),
        "total_bytes": corpus.files.iter().map(|f| f.size.max(0) as u64).sum::<u64>(),
    })
}

fn run_cell(
    cli: &Cli,
    corpus: &Corpus,
    settings: &Settings,
    cell: nodestone_matrix::Cell,
    round: usize,
    cancel: Arc<AtomicBool>,
) -> RunOutcome {
    let cell_dir = settings
        .work_dir
        .join(format!("{}-round{}", cell.id(), round));
    let _ = std::fs::remove_dir_all(&cell_dir);
    let download_dir = cell_dir.join("files");
    let cell_diag = Arc::new(settings.diag.extend_context(json!({
        "cell": cell.id(),
        "round": round,
        "engine": cell.engine.label(),
        "threads": cell.threads,
        "filter": cell.filter.label(),
    })));
    if cell_diag.is_logging() {
        cell_diag.event(
            "matrix",
            "cell_start",
            json!({
                "cell": cell.id(),
                "round": round,
                "peers_enabled": settings.peers_enabled,
                "web_seeds_enabled": settings.web_seeds_enabled,
                "timeout_seconds": settings.timeout.as_secs_f64(),
            }),
        );
    }

    // Say what the cell is about to talk to before it says nothing for 30s.
    // Cheap (a TCP connect per address, only when verbose) and it is the one
    // place where "the host is fine but the address the client picked is not"
    // becomes visible.
    if cell_diag.wants(1) {
        cell_diag.note(1, "cell", format_args!("{} starting", cell.id()));
        nodestone_matrix::preflight::probe(corpus, cell.filter, &cell_diag);
    }

    let started = std::time::Instant::now();
    let result = match cell.engine {
        Engine::Plain => plain::run(
            &plain::PlainCell {
                corpus,
                threads: cell.threads,
                filter: cell.filter,
                out_dir: &download_dir,
                cancel: Arc::clone(&cancel),
                diag: Arc::clone(&cell_diag),
                timeout: settings.timeout,
            },
            |_, _| {},
        ),
        Engine::Nodestone => {
            let cache_dir = cell_dir.join("cache");
            let mut proxy = nodestone_core::ProxyConfig::default();
            crate::cli::apply_proxy_choice(&mut proxy, &cli.proxy, &cli.no_proxy);
            let setup = NsSetup {
                cache_dir,
                download_dir: download_dir.clone(),
                web_seeds: cell.threads,
                filter: cell.filter,
                stall_timeout_seconds: settings.stall_timeout_seconds,
                extra_trackers: cli.tracker.clone(),
                proxy,
                providers: settings.providers.clone(),
                peers_enabled: settings.peers_enabled,
                web_seeds_enabled: settings.web_seeds_enabled,
            };
            nodestone::run(
                corpus,
                &setup,
                Arc::clone(&cancel),
                Arc::clone(&cell_diag),
                settings.timeout,
                |_, _| {},
            )
        }
    };

    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => RunOutcome {
            engine: cell.engine,
            threads: Some(cell.threads),
            filter: cell.filter,
            bytes: 0,
            files_ok: 0,
            files_failed: 0,
            files_total: corpus.reachable(cell.filter).len(),
            skipped_uncovered: corpus.len() - corpus.reachable(cell.filter).len(),
            elapsed: started.elapsed(),
            error: Some(error.to_string()),
        },
    };

    if settings.clean {
        let _ = std::fs::remove_dir_all(&cell_dir);
    }
    if cell_diag.is_logging() {
        cell_diag.event(
            "matrix",
            "cell_end",
            json!({
                "cell": cell.id(),
                "round": round,
                "bytes": outcome.bytes,
                "files_ok": outcome.files_ok,
                "files_failed": outcome.files_failed,
                "files_total": outcome.files_total,
                "skipped_uncovered": outcome.skipped_uncovered,
                "elapsed_seconds": outcome.elapsed.as_secs_f64(),
                "mib_per_second": outcome.mib_per_second(),
                "error": outcome.error,
            }),
        );
    }
    outcome
}

/// Public entry points used by the daemon's matrix task: the same run_cell,
/// resolve_hash and plan_event_fields the CLI used to call directly.
pub fn resolve_hash_public(
    listings: &[nodestone_core::TorrentListing],
    wanted: &str,
) -> Result<String> {
    resolve_hash(listings, wanted)
}

pub fn plan_event_fields_public(
    corpus: &Corpus,
    settings: &Settings,
    timeout_seconds: u64,
    peers_enabled: bool,
    web_seeds_enabled: bool,
    cells: &[String],
) -> serde_json::Value {
    plan_event_fields(
        corpus,
        settings,
        timeout_seconds,
        peers_enabled,
        web_seeds_enabled,
        cells,
    )
}

/// Runs one cell with the CLI's proxy/tracker flags. Used by the daemon's
/// matrix task.
pub fn run_cell_public(
    cli: &Cli,
    corpus: &Corpus,
    settings: &Settings,
    cell: nodestone_matrix::Cell,
    round: usize,
    cancel: Arc<AtomicBool>,
) -> RunOutcome {
    run_cell(cli, corpus, settings, cell, round, cancel)
}

fn resolve_hash(listings: &[nodestone_core::TorrentListing], wanted: &str) -> Result<String> {
    let wanted = wanted.trim();
    if wanted.len() == 64 && wanted.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(wanted.to_ascii_lowercase());
    }
    if let Some(exact) = listings.iter().find(|l| l.name == wanted) {
        return Ok(exact.torrenthash.clone());
    }
    let matches: Vec<_> = listings
        .iter()
        .filter(|l| l.torrenthash.starts_with(&wanted.to_ascii_lowercase()))
        .collect();
    match matches.len() {
        1 => Ok(matches[0].torrenthash.clone()),
        0 => Err(Error::Usage(format!(
            "no torrent matches {wanted:?}; try `nodestone matrix list`"
        ))),
        _ => Err(Error::Usage(format!(
            "{wanted:?} is ambiguous; it matches {} torrents",
            matches.len()
        ))),
    }
}

fn short(hash: &str) -> &str {
    hash.get(..12).unwrap_or(hash)
}

pub fn truncate_public(text: &str, width: usize) -> String {
    truncate(text, width)
}

fn truncate(text: &str, width: usize) -> String {
    if text.len() <= width {
        text.to_string()
    } else {
        format!("...{}", &text[text.len() - (width - 3)..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(name: &str, hash: &str) -> nodestone_core::TorrentListing {
        nodestone_core::TorrentListing {
            namespace: "minecraft".to_string(),
            torrenthash: hash.to_string(),
            name: name.to_string(),
            delivery_kind: "webseed".to_string(),
            torrent_url: None,
            magnet: None,
            total_size: 1,
        }
    }

    #[test]
    fn resolve_hash_accepts_hash_name_and_prefix() {
        let listings = vec![
            listing(
                "minecraft-1.20-full",
                "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899",
            ),
            listing(
                "minecraft-1.21-full",
                "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff",
            ),
        ];
        let full = "AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899";
        assert_eq!(
            resolve_hash(&listings, full).unwrap(),
            full.to_ascii_lowercase()
        );
        assert_eq!(
            resolve_hash(&listings, "minecraft-1.21-full").unwrap(),
            "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff"
        );
        assert_eq!(
            resolve_hash(&listings, "aabbccdd").unwrap(),
            "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899"
        );
    }

    #[test]
    fn resolve_hash_explains_misses() {
        let listings = vec![
            listing(
                "minecraft-1.20-full",
                "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899",
            ),
            listing(
                "minecraft-1.20-lite",
                "aabbccdd1111222233334444555566667777888899990000aaaabbbbccccdddd",
            ),
        ];
        let missing = resolve_hash(&listings, "nope").unwrap_err().to_string();
        assert!(missing.contains("nodestone matrix list"), "{missing}");
        let ambiguous = resolve_hash(&listings, "aabbccdd").unwrap_err().to_string();
        assert!(ambiguous.contains("ambiguous"), "{ambiguous}");
    }

    #[test]
    fn truncate_keeps_the_tail() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdefghijkl", 8), "...hijkl");
    }

    fn plan_corpus() -> Corpus {
        Corpus {
            label: "test".to_string(),
            torrenthash: "0".repeat(64),
            torrent_file: PathBuf::from("test.torrent"),
            files: Vec::new(),
            sources: nodestone_matrix::source::SourceMap {
                schemes: Vec::new(),
                mirror_sources: Vec::new(),
            },
        }
    }

    #[test]
    fn plan_event_reports_the_effective_stall_timeout() {
        let corpus = plan_corpus();
        let cells = vec!["ns-32-origin".to_string()];
        for (raw, expected) in [(0, 30), (-1, -1), (7, 7)] {
            let settings = Settings {
                stall_timeout_seconds: raw,
                ..Settings::default()
            };
            assert_eq!(settings.effective_stall_timeout_seconds(), expected);
            let fields = plan_event_fields(&corpus, &settings, 600, true, true, &cells);
            assert_eq!(fields["stall_timeout_seconds"], expected, "raw {raw}");
        }
    }
}
