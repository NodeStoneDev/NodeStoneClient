// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! `nodestone matrix` — throughput matrix benchmark for Nodestone delivery.
//!
//! The tool exists to answer one question with numbers instead of a hunch:
//! does letting the Mojang origin and the bmclapi mirror compete actually make
//! downloads faster, and at what parallelism? `nodestone matrix run` measures
//! the whole grid; `nodestone matrix list` shows what is in the manifest
//! without measuring anything.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use nodestone_matrix::corpus::{Corpus, CorpusFile};
use nodestone_matrix::diag::Diag;
use nodestone_matrix::matrix::{Engine, Matrix, RunOutcome, Settings};
use nodestone_matrix::nodestone::{self, NsSetup};
use nodestone_matrix::report::Report;
use nodestone_matrix::source::SourceFilter;
use nodestone_matrix::{plain, Error, Result};
use serde_json::json;

use crate::cli::{
    Cli, MatrixArgs, MatrixCommand, MatrixFilesArgs, MatrixListArgs, MatrixRunArgs, Toggle,
};
use crate::logging::{self, LogSession};

/// Runs one `nodestone matrix` invocation. Returns the process exit code.
pub fn run(cli: &Cli, args: &MatrixArgs) -> i32 {
    match dispatch(cli, args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("error: {error}");
            category(&error) as i32
        }
    }
}

fn category(error: &Error) -> u8 {
    match error {
        Error::Usage(_) => 2,
        _ => 1,
    }
}

fn dispatch(cli: &Cli, args: &MatrixArgs) -> Result<()> {
    match &args.command {
        MatrixCommand::Info => cmd_info(args),
        MatrixCommand::List(list_args) => cmd_list(cli, args, list_args),
        MatrixCommand::Files(files_args) => cmd_files(cli, args, files_args),
        MatrixCommand::Run(run_args) => cmd_run(cli, args, run_args),
    }
}

fn cmd_info(args: &MatrixArgs) -> Result<()> {
    let sdk_dir = std::env::var_os("NODESTONE_SDK_DIR").map(PathBuf::from);
    let rows = nodestone::describe_sdk(sdk_dir.as_deref());
    if args.json {
        let map: std::collections::BTreeMap<_, _> = rows.into_iter().collect();
        println!("{}", serde_json::to_string_pretty(&map).unwrap_or_default());
        return Ok(());
    }
    for (key, value) in rows {
        println!("{key:<14} {value}");
    }
    println!("{:<14} {}", "work dir", args.work_dir.display());
    Ok(())
}

fn cmd_list(cli: &Cli, args: &MatrixArgs, list_args: &MatrixListArgs) -> Result<()> {
    let client = open_client(cli, args)?;
    let revision = client.refresh_manifest().map_err(sdk_error)?;
    let listings = client.list_torrents().map_err(sdk_error)?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&listings).unwrap_or_default()
        );
        return Ok(());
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
    Ok(())
}

fn cmd_files(cli: &Cli, args: &MatrixArgs, files_args: &MatrixFilesArgs) -> Result<()> {
    let client = open_client(cli, args)?;
    client.refresh_manifest().map_err(sdk_error)?;
    let listings = client.list_torrents().map_err(sdk_error)?;
    let hash = resolve_hash(&listings, &files_args.torrent)?;

    let delivery = client.get_torrent(&hash).map_err(sdk_error)?;
    let corpus = Corpus::from_resolved(
        delivery.meta.name.clone(),
        delivery.meta.torrenthash.clone(),
        Path::new(&delivery.meta.torrent_file),
        delivery
            .meta
            .real_files()
            .map(|f| CorpusFile {
                rel_path: f.rel_path.clone(),
                size: f.size,
                nsfid: f.nsfid.clone(),
                orig_url: f.orig_url.clone(),
            })
            .collect(),
    )?
    .with_mirror_sources(client.web_seed_mirror_sources());

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&corpus.files).unwrap_or_default()
        );
        return Ok(());
    }

    println!("{} — {}", corpus.label, corpus.summary());
    println!("schemes: {}", corpus.sources.effective_schemes().join(", "));
    for source in &corpus.sources.mirror_sources {
        let hosts: Vec<&str> = source
            .mirrors
            .host_entries()
            .map(|(host, _)| host)
            .collect();
        println!(
            "mirror source  {} rev {}: {}",
            source.vars.namespace(),
            source.vars.revision(),
            if hosts.is_empty() {
                "(no usable mount)".to_string()
            } else {
                hosts.join(", ")
            }
        );
    }
    if corpus.sources.mirror_sources.is_empty() {
        println!("mirror source  (none in the verified manifests)");
    }
    println!();
    for filter in SourceFilter::ALL {
        println!(
            "{:<7} reachable {}, uncovered {}",
            filter.label(),
            corpus.len() - corpus.uncovered(filter),
            corpus.uncovered(filter)
        );
    }
    println!();
    for file in corpus.files.iter().take(files_args.limit) {
        println!("{:>10}  {}", file.size, truncate(&file.rel_path, 60));
        let origins = corpus.sources.origin_urls(&file.rel_path);
        let mirrors = corpus.sources.mirror_urls(&file.rel_path);
        if origins.is_empty() && mirrors.is_empty() {
            println!("            (no source URL)");
        }
        for origin in origins {
            println!("            origin  {origin}");
        }
        for mirror in mirrors {
            println!("            mirror  {mirror}");
        }
    }
    if corpus.files.len() > files_args.limit {
        println!("... {} more", corpus.files.len() - files_args.limit);
    }
    Ok(())
}

fn cmd_run(cli: &Cli, args: &MatrixArgs, run_args: &MatrixRunArgs) -> Result<()> {
    let mut session =
        LogSession::start(&run_args.log, "matrix", logging::matrix_meta(cli, run_args))
            .map_err(sdk_error)?;
    let result = cmd_run_inner(cli, args, run_args, &session);
    match &result {
        Ok(()) => session.finish(0, None),
        Err(error) => session.finish(category(error) as i32, Some(&error.to_string())),
    }
    result
}

fn cmd_run_inner(
    cli: &Cli,
    args: &MatrixArgs,
    run_args: &MatrixRunArgs,
    log: &LogSession,
) -> Result<()> {
    let peers_enabled = run_args.peers.map(Toggle::enabled).unwrap_or(true);
    let web_seeds_enabled = run_args.web_seeds.map(Toggle::enabled).unwrap_or(true);
    if !peers_enabled && !web_seeds_enabled {
        return Err(Error::Usage(
            "--peers off and --web-seeds off would leave no download path".into(),
        ));
    }
    let work = &args.work_dir;
    std::fs::create_dir_all(work).map_err(|e| Error::io(work.display(), e))?;

    let client = open_client(cli, args)?;
    client.refresh_manifest().map_err(sdk_error)?;
    let listings = client.list_torrents().map_err(sdk_error)?;
    let hash = resolve_hash(&listings, &run_args.torrent)?;
    let delivery = client.get_torrent(&hash).map_err(sdk_error)?;

    let full = Corpus::from_resolved(
        delivery.meta.name.clone(),
        delivery.meta.torrenthash.clone(),
        Path::new(&delivery.meta.torrent_file),
        delivery
            .meta
            .real_files()
            .map(|f| CorpusFile {
                rel_path: f.rel_path.clone(),
                size: f.size,
                nsfid: f.nsfid.clone(),
                orig_url: f.orig_url.clone(),
            })
            .collect(),
    )?
    .with_mirror_sources(client.web_seed_mirror_sources());
    let corpus = full.sample(run_args.max_files, run_args.max_bytes);
    if corpus.is_empty() {
        return Err(Error::Usage("the sampled corpus is empty".into()));
    }

    let settings = Settings {
        work_dir: work.clone(),
        sdk_dir: std::env::var_os("NODESTONE_SDK_DIR").map(PathBuf::from),
        timeout: Duration::from_secs(run_args.timeout),
        rounds: run_args.rounds.max(1),
        clean: !run_args.keep,
        diag: Arc::new(Diag::new(run_args.verbose)),
        stall_timeout_seconds: run_args
            .stall_timeout
            .map_or(0, |v| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32),
        providers: client.providers(),
        peers_enabled,
        web_seeds_enabled,
    };
    let settings = Settings {
        diag: match log.recorder() {
            Some(recorder) => Arc::new(Diag::with_recorder(run_args.verbose, recorder.clone())),
            None => Arc::new(Diag::new(run_args.verbose)),
        },
        ..settings
    };

    let engines: Vec<Engine> = run_args
        .engine
        .iter()
        .map(|e| e.parse())
        .collect::<Result<Vec<_>>>()?;
    let filters: Vec<SourceFilter> = run_args
        .sources
        .iter()
        .map(|f| SourceFilter::parse(f))
        .collect::<Result<Vec<_>>>()?;
    let mut matrix = Matrix::full(corpus.clone(), settings.clone()).narrowed_to(
        &engines,
        &filters,
        &run_args.level,
    );
    if !web_seeds_enabled {
        matrix.cells.retain(|cell| cell.engine != Engine::Plain);
    }
    if matrix.is_empty() {
        return Err(Error::Usage(
            "no cell matches the requested engines, sources, levels, and source switches".into(),
        ));
    }
    if log.is_logging() {
        let cells: Vec<String> = matrix.cells.iter().map(|cell| cell.id()).collect();
        log.event(
            "matrix",
            "plan",
            plan_event_fields(
                &corpus,
                &settings,
                run_args.timeout,
                peers_enabled,
                web_seeds_enabled,
                &cells,
            ),
        );
    }

    if run_args.dry_run {
        println!("{} — {}", corpus.label, corpus.summary());
        for cell in &matrix.cells {
            println!("{cell}");
        }
        return Ok(());
    }

    if !args.json {
        println!("{} — {}", corpus.label, corpus.summary());
        println!(
            "{} cells x {} round(s), work dir {}",
            matrix.len(),
            settings.rounds,
            work.display()
        );
    }

    let cancel = Arc::new(AtomicBool::new(false));
    {
        // A single Ctrl-C sets the flag; the engines poll it and stop cleanly,
        // so an interrupted run still reports what it measured.
        let cancel = Arc::clone(&cancel);
        let _ = ctrlc_hook(cancel);
    }

    let mut outcomes: Vec<RunOutcome> = Vec::new();
    for round in 0..settings.rounds {
        for cell in &matrix.cells {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let outcome = run_cell(
                cli,
                args,
                &corpus,
                &settings,
                *cell,
                round,
                Arc::clone(&cancel),
            );
            if !args.json {
                match outcome.mib_per_second() {
                    Some(speed) => println!(
                        "  {:<18} {:>12}  {:>6.1}s  {}/{} files",
                        cell.id(),
                        nodestone_matrix::report::human_rate(speed),
                        outcome.elapsed.as_secs_f64(),
                        outcome.files_ok,
                        outcome.files_total
                    ),
                    None => println!(
                        "  {:<18} failed after {:.1}s: {}",
                        cell.id(),
                        outcome.elapsed.as_secs_f64(),
                        outcome.error.as_deref().unwrap_or("unknown")
                    ),
                }
            }
            outcomes.push(outcome);
        }
    }

    let report = Report::from_outcomes(&corpus, &settings, outcomes);
    if let Some(path) = &run_args.out {
        let text = if path.extension().is_some_and(|e| e == "json") {
            report.to_json()
        } else {
            format!("{}\n\n{}", report.table(), report.speedups())
        };
        std::fs::write(path, text).map_err(|e| Error::io(path.display(), e))?;
        if !args.json {
            println!("\nwrote {}", path.display());
        }
    }

    if args.json {
        println!("{}", report.to_json());
    } else {
        println!("\n{}", report.table());
        println!("{}", report.speedups());
    }
    Ok(())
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
    _args: &MatrixArgs,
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

fn open_client(cli: &Cli, args: &MatrixArgs) -> Result<nodestone_core::Client> {
    let cache = args.work_dir.join("sdk-cache");
    let downloads = args.work_dir.join("sdk-files");
    std::fs::create_dir_all(&cache).map_err(|e| Error::io(cache.display(), e))?;
    std::fs::create_dir_all(&downloads).map_err(|e| Error::io(downloads.display(), e))?;
    let mut config = nodestone_core::Config::minecraft(cache, downloads);
    config.providers = crate::cli::load_providers(cli).map_err(sdk_error)?;
    config.options.extra_trackers = cli.tracker.clone();
    crate::cli::apply_proxy_choice(&mut config.options.proxy, &cli.proxy, &cli.no_proxy);
    nodestone_core::Client::open(config).map_err(sdk_error)
}

fn sdk_error(error: nodestone_core::Error) -> Error {
    Error::Sdk {
        code: error.code as i32,
        message: format!("{}: {}", error.code_name(), error.message),
    }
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

fn truncate(text: &str, width: usize) -> String {
    if text.len() <= width {
        text.to_string()
    } else {
        format!("...{}", &text[text.len() - (width - 3)..])
    }
}

/// The flag a console signal sets, so an interrupted run still reports what it
/// measured instead of vanishing.
static CANCEL_FLAG: std::sync::OnceLock<Arc<AtomicBool>> = std::sync::OnceLock::new();

fn request_cancel() {
    if let Some(flag) = CANCEL_FLAG.get() {
        flag.store(true, Ordering::Relaxed);
    }
}

fn ctrlc_hook(cancel: Arc<AtomicBool>) -> std::io::Result<()> {
    // The dependency set is deliberately small, so the signal handling is the
    // two platform primitives rather than a crate: both just raise a flag the
    // engines poll.
    let _ = CANCEL_FLAG.set(Arc::clone(&cancel));

    #[cfg(windows)]
    {
        unsafe extern "system" fn handler(_signal: u32) -> i32 {
            request_cancel();
            1
        }
        unsafe {
            SetConsoleCtrlHandler(Some(handler), 1);
        }
    }
    #[cfg(unix)]
    {
        extern "C" fn handler(_signal: i32) {
            request_cancel();
        }
        unsafe {
            signal(2, handler as extern "C" fn(i32) as usize);
        }
    }
    Ok(())
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
}

#[cfg(unix)]
extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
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
