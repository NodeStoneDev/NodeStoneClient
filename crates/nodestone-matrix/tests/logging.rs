// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! The plain engine must record source-level events and samples when a matrix
//! run enables diagnostics.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use nodestone_diagnostics::{inspect_file, Recorder};
use nodestone_matrix::corpus::{Corpus, CorpusFile};
use nodestone_matrix::diag::Diag;
use nodestone_matrix::plain;
use nodestone_matrix::source::{SourceFilter, SourceMap};
use serde_json::json;

struct TestServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("test server address");
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            for stream in listener.incoming() {
                if server_stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = stream {
                    thread::spawn(move || serve(stream));
                }
            }
        });
        Self {
            addr,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = [0u8; 1024];
    let _ = stream.read(&mut request);
    // Keep cells alive long enough for at least one detail sample.
    thread::sleep(Duration::from_millis(80));
    let body = vec![b'x'; 256];
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

fn corpus_for(addr: SocketAddr) -> Corpus {
    use nodestone_core::protocol::mirrors::{UrlVars, WebSeedMirrorSource, WebSeedMirrors};

    let mirrors = json!({
        "localhost": [ { "to": [format!("http://{addr}")] } ]
    });
    Corpus {
        label: "local-log".to_string(),
        torrenthash: "0".repeat(64),
        torrent_file: PathBuf::from("local.torrent"),
        files: vec![
            CorpusFile {
                rel_path: "localhost/a.bin".to_string(),
                size: 256,
                nsfid: None,
                orig_url: None,
            },
            CorpusFile {
                rel_path: "localhost/b.bin".to_string(),
                size: 256,
                nsfid: None,
                orig_url: None,
            },
        ],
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

fn temp_dir(name: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "nodestone-matrix-log-{name}-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn plain_cell_records_source_events_and_samples() {
    let server = TestServer::start();
    let corpus = corpus_for(server.addr);
    let root = temp_dir("plain");
    let out = root.join("out");
    let log = root.join("run.nslog.gz");
    let recorder = Recorder::create(&log, json!({"command": "matrix"})).expect("recorder");
    let diag = Arc::new(
        Diag::with_recorder(0, recorder.clone())
            .extend_context(json!({"engine": "plain", "cell": "plain-2-both"})),
    );

    let result = plain::run(
        &plain::PlainCell {
            corpus: &corpus,
            threads: 2,
            filter: SourceFilter::Both,
            out_dir: &out,
            cancel: Arc::new(AtomicBool::new(false)),
            diag,
            timeout: Duration::from_secs(5),
        },
        |_, _| {},
    );
    recorder
        .finish(json!({"exit_code": 0, "exit_reason": "completed"}))
        .expect("finish recorder");
    let outcome = result.expect("plain cell");
    assert_eq!(outcome.files_ok, 2);
    assert_eq!(outcome.files_failed, 0);
    assert_eq!(outcome.bytes, 512);

    let inspection = inspect_file(&log).expect("inspect log");
    assert!(inspection.footer_present);
    assert_eq!(inspection.malformed, 0);
    for event in [
        "plain.start",
        "plain.file_start",
        "plain.request_start",
        "plain.request_end",
        "plain.file",
    ] {
        assert!(
            inspection.event_counts.contains_key(event),
            "missing event {event}: {:?}",
            inspection.event_counts
        );
    }
    assert!(inspection.samples > 0, "no sampler records were written");
    assert!(
        inspection.sample_kinds.contains_key("totals"),
        "missing totals samples: {:?}",
        inspection.sample_kinds
    );
    assert!(
        inspection.sample_kinds.contains_key("detail"),
        "missing detail samples: {:?}",
        inspection.sample_kinds
    );
    let _ = std::fs::remove_dir_all(root);
}
