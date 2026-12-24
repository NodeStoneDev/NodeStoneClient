// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! The cell deadline must hold even while bytes are still arriving.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nodestone_matrix::corpus::{Corpus, CorpusFile};
use nodestone_matrix::diag::Diag;
use nodestone_matrix::plain;
use nodestone_matrix::source::{SourceFilter, SourceMap};
use nodestone_matrix::Error;

/// A one-file corpus whose mirror points at the local test server.
///
/// The torrent-relative path stays colon-free (`localhost/a.bin`) so the
/// plain engine can create it on Windows too; the port lives only in the
/// mirror URL.
fn corpus_for(addr: SocketAddr, size: i64) -> Corpus {
    use nodestone_core::protocol::mirrors::{UrlVars, WebSeedMirrorSource, WebSeedMirrors};
    let mirrors = serde_json::json!({
        "localhost": [ { "to": [format!("http://{addr}")] } ]
    });
    Corpus {
        label: "local".to_string(),
        torrenthash: "0".repeat(64),
        torrent_file: PathBuf::from("local.torrent"),
        files: vec![CorpusFile {
            rel_path: "localhost/a.bin".to_string(),
            size,
            nsfid: None,
            orig_url: None,
        }],
        sources: SourceMap {
            schemes: vec!["http".to_string()],
            mirror_sources: vec![WebSeedMirrorSource {
                namespace: "minecraft".to_string(),
                vars: UrlVars::new("http://127.0.0.1", "minecraft", 1),
                mirrors: WebSeedMirrors::parse(Some(&mirrors)),
            }],
        },
    }
}

fn work_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nodestone-matrix-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Accepts one connection, then sends a byte every tick until `stop` is set,
/// so reads keep succeeding and only the cell deadline can end the download.
fn spawn_trickle(interval: Duration) -> (SocketAddr, Arc<AtomicBool>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut request = [0u8; 512];
        let _ = stream.read(&mut request);
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n";
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        let payload = [b'x'; 64];
        while !server_stop.load(Ordering::Relaxed) {
            if stream.write_all(&payload).is_err() {
                return;
            }
            std::thread::sleep(interval);
        }
    });
    (addr, stop, handle)
}

#[test]
fn plain_cell_stops_at_the_deadline_while_data_is_flowing() {
    let (addr, stop, handle) = spawn_trickle(Duration::from_millis(50));
    let corpus = corpus_for(addr, 100_000);
    let out = work_dir("timeout-flowing");

    let started = Instant::now();
    let result = plain::run(
        &plain::PlainCell {
            corpus: &corpus,
            threads: 1,
            filter: SourceFilter::MirrorOnly,
            out_dir: &out,
            cancel: Arc::new(AtomicBool::new(false)),
            diag: Arc::new(Diag::off()),
            timeout: Duration::from_millis(400),
        },
        |_, _| {},
    );
    let elapsed = started.elapsed();

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&out);

    match result {
        Err(Error::Timeout(limit)) => assert_eq!(limit, Duration::from_millis(400)),
        Ok(outcome) => panic!("expected a timeout, got {outcome:?} after {elapsed:?}"),
        Err(other) => panic!("expected a timeout, got {other}"),
    }
    assert!(
        elapsed < Duration::from_secs(5),
        "deadline overrun too large: {elapsed:?}"
    );
}

#[test]
fn a_zero_deadline_is_disabled_and_a_normal_download_succeeds() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut request = [0u8; 512];
        let _ = stream.read(&mut request);
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello");
    });

    let corpus = corpus_for(addr, 5);
    let out = work_dir("timeout-disabled");
    let result = plain::run(
        &plain::PlainCell {
            corpus: &corpus,
            threads: 1,
            filter: SourceFilter::MirrorOnly,
            out_dir: &out,
            cancel: Arc::new(AtomicBool::new(false)),
            diag: Arc::new(Diag::off()),
            timeout: Duration::ZERO,
        },
        |_, _| {},
    );
    let _ = handle.join();

    let bytes = std::fs::read(out.join("localhost/a.bin")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&out);

    let outcome = result.expect("cell should finish without a deadline");
    assert_eq!(outcome.files_ok, 1);
    assert_eq!(outcome.files_failed, 0);
    assert_eq!(outcome.bytes, 5);
    assert_eq!(bytes, b"hello");
}
