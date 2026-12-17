// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! The `ns` engine: the Nodestone SDK, i.e. libtorrent with the NCP web-seed
//! extension.
//!
//! Everything BitTorrent-shaped lives in the SDK; this module only translates a
//! [`Corpus`] into an SDK batch, sets the two knobs the matrix varies
//! (concurrent web seeds and the source filter), and times the result. That is
//! the whole point of reusing the client crates instead of writing a downloader
//! from scratch: the engine under test is the one that ships.

use std::ffi::{c_void, CStr};
use std::os::raw::{c_char, c_int};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nodestone_core::{Client, Config, FileRequest, Options};

use crate::corpus::Corpus;
use crate::diag::Diag;
use crate::error::{Error, Result};
use crate::matrix::{Engine, RunOutcome};
use crate::source::SourceFilter;
use crate::watchdog::Watchdog;

/// How one `ns` cell is set up.
#[derive(Debug, Clone)]
pub struct NsSetup {
    /// Directory for the SDK's manifest/torrent cache.
    pub cache_dir: std::path::PathBuf,
    /// Directory files are written into.
    pub download_dir: std::path::PathBuf,
    /// Concurrent web-seed connections, the engine's parallelism knob.
    pub web_seeds: usize,
    /// Which delivery paths the torrent may use.
    pub filter: SourceFilter,
    /// Payload-stall window handed to the SDK (0 = its own default of 30s,
    /// negative disables the check). Only a diagnostic knob: a cell that
    /// reports `no progress` can be re-run with a longer window to tell a slow
    /// source apart from a dead one.
    pub stall_timeout_seconds: i32,
}

/// Translates the matrix filter into the client crate's equivalent.
fn to_core_filter(filter: SourceFilter) -> nodestone_core::SourceFilter {
    match filter {
        SourceFilter::Both => nodestone_core::SourceFilter::Both,
        SourceFilter::MirrorOnly => nodestone_core::SourceFilter::MirrorOnly,
        SourceFilter::OriginOnly => nodestone_core::SourceFilter::OriginOnly,
    }
}

/// Runs the Nodestone arm of one matrix cell.
///
/// `timeout` is the wall-clock deadline for the whole cell (zero disables it).
/// When it passes, the engine trips the SDK's cancel flag through a watcher
/// thread and reports [`Error::Timeout`] even though the SDK itself saw a
/// cancellation.
pub fn run(
    corpus: &Corpus,
    setup: &NsSetup,
    cancel: Arc<AtomicBool>,
    diag: Arc<Diag>,
    timeout: Duration,
    mut on_tick: impl FnMut(u64, u64),
) -> Result<RunOutcome> {
    let reachable = corpus.reachable(setup.filter);
    let skipped = corpus.len() - reachable.len();
    let total: u64 = reachable.files.iter().map(|f| f.size.max(0) as u64).sum();

    if reachable.is_empty() {
        return Err(Error::Usage(format!(
            "every file is unreachable under {}; there is nothing to measure",
            setup.filter
        )));
    }

    let watchdog = Watchdog::start(timeout);
    let expired = watchdog.expired();

    std::fs::create_dir_all(&setup.download_dir)
        .map_err(|e| Error::io(setup.download_dir.display(), e))?;
    std::fs::create_dir_all(&setup.cache_dir)
        .map_err(|e| Error::io(setup.cache_dir.display(), e))?;

    let mut config = Config::minecraft(&setup.cache_dir, &setup.download_dir);
    config.options = Options {
        enable_dht: Some(false),
        max_web_seed_connections: setup.web_seeds as i32,
        source_filter: to_core_filter(setup.filter),
        stall_timeout_seconds: setup.stall_timeout_seconds,
        ..Options::default()
    };

    let mut client = Client::open(config).map_err(map_error)?;

    // The SDK's own log covers manifest, torrent resolution and TLS. Install it
    // before anything can fail so a failure here is narrated too. `Arc::into_raw`
    // hands the sink to the callback; the matching `from_raw` after `client` is
    // dropped reclaims the reference.
    let sink = Arc::into_raw(Arc::clone(&diag));
    set_sdk_log_callback(
        client.raw().cast(),
        Some(sdk_log_callback),
        sink as *mut c_void,
    );

    let manifest = client.refresh_manifest().map_err(map_error);
    set_sdk_log_callback(client.raw().cast(), None, std::ptr::null_mut());
    drop(unsafe { Arc::from_raw(sink) });
    if watchdog.is_expired() {
        return Err(Error::Timeout(timeout));
    }
    manifest?;

    let delivery = client.get_torrent(&corpus.torrenthash).map_err(map_error)?;
    if delivery.meta.torrenthash != corpus.torrenthash {
        return Err(Error::Data(format!(
            "SDK resolved {} instead of {}",
            delivery.meta.torrenthash, corpus.torrenthash
        )));
    }
    if watchdog.is_expired() {
        return Err(Error::Timeout(timeout));
    }

    let requests: Vec<FileRequest> = reachable
        .files
        .iter()
        .filter_map(|f| {
            let id = f.nsfid.clone().or_else(|| f.orig_url.clone())?;
            Some(FileRequest {
                nsfid_or_url: id,
                target_path: None,
            })
        })
        .collect();

    let started = Instant::now();
    let mut last_report = Instant::now();
    let mut reported = 0u64;
    let mut progress = |p: nodestone_core::Progress| {
        if last_report.elapsed() >= Duration::from_millis(500) {
            last_report = Instant::now();
            reported = p.bytes_done.max(0) as u64;
            on_tick(reported, total);
        }
    };

    // The SDK takes one cancel flag; mirror both the caller's cancellation
    // and our deadline into it so either one aborts the batch cleanly.
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let bridge = {
        let stop = Arc::clone(&stop);
        let done = Arc::clone(&done);
        let cancel = Arc::clone(&cancel);
        let expired = Arc::clone(&expired);
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) || expired.load(Ordering::Relaxed) {
                    stop.store(true, Ordering::Relaxed);
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };

    let sink = Arc::into_raw(Arc::clone(&diag));
    set_sdk_log_callback(
        client.raw().cast(),
        Some(sdk_log_callback),
        sink as *mut c_void,
    );
    let outcome = client.download_files(&requests, Some(&mut progress), Some(Arc::clone(&stop)));
    set_sdk_log_callback(client.raw().cast(), None, std::ptr::null_mut());
    drop(unsafe { Arc::from_raw(sink) });
    done.store(true, Ordering::Relaxed);
    let _ = bridge.join();
    if watchdog.is_expired() && !cancel.load(Ordering::Relaxed) {
        return Err(Error::Timeout(timeout));
    }
    let outcome = outcome.map_err(map_error)?;

    let elapsed = started.elapsed();
    // Trust the on-disk sizes over the SDK's running counter: a resumed or
    // partly cached file still counts as bytes moved for the plain engine, so
    // it has to for this one too.
    let bytes: u64 = outcome
        .files
        .iter()
        .map(|f| std::fs::metadata(&f.local_path).map_or(0, |m| m.len()))
        .sum();

    for failure in &outcome.failures {
        diag.note(
            1,
            "ns",
            format_args!(
                "failed {}: sdk error {} ({})",
                failure.nsfid_or_url, failure.code, failure.code_name
            ),
        );
    }

    Ok(RunOutcome {
        engine: Engine::Nodestone,
        threads: Some(setup.web_seeds),
        filter: setup.filter,
        bytes: if bytes == 0 { reported } else { bytes },
        files_ok: outcome.files.len(),
        files_failed: outcome.failures.len(),
        files_total: reachable.len(),
        skipped_uncovered: skipped,
        elapsed,
        error: None,
    })
}

// The C ABI's log sink installer, taken straight from the SDK's `c_api.h`.
//
// Declared here rather than through a new `nodestone-sys` dependency: the symbol
// is already linked in through `nodestone-core`, and one three-argument function
// does not justify a second crate pin in the workspace.
extern "C" {
    fn nodestone_client_set_log_callback(
        client: *mut c_void,
        callback: Option<extern "C" fn(c_int, *const c_char, *mut c_void)>,
        user: *mut c_void,
    );
}

fn set_sdk_log_callback(
    client: *mut c_void,
    callback: Option<extern "C" fn(c_int, *const c_char, *mut c_void)>,
    user: *mut c_void,
) {
    unsafe { nodestone_client_set_log_callback(client, callback, user) }
}

/// Forwards one SDK log line into [`Diag`].
///
/// `user` is the `Arc<Diag>` handed over by [`run`] via `Arc::into_raw`; the
/// extra strong count keeps the sink alive for the length of the call, so a
/// callback racing the end of `run` cannot touch freed memory.
extern "C" fn sdk_log_callback(level: c_int, message: *const c_char, user: *mut c_void) {
    if user.is_null() || message.is_null() {
        return;
    }
    let sink = user as *const Diag;
    unsafe {
        Arc::increment_strong_count(sink);
        let diag = Arc::from_raw(sink);
        let text = CStr::from_ptr(message).to_string_lossy();
        let scope = match level {
            2 => "ns!error",
            1 => "ns!warn",
            _ => "ns",
        };
        diag.note(1, scope, text);
    }
}

fn map_error(error: nodestone_core::Error) -> Error {
    Error::Sdk {
        code: error.code,
        message: format!("{}: {}", error.code_name, error.message),
    }
}

/// Reports what the linked SDK is, for `nodestone matrix info`.
pub fn describe_sdk(sdk_dir: Option<&Path>) -> Vec<(String, String)> {
    vec![
        ("sdk version".to_string(), nodestone_core::sdk_version()),
        ("ncp version".to_string(), nodestone_core::ncp_version()),
        (
            "libtorrent".to_string(),
            nodestone_core::libtorrent_version(),
        ),
        (
            "sdk dir".to_string(),
            sdk_dir
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(from the build)".to_string()),
        ),
    ]
}
