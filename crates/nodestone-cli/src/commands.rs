//! Command implementations.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use nodestone_core::{
    BatchItem, Client, DiagnosticEvent, Error, LogEvent, Result, SeedState, TorrentListing,
};
use serde_json::{json, Value};

use crate::cli::{
    build_config, state_path, Cli, Command, DaemonArgs, DownloadArgs, ListArgs, ManifestArgs,
    RemoveArgs, SeedArgs, StatusArgs, Toggle,
};
use crate::logging::{self, LogSession};
use crate::output::{self, human_bytes, human_rate, percent, ProgressLine};
use crate::state::{now_unix, DaemonState, SeedEntry};

/// Route a parsed command to its handler. Returns the process exit code.
pub fn dispatch(cli: &Cli) -> Result<i32> {
    match &cli.command {
        Command::Version => cmd_version(cli),
        Command::Manifest(args) => cmd_manifest(cli, args),
        Command::List(args) => cmd_list(cli, args),
        Command::Download(args) => cmd_download(cli, args),
        Command::Seed(args) => cmd_seed(cli, args),
        Command::Status(args) => cmd_status(cli, args),
        Command::Remove(args) => cmd_remove(cli, args),
        Command::Daemon(args) => cmd_daemon(cli, args),
        Command::Log(args) => crate::logging::run_log(args),
        Command::Matrix(args) => Ok(crate::matrix::run(cli, args)),
        Command::Tui => crate::tui::run(cli),
        Command::Completion(args) => Ok(crate::cli::cmd_completion(args)),
    }
}

fn cmd_version(cli: &Cli) -> Result<i32> {
    let config = build_config(cli)?;
    println!("nodestone-cli {}", env!("CARGO_PKG_VERSION"));
    println!("sdk          {}", nodestone_core::sdk_version());
    println!("ncp          {}", nodestone_core::ncp_version());
    println!("libtorrent   {}", nodestone_core::libtorrent_version());
    println!("cache dir    {}", config.cache_dir.display());
    println!("download dir {}", config.download_dir.display());
    println!("state file   {}", state_path(cli).display());
    for provider in &config.providers {
        println!(
            "provider     {} ({})",
            provider.namespace,
            provider.urls.join(", ")
        );
    }
    Ok(0)
}

fn cmd_manifest(cli: &Cli, args: &ManifestArgs) -> Result<i32> {
    let client = Client::open(build_config(cli)?)?;
    let rev = client.refresh_manifest()?;
    if args.revision_only {
        println!("{rev}");
        return Ok(0);
    }
    let listings = client.list_torrents()?;
    println!("manifest revision {rev} ({} torrents)", listings.len());
    Ok(0)
}

fn cmd_list(cli: &Cli, args: &ListArgs) -> Result<i32> {
    let client = Client::open(build_config(cli)?)?;
    if client.local_revision() < 0 {
        client.refresh_manifest()?;
    }
    let mut listings = client.list_torrents()?;
    if let Some(namespace) = &args.namespace {
        listings.retain(|l| l.namespace == *namespace);
    }
    if let Some(filter) = &args.filter {
        listings.retain(|l| l.name.contains(filter.as_str()));
    }
    if args.json {
        let json = serde_json::to_string_pretty(&listings)
            .map_err(|e| Error::local(format!("serialize listings: {e}")))?;
        println!("{json}");
        return Ok(0);
    }
    let rows: Vec<Vec<String>> = listings
        .iter()
        .map(|l| {
            vec![
                short_hash(&l.torrenthash),
                l.namespace.clone(),
                l.name.clone(),
                l.delivery_kind.clone(),
                if l.total_size >= 0 {
                    human_bytes(l.total_size)
                } else {
                    "?".to_string()
                },
            ]
        })
        .collect();
    output::table(&["HASH", "NAMESPACE", "NAME", "DELIVERY", "SIZE"], &rows);
    Ok(0)
}

fn cmd_download(cli: &Cli, args: &DownloadArgs) -> Result<i32> {
    let mut session = LogSession::start(&args.log, "download", logging::download_meta(cli, args))?;
    let result = cmd_download_inner(cli, args, &session);
    match &result {
        Ok(code) => session.finish(*code, None),
        Err(error) => session.finish(1, Some(&error.to_string())),
    }
    result
}

fn cmd_download_inner(cli: &Cli, args: &DownloadArgs, log: &LogSession) -> Result<i32> {
    let mut config = build_config(cli)?;
    if let Some(connections) = args.web_seed_connections {
        config.options.max_web_seed_connections = connections;
    }
    config.options.enable_peers = args.peers.map(Toggle::enabled).unwrap_or(true);
    config.options.enable_web_seeds = args.web_seeds.map(Toggle::enabled).unwrap_or(true);
    let logging = log.is_logging();
    if logging {
        log.event(
            "client",
            "options",
            json!({
                "max_web_seed_connections": config.options.max_web_seed_connections,
                "download_rate_limit": config.options.download_rate_limit,
                "enable_peers": config.options.enable_peers,
                "enable_web_seeds": config.options.enable_web_seeds,
                "source_filter": config.options.source_filter.label(),
                "cache_dir": config.cache_dir,
                "download_dir": config.download_dir,
                "session_state_path": config.options.session_state_path,
                "proxy_mode": format!("{:?}", config.options.proxy.mode),
            }),
        );
    }
    let client = Arc::new(Client::open(config)?);
    if logging {
        client.set_engine_diagnostics(true)?;
    }
    if let Some(recorder) = log.recorder() {
        let log_recorder = recorder.clone();
        client.set_log_sink(Some(Arc::new(move |event: LogEvent| {
            log_recorder.event(
                "sdk",
                "log",
                json!({"level": event.level, "message": event.message}),
            );
        })));
        let event_recorder = recorder.clone();
        client.set_diagnostic_sink(Some(Arc::new(move |event: DiagnosticEvent| {
            event_recorder.event("sdk", &event.name, event.detail);
        })));
    }
    if client.local_revision() < 0 {
        if logging {
            log.event("client", "manifest_refresh_start", json!({}));
        }
        client.refresh_manifest()?;
        if logging {
            log.event(
                "client",
                "manifest_refresh_end",
                json!({"revision": client.local_revision()}),
            );
        }
    }

    let hash = resolve_hash(&client, args.name.as_deref(), args.hash.as_deref())?;
    if logging {
        log.event("download", "torrent_selected", json!({"hash": hash}));
    }
    if !cli.quiet {
        eprintln!("resolving {hash} ...");
    }
    let delivery = client.get_torrent(&hash)?;
    let meta = delivery.meta;

    if !cli.quiet {
        eprintln!(
            "{} — {} files, {} total ({})",
            meta.name,
            meta.real_file_count,
            human_bytes(payload_bytes(&meta)),
            meta.delivery_kind.as_str()
        );
    }
    if args.meta_only {
        if let Some(report) = &args.report {
            write_meta_report(report, &meta)?;
        }
        if logging {
            log.event("download", "meta_only_done", json!({"torrent": meta.name}));
        }
        return Ok(0);
    }

    // Collect the origin URLs of every real file and fetch them by batch. The
    // get_torrent above already expanded the tree, which fetch_files requires.
    let urls: Vec<String> = meta
        .real_files()
        .filter_map(|f| f.orig_url.clone())
        .collect();
    if urls.is_empty() {
        if logging {
            log.event(
                "download",
                "error",
                json!({"message": "torrent has no resolvable origin URLs"}),
            );
        }
        return Err(Error::local("torrent has no resolvable origin URLs"));
    }
    if logging {
        log.event(
            "download",
            "meta",
            json!({
                "name": meta.name,
                "torrenthash": meta.torrenthash,
                "real_file_count": meta.real_file_count,
                "payload_bytes": payload_bytes(&meta),
                "delivery_kind": meta.delivery_kind.as_str(),
                "url_count": urls.len(),
                "urls": urls.iter().map(|url| redact_url(url)).collect::<Vec<_>>(),
            }),
        );
    }

    let state = Arc::new(Mutex::new(json!({"phase": "preparing"})));
    let line = Rc::new(RefCell::new(ProgressLine::new()));
    let mut on_prepare = {
        let state = Arc::clone(&state);
        let line = Rc::clone(&line);
        move |p: nodestone_core::Progress| {
            if logging {
                if let Ok(mut current) = state.lock() {
                    *current = progress_snapshot(&p, "preparing");
                }
            }
            line.borrow_mut().update(&format!(
                "preparing  {}/{} files  {}",
                p.files_done,
                p.files_total,
                human_bytes(p.bytes_total)
            ));
        }
    };
    let mut last_pct = -1i64;
    let mut last_files_done = -1i32;
    let mut last_bytes_total = -1i64;
    let progress_started = Instant::now();
    let speed_curve = Rc::new(RefCell::new((
        nodestone_diagnostics::TotalsTracker::new(),
        nodestone_diagnostics::CurveBuilder::new(nodestone_diagnostics::DEFAULT_BUCKET_MS),
    )));
    let mut on_progress = {
        let state = Arc::clone(&state);
        let line = Rc::clone(&line);
        let speed_curve = Rc::clone(&speed_curve);
        move |p: nodestone_core::Progress| {
            let elapsed_ms = progress_started.elapsed().as_millis() as u64;
            let mut speed = speed_curve.borrow_mut();
            if let Some(rate) = speed
                .0
                .push(elapsed_ms, Some(p.bytes_done as f64), Some(p.rate))
            {
                speed.1.push(elapsed_ms, rate);
            }
            if logging {
                if let Ok(mut current) = state.lock() {
                    *current = progress_snapshot(&p, "downloading");
                }
            }
            let pct = (p.fraction() * 100.0) as i64;
            if pct != last_pct
                || p.files_done != last_files_done
                || p.bytes_total != last_bytes_total
            {
                last_pct = pct;
                last_files_done = p.files_done;
                last_bytes_total = p.bytes_total;
                line.borrow_mut().update(&format!(
                    "{}  {}/{} files  {}  {}",
                    percent(p.fraction()),
                    p.files_done,
                    p.files_total,
                    human_bytes(p.bytes_done),
                    human_rate(p.rate)
                ));
            }
        }
    };

    let sampler = if let Some(recorder) = log.recorder() {
        let recorder = recorder.clone();
        let client_for_detail = Arc::clone(&client);
        let client_for_events = Arc::clone(&client);
        let recorder_for_events = recorder.clone();
        let totals_state = Arc::clone(&state);
        let detail_state = Arc::clone(&state);
        Some(
            recorder
                .start_sampler(
                    json!({"command": "download"}),
                    move || {
                        if let Ok(events) = client_for_events.take_engine_diagnostics_events() {
                            for event in events {
                                let name = event
                                    .get("type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("alert")
                                    .to_owned();
                                recorder_for_events.event("engine", &name, event);
                            }
                        }
                        totals_state
                            .lock()
                            .map(|value| value.clone())
                            .unwrap_or(Value::Null)
                    },
                    move || {
                        let progress = detail_state
                            .lock()
                            .map(|value| value.clone())
                            .unwrap_or(Value::Null);
                        let active_http = client_for_detail.active_http_requests();
                        match client_for_detail.live_diagnostics() {
                            Ok(engine) => json!({
                                "progress": progress,
                                "active_http": active_http,
                                "engine": engine,
                            }),
                            Err(error) => {
                                json!({
                                    "progress": progress,
                                    "active_http": active_http,
                                    "engine_error": error.to_string(),
                                })
                            }
                        }
                    },
                )
                .map_err(|error| Error::local(format!("start diagnostics sampler: {error}")))?,
        )
    } else {
        None
    };

    let outcome = client.fetch_files_with_prepare_progress(
        &urls,
        Some(&mut on_progress),
        Some(&mut on_prepare),
        None,
    )?;
    if let Some(sampler) = sampler {
        sampler.stop();
    }
    if logging {
        // A download can finish before the 50 ms sampler ticks; record the
        // final snapshot so the log and its speed curve never miss the task.
        if let Some(recorder) = log.recorder() {
            let snapshot = state
                .lock()
                .map(|value| value.clone())
                .unwrap_or(Value::Null);
            recorder.totals_sample(&json!({"command": "download"}), snapshot);
        }
    }
    line.borrow_mut().finish(&format!(
        "downloaded {} files ({}), {} failed",
        outcome.ok_count(),
        human_bytes(payload_bytes(&meta)),
        outcome.failure_count()
    ));
    if !cli.quiet {
        if let Some(curve) = speed_curve.borrow().1.curve() {
            eprintln!(
                "speed curve  {}  max {}  avg {}",
                curve.sparkline(48),
                human_rate(curve.max_rate),
                human_rate(curve.average_rate)
            );
        }
    }

    if logging {
        if let Ok(mut current) = state.lock() {
            *current = json!({
                "phase": "finished",
                "files_ok": outcome.ok_count(),
                "files_failed": outcome.failure_count(),
                "files_verified": outcome.files_verified,
                "files_unverifiable": outcome.files_unverifiable,
            });
        }
        for item in &outcome.results {
            match item {
                BatchItem::File(file) => log.event(
                    "download",
                    "file",
                    json!({
                        "outcome": "ok",
                        "nsfid": file.nsfid,
                        "local_path": file.local_path,
                        "orig_url": file.orig_url.as_deref().map(redact_url),
                        "torrenthash": file.torrenthash,
                    }),
                ),
                BatchItem::Failure(failure) => log.event(
                    "download",
                    "file",
                    json!({
                        "outcome": "failed",
                        "input": redact_maybe_url(&failure.input),
                        "nsfid_or_url": redact_maybe_url(&failure.nsfid_or_url),
                        "code": failure.code,
                        "code_name": failure.code_name,
                        "message": failure.message,
                        "phase": failure.phase,
                    }),
                ),
            }
        }
        log.event(
            "download",
            "complete",
            json!({
                "ok": outcome.ok_count(),
                "failed": outcome.failure_count(),
                "files_verified": outcome.files_verified,
                "files_unverifiable": outcome.files_unverifiable,
            }),
        );
    }

    if let Some(report) = &args.report {
        write_download_report(report, &meta, &outcome)?;
    }
    if outcome.is_total_success() {
        Ok(0)
    } else {
        for f in outcome.failures() {
            eprintln!("  failed {} : {}", f.nsfid_or_url, f.code_name);
        }
        Ok(1)
    }
}

fn redact_maybe_url(value: &str) -> String {
    if value.contains("://") {
        redact_url(value)
    } else {
        value.to_string()
    }
}

/// Keeps scheme, host and path for diagnostics while dropping userinfo, query
/// strings and fragments that may carry signed-URL credentials.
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

fn progress_snapshot(p: &nodestone_core::Progress, phase: &str) -> Value {
    json!({
        "phase": phase,
        "files_done": p.files_done,
        "files_total": p.files_total,
        "bytes_done": p.bytes_done,
        "bytes_total": p.bytes_total,
        "fraction": p.fraction(),
        "rate": p.rate,
        "upload_rate": p.upload_rate,
        "download_rate": p.download_rate,
        "num_peers": p.num_peers,
        "num_seeds": p.num_seeds,
        "torrent_count": p.torrent_count,
        "total_upload": p.total_upload,
        "total_download": p.total_download,
    })
}

fn cmd_seed(cli: &Cli, args: &SeedArgs) -> Result<i32> {
    let mut config = build_config(cli)?;
    // libtorrent cannot accept inbound TCP peers while peer connections are
    // routed through a proxy. Seeding therefore defaults to direct mode unless
    // the user explicitly asks for a proxy.
    if cli.proxy.is_none() {
        config.options.proxy.mode = nodestone_core::ProxyMode::Disabled;
        config.options.proxy.url = None;
        config.options.proxy.no_proxy = None;
    }
    // Several seed processes used to share one session.state; give each
    // requested version its own session directory.
    let seed_key = args
        .hash
        .as_deref()
        .or(args.name.as_deref())
        .unwrap_or("seed");
    let seed_key: String = seed_key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    config.options.session_state_path =
        Some(state_path(cli).with_file_name(format!("session-{seed_key}")));
    let download_dir = config.download_dir.clone();
    let client = Client::open(config)?;
    if client.local_revision() < 0 {
        client.refresh_manifest()?;
    }
    let hash = resolve_hash(&client, args.name.as_deref(), args.hash.as_deref())?;
    let main_hash = hash.to_ascii_lowercase();
    let hashes = vec![main_hash.clone()];
    let mut state = DaemonState::load(&state_path(cli)).unwrap_or_default();
    let mut seeded = Vec::new();
    for hash in hashes {
        let is_main = hash == main_hash;
        let delivery = match client.get_torrent(&hash) {
            Ok(delivery) => delivery,
            Err(error) if !is_main => {
                if !cli.quiet {
                    eprintln!("skipping seed torrent {hash}: {error}");
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        let meta = delivery.meta;
        let torrent_file = meta.torrent_file.clone();
        if !cli.quiet {
            eprintln!("seeding {} from {}", meta.name, download_dir.display());
        }
        let seed_hash = match client.seed_torrent(
            &torrent_file,
            Some(&download_dir.to_string_lossy().replace('\\', "/")),
        ) {
            Ok(seed_hash) => seed_hash,
            Err(error) if !is_main => {
                if !cli.quiet {
                    eprintln!("skipping seed torrent {hash}: {error}");
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        if !cli.quiet {
            eprintln!("seeding hash {seed_hash}");
        }

        // Persist intent so the daemon can restore it after restart.
        state.upsert(SeedEntry {
            torrenthash: seed_hash.clone(),
            name: meta.name.clone(),
            torrent_file,
            content_path: download_dir.to_string_lossy().into_owned(),
            added_unix: now_unix(),
            enabled: true,
        });
        seeded.push((seed_hash, meta.name));
    }
    let _ = state.save(&state_path(cli));

    if seeded.is_empty() {
        return Err(Error::local("no torrents were resolved for seeding"));
    }

    // Poll until every torrent's disk check completes and it reaches seeding
    // (or timeout). libtorrent runs its own session thread; polling the status
    // is enough and avoids blocking forever inside `service_seed`.
    let mut waited = 0i32;
    let mut confirmed = BTreeSet::new();
    loop {
        let mut all_seeding = true;
        for (seed_hash, name) in &seeded {
            let status = client.seed_status_for(seed_hash)?;
            if !cli.quiet {
                eprintln!(
                    "  {}  {} peers  up {}",
                    status.state.as_str(),
                    status.num_peers,
                    human_rate(status.upload_rate)
                );
            }
            if status.state == SeedState::Seeding || status.state == SeedState::Finished {
                if confirmed.insert(seed_hash.clone()) && !cli.quiet {
                    eprintln!(
                        "seeding confirmed {} ({} bytes verified)",
                        name, status.total_done
                    );
                }
            } else {
                all_seeding = false;
            }
        }
        if all_seeding && !args.watch {
            return Ok(0);
        }
        waited += 1000;
        if waited >= 120_000 && !args.watch {
            eprintln!("timed out waiting for seeding (state still not seeding)");
            return Ok(1);
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn cmd_status(cli: &Cli, args: &StatusArgs) -> Result<i32> {
    let state = DaemonState::load(&state_path(cli)).unwrap_or_default();
    if state.seeds.is_empty() {
        if !cli.quiet {
            println!(
                "no seeded torrents recorded in {}",
                state_path(cli).display()
            );
        }
        return Ok(0);
    }
    let client = Client::open(build_config(cli)?)?;

    let mut rows = Vec::new();
    let mut json = Vec::new();
    for entry in &state.seeds {
        // Re-add to the session so we can read live status (SDK does not persist).
        match client.seed_torrent(&entry.torrent_file, Some(&entry.content_path)) {
            Ok(_) => {}
            Err(e) if !cli.quiet => {
                eprintln!("note: could not re-add {}: {e}", entry.name);
            }
            Err(_) => {}
        }
        if let Ok(status) = client.seed_status_for(&entry.torrenthash) {
            if args.json {
                json.push(serde_json::to_value(&status).unwrap_or_default());
            } else {
                rows.push(vec![
                    short_hash(&entry.torrenthash),
                    entry.name.clone(),
                    status.state.as_str().to_string(),
                    percent(status.progress as f64),
                    human_bytes(status.total_upload),
                    human_rate(status.upload_rate),
                    status.num_peers.to_string(),
                ]);
            }
        }
    }
    if args.json {
        let text = serde_json::to_string_pretty(&json)
            .map_err(|e| Error::local(format!("serialize status: {e}")))?;
        println!("{text}");
    } else {
        output::table(
            &["HASH", "NAME", "STATE", "PROG", "UPLOADED", "RATE", "PEERS"],
            &rows,
        );
    }
    Ok(0)
}

fn cmd_remove(cli: &Cli, args: &RemoveArgs) -> Result<i32> {
    let path = state_path(cli);
    let mut state = DaemonState::load(&path).unwrap_or_default();
    if state.seeds.is_empty() {
        if !cli.quiet {
            eprintln!("no seeded torrents recorded in {}", path.display());
        }
        return Ok(0);
    }

    // Match the target against the seed set: exact hash, unique hash prefix, or name.
    let target = args.target.trim();
    let matched: Option<String> =
        if let Some(e) = state.seeds.iter().find(|e| e.torrenthash == target) {
            Some(e.torrenthash.clone())
        } else if let Some(e) = state.seeds.iter().find(|e| e.name == target) {
            Some(e.torrenthash.clone())
        } else {
            let by_prefix: Vec<&SeedEntry> = state
                .seeds
                .iter()
                .filter(|e| e.torrenthash.starts_with(target))
                .collect();
            match by_prefix.as_slice() {
                [one] => Some(one.torrenthash.clone()),
                [] => None,
                _ => {
                    return Err(Error::local(format!(
                        "'{target}' is an ambiguous hash prefix ({} seeds match)",
                        by_prefix.len()
                    )))
                }
            }
        };

    let Some(hash) = matched else {
        return Err(Error::local(format!(
            "no seeded torrent matches '{target}' (see `nodestone status`)"
        )));
    };

    let name = state
        .seeds
        .iter()
        .find(|e| e.torrenthash == hash)
        .map(|e| e.name.clone())
        .unwrap_or_default();
    state.remove(&hash);
    state
        .save(&path)
        .map_err(|e| Error::local(format!("save {}: {e}", path.display())))?;
    if !cli.quiet {
        println!("removed {} ({})", name, short_hash(&hash));
    }
    Ok(0)
}

fn cmd_daemon(cli: &Cli, args: &DaemonArgs) -> Result<i32> {
    let config = build_config(cli)?;
    let download_dir = config.download_dir.clone();
    let mut client = Client::open(config)?;

    if !cli.quiet {
        eprintln!(
            "nodestone daemon starting (refresh every {}s)",
            args.refresh_interval
        );
    }

    // The SDK does not persist torrents across sessions, so re-attach every
    // seed recorded in our own state file before the loop starts servicing.
    rehydrate_seeds(&mut client, cli);

    loop {
        let rev = match client.refresh_manifest() {
            Ok(rev) => rev,
            Err(e) => {
                eprintln!("manifest refresh failed: {e}");
                if args.once {
                    return Err(e);
                }
                std::thread::sleep(std::time::Duration::from_secs(args.refresh_interval));
                continue;
            }
        };
        let mut state = DaemonState::load(&state_path(cli)).unwrap_or_default();
        if rev != state.last_revision {
            if !cli.quiet {
                eprintln!("manifest revision {rev} (was {})", state.last_revision);
            }
            state.last_revision = rev;
        }

        let listings = client.list_torrents()?;
        let targets = select_targets(
            &listings,
            args.namespace.as_deref(),
            args.name.as_deref(),
            args.all,
        );
        if targets.is_empty() {
            eprintln!("no torrent matched the daemon target");
        }

        for listing in targets {
            daemon_seed_one(
                &mut client,
                &mut state,
                &download_dir,
                listing,
                args.no_download,
                cli.quiet,
            );
        }

        // Record the manifest hash set for change detection.
        let hashes: BTreeSet<String> = listings.iter().map(|l| l.torrenthash.clone()).collect();
        state.known_hashes = hashes.into_iter().collect();
        let _ = state.save(&state_path(cli));

        // Make progress on every enabled seed for a slice of time.
        let seeds: Vec<SeedEntry> = state.enabled().cloned().collect();
        for entry in &seeds {
            match client.seed_status_for(&entry.torrenthash) {
                Ok(status) => {
                    if !cli.quiet {
                        eprintln!(
                            "{}: {} peers {} up {}",
                            entry.name,
                            status.num_peers,
                            status.state.as_str(),
                            human_rate(status.upload_rate)
                        );
                    }
                }
                Err(e) => eprintln!("{}: service error: {e}", entry.name),
            }
        }

        if args.once {
            return Ok(0);
        }
        std::thread::sleep(std::time::Duration::from_secs(args.refresh_interval));
    }
}

/// Re-attach every seed recorded in the state file to a freshly opened client.
fn rehydrate_seeds(client: &mut Client, cli: &Cli) {
    let state = DaemonState::load(&state_path(cli)).unwrap_or_default();
    for entry in state.enabled() {
        match client.seed_torrent(&entry.torrent_file, Some(&entry.content_path)) {
            Ok(_) => {
                if !cli.quiet {
                    eprintln!("re-attached seed {}", entry.name);
                }
            }
            Err(e) => {
                if !cli.quiet {
                    eprintln!("note: could not re-attach {}: {e}", entry.name);
                }
            }
        }
    }
}

/// Download (unless disabled) and start seeding one target listing.
fn daemon_seed_one(
    client: &mut Client,
    state: &mut DaemonState,
    download_dir: &std::path::Path,
    listing: &TorrentListing,
    no_download: bool,
    quiet: bool,
) {
    // Already tracked?
    if state
        .enabled()
        .any(|e| e.torrenthash == listing.torrenthash)
    {
        return;
    }
    let delivery = match client.get_torrent(&listing.torrenthash) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{}: cannot resolve torrent: {e}", listing.name);
            return;
        }
    };
    let meta = delivery.meta;

    // A torrent_file is required to seed; skip listings that only carry a
    // raw-file/integrated delivery (the SDK cannot seed those directly).
    if meta.torrent_file.trim().is_empty() {
        if !quiet {
            eprintln!("{}: skipping (no torrent metadata to seed)", meta.name);
        }
        return;
    }

    if !no_download {
        let urls: Vec<String> = meta
            .real_files()
            .filter_map(|f| f.orig_url.clone())
            .collect();
        if !urls.is_empty() && !quiet {
            eprintln!("downloading {} ({} files)", meta.name, urls.len());
        }
        if !urls.is_empty() {
            match client.fetch_files(&urls, None, None) {
                Ok(batch) if !batch.is_total_success() => {
                    eprintln!("{}: {} files failed", meta.name, batch.failure_count());
                    return;
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("{}: download failed: {e}", meta.name);
                    return;
                }
            }
        }
    }

    match client.seed_torrent(
        &meta.torrent_file,
        Some(&download_dir.to_string_lossy().replace('\\', "/")),
    ) {
        Ok(hash) => {
            state.upsert(SeedEntry {
                torrenthash: hash,
                name: meta.name.clone(),
                torrent_file: meta.torrent_file.clone(),
                content_path: download_dir.to_string_lossy().into_owned(),
                added_unix: now_unix(),
                enabled: true,
            });
            if !quiet {
                eprintln!("seeding {}", meta.name);
            }
        }
        Err(e) => eprintln!("{}: seed failed: {e}", meta.name),
    }
}

/// Which listings the daemon should serve: a named one, every advertised
/// torrent when `all` is set, or (default) just the newest `*-full` seed in
/// the selected namespaces. Modloader seeds have no `*-full` variant, so a
/// modloader namespace needs `--name` or `--all`.
fn select_targets<'a>(
    listings: &'a [TorrentListing],
    namespace: Option<&str>,
    name: Option<&str>,
    all: bool,
) -> Vec<&'a TorrentListing> {
    let listings: Vec<&'a TorrentListing> = listings
        .iter()
        .filter(|l| namespace.is_none_or(|want| l.namespace == want))
        .collect();
    if let Some(want) = name {
        return listings.into_iter().filter(|l| l.name == want).collect();
    }
    if all {
        return listings;
    }
    // Default: the highest "minecraft-<version>-full" by simple name sort.
    let mut fulls: Vec<&TorrentListing> = listings
        .into_iter()
        .filter(|l| l.name.ends_with("-full"))
        .collect();
    fulls.sort_by(|a, b| a.name.cmp(&b.name));
    fulls.pop().into_iter().collect()
}

fn resolve_hash(client: &Client, name: Option<&str>, hash: Option<&str>) -> Result<String> {
    if let Some(h) = hash {
        return Ok(h.to_string());
    }
    let Some(name) = name else {
        return Err(Error::local("specify a version name or --hash"));
    };
    // Accept an exact 64-hex hash passed as NAME too.
    if name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(name.to_string());
    }
    let listings = client.list_torrents()?;
    if let Some(found) = listings.iter().find(|l| l.name == name) {
        return Ok(found.torrenthash.clone());
    }
    // Fall back to a substring match, erroring if ambiguous.
    let matches: Vec<&TorrentListing> = listings.iter().filter(|l| l.name.contains(name)).collect();
    match matches.as_slice() {
        [one] => Ok(one.torrenthash.clone()),
        [] => Err(Error::local(format!(
            "no torrent named '{name}' in the manifest"
        ))),
        many => {
            let names: Vec<&str> = many.iter().map(|l| l.name.as_str()).collect();
            Err(Error::local(format!(
                "'{name}' is ambiguous; matches: {}",
                names.join(", ")
            )))
        }
    }
}

fn short_hash(hash: &str) -> String {
    if hash.len() > 12 {
        format!("{}…{}", &hash[..8], &hash[hash.len() - 4..])
    } else {
        hash.to_string()
    }
}

/// Sum of real file sizes; BitTorrent padding files are not part of the
/// download the user sees on disk.
fn payload_bytes(meta: &nodestone_core::TorrentMeta) -> i64 {
    meta.real_files().map(|file| file.size.max(0)).sum()
}

fn write_meta_report(path: &PathBuf, meta: &nodestone_core::TorrentMeta) -> Result<()> {
    let json = serde_json::to_string_pretty(meta)
        .map_err(|e| Error::local(format!("serialize meta: {e}")))?;
    std::fs::write(path, json)
        .map_err(|e| Error::local(format!("write {}: {e}", path.display())))?;
    Ok(())
}

fn write_download_report(
    path: &PathBuf,
    meta: &nodestone_core::TorrentMeta,
    outcome: &nodestone_core::BatchOutcome,
) -> Result<()> {
    let failures: Vec<&nodestone_core::FileFailure> = outcome.failures().collect();
    let report = serde_json::json!({
        "torrent": {
            "hash": meta.torrenthash,
            "name": meta.name,
            "total_size": payload_bytes(meta),
            "torrent_total_size": meta.total_size,
            "real_file_count": meta.real_file_count,
        },
        "ok": outcome.ok_count(),
        "failed": outcome.failure_count(),
        "failures": failures,
    });
    let text = serde_json::to_string_pretty(&report)
        .map_err(|e| Error::local(format!("serialize report: {e}")))?;
    std::fs::write(path, text)
        .map_err(|e| Error::local(format!("write {}: {e}", path.display())))?;
    Ok(())
}
