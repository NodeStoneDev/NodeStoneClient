//! End-to-end coverage for daemon mode.
//!
//! Every test starts the real `nodestone daemon` binary and talks to it the
//! way a client does: over loopback HTTP using the port and token from
//! `<data_dir>/run/daemon.json`, plus filesystem assertions. Nothing here
//! touches daemon internals directly.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use blake2::digest::Digest;
use blake2::Blake2b512;
use ed25519_dalek::{Signer, SigningKey};
use nodestone_core::protocol::url::nsfid_from_url;
use serde_json::{json, Value};
use sha2::Sha256;

const NAMESPACE: &str = "minecraft";
/// Wait budget for daemon side effects that depend on background threads.
const WAIT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Test provider server
// ---------------------------------------------------------------------------

/// One route of the test provider.
///
/// `hang` keeps the connection open after the first few body bytes so a
/// download can be cancelled while it is still in flight.
#[derive(Clone)]
struct Route {
    status: u16,
    body: Vec<u8>,
    hang: Option<Duration>,
    /// Answer HTTP Range requests (needed by libtorrent web seeds).
    range: bool,
    /// Delay before the response is written, so two downloads overlap.
    delay: Option<Duration>,
}

impl Route {
    fn ok(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            body,
            hang: None,
            range: true,
            delay: None,
        }
    }

    /// Serves the headers and the first bytes of the body, then stalls.
    fn slow(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            body,
            hang: Some(Duration::from_secs(120)),
            range: true,
            delay: None,
        }
    }

    /// Answers normally, but only after `delay`: keeps one download in flight
    /// long enough for another task to start.
    fn delayed(body: Vec<u8>, delay: Duration) -> Self {
        Self {
            status: 200,
            body,
            hang: None,
            range: true,
            delay: Some(delay),
        }
    }

    fn not_found() -> Self {
        Self {
            status: 404,
            body: b"not found".to_vec(),
            hang: None,
            range: false,
            delay: None,
        }
    }
}

type RouteMap = HashMap<String, Route>;

struct TestServer {
    addr: SocketAddr,
    routes: Arc<Mutex<RouteMap>>,
    /// Every request path the server saw, in order.
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test provider");
        let addr = listener.local_addr().expect("test provider address");
        let routes: Arc<Mutex<RouteMap>> = Arc::new(Mutex::new(HashMap::new()));
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let server_routes = Arc::clone(&routes);
        let server_seen = Arc::clone(&seen);
        let server_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            for stream in listener.incoming() {
                if server_stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = stream {
                    let routes = Arc::clone(&server_routes);
                    let seen = Arc::clone(&server_seen);
                    thread::spawn(move || handle_request(stream, &routes, &seen));
                }
            }
        });
        Self {
            addr,
            routes,
            seen,
            stop,
            thread: Some(thread),
        }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn route(&self, path: &str, route: Route) {
        self.routes
            .lock()
            .expect("route mutex")
            .insert(path.to_string(), route);
    }

    fn requests(&self) -> Vec<String> {
        self.seen.lock().expect("seen mutex").clone()
    }

    fn saw_prefix(&self, prefix: &str) -> bool {
        self.requests().iter().any(|path| path.starts_with(prefix))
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

fn handle_request(mut stream: TcpStream, routes: &Mutex<RouteMap>, seen: &Mutex<Vec<String>>) {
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
    let text = String::from_utf8_lossy(&request).into_owned();
    let path = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    seen.lock().expect("seen mutex").push(path.clone());
    let range_header = text
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("range:"))
        .and_then(|line| line.split_once('='))
        .map(|(_, value)| value.trim().to_string());
    let route = routes
        .lock()
        .expect("route mutex")
        .get(&path)
        .cloned()
        .unwrap_or_else(Route::not_found);
    if let Some(delay) = route.delay {
        thread::sleep(delay);
    }

    let mut status = route.status;
    let mut body = route.body.clone();
    let mut extra = String::new();
    if route.range && route.status == 200 {
        match range_header
            .as_deref()
            .and_then(|value| parse_range(value, body.len()))
        {
            Some((start, end)) => {
                status = 206;
                extra.push_str(&format!(
                    "Content-Range: bytes {start}-{end}/{}\r\nAccept-Ranges: bytes\r\n",
                    body.len()
                ));
                body = body[start..=end].to_vec();
            }
            None => extra.push_str("Accept-Ranges: bytes\r\n"),
        }
    }
    let reason = match status {
        200 => "OK",
        206 => "Partial Content",
        404 => "Not Found",
        _ => "Error",
    };
    // A stalling route still declares the full length, then sends only a
    // prefix of the body and keeps the socket open.
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/octet-stream\r\n{extra}\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let send = if route.hang.is_some() {
        body.len().min(4)
    } else {
        body.len()
    };
    let _ = stream.write_all(&body[..send]);
    let _ = stream.flush();
    if let Some(hang) = route.hang {
        let deadline = Instant::now() + hang;
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn parse_range(value: &str, len: usize) -> Option<(usize, usize)> {
    if len == 0 {
        return None;
    }
    let (start, end) = value.split_once('-')?;
    let start: usize = start.trim().parse().ok()?;
    let end: usize = if end.trim().is_empty() {
        len - 1
    } else {
        end.trim().parse().ok()?
    };
    if start >= len {
        return None;
    }
    Some((start, end.min(len - 1)))
}

// ---------------------------------------------------------------------------
// Temp dir, hashing and manifest signing
// ---------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "nodestone-daemon-e2e-{name}-{}-{nonce}",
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

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha256_bytes(bytes);
    let mut output = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// Signs a manifest body the way the SDK verifies it: ED algorithm, key id
/// `[7; 8]`, Blake2b512 prehash, trusted comment naming the namespace and
/// the manifest revision.
fn sign_manifest(body: &[u8], namespace: &str, revision: u64) -> (String, String) {
    let signing_key = SigningKey::from_bytes(&[0x42u8; 32]);
    let key_id = [7u8; 8];
    let prehash = Blake2b512::digest(body);
    let signature = signing_key.sign(&prehash);
    let trusted_comment = format!("namespace: {namespace} revision: {revision}");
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

/// Writes a manifest and its signature to the provider routes.
fn publish_manifest(
    server: &TestServer,
    namespace: &str,
    revision: u64,
    manifest: &Value,
    public_key: &mut Option<String>,
) {
    let body = serde_json::to_vec(manifest).expect("manifest JSON");
    let (signature, published) = sign_manifest(&body, namespace, revision);
    if let Some(existing) = public_key.as_deref() {
        assert_eq!(existing, published, "test key changed between revisions");
    }
    *public_key = Some(published);
    let path = format!("/v012/{namespace}/latest.json");
    server.route(&path, Route::ok(body));
    server.route(
        &format!("{path}.{revision}.minisig"),
        Route::ok(signature.into_bytes()),
    );
}

// ---------------------------------------------------------------------------
// Minimal BitTorrent v2 torrent builder
// ---------------------------------------------------------------------------

/// One file in a test torrent: `host/dir/name` inside the file tree.
struct TorrentFile {
    /// Path segments: the first is the host, the last is the file name.
    segments: Vec<&'static str>,
    content: Vec<u8>,
}

struct BuiltTorrent {
    /// Lowercase hex SHA-256 of the bencoded `info` dictionary.
    hash: String,
    bytes: Vec<u8>,
    payload_bytes: i64,
    /// `host/.../name` for every real file, as the SDK reports it.
    rel_paths: Vec<String>,
}

impl BuiltTorrent {
    /// The origin URL the SDK derives from a `rel_path`.
    fn origins(&self) -> Vec<String> {
        self.rel_paths
            .iter()
            .map(|rel_path| format!("http://{rel_path}"))
            .collect()
    }
}

/// Bencode helpers. Dictionary keys must be sorted by raw bytes.
fn bencode_bytes(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(format!("{}:", value.len()).as_bytes());
    out.extend_from_slice(value);
}

fn bencode_int(out: &mut Vec<u8>, value: i64) {
    out.extend_from_slice(format!("i{value}e").as_bytes());
}

fn bencode_dict<F: FnOnce(&mut Vec<u8>)>(out: &mut Vec<u8>, entries: F) {
    out.push(b'd');
    entries(out);
    out.push(b'e');
}

/// Builds a BitTorrent v2 torrent whose files live under `host/...`.
///
/// The host is a `.invalid` name, so the engine can only reach the content
/// through the manifest's `web_seed_mirrors` mapping to the test provider.
fn build_v2_torrent(name: &str, files: &[TorrentFile]) -> BuiltTorrent {
    let mut hosts: std::collections::BTreeMap<&str, Vec<&TorrentFile>> =
        std::collections::BTreeMap::new();
    for file in files {
        hosts.entry(file.segments[0]).or_default().push(file);
    }

    let mut info = Vec::new();
    bencode_dict(&mut info, |out| {
        bencode_bytes(out, b"file tree");
        bencode_dict(out, |out| {
            for (host, host_files) in &hosts {
                bencode_bytes(out, host.as_bytes());
                write_tree(out, host_files, 1);
            }
        });
        bencode_bytes(out, b"meta version");
        bencode_int(out, 2);
        bencode_bytes(out, b"name");
        bencode_bytes(out, name.as_bytes());
        bencode_bytes(out, b"ns-schemes");
        out.push(b'l');
        bencode_bytes(out, b"http");
        out.push(b'e');
        bencode_bytes(out, b"piece length");
        bencode_int(out, 16 * 1024);
    });

    let mut root = Vec::new();
    bencode_dict(&mut root, |out| {
        bencode_bytes(out, b"creation date");
        bencode_int(out, 1_767_225_600);
        bencode_bytes(out, b"info");
        out.extend_from_slice(&info);
    });

    let payload_bytes = files
        .iter()
        .map(|file| file.content.len() as i64)
        .sum::<i64>();
    BuiltTorrent {
        hash: sha256_hex(&info),
        bytes: root,
        payload_bytes,
        rel_paths: files.iter().map(|file| file.segments.join("/")).collect(),
    }
}

/// Writes the nested directory dictionaries for one host.
fn write_tree(out: &mut Vec<u8>, files: &[&TorrentFile], depth: usize) {
    let mut names: std::collections::BTreeMap<&str, Vec<&TorrentFile>> =
        std::collections::BTreeMap::new();
    for file in files {
        names.entry(file.segments[depth]).or_default().push(file);
    }
    bencode_dict(out, |out| {
        for (name, group) in &names {
            bencode_bytes(out, name.as_bytes());
            let is_file = group.iter().all(|file| file.segments.len() == depth + 1);
            if is_file {
                let file = group[0];
                bencode_dict(out, |out| {
                    bencode_bytes(out, b"");
                    bencode_dict(out, |out| {
                        bencode_bytes(out, b"length");
                        bencode_int(out, file.content.len() as i64);
                        bencode_bytes(out, b"pieces root");
                        bencode_bytes(out, &sha256_bytes(&file.content));
                    });
                });
            } else {
                write_tree(out, group, depth + 1);
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Manifest fixtures
// ---------------------------------------------------------------------------

/// A manifest with one direct file served from the test provider.
struct DirectFixture {
    manifest: Value,
    hash: String,
    payload: Vec<u8>,
    file_name: &'static str,
}

fn direct_fixture(payload: Vec<u8>, file_name: &'static str) -> DirectFixture {
    let hash = sha256_hex(&payload);
    let url = format!("${{PROVIDER_URL}}/files/{file_name}");
    let nsfid = nsfid_from_url(&format!("http://provider.invalid/files/{file_name}"))
        .expect("nsfid of the direct file URL");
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
                    "delivery": { "url": [url] }
                }
            }
        }
    });
    DirectFixture {
        manifest,
        hash,
        payload,
        file_name,
    }
}

/// A manifest that publishes `specs` as torrents whose listings are named by
/// the second tuple field. Content is reached through the `fixture/` mirror
/// mapping because the torrent hosts are `.invalid` names.
fn torrents_manifest(specs: &[(&BuiltTorrent, &str)]) -> Value {
    let mut torrents = serde_json::Map::new();
    let mut raw_kv = serde_json::Map::new();
    for (torrent, listing) in specs {
        for url in torrent.origins() {
            let nsfid = nsfid_from_url(&url).expect("nsfid of a torrent file URL");
            raw_kv.insert(nsfid, json!(torrent.hash));
        }
        torrents.insert(
            torrent.hash.clone(),
            json!({
                "delivery": {
                    "url": [format!("${{PROVIDER_URL}}/fixtures/{listing}.torrent")],
                    "magnetic": format!("magnet:?xt=urn:btih:{}&dn={listing}", torrent.hash)
                }
            }),
        );
    }
    json!({
        "filetype": "nscl",
        "namespace": NAMESPACE,
        "revision": 1,
        "generatedBy": "nodestone-test",
        "generateDate": "2026-01-01T00:00:00Z",
        "nsci": { "raw_kv": raw_kv },
        "assets": { "torrents": torrents },
        "web_seed_mirrors": {
            "fixture.invalid": [
                { "from": "fixture/", "to": ["${PROVIDER_URL}/mirror-x"] }
            ]
        }
    })
}

/// Settings that keep the daemon off every public network.
fn quiet_settings() -> Value {
    json!({
        "network": {
            "dht": false,
            "lsd": false,
            "peers_enabled": false,
            "trackers_enabled": false,
            "web_seeds_enabled": true
        }
    })
}

// ---------------------------------------------------------------------------
// Daemon process and RPC client
// ---------------------------------------------------------------------------

struct RunningDaemon {
    child: Child,
    root: TempDir,
    data_dir: PathBuf,
    download_dir: PathBuf,
    server: TestServer,
    port: u16,
    token: String,
}

impl RunningDaemon {
    /// Starts the daemon binary against the test provider and waits until it
    /// reports a ready client. `setup` registers provider routes before the
    /// daemon can ask for them.
    fn start(
        name: &str,
        manifest: Value,
        ephemeral: bool,
        settings: Value,
        setup: impl FnOnce(&TestServer),
    ) -> Self {
        let root = TempDir::new(name);
        let data_dir = root.path().join("data");
        let cache_dir = root.path().join("cache");
        let download_dir = root.path().join("downloads");
        fs::create_dir_all(&data_dir).expect("data dir");
        fs::create_dir_all(&download_dir).expect("download dir");

        let server = TestServer::start();
        setup(&server);
        let base = server.base();
        let mut manifest = manifest;
        fill_manifest_urls(&mut manifest, &base);
        let revision = manifest["revision"].as_u64().unwrap_or(1);
        let mut public_key = None;
        publish_manifest(&server, NAMESPACE, revision, &manifest, &mut public_key);

        let provider = root.path().join("providers.json");
        let provider_json = json!({
            "providers": [{
                "namespace": NAMESPACE,
                "urls": [base],
                "keys": [public_key.expect("manifest published")],
                "allow_legacy_signatures": false
            }]
        });
        fs::write(
            &provider,
            serde_json::to_vec_pretty(&provider_json).expect("provider JSON"),
        )
        .expect("write provider config");
        fs::write(
            data_dir.join("settings.json"),
            serde_json::to_vec_pretty(&settings).expect("settings JSON"),
        )
        .expect("write settings");

        let mut args: Vec<OsString> = vec![
            "--provider-config".into(),
            provider.into_os_string(),
            "--cache-dir".into(),
            cache_dir.into_os_string(),
            "--download-dir".into(),
            download_dir.clone().into_os_string(),
            "--state-file".into(),
            root.path().join("state.json").into_os_string(),
            "--proxy".into(),
            "disabled".into(),
            "--quiet".into(),
            "daemon".into(),
            "--refresh-interval".into(),
            "1".into(),
        ];
        if ephemeral {
            args.push("--ephemeral".into());
        }
        let child = Command::new(env!("CARGO_BIN_EXE_nodestone"))
            .env("NODESTONE_DATA_DIR", &data_dir)
            .env_remove("NODESTONE_PROVIDER_CONFIG")
            .args(args)
            .spawn()
            .expect("spawn nodestone daemon");

        let daemon_file = wait_for_daemon_file(&data_dir);
        let daemon = Self {
            child,
            root,
            data_dir,
            download_dir,
            server,
            port: daemon_file.port,
            token: daemon_file.token,
        };
        daemon.wait_ready();
        daemon
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Ok(hello) = self.rpc("hello", json!({})) {
                if hello["state"] == "ready" {
                    return;
                }
            }
            assert!(
                Instant::now() < deadline,
                "daemon never became ready (rpc port {})",
                self.port
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn rpc(&self, method: &str, params: Value) -> Result<Value, Value> {
        self.rpc_as(None, method, params)
    }

    fn rpc_as(&self, client: Option<&str>, method: &str, params: Value) -> Result<Value, Value> {
        let body = json!({"id": 1, "method": method, "params": params}).to_string();
        let reply = http_post(self.port, "/api/rpc", Some(&self.token), client, &body);
        expect_rpc(reply)
    }

    /// Polls `manifest.list` until the daemon holds a manifest.
    fn wait_manifest(&self) {
        let deadline = Instant::now() + WAIT;
        loop {
            let manifest = self
                .rpc("manifest.list", json!({"refresh": false}))
                .expect("manifest.list");
            if manifest["revision"].as_i64().unwrap_or(-1) >= 1 {
                return;
            }
            assert!(Instant::now() < deadline, "manifest was never listed");
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Polls `task.get` until the task reaches a terminal status.
    fn wait_task(&self, id: u64) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let task = self.rpc("task.get", json!({"id": id})).expect("task.get");
            if task["status"] == "done"
                || task["status"] == "failed"
                || task["status"] == "cancelled"
            {
                return task;
            }
            assert!(
                Instant::now() < deadline,
                "task {id} never finished: {task}"
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits for a terminal task state, but only for `limit`.
    fn wait_task_within(&self, id: u64, limit: Duration) -> Value {
        let deadline = Instant::now() + limit;
        loop {
            let task = self.rpc("task.get", json!({"id": id})).expect("task.get");
            if task["status"] == "done"
                || task["status"] == "failed"
                || task["status"] == "cancelled"
            {
                return task;
            }
            assert!(
                Instant::now() < deadline,
                "task {id} did not stop within {limit:?}: {task}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn seeds(&self) -> Vec<Value> {
        self.rpc("seed.list", json!({})).expect("seed.list")["seeds"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn seed_of(&self, hash: &str) -> Option<Value> {
        self.seeds()
            .into_iter()
            .find(|seed| seed["status"]["torrenthash"] == hash)
    }

    /// Polls `seed.list` until `hash` is seeded in a settled state.
    fn wait_seeded(&self, hash: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(seed) = self.seed_of(hash) {
                if seed_settled(&seed) {
                    return seed;
                }
            }
            assert!(
                Instant::now() < deadline,
                "seed {hash} never settled: {:?}",
                self.seeds()
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_no_seeds(&self) {
        let deadline = Instant::now() + WAIT;
        loop {
            let seeds = self.seeds();
            if seeds.is_empty() {
                return;
            }
            assert!(Instant::now() < deadline, "seeds never drained: {seeds:?}");
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn catalog_entry(&self, hash: &str) -> Option<Value> {
        self.rpc("catalog.list", json!({})).expect("catalog.list")["catalog"]
            .as_array()?
            .iter()
            .find(|entry| entry["hash"] == hash)
            .cloned()
    }

    fn wait_gone(&self, path: &Path) {
        let deadline = Instant::now() + WAIT;
        while path.exists() {
            assert!(Instant::now() < deadline, "{} still exists", path.display());
            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        // The daemon may already have exited (a test shut it down, or it was
        // an ephemeral one), so a refused connection here is expected.
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", self.port)) {
            let body = json!({"id": 1, "method": "shutdown", "params": {}}).to_string();
            let request = format!(
                "POST /api/rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nAuthorization: Bearer {}\r\n\r\n{body}",
                self.port,
                body.len(),
                self.token
            );
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = stream.write_all(request.as_bytes());
            let mut sink = [0u8; 1024];
            let _ = stream.read(&mut sink);
        }
        let deadline = Instant::now() + WAIT;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(100));
                }
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
        let _ = fs::remove_dir_all(self.root.path());
    }
}

/// Waits until `check` is true, failing with `label` after the deadline.
fn wait_until(label: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    loop {
        if check() {
            return;
        }
        assert!(Instant::now() < deadline, "{label} never happened");
        thread::sleep(Duration::from_millis(100));
    }
}

/// A seed whose state stopped changing (complete, no peers attached).
fn seed_settled(seed: &Value) -> bool {
    seed["status"]["state"] == "finished" || seed["status"]["state"] == "seeding"
}

struct DaemonJson {
    port: u16,
    token: String,
}

/// Waits for `<data_dir>/run/daemon.json`, the daemon's discovery file.
fn wait_for_daemon_file(data_dir: &Path) -> DaemonJson {
    let path = data_dir.join("run").join("daemon.json");
    let deadline = Instant::now() + WAIT;
    loop {
        if let Ok(bytes) = fs::read(&path) {
            if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                return DaemonJson {
                    port: value["port"].as_u64().expect("daemon.json port") as u16,
                    token: value["token"]
                        .as_str()
                        .expect("daemon.json token")
                        .to_string(),
                };
            }
        }
        assert!(
            Instant::now() < deadline,
            "daemon.json never appeared at {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// Raw HTTP POST to one daemon endpoint. Returns `(status, body)`.
fn http_post(
    port: u16,
    path: &str,
    token: Option<&str>,
    client: Option<&str>,
    body: &str,
) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .unwrap_or_else(|error| panic!("connect daemon: {error}"));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(client) = client {
        request.push_str(&format!("X-NodeStone-Client: {client}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream
        .write_all(request.as_bytes())
        .expect("write rpc request");
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    parse_http_response(&response)
}

/// Raw HTTP GET to one daemon endpoint. Returns `(status, body)`.
fn http_get(port: u16, path: &str, token: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .unwrap_or_else(|error| panic!("connect daemon: {error}"));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).expect("write request");
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    parse_http_response(&response)
}

fn expect_rpc((status, body): (u16, String)) -> Result<Value, Value> {
    let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(value);
    }
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(error.clone());
    }
    Ok(value["result"].clone())
}

fn parse_http_response(response: &[u8]) -> (u16, String) {
    let text = String::from_utf8_lossy(response).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    (status, body.to_string())
}

/// Fills `${PROVIDER_URL}` placeholders that the manifest builder left in.
fn fill_manifest_urls(manifest: &mut Value, base: &str) {
    let text = manifest.to_string().replace("${PROVIDER_URL}", base);
    *manifest = serde_json::from_str(&text).expect("manifest with provider URLs");
}

// ---------------------------------------------------------------------------
// SSE reader
// ---------------------------------------------------------------------------

struct SseClient {
    stream: TcpStream,
    buffer: String,
    headers_skipped: bool,
}

impl SseClient {
    /// Opens `GET /api/events`. `since` replays the bus ring from that seq.
    fn open(port: u16, token: &str, client: &str, since: u64) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect events stream");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let request = format!(
            "GET /api/events?since={since}&token={token}&client={client} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .expect("write events request");
        Self {
            stream,
            buffer: String::new(),
            headers_skipped: false,
        }
    }

    /// Reads until a complete SSE event is buffered.
    fn next_event(&mut self, deadline: Instant) -> Option<(String, Value)> {
        loop {
            if let Some(event) = self.take_event() {
                return Some(event);
            }
            if Instant::now() >= deadline {
                return None;
            }
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => return None,
                Ok(read) => self
                    .buffer
                    .push_str(&String::from_utf8_lossy(&chunk[..read])),
                Err(_) => continue,
            }
        }
    }

    fn take_event(&mut self) -> Option<(String, Value)> {
        if !self.headers_skipped {
            let end = self.buffer.find("\r\n\r\n")?;
            self.buffer.drain(..end + 4);
            self.headers_skipped = true;
        }
        // Events end with a blank line.
        let split = self.buffer.find("\n\n")?;
        let block = self.buffer[..split].to_string();
        self.buffer.drain(..split + 2);
        let mut name = String::new();
        let mut data = String::new();
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("event:") {
                name = value.trim().to_string();
            } else if let Some(value) = line.strip_prefix("data:") {
                data.push_str(value.trim());
            }
        }
        if name.is_empty() && data.is_empty() {
            // Keep-alive comment; keep reading.
            return self.take_event();
        }
        Some((name, serde_json::from_str(&data).unwrap_or(Value::Null)))
    }

    /// Collects events until `wanted` is true or the deadline passes.
    fn collect_until(
        &mut self,
        deadline: Instant,
        mut wanted: impl FnMut(&str, &Value) -> bool,
    ) -> Vec<(String, Value)> {
        let mut events = Vec::new();
        while let Some((name, data)) = self.next_event(deadline) {
            let done = wanted(&name, &data);
            events.push((name, data));
            if done {
                break;
            }
        }
        events
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn daemon_downloads_direct_file_and_shuts_down() {
    let payload = b"daemon direct payload".to_vec();
    let fixture = direct_fixture(payload.clone(), "world.bin");
    let served = payload.clone();
    let mut daemon = RunningDaemon::start(
        "direct",
        fixture.manifest.clone(),
        false,
        quiet_settings(),
        move |server| {
            server.route("/files/world.bin", Route::ok(served));
        },
    );
    daemon.wait_manifest();

    // Subscribe before submitting so the whole task lifecycle is replayed.
    let mut events = SseClient::open(daemon.port, &daemon.token, "watcher", 0);
    let submitted = daemon
        .rpc(
            "task.submit",
            json!({"kind": "download", "params": {"hash": fixture.hash}}),
        )
        .expect("task.submit");
    let id = submitted["id"].as_u64().expect("task id");
    assert_eq!(submitted["merged"], false, "first submit: {submitted}");
    let task = daemon.wait_task(id);
    assert_eq!(task["status"], "done", "download task failed: {task}");
    assert_eq!(task["result"]["ok"], 1, "result: {}", task["result"]);
    assert_eq!(task["result"]["failed"], 0, "result: {}", task["result"]);

    let downloaded = daemon.download_dir.join(fixture.file_name);
    assert_eq!(
        fs::read(&downloaded).expect("downloaded file"),
        fixture.payload,
        "downloaded bytes differ"
    );

    // The catalog records the download.
    let entry = daemon
        .catalog_entry(&fixture.hash)
        .unwrap_or_else(|| panic!("catalog has no entry for the download"));
    assert_eq!(entry["source"], "download");
    assert_eq!(entry["present"], true);

    // The SSE stream carried the task lifecycle and the manifest update.
    let events = events.collect_until(Instant::now() + WAIT, |name, data| {
        name == "task.finished" && data["id"].as_u64() == Some(id)
    });
    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
    assert!(names.contains(&"task.queued"), "events: {names:?}");
    assert!(names.contains(&"task.running"), "events: {names:?}");
    assert!(names.contains(&"task.finished"), "events: {names:?}");
    assert!(names.contains(&"manifest.updated"), "events: {names:?}");
    let finished = events
        .iter()
        .find(|(name, _)| name == "task.finished")
        .expect("task.finished event");
    assert_eq!(finished.1["status"], "done", "event: {}", finished.1);

    // Shutdown removes the discovery file and exits the process.
    let stop = daemon.rpc("shutdown", json!({})).expect("shutdown");
    assert_eq!(stop["stopping"], true);
    let json_path = daemon.data_dir.join("run").join("daemon.json");
    daemon.wait_gone(&json_path);
    let deadline = Instant::now() + WAIT;
    loop {
        match daemon.child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
            other => panic!("daemon did not exit after shutdown: {other:?}"),
        }
    }
}

#[test]
fn task_cancel_marks_task_cancelled() {
    let alpha = b"alpha payload for the cancel test".to_vec();
    let torrent = build_v2_torrent(
        "minecraft-1.0-release",
        &[TorrentFile {
            segments: vec!["fixture.invalid", "fixture", "alpha.txt"],
            content: alpha.clone(),
        }],
    );
    let manifest = torrents_manifest(&[(&torrent, "minecraft-1.0-release")]);
    let torrent_bytes = torrent.bytes.clone();
    let served = alpha.clone();
    let daemon = RunningDaemon::start("cancel", manifest, false, quiet_settings(), move |server| {
        server.route(
            "/fixtures/minecraft-1.0-release.torrent",
            Route::ok(torrent_bytes),
        );
        server.route("/mirror-x/alpha.txt", Route::slow(served));
    });
    daemon.wait_manifest();

    let submitted = daemon
        .rpc(
            "task.submit",
            json!({"kind": "download", "params": {"hash": torrent.hash}}),
        )
        .expect("task.submit");
    let id = submitted["id"].as_u64().expect("task id");
    // Wait until the task is running and the provider served the web seed.
    wait_until("the download started", || {
        let task = daemon.rpc("task.get", json!({"id": id})).expect("task.get");
        task["status"] == "running" && daemon.server.saw_prefix("/mirror-x/")
    });

    let cancelled = daemon
        .rpc("task.cancel", json!({"id": id}))
        .expect("task.cancel");
    assert_eq!(cancelled["cancelling"], true, "cancel: {cancelled}");
    let task = daemon.wait_task(id);
    assert_eq!(task["status"], "cancelled", "task after cancel: {task}");
    assert!(
        task["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "cancelled task has no error message: {task}"
    );

    // The cancelled download never reached the catalog as a complete file.
    let entry = daemon.catalog_entry(&torrent.hash);
    assert!(
        entry
            .as_ref()
            .and_then(|entry| entry["present"].as_bool())
            .is_none_or(|present| !present),
        "cancelled download was recorded as present: {entry:?}"
    );
}

#[test]
fn cancel_stops_a_slow_direct_file_download() {
    let payload = vec![b'd'; 4096];
    let fixture = direct_fixture(payload.clone(), "slow-direct.bin");
    let served = payload.clone();
    let daemon = RunningDaemon::start(
        "direct-cancel",
        fixture.manifest.clone(),
        false,
        quiet_settings(),
        move |server| {
            server.route("/files/slow-direct.bin", Route::slow(served));
        },
    );
    daemon.wait_manifest();

    let submitted = daemon
        .rpc(
            "task.submit",
            json!({"kind": "download", "params": {"hash": fixture.hash}}),
        )
        .expect("task.submit");
    let id = submitted["id"].as_u64().expect("task id");

    // The direct file is fetched inside the task, so wait until the provider
    // actually serves the body before cancelling.
    wait_until("the direct download started", || {
        let task = daemon.rpc("task.get", json!({"id": id})).expect("task.get");
        task["status"] == "running" && daemon.server.saw_prefix("/files/slow-direct.bin")
    });

    let started = Instant::now();
    let cancelled = daemon
        .rpc("task.cancel", json!({"id": id}))
        .expect("task.cancel");
    assert_eq!(cancelled["cancelling"], true, "cancel: {cancelled}");
    let task = daemon.wait_task_within(id, Duration::from_secs(5));
    assert_eq!(task["status"], "cancelled", "task after cancel: {task}");
    assert!(
        task["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "cancelled task has no error message: {task}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "cancel took {:?}",
        started.elapsed()
    );

    // Neither the final file nor the partial download survive.
    let destination = daemon.download_dir.join(fixture.file_name);
    assert!(
        !destination.exists(),
        "cancelled download left {}",
        destination.display()
    );
    let part = daemon
        .download_dir
        .join(format!(".{}.part", fixture.file_name));
    assert!(!part.exists(), "cancelled download left {}", part.display());

    let entry = daemon.catalog_entry(&fixture.hash);
    assert!(
        entry
            .as_ref()
            .and_then(|entry| entry["present"].as_bool())
            .is_none_or(|present| !present),
        "cancelled download was recorded as present: {entry:?}"
    );
}

#[test]
fn client_disconnect_cancels_a_slow_direct_file_download() {
    let payload = vec![b'c'; 4096];
    let fixture = direct_fixture(payload.clone(), "owner-direct.bin");
    let served = payload.clone();
    let daemon = RunningDaemon::start(
        "direct-disconnect",
        fixture.manifest.clone(),
        false,
        quiet_settings(),
        move |server| {
            server.route("/files/owner-direct.bin", Route::slow(served));
        },
    );
    daemon.wait_manifest();

    let events = SseClient::open(daemon.port, &daemon.token, "owner", 0);
    let submitted = daemon
        .rpc_as(
            Some("owner"),
            "task.submit",
            json!({"kind": "download", "params": {"hash": fixture.hash}}),
        )
        .expect("task.submit");
    let id = submitted["id"].as_u64().expect("task id");

    wait_until("the owned direct download started", || {
        let task = daemon.rpc("task.get", json!({"id": id})).expect("task.get");
        task["status"] == "running" && daemon.server.saw_prefix("/files/owner-direct.bin")
    });

    let started = Instant::now();
    drop(events);
    let task = daemon.wait_task_within(id, Duration::from_secs(5));
    assert_eq!(task["status"], "cancelled", "task after disconnect: {task}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "disconnect cancel took {:?}",
        started.elapsed()
    );
    let destination = daemon.download_dir.join(fixture.file_name);
    assert!(
        !destination.exists(),
        "cancelled download left {}",
        destination.display()
    );
}

#[test]
fn client_disconnect_cancels_owned_tasks() {
    let owned = build_v2_torrent(
        "minecraft-1.0-release",
        &[TorrentFile {
            segments: vec!["fixture.invalid", "fixture", "owned.txt"],
            content: b"owned slow payload".to_vec(),
        }],
    );
    let other = build_v2_torrent(
        "minecraft-1.1-release",
        &[TorrentFile {
            segments: vec!["fixture.invalid", "fixture", "other.txt"],
            content: b"other slow payload".to_vec(),
        }],
    );
    let manifest = torrents_manifest(&[
        (&owned, "minecraft-1.0-release"),
        (&other, "minecraft-1.1-release"),
    ]);
    let owned_bytes = owned.bytes.clone();
    let other_bytes = other.bytes.clone();
    let daemon = RunningDaemon::start(
        "disconnect",
        manifest,
        false,
        quiet_settings(),
        move |server| {
            server.route(
                "/fixtures/minecraft-1.0-release.torrent",
                Route::ok(owned_bytes),
            );
            server.route(
                "/fixtures/minecraft-1.1-release.torrent",
                Route::ok(other_bytes),
            );
            server.route(
                "/mirror-x/owned.txt",
                Route::slow(b"owned slow payload".to_vec()),
            );
            server.route(
                "/mirror-x/other.txt",
                Route::slow(b"other slow payload".to_vec()),
            );
        },
    );
    daemon.wait_manifest();

    // "owner" holds an SSE subscription; the other download has no client.
    let events = SseClient::open(daemon.port, &daemon.token, "owner", 0);
    let owned_task = daemon
        .rpc_as(
            Some("owner"),
            "task.submit",
            json!({"kind": "download", "params": {"hash": owned.hash}}),
        )
        .expect("task.submit owned");
    let owned_id = owned_task["id"].as_u64().expect("owned task id");
    assert_eq!(owned_task["merged"], false);

    let other_task = daemon
        .rpc(
            "task.submit",
            json!({"kind": "download", "params": {"hash": other.hash}}),
        )
        .expect("task.submit other");
    let other_id = other_task["id"].as_u64().expect("other task id");

    // Both tasks must be running before the subscription goes away.
    wait_until("both downloads are running", || {
        let owned_info = daemon
            .rpc("task.get", json!({"id": owned_id}))
            .expect("task.get owned");
        let other_info = daemon
            .rpc("task.get", json!({"id": other_id}))
            .expect("task.get other");
        owned_info["status"] == "running" && other_info["status"] == "running"
    });

    drop(events);
    let owned_after = daemon.wait_task(owned_id);
    assert_eq!(
        owned_after["status"], "cancelled",
        "owned task after disconnect: {owned_after}"
    );

    // The task without a client keeps running.
    let other_after = daemon
        .rpc("task.get", json!({"id": other_id}))
        .expect("task.get other");
    assert_eq!(
        other_after["status"], "running",
        "unowned task was cancelled too: {other_after}"
    );
    let _ = daemon.rpc("task.cancel", json!({"id": other_id}));
    let _ = daemon.wait_task(other_id);
}

#[test]
fn duplicate_download_submit_merges_into_the_active_task() {
    let torrent = build_v2_torrent(
        "minecraft-1.0-release",
        &[TorrentFile {
            segments: vec!["fixture.invalid", "fixture", "merge.txt"],
            content: b"merge payload".to_vec(),
        }],
    );
    let manifest = torrents_manifest(&[(&torrent, "minecraft-1.0-release")]);
    let torrent_bytes = torrent.bytes.clone();
    let daemon = RunningDaemon::start("merge", manifest, false, quiet_settings(), move |server| {
        server.route(
            "/fixtures/minecraft-1.0-release.torrent",
            Route::ok(torrent_bytes),
        );
        server.route(
            "/mirror-x/merge.txt",
            Route::slow(b"merge payload".to_vec()),
        );
    });
    daemon.wait_manifest();

    let first = daemon
        .rpc(
            "task.submit",
            json!({"kind": "download", "params": {"hash": torrent.hash}}),
        )
        .expect("first submit");
    let second = daemon
        .rpc(
            "task.submit",
            json!({"kind": "download", "params": {"hash": torrent.hash}}),
        )
        .expect("second submit");
    assert_eq!(first["merged"], false, "first submit: {first}");
    assert_eq!(second["merged"], true, "second submit: {second}");
    assert_eq!(second["id"], first["id"], "merged task id differs");

    let tasks = daemon.rpc("task.list", json!({})).expect("task.list");
    let active: Vec<&Value> = tasks
        .as_array()
        .expect("task list")
        .iter()
        .filter(|task| task["status"] == "queued" || task["status"] == "running")
        .collect();
    assert_eq!(active.len(), 1, "active tasks: {active:?}");

    let id = first["id"].as_u64().expect("task id");
    let _ = daemon.rpc("task.cancel", json!({"id": id}));
    let _ = daemon.wait_task(id);
}

#[test]
fn seeded_torrent_serves_from_mirrors() {
    let alpha = b"alpha payload for the mirror".to_vec();
    let beta = b"beta payload, a bit longer than alpha".to_vec();
    let torrent = build_v2_torrent(
        "minecraft-1.0-release",
        &[
            TorrentFile {
                segments: vec!["fixture.invalid", "fixture", "alpha.txt"],
                content: alpha.clone(),
            },
            TorrentFile {
                segments: vec!["fixture.invalid", "fixture", "beta.txt"],
                content: beta.clone(),
            },
        ],
    );
    let manifest = torrents_manifest(&[(&torrent, "minecraft-1.0-release")]);
    let torrent_bytes = torrent.bytes.clone();
    let alpha_served = alpha.clone();
    let beta_served = beta.clone();
    let daemon = RunningDaemon::start("seed", manifest, false, quiet_settings(), move |server| {
        server.route(
            "/fixtures/minecraft-1.0-release.torrent",
            Route::ok(torrent_bytes),
        );
        server.route("/mirror-x/alpha.txt", Route::ok(alpha_served));
        server.route("/mirror-x/beta.txt", Route::ok(beta_served));
    });
    daemon.wait_manifest();

    // seed.add submits the download itself when the files are not here yet.
    let added = daemon
        .rpc("seed.add", json!({"name_or_hash": "minecraft-1.0-release"}))
        .expect("seed.add");
    assert_eq!(added["state"], "downloading", "seed.add: {added}");
    let task_id = added["task"].as_u64().expect("seed.add task id");
    let task = daemon.wait_task(task_id);
    assert_eq!(task["status"], "done", "torrent download failed: {task}");

    let seed = daemon.wait_seeded(&torrent.hash);
    assert_eq!(seed["source"], "seed", "seed view: {seed}");
    assert_eq!(
        seed["status"]["total_size"].as_i64(),
        Some(torrent.payload_bytes),
        "seed size: {seed}"
    );
    assert_eq!(
        seed["status"]["total_done"].as_i64(),
        Some(torrent.payload_bytes),
        "seed progress: {seed}"
    );

    // The files came through the mirror mapping into download_dir/<host>/...
    assert_eq!(
        fs::read(
            daemon
                .download_dir
                .join("fixture.invalid/fixture/alpha.txt")
        )
        .expect("alpha file"),
        alpha
    );
    assert_eq!(
        fs::read(daemon.download_dir.join("fixture.invalid/fixture/beta.txt")).expect("beta file"),
        beta
    );
    assert!(
        daemon.server.saw_prefix("/mirror-x/"),
        "mirror was never used: {:?}",
        daemon.server.requests()
    );

    // seed.remove drops the seed.
    let removed = daemon
        .rpc("seed.remove", json!({"hash": torrent.hash}))
        .expect("seed.remove");
    assert_eq!(removed["hash"], torrent.hash.as_str());
    daemon.wait_no_seeds();

    // Unknown names are reported as not_found.
    let missing = daemon
        .rpc("seed.add", json!({"name_or_hash": "no-such-torrent"}))
        .expect_err("seed.add of an unknown name");
    assert_eq!(missing["code"], "not_found", "error: {missing}");
}

#[test]
fn ephemeral_daemon_exits_when_idle() {
    let fixture = direct_fixture(b"ephemeral payload".to_vec(), "ephemeral.bin");
    let mut daemon = RunningDaemon::start(
        "ephemeral",
        fixture.manifest,
        true,
        quiet_settings(),
        |server| {
            server.route(
                "/files/ephemeral.bin",
                Route::ok(b"ephemeral payload".to_vec()),
            );
        },
    );
    let json_path = daemon.data_dir.join("run").join("daemon.json");

    // While the subscription is held the daemon keeps running.
    let events = SseClient::open(daemon.port, &daemon.token, "holder", 0);
    thread::sleep(Duration::from_secs(12));
    let hello = daemon
        .rpc("hello", json!({}))
        .expect("hello while subscribed");
    assert_eq!(hello["state"], "ready", "daemon left while subscribed");
    assert!(json_path.is_file(), "daemon.json disappeared early");

    drop(events);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match daemon.child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(200)),
            other => panic!("ephemeral daemon did not exit: {other:?}"),
        }
    }
    assert!(
        !json_path.exists(),
        "daemon.json was left behind: {}",
        json_path.display()
    );
}

#[test]
fn auto_seed_rotates_window_and_deletes_evicted_files() {
    const OLD: &[u8] = b"old release payload";
    const NEW: &[u8] = b"new release payload, slightly bigger";
    let old = build_v2_torrent(
        "minecraft-1.0-release",
        &[TorrentFile {
            segments: vec!["fixture.invalid", "fixture", "old.txt"],
            content: OLD.to_vec(),
        }],
    );
    let new = build_v2_torrent(
        "minecraft-2.0-release",
        &[TorrentFile {
            segments: vec!["fixture.invalid", "fixture", "new.txt"],
            content: NEW.to_vec(),
        }],
    );
    // The window fits exactly one torrent, so the newest one evicts the other.
    let cap = new.payload_bytes;
    let mut settings = quiet_settings();
    settings["auto_seed"] = json!({
        "presets": {
            "default": {
                "namespace": NAMESPACE,
                "stable_only": true,
                "max_total_bytes": cap,
                "auto_download": true,
                "auto_delete": true
            }
        },
        "active": ["default"]
    });

    // Revision 1 carries only 1.0; revision 2 adds 2.0 and evicts 1.0.
    let manifest = torrents_manifest(&[(&old, "minecraft-1.0-release")]);
    let old_bytes = old.bytes.clone();
    let new_bytes = new.bytes.clone();
    let old_served = OLD.to_vec();
    let new_served = NEW.to_vec();
    let daemon = RunningDaemon::start("autoseed", manifest, false, settings, move |server| {
        server.route(
            "/fixtures/minecraft-1.0-release.torrent",
            Route::ok(old_bytes),
        );
        server.route(
            "/fixtures/minecraft-2.0-release.torrent",
            Route::ok(new_bytes),
        );
        server.route("/mirror-x/old.txt", Route::ok(old_served));
        server.route("/mirror-x/new.txt", Route::ok(new_served));
    });
    daemon.wait_manifest();

    let old_seed = daemon.wait_seeded(&old.hash);
    assert_eq!(
        old_seed["source"], "auto-seed:default",
        "auto-seeded view: {old_seed}"
    );
    let old_file = daemon.download_dir.join("fixture.invalid/fixture/old.txt");
    assert_eq!(fs::read(&old_file).expect("old release file"), OLD);

    // Publish revision 2 with both torrents and trigger a refresh.
    let mut next = torrents_manifest(&[
        (&old, "minecraft-1.0-release"),
        (&new, "minecraft-2.0-release"),
    ]);
    next["revision"] = json!(2);
    fill_manifest_urls(&mut next, &daemon.server.base());
    let mut public_key = None;
    publish_manifest(&daemon.server, NAMESPACE, 2, &next, &mut public_key);
    let listed = daemon
        .rpc("manifest.list", json!({"refresh": true}))
        .expect("manifest refresh");
    assert_eq!(listed["revision"].as_i64(), Some(2), "manifest: {listed}");
    daemon
        .rpc("autoseed.evaluate", json!({}))
        .expect("autoseed.evaluate");

    // 2.0 comes in and is seeded.
    let new_seed = daemon.wait_seeded(&new.hash);
    assert_eq!(
        new_seed["source"], "auto-seed:default",
        "auto-seeded view: {new_seed}"
    );
    // ... and 1.0 leaves the seed set, the disk and the catalog.
    wait_until("1.0 left the seed set", || {
        daemon.seed_of(&old.hash).is_none()
    });
    wait_until("1.0 files were deleted", || !old_file.exists());
    wait_until("1.0 is marked absent in the catalog", || {
        daemon
            .catalog_entry(&old.hash)
            .and_then(|entry| entry["present"].as_bool())
            == Some(false)
    });
    let entry = daemon
        .catalog_entry(&old.hash)
        .expect("catalog entry of the evicted torrent");
    assert_eq!(entry["source"], "auto-seed", "catalog entry: {entry}");
    assert!(
        fs::read(daemon.download_dir.join("fixture.invalid/fixture/new.txt")).is_ok(),
        "the kept release must stay on disk"
    );
}

#[test]
fn unauthorized_requests_are_rejected() {
    let fixture = direct_fixture(b"auth payload".to_vec(), "auth.bin");
    let daemon = RunningDaemon::start("auth", fixture.manifest, false, quiet_settings(), |_| {});
    let body = json!({"id": 1, "method": "hello", "params": {}}).to_string();

    let (status, text) = http_post(daemon.port, "/api/rpc", None, None, &body);
    assert_eq!(status, 401, "missing token: {text}");
    let error: Value = serde_json::from_str(&text).expect("401 body is JSON");
    assert_eq!(error["error"]["code"], "unauthorized", "body: {text}");

    let (status, text) = http_post(daemon.port, "/api/rpc", Some("wrong-token"), None, &body);
    assert_eq!(status, 401, "wrong token: {text}");
    let error: Value = serde_json::from_str(&text).expect("401 body is JSON");
    assert_eq!(error["error"]["code"], "unauthorized", "body: {text}");

    let (status, text) = http_get(daemon.port, "/api/snapshot", None);
    assert_eq!(status, 401, "snapshot without token: {text}");
    let error: Value = serde_json::from_str(&text).expect("401 body is JSON");
    assert_eq!(error["error"]["code"], "unauthorized", "body: {text}");

    // The same endpoints answer with the token from daemon.json.
    let (status, text) = http_get(daemon.port, "/api/snapshot", Some(&daemon.token));
    assert_eq!(status, 200, "snapshot with token: {text}");
    let snapshot: Value = serde_json::from_str(&text).expect("snapshot JSON");
    assert_eq!(snapshot["daemon"]["state"], "ready", "snapshot: {snapshot}");
}

#[test]
fn concurrent_downloads_sharing_a_torrent_both_finish() {
    // Two releases share a file. The manifest maps the shared URL to the
    // newer torrent, so downloading the older release also adds the newer
    // torrent to the engine. Regression point: with both tasks running at
    // once on the one SDK client, the second add failed with "duplicate
    // torrent" and the shared target file was written concurrently.
    let shared = b"shared payload across releases".to_vec();
    let extra = b"extra payload only in the newer release".to_vec();
    let old = build_v2_torrent(
        "mc-1.0",
        &[TorrentFile {
            segments: vec!["fixture.invalid", "fixture", "shared.txt"],
            content: shared.clone(),
        }],
    );
    let new = build_v2_torrent(
        "mc-1.1",
        &[
            TorrentFile {
                segments: vec!["fixture.invalid", "fixture", "shared.txt"],
                content: shared.clone(),
            },
            TorrentFile {
                segments: vec!["fixture.invalid", "fixture", "extra.txt"],
                content: extra.clone(),
            },
        ],
    );
    let manifest = torrents_manifest(&[(&old, "mc-1.0"), (&new, "mc-1.1")]);
    // The shared URL resolves to the newer torrent, the regression condition.
    let shared_nsfid = nsfid_from_url("http://fixture.invalid/fixture/shared.txt")
        .expect("nsfid of the shared file URL");
    assert_eq!(
        manifest["nsci"]["raw_kv"].get(&shared_nsfid),
        Some(&json!(new.hash)),
        "manifest fixture maps the shared file to the newer torrent: {manifest}"
    );

    let old_torrent = old.bytes.clone();
    let new_torrent = new.bytes.clone();
    let shared_served = shared.clone();
    let extra_served = extra.clone();
    let daemon = RunningDaemon::start(
        "concurrent",
        manifest,
        false,
        quiet_settings(),
        move |server| {
            server.route("/fixtures/mc-1.0.torrent", Route::ok(old_torrent));
            server.route("/fixtures/mc-1.1.torrent", Route::ok(new_torrent));
            // Hold the payload long enough that the second task reaches the
            // engine while the first one still has the torrent loaded.
            server.route(
                "/mirror-x/shared.txt",
                Route::delayed(shared_served, Duration::from_millis(900)),
            );
            server.route("/mirror-x/extra.txt", Route::ok(extra_served));
        },
    );
    daemon.wait_manifest();

    let first = daemon
        .rpc(
            "task.submit",
            json!({"kind": "download", "params": {"hash": old.hash}}),
        )
        .expect("submit older release");
    let second = daemon
        .rpc(
            "task.submit",
            json!({"kind": "download", "params": {"hash": new.hash}}),
        )
        .expect("submit newer release");
    assert_eq!(first["merged"], false, "older submit: {first}");
    assert_eq!(second["merged"], false, "newer submit: {second}");
    assert_ne!(
        first["id"], second["id"],
        "the two releases must run separately"
    );

    let older = daemon.wait_task(first["id"].as_u64().expect("older task id"));
    assert_eq!(older["status"], "done", "older release task: {older}");
    assert_eq!(older["result"]["failed"], 0, "older result: {older}");
    let newer = daemon.wait_task(second["id"].as_u64().expect("newer task id"));
    assert_eq!(newer["status"], "done", "newer release task: {newer}");
    assert_eq!(newer["result"]["failed"], 0, "newer result: {newer}");

    assert_eq!(
        fs::read(
            daemon
                .download_dir
                .join("fixture.invalid/fixture/shared.txt")
        )
        .expect("shared file"),
        shared
    );
    assert_eq!(
        fs::read(
            daemon
                .download_dir
                .join("fixture.invalid/fixture/extra.txt")
        )
        .expect("extra file"),
        extra
    );
}

#[test]
fn download_suspends_and_resumes_an_overlapping_seed() {
    // Two releases share one torrent: the manifest maps the shared file's URL
    // to the "shared-1.0" torrent. Once that torrent is seeded, downloading
    // "mc-2.0" adds the same hash to the engine again, which the engine
    // rejects as a duplicate unless the seed is suspended for the download.
    let shared_content = b"shared file between two releases".to_vec();
    let other_content = b"file only in the newer release".to_vec();
    let shared = build_v2_torrent(
        "shared-1.0",
        &[TorrentFile {
            segments: vec!["fixture.invalid", "fixture", "shared.txt"],
            content: shared_content.clone(),
        }],
    );
    let target = build_v2_torrent(
        "mc-2.0",
        &[
            TorrentFile {
                segments: vec!["fixture.invalid", "fixture", "shared.txt"],
                content: shared_content.clone(),
            },
            TorrentFile {
                segments: vec!["fixture.invalid", "fixture", "b.txt"],
                content: other_content.clone(),
            },
        ],
    );
    let shared_nsfid = nsfid_from_url("http://fixture.invalid/fixture/shared.txt")
        .expect("nsfid of the shared file URL");
    let other_nsfid =
        nsfid_from_url("http://fixture.invalid/fixture/b.txt").expect("nsfid of the other URL");
    let manifest = json!({
        "filetype": "nscl",
        "namespace": NAMESPACE,
        "revision": 1,
        "generatedBy": "nodestone-test",
        "generateDate": "2026-01-01T00:00:00Z",
        // The shared URL resolves to the shared torrent, so downloading
        // mc-2.0 has to load that torrent as well.
        "nsci": { "raw_kv": { shared_nsfid: shared.hash, other_nsfid: target.hash } },
        "assets": {
            "torrents": {
                shared.hash.clone(): {
                    "delivery": {
                        "url": ["${PROVIDER_URL}/fixtures/shared-1.0.torrent"],
                        "magnetic": format!("magnet:?xt=urn:btih:{}&dn=shared-1.0", shared.hash)
                    }
                },
                target.hash.clone(): {
                    "delivery": {
                        "url": ["${PROVIDER_URL}/fixtures/mc-2.0.torrent"],
                        "magnetic": format!("magnet:?xt=urn:btih:{}&dn=mc-2.0", target.hash)
                    }
                }
            }
        },
        "web_seed_mirrors": {
            "fixture.invalid": [
                { "from": "fixture/", "to": ["${PROVIDER_URL}/mirror-x"] }
            ]
        }
    });

    let shared_bytes = shared.bytes.clone();
    let target_bytes = target.bytes.clone();
    let shared_served = shared_content.clone();
    let other_served = other_content.clone();
    let daemon = RunningDaemon::start(
        "suspend",
        manifest,
        false,
        quiet_settings(),
        move |server| {
            server.route("/fixtures/shared-1.0.torrent", Route::ok(shared_bytes));
            server.route("/fixtures/mc-2.0.torrent", Route::ok(target_bytes));
            server.route("/mirror-x/shared.txt", Route::ok(shared_served));
            server.route("/mirror-x/b.txt", Route::ok(other_served));
        },
    );
    daemon.wait_manifest();

    // seed.add downloads the shared torrent itself, then keeps it seeded.
    let added = daemon
        .rpc("seed.add", json!({"name_or_hash": "shared-1.0"}))
        .expect("seed.add");
    let task_id = added["task"].as_u64().expect("seed.add task id");
    let task = daemon.wait_task(task_id);
    assert_eq!(task["status"], "done", "shared torrent download: {task}");
    let seeded = daemon.wait_seeded(&shared.hash);
    assert_eq!(seeded["source"], "seed", "seed view: {seeded}");

    // Downloading mc-2.0 loads the same shared torrent hash again.
    let submitted = daemon
        .rpc(
            "task.submit",
            json!({"kind": "download", "params": {"hash": target.hash}}),
        )
        .expect("submit mc-2.0");
    let id = submitted["id"].as_u64().expect("task id");
    let task = daemon.wait_task(id);
    assert_eq!(task["status"], "done", "mc-2.0 task: {task}");
    assert_eq!(task["result"]["failed"], 0, "mc-2.0 result: {task}");
    assert_eq!(task["result"]["ok"], 2, "mc-2.0 result: {task}");

    assert_eq!(
        fs::read(
            daemon
                .download_dir
                .join("fixture.invalid/fixture/shared.txt")
        )
        .expect("shared file"),
        shared_content
    );
    assert_eq!(
        fs::read(daemon.download_dir.join("fixture.invalid/fixture/b.txt")).expect("b file"),
        other_content
    );

    // The shared torrent is seeded again with its original source.
    let restored = daemon.wait_seeded(&shared.hash);
    assert_eq!(restored["source"], "seed", "restored seed: {restored}");
    let lines: Vec<&str> = task["lines"]
        .as_array()
        .map(|lines| lines.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    assert!(
        lines.iter().any(|line| line.starts_with("resumed seed")),
        "task lines: {lines:?}"
    );
}
