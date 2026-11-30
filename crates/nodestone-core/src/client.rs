//! The safe [`Client`] wrapper: one owning handle over a `NodestoneClient*`.
//!
//! Construction runs [`Config`] through [`sys::nodestone_client_create`]; the
//! handle is destroyed on [`Drop`]. Every method that can fail snapshots the SDK
//! error into an owned [`Error`] and, on success, copies result structs into the
//! owned types in [`crate::types`] before freeing the FFI allocation.

use std::ffi::{c_void, CString};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use nodestone_sys as sys;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::types::{
    BatchOutcome, Delivery, DeliveryKind, FileFailure, FileOutcome, FileRequest, Progress,
    SeedStatus, TorrentFile, TorrentListing, TorrentMeta,
};

/// Owns a `NodestoneClient*`. Not `Sync`; wrap in a mutex if shared.
pub struct Client {
    raw: *mut sys::NodestoneClient,
    download_dir: std::path::PathBuf,
}

impl Client {
    /// Create a client from a [`Config`].
    pub fn open(config: Config) -> Result<Client> {
        let ns = CString::new(config.provider.namespace.clone())
            .map_err(|_| Error::local("provider namespace contains a NUL byte"))?;
        let url_cstrings = config
            .provider
            .urls
            .iter()
            .map(|u| CString::new(u.as_str()))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| Error::local("provider URL contains a NUL byte"))?;
        let key_cstrings = config
            .provider
            .keys
            .iter()
            .map(|k| CString::new(k.as_str()))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| Error::local("provider key contains a NUL byte"))?;
        let url_ptrs: Vec<*const std::os::raw::c_char> =
            url_cstrings.iter().map(|c| c.as_ptr()).collect();
        let key_ptrs: Vec<*const std::os::raw::c_char> =
            key_cstrings.iter().map(|c| c.as_ptr()).collect();

        let provider = sys::NodestoneProvider {
            namespace_id: ns.as_ptr(),
            urls: url_ptrs.as_ptr(),
            url_count: url_ptrs.len(),
            minisign_keys: key_ptrs.as_ptr(),
            key_count: key_ptrs.len(),
        };

        let cache = path_cstring(&config.cache_dir)?;
        let dl = path_cstring(&config.download_dir)?;

        let user_agent = config
            .options
            .user_agent
            .as_deref()
            .map(cstring)
            .transpose()?;
        let client_id = config
            .options
            .client_id
            .as_deref()
            .map(cstring)
            .transpose()?;
        let session = config
            .options
            .session_state_path
            .as_ref()
            .map(|p| path_cstring(p))
            .transpose()?;
        let tracker_cstrings = config
            .options
            .extra_trackers
            .iter()
            .map(|t| CString::new(t.as_str()))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| Error::local("tracker URL contains a NUL byte"))?;
        let tracker_ptrs: Vec<*const std::os::raw::c_char> =
            tracker_cstrings.iter().map(|c| c.as_ptr()).collect();

        // Start from the SDK's own defaults, then override the fields we expose.
        let mut opts: sys::NodestoneOptions = unsafe { std::mem::zeroed() };
        unsafe { sys::nodestone_options_init(&mut opts) };
        opts.enable_dht = tri_state(config.options.enable_dht);
        opts.enable_lsd = tri_state(config.options.enable_lsd);
        opts.max_web_seed_connections = config.options.max_web_seed_connections;
        opts.source_filter = config.options.source_filter.as_abi();
        opts.fail_fast = tri_state(config.options.fail_fast);
        opts.listen_port_start = config.options.listen_port_start;
        opts.listen_port_end = config.options.listen_port_end;
        opts.extra_trackers = if tracker_ptrs.is_empty() {
            ptr::null()
        } else {
            tracker_ptrs.as_ptr()
        };
        opts.extra_tracker_count = tracker_ptrs.len();
        opts.user_agent = user_agent.as_ref().map_or(ptr::null(), |c| c.as_ptr());
        opts.client_id = client_id.as_ref().map_or(ptr::null(), |c| c.as_ptr());
        opts.session_state_path = session.as_ref().map_or(ptr::null(), |c| c.as_ptr());

        let mut err = empty_error();
        let raw = unsafe {
            sys::nodestone_client_create(&provider, cache.as_ptr(), dl.as_ptr(), &opts, &mut err)
        };
        if raw.is_null() {
            return Err(Error::from_sdk(&err));
        }
        Ok(Client {
            raw,
            download_dir: config.download_dir,
        })
    }

    /// The directory files are written into.
    pub fn download_dir(&self) -> &std::path::Path {
        &self.download_dir
    }

    /// Refresh the signed manifest from the provider. Returns the active revision.
    pub fn refresh_manifest(&mut self) -> Result<i64> {
        let mut rev: i64 = 0;
        let mut err = empty_error();
        let rc = unsafe { sys::nodestone_client_refresh_manifest(self.raw, &mut rev, &mut err) };
        check(rc, &err)?;
        Ok(rev)
    }

    /// The revision of the manifest currently held (0 if none).
    pub fn local_revision(&self) -> i64 {
        unsafe { sys::nodestone_client_local_revision(self.raw) }
    }

    /// List every torrent advertised by the verified manifest.
    pub fn list_torrents(&mut self) -> Result<Vec<TorrentListing>> {
        let mut out: sys::NodestoneTorrentListingResult = unsafe { std::mem::zeroed() };
        let mut err = empty_error();
        let rc = unsafe { sys::nodestone_client_list_torrents(self.raw, &mut out, &mut err) };
        check(rc, &err)?;
        let mut listings = Vec::with_capacity(out.count);
        unsafe {
            if !out.torrents.is_null() {
                for i in 0..out.count {
                    let item = &*out.torrents.add(i);
                    listings.push(TorrentListing {
                        torrenthash: s(item.torrenthash),
                        name: s(item.name),
                        delivery_kind: s(item.delivery_kind),
                        torrent_url: opt(item.torrent_url),
                        magnet: opt(item.magnet),
                        total_size: item.total_size,
                    });
                }
            }
            sys::nodestone_torrent_listing_free(&mut out);
        }
        Ok(listings)
    }

    /// Resolve a torrent by its 64-hex v2 info-hash, materializing the `.torrent`.
    pub fn get_torrent(&mut self, torrenthash: &str) -> Result<Delivery> {
        self.get_torrent_inner(torrenthash, None)
    }

    /// Resolve a torrent by hash, writing its `.torrent` to `target_path`.
    pub fn get_torrent_with_target(&mut self, torrenthash: &str, target: &str) -> Result<Delivery> {
        self.get_torrent_inner(torrenthash, Some(target))
    }

    fn get_torrent_inner(&mut self, torrenthash: &str, target: Option<&str>) -> Result<Delivery> {
        let hash_c = cstring(torrenthash)?;
        let target_c = target.map(cstring).transpose()?;
        let mut out: sys::NodestoneDeliveryResult = unsafe { std::mem::zeroed() };
        let mut err = empty_error();
        let rc = unsafe {
            sys::nodestone_client_get_torrent(
                self.raw,
                hash_c.as_ptr(),
                target_c.as_ref().map_or(ptr::null(), |c| c.as_ptr()),
                &mut out,
                &mut err,
            )
        };
        if rc != sys::NS_OK {
            return Err(Error::from_sdk(&err));
        }
        let delivery = unsafe { take_delivery(&mut out) };
        Ok(delivery)
    }

    /// Resolve a torrent from an original file URL (the manifest maps URL → torrent).
    pub fn get_torrent_for_url(&mut self, orig_url: &str) -> Result<Delivery> {
        let url_c = cstring(orig_url)?;
        let mut out: sys::NodestoneDeliveryResult = unsafe { std::mem::zeroed() };
        let mut err = empty_error();
        let rc = unsafe {
            sys::nodestone_client_get_torrent_for_url(self.raw, url_c.as_ptr(), &mut out, &mut err)
        };
        if rc != sys::NS_OK {
            return Err(Error::from_sdk(&err));
        }
        Ok(unsafe { take_delivery(&mut out) })
    }

    /// Download a single file by nsfid or URL. Returns its local path.
    pub fn get_file(&mut self, nsfid_or_url: &str) -> Result<String> {
        let id_c = cstring(nsfid_or_url)?;
        let mut out: *mut std::os::raw::c_char = ptr::null_mut();
        let mut err = empty_error();
        let rc = unsafe {
            sys::nodestone_client_get_file(self.raw, id_c.as_ptr(), ptr::null(), &mut out, &mut err)
        };
        check(rc, &err)?;
        Ok(unsafe { take_string(out) })
    }

    /// Download a batch of files, each with an optional target path.
    pub fn download_files(
        &mut self,
        requests: &[FileRequest],
        progress: Option<&mut dyn FnMut(Progress)>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<BatchOutcome> {
        let ff_requests = requests
            .iter()
            .map(|r| {
                Ok(sys::NodestoneFileRequest {
                    nsfid_or_url: cstring(&r.nsfid_or_url)?.into_raw(),
                    target_path: r
                        .target_path
                        .as_deref()
                        .map(cstring)
                        .transpose()?
                        .map_or(ptr::null(), |c| c.into_raw()),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // run_batch frees the leaked CStrings after the call returns.
        self.run_batch(ff_requests, progress, cancel)
    }

    /// Download a batch of files identified by original URLs.
    pub fn fetch_files(
        &mut self,
        urls: &[String],
        progress: Option<&mut dyn FnMut(Progress)>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<BatchOutcome> {
        let url_cstrings = urls
            .iter()
            .map(|u| cstring(u))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let url_ptrs: Vec<*const std::os::raw::c_char> =
            url_cstrings.iter().map(|c| c.as_ptr()).collect();

        let has_cb = progress.is_some() || cancel.is_some();
        let mut cb_state = ProgressState {
            cb: progress,
            cancel: cancel.clone(),
        };
        let cb: Option<sys::NodestoneProgressCallback> = if has_cb {
            Some(trampoline_progress)
        } else {
            None
        };
        let user = &mut cb_state as *mut ProgressState as *mut c_void;

        let mut out: sys::NodestoneBatchResult = unsafe { std::mem::zeroed() };
        let mut err = empty_error();
        let rc = unsafe {
            sys::nodestone_client_fetch_files(
                self.raw,
                url_ptrs.as_ptr(),
                url_ptrs.len(),
                cb,
                user,
                ptr::null(),
                &mut out,
                &mut err,
            )
        };
        drop(cb_state);
        if rc != sys::NS_OK {
            return Err(Error::from_sdk(&err));
        }
        Ok(unsafe { take_batch(&mut out) })
    }

    fn run_batch(
        &mut self,
        requests: Vec<sys::NodestoneFileRequest>,
        progress: Option<&mut dyn FnMut(Progress)>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<BatchOutcome> {
        let has_cb = progress.is_some() || cancel.is_some();
        let mut cb_state = ProgressState {
            cb: progress,
            cancel: cancel.clone(),
        };
        let cb: Option<sys::NodestoneProgressCallback> = if has_cb {
            Some(trampoline_progress)
        } else {
            None
        };
        let user = &mut cb_state as *mut ProgressState as *mut c_void;

        let mut out: sys::NodestoneBatchResult = unsafe { std::mem::zeroed() };
        let mut err = empty_error();
        let rc = unsafe {
            sys::nodestone_client_download_files(
                self.raw,
                requests.as_ptr(),
                requests.len(),
                cb,
                user,
                ptr::null(),
                &mut out,
                &mut err,
            )
        };
        drop(cb_state);
        // Free the CStrings leaked in download_files.
        unsafe {
            for r in &requests {
                if !r.nsfid_or_url.is_null() {
                    drop(CString::from_raw(
                        r.nsfid_or_url as *mut std::os::raw::c_char,
                    ));
                }
                if !r.target_path.is_null() {
                    drop(CString::from_raw(
                        r.target_path as *mut std::os::raw::c_char,
                    ));
                }
            }
        }
        if rc != sys::NS_OK {
            return Err(Error::from_sdk(&err));
        }
        Ok(unsafe { take_batch(&mut out) })
    }

    /// Path in the cache directory where a torrent is stored (if present).
    pub fn cache_size(&self) -> i64 {
        unsafe { sys::nodestone_client_cache_size(self.raw) }
    }

    /// Remove cached torrents/manifests not currently in use.
    pub fn prune(&mut self) -> Result<()> {
        let mut err = empty_error();
        let rc = unsafe { sys::nodestone_client_prune(self.raw, &mut err) };
        check(rc, &err)
    }

    /// Human-readable diagnostics blob from the SDK.
    pub fn diagnostics(&mut self) -> Result<String> {
        let mut out: *mut std::os::raw::c_char = ptr::null_mut();
        let mut err = empty_error();
        let rc = unsafe { sys::nodestone_client_diagnostics(self.raw, &mut out, &mut err) };
        check(rc, &err)?;
        Ok(unsafe { take_string(out) })
    }

    // --- seeding -------------------------------------------------------------

    /// Start seeding a torrent file. `content_path` overrides the layout root.
    /// Returns the torrent's v2 info-hash.
    pub fn seed_torrent(
        &mut self,
        torrent_file: &str,
        content_path: Option<&str>,
    ) -> Result<String> {
        let file_c = cstring(torrent_file)?;
        let content_c = content_path.map(cstring).transpose()?;
        let mut out_hash: *mut std::os::raw::c_char = ptr::null_mut();
        let mut err = empty_error();
        let rc = unsafe {
            sys::nodestone_client_seed_torrent(
                self.raw,
                file_c.as_ptr(),
                ptr::null(),
                content_c.as_ref().map_or(ptr::null(), |c| c.as_ptr()),
                &mut out_hash,
                &mut err,
            )
        };
        check(rc, &err)?;
        Ok(unsafe { take_string(out_hash) })
    }

    /// Status of a seeding torrent.
    pub fn seed_status(&mut self, torrenthash: &str) -> Result<SeedStatus> {
        let hash_c = cstring(torrenthash)?;
        let mut out: sys::NodestoneSeedStatus = unsafe { std::mem::zeroed() };
        let mut err = empty_error();
        let rc = unsafe {
            sys::nodestone_client_seed_status(self.raw, hash_c.as_ptr(), &mut out, &mut err)
        };
        check(rc, &err)?;
        Ok(unsafe { take_seed_status(&out) })
    }

    /// Service a seeding torrent for up to `run_for_ms`, returning its status.
    pub fn service_seed(&mut self, torrenthash: &str, run_for_ms: i32) -> Result<SeedStatus> {
        let hash_c = cstring(torrenthash)?;
        let mut out: sys::NodestoneSeedStatus = unsafe { std::mem::zeroed() };
        let mut err = empty_error();
        let rc = unsafe {
            sys::nodestone_client_service_seed(
                self.raw,
                hash_c.as_ptr(),
                run_for_ms,
                &mut out,
                &mut err,
            )
        };
        check(rc, &err)?;
        Ok(unsafe { take_seed_status(&out) })
    }

    pub fn pause_seed(&mut self, torrenthash: &str) -> Result<()> {
        let hash_c = cstring(torrenthash)?;
        let mut err = empty_error();
        let rc = unsafe { sys::nodestone_client_pause_seed(self.raw, hash_c.as_ptr(), &mut err) };
        check(rc, &err)
    }

    pub fn resume_seed(&mut self, torrenthash: &str) -> Result<()> {
        let hash_c = cstring(torrenthash)?;
        let mut err = empty_error();
        let rc = unsafe { sys::nodestone_client_resume_seed(self.raw, hash_c.as_ptr(), &mut err) };
        check(rc, &err)
    }

    pub fn stop_seed(&mut self, torrenthash: &str) -> Result<()> {
        let hash_c = cstring(torrenthash)?;
        let mut err = empty_error();
        let rc = unsafe { sys::nodestone_client_stop_seed(self.raw, hash_c.as_ptr(), &mut err) };
        check(rc, &err)
    }

    // --- raw access for advanced callers ------------------------------------

    /// The underlying raw handle (for [`crate::Client::set_log_callback`] etc.).
    pub fn raw(&self) -> *mut sys::NodestoneClient {
        self.raw
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { sys::nodestone_client_destroy(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct ProgressState<'a> {
    cb: Option<&'a mut dyn FnMut(Progress)>,
    cancel: Option<Arc<AtomicBool>>,
}

extern "C" fn trampoline_progress(
    progress: *const sys::NodestoneProgress,
    user: *mut c_void,
) -> i32 {
    if user.is_null() {
        return 0;
    }
    // SAFETY: `user` points to the ProgressState owned by the calling frame, which
    // outlives this synchronous callback.
    let state = unsafe { &mut *(user as *mut ProgressState) };
    if let Some(flag) = &state.cancel {
        if flag.load(Ordering::Relaxed) {
            return 1; // non-zero aborts the download -> NS_ERROR_CANCELLED
        }
    }
    if progress.is_null() {
        return 0;
    }
    if let Some(cb) = state.cb.as_deref_mut() {
        let p = unsafe { &*progress };
        cb(Progress {
            files_done: p.files_done,
            files_total: p.files_total,
            bytes_done: p.bytes_done,
            bytes_total: p.bytes_total,
            rate: p.rate,
        });
    }
    0 // 0 = keep going
}

fn empty_error() -> sys::NodestoneError {
    unsafe { std::mem::zeroed() }
}

fn check(rc: i32, err: &sys::NodestoneError) -> Result<()> {
    if rc == sys::NS_OK {
        Ok(())
    } else {
        Err(Error::from_sdk(err))
    }
}

fn cstring(value: &str) -> Result<CString> {
    CString::new(value).map_err(|_| Error::local("string contains a NUL byte"))
}

/// Map an `Option<bool>` to the SDK's tri-state int: `None` → -1 (default),
/// `Some(true)` → 1, `Some(false)` → 0.
fn tri_state(value: Option<bool>) -> i32 {
    match value {
        None => -1,
        Some(true) => 1,
        Some(false) => 0,
    }
}

fn path_cstring(path: &std::path::Path) -> Result<CString> {
    CString::new(path.to_string_lossy().replace('\\', "/"))
        .map_err(|_| Error::local("path contains a NUL byte"))
}

/// Read a `*const c_char` into a `String` ("" when NULL).
fn s(ptr: *const std::os::raw::c_char) -> String {
    unsafe { sys::cstr_to_string(ptr) }
}

fn opt(ptr: *const std::os::raw::c_char) -> Option<String> {
    let v = s(ptr);
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

unsafe fn take_string(ptr: *mut std::os::raw::c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let owned = sys::cstr_to_string(ptr);
    sys::nodestone_string_free(ptr);
    owned
}

unsafe fn take_delivery(out: &mut sys::NodestoneDeliveryResult) -> Delivery {
    let meta = take_torrent_meta(&out.torrent);
    let local_path = opt(out.local_path as *const std::os::raw::c_char);
    // delivery_result_free frees the meta strings, the file array, every per-file
    // string, and local_path, then zeroes the struct — so copy everything out
    // first and let the SDK own the single teardown here.
    sys::nodestone_delivery_result_free(out);
    Delivery { meta, local_path }
}

unsafe fn take_torrent_meta(meta: &sys::NodestoneTorrentMeta) -> TorrentMeta {
    let torrenthash = s(meta.torrenthash);
    let name = s(meta.name);
    let torrent_file = s(meta.torrent_file);
    let delivery_kind = DeliveryKind::from_ffi(&s(meta.delivery_kind));
    let mut files = Vec::new();
    if !meta.files.is_null() {
        for i in 0..meta.file_array_size {
            let f = &*meta.files.add(i);
            files.push(TorrentFile {
                index: f.file_index,
                size: f.size,
                pad_file: f.pad_file != 0,
                rel_path: s(f.rel_path),
                orig_url: opt(f.orig_url),
                nsfid: opt(f.nsfid),
            });
        }
    }
    TorrentMeta {
        torrenthash,
        name,
        torrent_file,
        delivery_kind,
        file_count: meta.file_count,
        real_file_count: meta.real_file_count,
        total_size: meta.total_size,
        from_cache: meta.from_cache != 0,
        files,
    }
}

unsafe fn take_batch(out: &mut sys::NodestoneBatchResult) -> BatchOutcome {
    let mut files = Vec::with_capacity(out.file_count);
    if !out.files.is_null() {
        for i in 0..out.file_count {
            let f = &*out.files.add(i);
            files.push(FileOutcome {
                nsfid: s(f.nsfid),
                local_path: s(f.local_path),
                orig_url: opt(f.orig_url),
                torrenthash: opt(f.torrenthash),
            });
        }
    }
    let mut failures = Vec::with_capacity(out.failure_count);
    if !out.failed_nsfids.is_null() && !out.failed_codes.is_null() {
        for i in 0..out.failure_count {
            let nsfid_ptr = *out.failed_nsfids.add(i);
            let code = *out.failed_codes.add(i);
            let code_name = sys::cstr_to_str(sys::nodestone_error_code_name(code))
                .unwrap_or("Unknown")
                .to_string();
            failures.push(FileFailure {
                nsfid_or_url: s(nsfid_ptr),
                code,
                code_name,
            });
        }
    }
    sys::nodestone_batch_result_free(out);
    BatchOutcome { files, failures }
}

unsafe fn take_seed_status(st: &sys::NodestoneSeedStatus) -> SeedStatus {
    SeedStatus {
        torrenthash: s(st.torrenthash),
        name: s(st.name),
        state: crate::types::SeedState::from_ffi(&s(st.state)),
        progress: st.progress,
        total_size: st.total_size,
        total_done: st.total_done,
        total_upload: st.total_upload,
        total_download: st.total_download,
        upload_rate: st.upload_rate,
        download_rate: st.download_rate,
        num_peers: st.num_peers,
        num_seeds: st.num_seeds,
        num_complete: st.num_complete,
    }
}
