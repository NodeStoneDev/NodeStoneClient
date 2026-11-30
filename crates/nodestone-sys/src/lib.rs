//! Raw FFI bindings to the Nodestone Client SDK C ABI.
//!
//! These declarations mirror `include/nodestone/c_api.h` one-to-one: same struct
//! layout, same field order, same integer widths. They are hand-written (no
//! bindgen) so the crate builds without libclang, and are wrapped by the safe
//! API in `nodestone-core`. Nothing here is memory-safe on its own — copy strings
//! out before the owning result is freed.
//!
//! The SDK is a C++ library with a C ABI, linked as `nodestone.dll` on Windows
//! (and `libnodestone.so`/`.dylib` elsewhere). `build.rs` locates it; see the
//! crate README for `NODESTONE_SDK_DIR`.

#![allow(non_camel_case_types)]

use std::os::raw::{c_char, c_double, c_float, c_int, c_longlong, c_void};

// ---------------------------------------------------------------------------
// Error codes (mirror enum NodestoneErrorCode)
// ---------------------------------------------------------------------------

pub const NS_OK: c_int = 0;
pub const NS_ERROR_INVALID_ARGUMENT: c_int = 1;
pub const NS_ERROR_NOT_INITIALISED: c_int = 2;
pub const NS_ERROR_SOURCE_UNREACHABLE: c_int = 10;
pub const NS_ERROR_MANIFEST_REJECTED: c_int = 11;
pub const NS_ERROR_NO_USABLE_SOURCE: c_int = 12;
pub const NS_ERROR_REVISION_ROLLBACK: c_int = 13;
pub const NS_ERROR_INTEGRITY_FAILURE: c_int = 14;
pub const NS_ERROR_NOT_FOUND: c_int = 20;
pub const NS_ERROR_TORRENT_UNAVAILABLE: c_int = 30;
pub const NS_ERROR_TORRENT_INVALID: c_int = 31;
pub const NS_ERROR_DOWNLOAD_FAILED: c_int = 32;
pub const NS_ERROR_CANCELLED: c_int = 33;
pub const NS_ERROR_STORAGE_FAILURE: c_int = 40;
pub const NS_ERROR_SIGNATURE_FAILURE: c_int = 41;
pub const NS_ERROR_CA_BUNDLE_MISSING: c_int = 42;
pub const NS_ERROR_INTERNAL: c_int = 99;

pub const NS_ERROR_MESSAGE_CAPACITY: usize = 1024;
pub const NS_ERROR_URL_CAPACITY: usize = 1024;
pub const NS_ERROR_NSFID_CAPACITY: usize = 2048;

// ---------------------------------------------------------------------------
// Error struct
// ---------------------------------------------------------------------------

/// Detail of a failed call. Only meaningful after a non-`NS_OK` return.
#[repr(C)]
pub struct NodestoneError {
    pub code: c_int,
    pub message: [c_char; NS_ERROR_MESSAGE_CAPACITY],
    pub orig_url: [c_char; NS_ERROR_URL_CAPACITY],
    pub nsfid: [c_char; NS_ERROR_NSFID_CAPACITY],
    pub local_revision: c_longlong,
}

impl NodestoneError {
    pub fn code_name(&self) -> &'static str {
        // SAFETY: nodestone_error_code_name takes an int and returns a static C string.
        unsafe { cstr_to_str(nodestone_error_code_name(self.code)).unwrap_or("Unknown") }
    }

    /// The NUL-terminated message as a Rust string (lossy).
    pub fn message_str(&self) -> String {
        unsafe { cstr_to_string(self.message.as_ptr()) }
    }

    pub fn orig_url_str(&self) -> String {
        unsafe { cstr_to_string(self.orig_url.as_ptr()) }
    }

    pub fn nsfid_str(&self) -> String {
        unsafe { cstr_to_string(self.nsfid.as_ptr()) }
    }
}

// ---------------------------------------------------------------------------
// Provider and options
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct NodestoneProvider {
    pub namespace_id: *const c_char,
    pub urls: *const *const c_char,
    pub url_count: usize,
    pub minisign_keys: *const *const c_char,
    pub key_count: usize,
}

#[repr(C)]
pub struct NodestoneOptions {
    pub manifest_ttl_seconds: c_int,
    pub connect_timeout_seconds: c_int,
    pub request_timeout_seconds: c_int,
    pub max_manifest_bytes: c_longlong,
    pub max_torrent_bytes: c_longlong,
    pub max_sources_to_try: c_int,
    pub session_state_path: *const c_char,
    pub listen_port_start: c_int,
    pub listen_port_end: c_int,
    pub extra_trackers: *const *const c_char,
    pub extra_tracker_count: usize,
    pub enable_dht: c_int,
    pub enable_lsd: c_int,
    /// Max concurrent HTTP web-seed connections per torrent (0 = SDK default).
    pub max_web_seed_connections: c_int,
    /// 0 = origin and mirrors, 1 = mirrors only, 2 = origin only.
    pub source_filter: c_int,
    pub fail_fast: c_int,
    pub user_agent: *const c_char,
    pub client_id: *const c_char,
}

// ---------------------------------------------------------------------------
// Result types
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct NodestoneTorrentFile {
    pub file_index: c_int,
    pub size: c_longlong,
    pub pad_file: c_int,
    pub rel_path: *const c_char,
    pub orig_url: *const c_char,
    pub nsfid: *const c_char,
}

#[repr(C)]
pub struct NodestoneTorrentMeta {
    pub torrenthash: *const c_char,
    pub name: *const c_char,
    pub torrent_file: *const c_char,
    pub delivery_kind: *const c_char,
    pub file_count: c_int,
    pub real_file_count: c_int,
    pub total_size: c_longlong,
    pub from_cache: c_int,
    pub files: *mut NodestoneTorrentFile,
    pub file_array_size: usize,
}

#[repr(C)]
pub struct NodestoneDeliveryResult {
    pub kind: c_int,
    pub torrent: NodestoneTorrentMeta,
    pub local_path: *mut c_char,
}

#[repr(C)]
pub struct NodestoneFileRequest {
    pub nsfid_or_url: *const c_char,
    pub target_path: *const c_char,
}

#[repr(C)]
pub struct NodestoneFileResult {
    pub nsfid: *const c_char,
    pub local_path: *const c_char,
    pub orig_url: *const c_char,
    pub torrenthash: *const c_char,
}

#[repr(C)]
pub struct NodestoneBatchResult {
    pub files: *mut NodestoneFileResult,
    pub file_count: usize,
    pub failed_nsfids: *mut *const c_char,
    pub failed_codes: *mut c_int,
    pub failure_count: usize,
}

#[repr(C)]
pub struct NodestoneProgress {
    pub files_done: c_int,
    pub files_total: c_int,
    pub bytes_done: c_longlong,
    pub bytes_total: c_longlong,
    pub current_nsfid: *const c_char,
    pub rate: c_double,
}

#[repr(C)]
pub struct NodestoneSeedStatus {
    pub torrenthash: *const c_char,
    pub name: *const c_char,
    pub state: *const c_char,
    pub progress: c_float,
    pub total_size: c_longlong,
    pub total_done: c_longlong,
    pub total_upload: c_longlong,
    pub total_download: c_longlong,
    pub upload_rate: c_double,
    pub download_rate: c_double,
    pub num_peers: c_int,
    pub num_seeds: c_int,
    pub num_complete: c_int,
}

#[repr(C)]
pub struct NodestoneTorrentListing {
    pub torrenthash: *const c_char,
    pub name: *const c_char,
    pub delivery_kind: *const c_char,
    pub torrent_url: *const c_char,
    pub magnet: *const c_char,
    pub total_size: c_longlong,
}

#[repr(C)]
pub struct NodestoneTorrentListingResult {
    pub torrents: *mut NodestoneTorrentListing,
    pub count: usize,
}

/// Opaque client handle.
#[repr(C)]
pub struct NodestoneClient {
    _private: [u8; 0],
}

// ---------------------------------------------------------------------------
// Callbacks
// ---------------------------------------------------------------------------

pub type NodestoneProgressCallback =
    extern "C" fn(progress: *const NodestoneProgress, user: *mut c_void) -> c_int;
pub type NodestoneLogCallback =
    extern "C" fn(level: c_int, message: *const c_char, user: *mut c_void);

// ---------------------------------------------------------------------------
// Extern functions
// ---------------------------------------------------------------------------

#[link(name = "nodestone")]
extern "C" {
    // diagnostics / version
    pub fn nodestone_error_code_name(code: c_int) -> *const c_char;

    // options
    pub fn nodestone_options_init(options: *mut NodestoneOptions);

    // lifecycle
    pub fn nodestone_client_create(
        provider: *const NodestoneProvider,
        cache_dir: *const c_char,
        download_dir: *const c_char,
        options: *const NodestoneOptions,
        out_error: *mut NodestoneError,
    ) -> *mut NodestoneClient;
    pub fn nodestone_client_destroy(client: *mut NodestoneClient);

    // manifest
    pub fn nodestone_client_refresh_manifest(
        client: *mut NodestoneClient,
        out_revision: *mut c_longlong,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_local_revision(client: *mut NodestoneClient) -> c_longlong;

    // resolution
    pub fn nodestone_client_get_torrent_for_url(
        client: *mut NodestoneClient,
        orig_url: *const c_char,
        out_result: *mut NodestoneDeliveryResult,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_get_torrent(
        client: *mut NodestoneClient,
        torrenthash: *const c_char,
        target_path: *const c_char,
        out_result: *mut NodestoneDeliveryResult,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_get_file(
        client: *mut NodestoneClient,
        orig_url: *const c_char,
        target_path: *const c_char,
        out_local_path: *mut *mut c_char,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_get_files(
        client: *mut NodestoneClient,
        orig_urls: *const *const c_char,
        url_count: usize,
        out_result: *mut NodestoneBatchResult,
        out_error: *mut NodestoneError,
    ) -> c_int;

    // download
    pub fn nodestone_client_download_files(
        client: *mut NodestoneClient,
        requests: *const NodestoneFileRequest,
        request_count: usize,
        on_progress: Option<NodestoneProgressCallback>,
        progress_user: *mut c_void,
        cancel_flag: *const c_int,
        out_result: *mut NodestoneBatchResult,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_fetch_files(
        client: *mut NodestoneClient,
        orig_urls: *const *const c_char,
        url_count: usize,
        on_progress: Option<NodestoneProgressCallback>,
        progress_user: *mut c_void,
        cancel_flag: *const c_int,
        out_result: *mut NodestoneBatchResult,
        out_error: *mut NodestoneError,
    ) -> c_int;

    // seeding
    pub fn nodestone_client_seed_torrent(
        client: *mut NodestoneClient,
        torrent_file: *const c_char,
        save_path: *const c_char,
        content_path: *const c_char,
        out_torrenthash: *mut *mut c_char,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_seed_status(
        client: *mut NodestoneClient,
        torrenthash: *const c_char,
        out_status: *mut NodestoneSeedStatus,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_pause_seed(
        client: *mut NodestoneClient,
        torrenthash: *const c_char,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_resume_seed(
        client: *mut NodestoneClient,
        torrenthash: *const c_char,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_service_seed(
        client: *mut NodestoneClient,
        torrenthash: *const c_char,
        run_for_ms: c_int,
        out_status: *mut NodestoneSeedStatus,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_stop_seed(
        client: *mut NodestoneClient,
        torrenthash: *const c_char,
        out_error: *mut NodestoneError,
    ) -> c_int;

    // listing
    pub fn nodestone_client_list_torrents(
        client: *mut NodestoneClient,
        out_result: *mut NodestoneTorrentListingResult,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_torrent_listing_free(result: *mut NodestoneTorrentListingResult);

    // housekeeping
    pub fn nodestone_client_prune(
        client: *mut NodestoneClient,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_cache_size(client: *mut NodestoneClient) -> c_longlong;
    pub fn nodestone_client_shutdown(client: *mut NodestoneClient);
    pub fn nodestone_client_set_log_callback(
        client: *mut NodestoneClient,
        callback: Option<NodestoneLogCallback>,
        user: *mut c_void,
    );
    pub fn nodestone_client_diagnostics(
        client: *mut NodestoneClient,
        out_text: *mut *mut c_char,
        out_error: *mut NodestoneError,
    ) -> c_int;

    // free / ownership
    pub fn nodestone_torrent_meta_free(meta: *mut NodestoneTorrentMeta);
    pub fn nodestone_delivery_result_free(result: *mut NodestoneDeliveryResult);
    pub fn nodestone_batch_result_free(result: *mut NodestoneBatchResult);
    pub fn nodestone_string_free(text: *mut c_char);

    // utilities
    pub fn nodestone_sdk_version() -> *const c_char;
    pub fn nodestone_ncp_version() -> *const c_char;
    pub fn nodestone_libtorrent_version() -> *const c_char;
    pub fn nodestone_nsfid_for_url(
        orig_url: *const c_char,
        out_nsfid: *mut *mut c_char,
        out_error: *mut NodestoneError,
    ) -> c_int;
}

// ---------------------------------------------------------------------------
// Small helpers shared with nodestone-core
// ---------------------------------------------------------------------------

/// Borrow a NUL-terminated C string as `&str`, or `None` for NULL / invalid UTF-8.
///
/// # Safety
/// `ptr` must be NULL or point at a valid NUL-terminated string that stays alive
/// for `'a`.
pub unsafe fn cstr_to_str<'a>(ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    std::ffi::CStr::from_ptr(ptr).to_str().ok()
}

/// Copy a NUL-terminated C string into an owned `String` (lossy, "" for NULL).
///
/// # Safety
/// Same contract as [`cstr_to_str`].
pub unsafe fn cstr_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
}
