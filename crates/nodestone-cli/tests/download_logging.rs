//! End-to-end coverage for the download command's diagnostics logging.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use blake2::digest::Digest;
use blake2::Blake2b512;
use ed25519_dalek::{Signer, SigningKey};
use nodestone_core::protocol::url::nsfid_from_url;
use serde_json::{json, Value};
use sha2::Sha256;

const NAMESPACE: &str = "minecraft";

type RouteMap = HashMap<String, (u16, Vec<u8>)>;

struct TestServer {
    addr: SocketAddr,
    routes: Arc<Mutex<RouteMap>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test provider");
        let addr = listener.local_addr().expect("test provider address");
        let routes: RouteMap = HashMap::new();
        let routes = Arc::new(Mutex::new(routes));
        let stop = Arc::new(AtomicBool::new(false));
        let server_routes = Arc::clone(&routes);
        let server_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            for stream in listener.incoming() {
                if server_stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = stream {
                    let routes = Arc::clone(&server_routes);
                    thread::spawn(move || handle_request(stream, &routes));
                }
            }
        });
        Self {
            addr,
            routes,
            stop,
            thread: Some(thread),
        }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn route(&self, path: &str, status: u16, body: Vec<u8>) {
        self.routes
            .lock()
            .expect("route mutex")
            .insert(path.to_string(), (status, body));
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

fn handle_request(mut stream: TcpStream, routes: &Mutex<RouteMap>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = Vec::new();
    let mut buffer = [0u8; 4096];
    while request.len() < 64 * 1024 {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let path = String::from_utf8_lossy(&request)
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let (status, body) = routes
        .lock()
        .expect("route mutex")
        .get(&path)
        .cloned()
        .unwrap_or_else(|| (404, b"not found".to_vec()));
    let reason = if status == 200 { "OK" } else { "Not Found" };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/octet-stream\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "nodestone-cli-e2e-{name}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create temp dir");
        Self(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn sign_manifest(body: &[u8], namespace: &str) -> (String, String) {
    let signing_key = SigningKey::from_bytes(&[0x42u8; 32]);
    let key_id = [7u8; 8];
    let prehash = Blake2b512::digest(body);
    let signature = signing_key.sign(&prehash);
    let trusted_comment = format!("namespace: {namespace} revision: 1");
    let mut global_message = Vec::new();
    global_message.extend_from_slice(&signature.to_bytes());
    global_message.extend_from_slice(trusted_comment.as_bytes());
    let global = signing_key.sign(&global_message);

    let mut signature_blob = b"ED".to_vec();
    signature_blob.extend_from_slice(&key_id);
    signature_blob.extend_from_slice(&signature.to_bytes());
    let signature_text = format!(
        "untrusted comment: nodestone test\n{}\ntrusted comment: {}\n{}\n",
        BASE64.encode(&signature_blob),
        trusted_comment,
        BASE64.encode(global.to_bytes())
    );

    let mut public_blob = b"ED".to_vec();
    public_blob.extend_from_slice(&key_id);
    public_blob.extend_from_slice(signing_key.verifying_key().as_bytes());
    (signature_text, BASE64.encode(&public_blob))
}

fn manifest_fixture(base: &str) -> (Vec<u8>, String, String) {
    let file_url = format!("{base}/files/world.bin");
    let payload = b"world!";
    let hash = sha256_hex(payload);
    let nsfid = nsfid_from_url(&file_url).expect("nsfid");
    let manifest = json!({
        "filetype": "nscl",
        "namespace": NAMESPACE,
        "revision": 1,
        "generatedBy": "nodestone-test",
        "generateDate": "2026-01-01T00:00:00Z",
        "nsci": { "raw_kv": { nsfid: hash } },
        "assets": {
            "torrents": {},
            "direct_file": {
                hash.clone(): {
                    "size": payload.len(),
                    "delivery": { "url": [file_url] }
                }
            }
        }
    });
    (
        serde_json::to_vec(&manifest).expect("manifest JSON"),
        hash,
        file_url,
    )
}

struct Fixture {
    server: TestServer,
    provider: PathBuf,
    hash: String,
}

fn setup_fixture(root: &Path) -> Fixture {
    let server = TestServer::start();
    let base = server.base();
    let (body, hash, file_url) = manifest_fixture(&base);
    let path = format!("/v012/{NAMESPACE}/latest.json");
    let (signature, public_key) = sign_manifest(&body, NAMESPACE);
    server.route(&path, 200, body);
    server.route(&format!("{path}.1.minisig"), 200, signature.into_bytes());
    server.route("/files/world.bin", 200, b"world!".to_vec());
    assert_eq!(file_url, format!("{base}/files/world.bin"));

    let provider = root.join("providers.json");
    let provider_json = json!({
        "providers": [{
            "namespace": NAMESPACE,
            "urls": [base],
            "keys": [public_key],
            "allow_legacy_signatures": false
        }]
    });
    fs::write(
        &provider,
        serde_json::to_vec_pretty(&provider_json).expect("provider JSON"),
    )
    .expect("write provider config");
    Fixture {
        server,
        provider,
        hash,
    }
}

fn run_cli(root: &Path, args: Vec<OsString>) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nodestone"))
        .env("NODESTONE_DATA_DIR", root)
        .env_remove("NODESTONE_PROVIDER_CONFIG")
        .args(args)
        .output()
        .expect("run nodestone")
}

fn download_args(root: &Path, fixture: &Fixture, log: Option<&Path>) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--provider-config".into(),
        fixture.provider.clone().into_os_string(),
        "--cache-dir".into(),
        root.join("cache").into_os_string(),
        "--download-dir".into(),
        root.join("downloads").into_os_string(),
        "--state-file".into(),
        root.join("state.json").into_os_string(),
        "--proxy".into(),
        "disabled".into(),
        "--quiet".into(),
        "download".into(),
        "--hash".into(),
        fixture.hash.clone().into(),
        "--peers".into(),
        "off".into(),
        "--web-seeds".into(),
        "off".into(),
    ];
    if let Some(path) = log {
        args.push(format!("--log={}", path.display()).into());
    }
    args
}

fn output_text(output: &Output) -> String {
    format!(
        "status: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn find_payload(dir: &Path, payload: &[u8]) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    for entry in fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        if path.is_dir() {
            if let Some(found) = find_payload(&path, payload) {
                return Some(found);
            }
        } else if fs::read(&path)
            .map(|bytes| bytes == payload)
            .unwrap_or(false)
        {
            return Some(path);
        }
    }
    None
}

fn log_files(root: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(root.join("logs"))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "gz"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

#[test]
fn download_with_explicit_log_is_inspectable() {
    let root = TempDir::new("explicit-log");
    let data = root.path().join("data");
    fs::create_dir_all(&data).expect("data dir");
    let fixture = setup_fixture(root.path());
    let log = root.path().join("run.nslog.gz");

    let output = run_cli(&data, download_args(&data, &fixture, Some(&log)));
    assert!(output.status.success(), "{}", output_text(&output));
    assert!(log.is_file(), "log file missing at {}", log.display());
    assert!(
        find_payload(&data.join("downloads"), b"world!").is_some(),
        "direct payload was not downloaded: {}",
        output_text(&output)
    );
    let _ = fixture.server.base();

    let inspect = run_cli(
        &data,
        vec![
            "log".into(),
            "inspect".into(),
            log.as_os_str().to_owned(),
            "--json".into(),
        ],
    );
    assert!(inspect.status.success(), "{}", output_text(&inspect));
    let value: Value = serde_json::from_slice(&inspect.stdout).expect("inspection JSON");
    assert_eq!(value["header"]["command"], "download");
    assert_eq!(value["footer_present"], true);
    assert_eq!(value["malformed"], 0);
    assert_eq!(value["truncated"], false);
    let events = value["event_counts"].as_object().expect("event counts");
    assert!(
        events.contains_key("sdk.http_request_start"),
        "missing start events: {events:?}"
    );
    assert!(
        events.contains_key("sdk.http_request_end"),
        "missing end events: {events:?}"
    );
    assert!(
        events.contains_key("sdk.http_hop_start"),
        "missing HTTP hop events: {events:?}"
    );
    assert!(
        events.contains_key("sdk.http_response"),
        "missing HTTP response events: {events:?}"
    );
    assert!(events.contains_key("download.complete"), "{events:?}");
    assert!(events.contains_key("client.options"), "{events:?}");
    let curves = value["speed_curves"]
        .as_object()
        .expect("speed curves in inspection JSON");
    let curve = curves.get("download").expect("speed curve for download");
    assert_eq!(curve["bucket_ms"], 1000);
    assert!(
        curve["rates"]
            .as_array()
            .is_some_and(|rates| !rates.is_empty()),
        "speed curve has no points: {curve}"
    );
}

#[test]
fn persistent_logging_switch_controls_automatic_logs() {
    let root = TempDir::new("persistent-log");
    let data = root.path().join("data");
    fs::create_dir_all(&data).expect("data dir");
    let fixture = setup_fixture(root.path());

    let enable = run_cli(&data, vec!["log".into(), "on".into()]);
    assert!(enable.status.success(), "{}", output_text(&enable));
    let settings: Value =
        serde_json::from_slice(&fs::read(data.join("settings.json")).expect("read settings"))
            .expect("settings JSON");
    assert_eq!(settings["logging"]["enabled"], true);

    let first = run_cli(&data, download_args(&data, &fixture, None));
    assert!(first.status.success(), "{}", output_text(&first));
    let first_logs = log_files(&data);
    assert!(
        !first_logs.is_empty(),
        "persistent logging produced no log: {}",
        output_text(&first)
    );

    let disable = run_cli(&data, vec!["log".into(), "off".into()]);
    assert!(disable.status.success(), "{}", output_text(&disable));
    let settings: Value =
        serde_json::from_slice(&fs::read(data.join("settings.json")).expect("read settings"))
            .expect("settings JSON");
    assert_eq!(settings["logging"]["enabled"], false);

    let second = run_cli(&data, download_args(&data, &fixture, None));
    assert!(second.status.success(), "{}", output_text(&second));
    assert_eq!(
        log_files(&data),
        first_logs,
        "logging is off but a new log appeared: {}",
        output_text(&second)
    );
    let _ = fixture.server.base();
}
