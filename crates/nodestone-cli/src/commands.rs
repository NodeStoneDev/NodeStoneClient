//! Command implementations. Every command that needs the SDK goes through the
//! daemon (see [`crate::dclient`] and docs/daemon.md §8).

use nodestone_core::{Error, Result, SeedState};
use serde_json::{json, Value};

use crate::cli::{
    DaemonArgs, DaemonCommand, DownloadArgs, ListArgs, ManifestArgs, RemoveArgs, SeedArgs,
    StatusArgs, Toggle,
};
use crate::dclient::{self, Daemon};
use crate::output::{self, human_bytes, human_rate, percent};

/// Route a parsed command to its handler. Returns the process exit code.
pub fn dispatch(cli: &crate::cli::Cli) -> Result<i32> {
    use crate::cli::Command;
    match &cli.command {
        Command::Version => cmd_version(cli),
        Command::Manifest(args) => cmd_manifest(cli, args),
        Command::List(args) => cmd_list(cli, args),
        Command::Download(args) => cmd_download(cli, args),
        Command::Seed(args) => cmd_seed(cli, args),
        Command::Status(args) => cmd_status(cli, args),
        Command::Remove(args) => cmd_remove(cli, args),
        Command::Daemon(args) => cmd_daemon(cli, args),
        Command::Log(args) => crate::logging::run_log(cli, args),
        Command::Matrix(args) => Ok(crate::matrix::run(cli, args)),
        Command::Tui => crate::tui::run(cli),
        Command::Completion(args) => Ok(crate::cli::cmd_completion(args)),
    }
}

pub fn short_hash(hash: &str) -> String {
    crate::download::short_hash(hash)
}

fn cmd_version(cli: &crate::cli::Cli) -> Result<i32> {
    let config = crate::cli::build_config(cli)?;
    println!("nodestone-cli {}", env!("CARGO_PKG_VERSION"));
    println!("sdk          {}", nodestone_core::sdk_version());
    println!("ncp          {}", nodestone_core::ncp_version());
    println!("libtorrent   {}", nodestone_core::libtorrent_version());
    println!("cache dir    {}", config.cache_dir.display());
    println!("download dir {}", config.download_dir.display());
    println!("state file   {}", crate::cli::state_path(cli).display());
    for provider in &config.providers {
        println!(
            "provider     {} ({})",
            provider.namespace,
            provider.urls.join(", ")
        );
    }
    Ok(0)
}

fn cmd_manifest(cli: &crate::cli::Cli, args: &ManifestArgs) -> Result<i32> {
    let daemon = dclient::ensure(cli)?;
    let view = daemon.rpc("manifest.list", json!({"refresh": true}))?;
    let revision = view.get("revision").and_then(Value::as_i64).unwrap_or(-1);
    if args.revision_only {
        println!("{revision}");
        return Ok(0);
    }
    let count = view
        .get("torrents")
        .and_then(Value::as_array)
        .map(|list| list.len())
        .unwrap_or(0);
    println!("manifest revision {revision} ({count} torrents)");
    Ok(0)
}

fn cmd_list(cli: &crate::cli::Cli, args: &ListArgs) -> Result<i32> {
    let daemon = dclient::ensure(cli)?;
    let view = daemon.rpc("manifest.list", json!({}))?;
    let mut listings: Vec<nodestone_core::TorrentListing> = serde_json::from_value(
        view.get("torrents")
            .cloned()
            .unwrap_or(Value::Array(Vec::new())),
    )
    .map_err(|error| Error::local(format!("manifest listings: {error}")))?;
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

fn cmd_download(cli: &crate::cli::Cli, args: &DownloadArgs) -> Result<i32> {
    let daemon = dclient::ensure(cli)?;
    let params = crate::proto::DownloadParams {
        name: args.name.clone(),
        hash: args.hash.clone(),
        meta_only: args.meta_only,
        report: args
            .report
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        web_seed_connections: args.web_seed_connections,
        peers: args.peers.map(Toggle::enabled),
        web_seeds: args.web_seeds.map(Toggle::enabled),
        log_default: matches!(args.log, Some(None)),
        log_path: match &args.log {
            Some(Some(path)) => Some(path.to_string_lossy().into_owned()),
            _ => None,
        },
        seed_after: false,
        seed_source: None,
        label: args
            .name
            .clone()
            .or_else(|| args.hash.clone().map(|h| short_hash(&h))),
    };
    follow_task(
        cli,
        &daemon,
        "download",
        serde_json::to_value(params).unwrap_or(Value::Null),
    )
}

/// Submits a task on the daemon, follows its events and prints its result.
/// Returns the task's exit code: 0 done, 1 failed, 130 cancelled.
pub fn follow_task(
    cli: &crate::cli::Cli,
    daemon: &Daemon,
    kind: &str,
    params: Value,
) -> Result<i32> {
    let subscription = daemon.subscribe();
    let (id, _merged) = dclient::submit_task(daemon, kind, params)?;
    let mut progress: Option<output::ProgressLine> = if output::is_tty() {
        Some(output::ProgressLine::new())
    } else {
        None
    };
    let mut last_progress = String::new();
    loop {
        let Some(event) = subscription.recv_timeout(std::time::Duration::from_millis(500)) else {
            continue;
        };
        match event.topic.as_str() {
            "task.progress" => {
                if event.data.get("id").and_then(Value::as_u64) != Some(id) {
                    continue;
                }
                let text = event
                    .data
                    .get("line")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if text.is_empty() || text == last_progress {
                    continue;
                }
                last_progress = text.clone();
                if let Some(line) = progress.as_mut() {
                    line.update(&text);
                }
            }
            "task.finished" => {
                if event.data.get("id").and_then(Value::as_u64) != Some(id) {
                    continue;
                }
                return finish_task_output(cli, &event.data, &mut progress, &last_progress);
            }
            _ => {}
        }
    }
}

fn finish_task_output(
    cli: &crate::cli::Cli,
    data: &Value,
    progress: &mut Option<output::ProgressLine>,
    last_progress: &str,
) -> Result<i32> {
    let status = data
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("failed")
        .to_string();
    let result = data.get("result").cloned().unwrap_or(Value::Null);
    let error = data
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_string);
    let lines: Vec<String> = data
        .get("lines")
        .and_then(Value::as_array)
        .map(|lines| {
            lines
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if let Some(line) = progress.as_mut() {
        if !last_progress.is_empty() {
            line.finish(last_progress);
        }
    }
    if status == "done" || status == "failed" {
        // Lines carry the task's narration (the summary, speeds, file list).
        for text in &lines {
            if !cli.quiet || status != "done" {
                println!("{text}");
            }
        }
        if let Some(report) = result.get("json").and_then(Value::as_str) {
            println!("{report}");
        }
    } else if status == "cancelled" {
        if !cli.quiet {
            eprintln!("cancelled");
        }
        return Ok(130);
    }
    if status == "failed" {
        if let Some(error) = &error {
            if !cli.quiet {
                eprintln!("error: {error}");
            }
        }
        return Ok(1);
    }
    Ok(0)
}

fn seed_error(error: nodestone_core::Error) -> Error {
    if error.code == nodestone_core::ErrorCode::TorrentUnavailable
        || error.code == nodestone_core::ErrorCode::NotFound
    {
        Error::local(error.message)
    } else {
        error
    }
}

fn cmd_seed(cli: &crate::cli::Cli, args: &SeedArgs) -> Result<i32> {
    // Seeding needs direct inbound peer connections, so a daemon started for
    // this command defaults to a direct connection unless --proxy was given.
    let mut seed_cli = cli.clone();
    if seed_cli.proxy.is_none() {
        seed_cli.proxy = Some(crate::cli::ProxyChoice::Disabled);
    }
    let daemon = dclient::ensure(&seed_cli)?;
    let target = args
        .hash
        .clone()
        .or_else(|| args.name.clone())
        .ok_or_else(|| Error::local("specify a version name or --hash"))?;
    let added = daemon
        .rpc("seed.add", json!({"name_or_hash": target}))
        .map_err(seed_error)?;
    let hash = added
        .get("hash")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let name = added
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if let Some(task) = added.get("task").and_then(Value::as_u64) {
        // The files are not local yet: follow the download, then seed.
        if !cli.quiet {
            eprintln!("downloading {name} before seeding it");
        }
        let code = wait_task(&daemon, task)?;
        if code != 0 {
            return Ok(code);
        }
    }
    // Wait until the disk check completes and the torrent reports Seeding
    // (or Finished); `--watch` keeps printing status after that.
    let mut confirmed = false;
    let mut waited = 0u64;
    loop {
        let listed = daemon.rpc("seed.list", json!({}))?;
        let seeds: Vec<crate::proto::SeedView> = serde_json::from_value(
            listed
                .get("seeds")
                .cloned()
                .unwrap_or(Value::Array(Vec::new())),
        )
        .map_err(|error| Error::local(format!("seed.list: {error}")))?;
        let mine = seeds
            .iter()
            .find(|seed| seed.status.torrenthash.eq_ignore_ascii_case(&hash));
        let Some(mine) = mine else {
            if args.watch {
                std::thread::sleep(std::time::Duration::from_secs(1));
                waited += 1000;
                if waited >= 120_000 {
                    eprintln!("timed out waiting for seeding (state still not seeding)");
                    return Ok(1);
                }
                continue;
            }
            eprintln!("torrent {hash} left the seed set before it started seeding");
            return Ok(1);
        };
        let status = &mine.status;
        if !cli.quiet {
            eprintln!(
                "  {}  {} peers  up {}",
                status.state.as_str(),
                status.num_peers,
                human_rate(status.upload_rate)
            );
        }
        let seeding = matches!(status.state, SeedState::Seeding | SeedState::Finished);
        if seeding && !confirmed {
            confirmed = true;
            if !cli.quiet {
                eprintln!(
                    "seeding confirmed {} ({} bytes verified)",
                    status.name, status.total_done
                );
            }
            if !args.watch {
                return Ok(0);
            }
        }
        if !seeding {
            waited += 1000;
            if waited >= 120_000 && !args.watch {
                eprintln!("timed out waiting for seeding (state still not seeding)");
                return Ok(1);
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Waits for a daemon task's terminal status without printing its output.
fn wait_task(daemon: &Daemon, id: u64) -> Result<i32> {
    let subscription = daemon.subscribe();
    loop {
        if let Some(event) = subscription.recv_timeout(std::time::Duration::from_millis(500)) {
            if event.topic == "task.finished"
                && event.data.get("id").and_then(Value::as_u64) == Some(id)
            {
                let status = event
                    .data
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("failed");
                return Ok(match status {
                    "done" => 0,
                    "cancelled" => 130,
                    _ => 1,
                });
            }
        }
        // The subscription may miss an already-finished task; check directly.
        let info = daemon.rpc("task.get", json!({"id": id}))?;
        let status = info
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("running");
        if crate::proto::task_terminal(status) {
            return Ok(match status {
                "done" => 0,
                "cancelled" => 130,
                _ => 1,
            });
        }
    }
}

fn cmd_status(cli: &crate::cli::Cli, args: &StatusArgs) -> Result<i32> {
    let Some(daemon) = dclient::connect_existing(cli)? else {
        if args.json {
            println!("[]");
        } else if !cli.quiet {
            println!("no daemon is running (start one with `nodestone daemon start` or `nodestone seed <name>`)");
        }
        return Ok(0);
    };
    let listed = daemon.rpc("seed.list", json!({}))?;
    let seeds: Vec<crate::proto::SeedView> = serde_json::from_value(
        listed
            .get("seeds")
            .cloned()
            .unwrap_or(Value::Array(Vec::new())),
    )
    .map_err(|error| Error::local(format!("seed.list: {error}")))?;
    if seeds.is_empty() {
        if args.json {
            println!("[]");
        } else if !cli.quiet {
            println!("no seeded torrents in the running daemon");
        }
        return Ok(0);
    }
    if args.json {
        let statuses: Vec<&nodestone_core::SeedStatus> = seeds.iter().map(|s| &s.status).collect();
        let text = serde_json::to_string_pretty(&statuses)
            .map_err(|e| Error::local(format!("serialize status: {e}")))?;
        println!("{text}");
        return Ok(0);
    }
    let rows: Vec<Vec<String>> = seeds
        .iter()
        .map(|seed| {
            let status = &seed.status;
            vec![
                short_hash(&status.torrenthash),
                status.name.clone(),
                status.state.as_str().to_string(),
                percent(status.progress as f64),
                human_bytes(status.total_upload),
                human_rate(status.upload_rate),
                status.num_peers.to_string(),
            ]
        })
        .collect();
    output::table(
        &["HASH", "NAME", "STATE", "PROG", "UPLOADED", "RATE", "PEERS"],
        &rows,
    );
    Ok(0)
}

fn cmd_remove(cli: &crate::cli::Cli, args: &RemoveArgs) -> Result<i32> {
    let Some(daemon) = dclient::connect_existing(cli)? else {
        if !cli.quiet {
            eprintln!("no daemon is running, so no torrents are being seeded");
        }
        return Ok(0);
    };
    match daemon.rpc("seed.remove", json!({"hash": args.target.trim()})) {
        Ok(removed) => {
            if !cli.quiet {
                let name = removed
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let hash = removed
                    .get("hash")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                println!("removed {name} ({})", short_hash(hash));
            }
            Ok(0)
        }
        Err(error) => Err(seed_error(error)),
    }
}

fn cmd_daemon(cli: &crate::cli::Cli, args: &DaemonArgs) -> Result<i32> {
    match &args.command {
        None => run_daemon_process(cli, args),
        Some(DaemonCommand::Start) => {
            if let Some(existing) = dclient::connect_existing(cli)? {
                let hello = existing.hello()?;
                println!(
                    "daemon already running (pid {}, port {})",
                    hello.pid, hello.port
                );
                return Ok(0);
            }
            dclient::spawn_resident(cli, args, false)?;
            let daemon = dclient::wait_for_daemon(cli)?;
            let hello = daemon.hello()?;
            println!("daemon started (pid {}, port {})", hello.pid, hello.port);
            println!(
                "webui: http://127.0.0.1:{}/?token=<token in run/daemon.json>",
                hello.port
            );
            Ok(0)
        }
        Some(DaemonCommand::Stop) => {
            let Some(daemon) = dclient::connect_existing(cli)? else {
                println!("no daemon is running");
                return Ok(0);
            };
            let _ = daemon.rpc("shutdown", json!({}));
            for _ in 0..100 {
                if dclient::connect_existing(cli)?.is_none() {
                    println!("daemon stopped");
                    return Ok(0);
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(Error::local("the daemon did not stop within 10s"))
        }
        Some(DaemonCommand::Restart) => {
            if let Some(daemon) = dclient::connect_existing(cli)? {
                let _ = daemon.rpc("shutdown", json!({}));
                for _ in 0..100 {
                    if dclient::connect_existing(cli)?.is_none() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            dclient::spawn_resident(cli, args, false)?;
            let daemon = dclient::wait_for_daemon(cli)?;
            let hello = daemon.hello()?;
            println!("daemon restarted (pid {}, port {})", hello.pid, hello.port);
            Ok(0)
        }
        Some(DaemonCommand::Status { json }) => {
            let Some(daemon) = dclient::connect_existing(cli)? else {
                if *json {
                    println!("{}", serde_json::json!({"running": false}));
                } else {
                    println!("no daemon is running");
                }
                return Ok(1);
            };
            let hello = daemon.hello()?;
            let snapshot = daemon.snapshot()?;
            let running = snapshot
                .tasks
                .iter()
                .filter(|task| !crate::proto::task_terminal(&task.status))
                .count();
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "running": true,
                        "hello": hello,
                        "tasks_active": running,
                        "seeds": snapshot.seeds.len(),
                        "manifest_revision": snapshot.manifest.revision,
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!("daemon running");
                println!("  pid           {}", hello.pid);
                println!("  port          {}", hello.port);
                println!("  state         {}", hello.state);
                println!("  protocol      {}", hello.protocol);
                println!("  data dir      {}", hello.data_dir);
                println!("  cache dir     {}", hello.cache_dir);
                println!("  download dir  {}", hello.download_dir);
                println!("  manifest rev  {}", snapshot.manifest.revision);
                println!("  seeds         {}", snapshot.seeds.len());
                println!("  active tasks  {running}");
            }
            Ok(0)
        }
        Some(DaemonCommand::Reload) => {
            let Some(daemon) = dclient::connect_existing(cli)? else {
                return Err(Error::local("no daemon is running"));
            };
            daemon.rpc("reload", json!({}))?;
            println!("settings reloaded");
            Ok(0)
        }
    }
}

/// Runs the daemon in this process (foreground `nodestone daemon`).
fn run_daemon_process(cli: &crate::cli::Cli, args: &DaemonArgs) -> Result<i32> {
    if !cli.quiet {
        let config = crate::cli::build_config(cli)?;
        eprintln!("nodestone daemon {}", env!("CARGO_PKG_VERSION"));
        eprintln!("  data dir      {}", crate::cli::data_dir().display());
        eprintln!("  cache dir     {}", config.cache_dir.display());
        eprintln!("  download dir  {}", config.download_dir.display());
        eprintln!("  refresh every {}s", args.refresh_interval);
        eprintln!("  seeds         {:?}", args.seed);
        eprintln!("  auto-seed     {:?}", args.auto_seed);
        if let Some(namespace) = &args.namespace {
            eprintln!("  namespace     {namespace} (for --seed all)");
        }
        eprintln!("press Ctrl-C to stop");
    }
    let startup = crate::daemon::StartupOptions {
        seeds: args.seed.clone(),
        auto_seed: args.auto_seed.clone(),
        upload_rate: args.upload_rate,
        refresh_interval: args.refresh_interval,
        namespace: args.namespace.clone(),
    };
    crate::daemon::serve(cli.clone(), startup, args.ephemeral)
}
