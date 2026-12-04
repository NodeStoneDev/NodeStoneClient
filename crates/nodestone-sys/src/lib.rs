//! Raw FFI bindings to the Nodestone Client SDK C ABI.
//!
//! These declarations mirror `include/nodestone/c_api.h` one-to-one: same struct
//! layout, same field order, same integer widths. They are hand-written (no
//! bindgen) so the crate builds without libclang, and are wrapped by the safe
//! API in `nodestone-core`. Nothing here is memory-safe on its own — copy strings
//! out before the owning result is freed.
//!
//! The mirror must be **exactly** the layout `.github/native-tag` ships. The SDK
//! appends knobs to the tail of these structs, and `nodestone_options_init()`
//! memsets `sizeof(*options)` bytes, so a field missing on this side is not a
//! type error -- it is a write past the end of the Rust allocation. The
//! `Layout guards` block below asserts the measured sizes of native-v0.3.0, and
//! `tests/layout.rs` cross-checks them against the SDK header that `build.rs`
//! resolved; when the pin moves, both will fail until the structs are updated.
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
    /// 1 = also accept legacy `Ed` minisign signatures over the raw manifest
    /// bytes; 0 = NCP v0.11 only (prehashed `ED`). 0 is the SDK default.
    pub allow_legacy_signatures: c_int,
}

// ---------------------------------------------------------------------------
// Upload budget
// ---------------------------------------------------------------------------

/// Aggregate upload caps. Both fields are "0 = unlimited"; negatives are
/// rejected by the SDK with `NS_ERROR_INVALID_ARGUMENT`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NodestoneUploadLimits {
    /// Payload bytes per second, across every torrent in the session.
    pub rate_limit: c_longlong,
    /// Payload bytes per UTC day, across every torrent in the session.
    pub daily_limit: c_longlong,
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
    // Trailing fields appended by the SDK after the native-v0.2.2 tag. They are
    // kept here so that moving the pin does not overflow: nodestone_options_init
    // memsets the whole C struct, so a field missing on this side is a write
    // past the end of the Rust allocation.
    /// Payload-byte-progress window in seconds. 0 = SDK default (30); a
    /// negative value disables the check.
    pub stall_timeout_seconds: c_int,
    /// Max torrents downloaded at once within one batch. 0 = SDK default (8);
    /// a negative value means no limit.
    pub max_parallel_torrents: c_int,
    /// Deprecated alias for `upload_limits.rate_limit`, kept because the SDK
    /// keeps it: `upload_limits` wins when both are set. Bytes/s, 0 = unlimited.
    pub upload_rate_limit: c_int,
    /// Upload budget applied at construction time. Leave at zero and call
    /// `nodestone_client_set_upload_limits()` once the user's settings are known.
    pub upload_limits: NodestoneUploadLimits,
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
    /// Aggregate swarm state across every torrent in the session.
    pub upload_rate: c_double,
    pub download_rate: c_double,
    pub num_peers: c_int,
    pub num_seeds: c_int,
    pub torrent_count: c_int,
    pub total_upload: c_longlong,
    pub total_download: c_longlong,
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

/// One provider a client serves, as copied out by `nodestone_client_provider_at`.
///
/// Every string and both arrays are owned by the result; release them with
/// `nodestone_provider_info_free()`.
#[repr(C)]
pub struct NodestoneProviderInfo {
    pub namespace_id: *const c_char,
    pub urls: *const *const c_char,
    pub url_count: usize,
    pub minisign_keys: *const *const c_char,
    pub key_count: usize,
    pub allow_legacy_signatures: c_int,
}

// ---------------------------------------------------------------------------
// Layout guards
// ---------------------------------------------------------------------------

// The SDK reads and writes these structs by their C++ definitions, so a field
// this side is missing is not a type error -- it is a read or write past the end
// of the Rust allocation (`nodestone_options_init()` memsets `sizeof(*options)`).
// Comparing against the sizes measured from `include/nodestone/c_api.h` at
// native-v0.3.0 turns that class of drift into a compile error.
#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::size_of;
    assert!(size_of::<NodestoneUploadLimits>() == 16);
    assert!(size_of::<NodestoneProvider>() == 48);
    assert!(size_of::<NodestoneOptions>() == 144);
    assert!(size_of::<NodestoneProgress>() == 88);
    assert!(size_of::<NodestoneProviderInfo>() == 48);
};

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
    /// Creates a client serving several providers at once. Providers are
    /// consulted in the order given, and each keeps its own namespace and trust
    /// root, so neither can impersonate the other.
    pub fn nodestone_client_create_multi(
        providers: *const NodestoneProvider,
        provider_count: usize,
        cache_dir: *const c_char,
        download_dir: *const c_char,
        options: *const NodestoneOptions,
        out_error: *mut NodestoneError,
    ) -> *mut NodestoneClient;
    pub fn nodestone_client_destroy(client: *mut NodestoneClient);

    // providers
    /// Registers one more provider on a live client. Its manifest is not fetched
    /// until the next refresh. Fails when the namespace is already registered.
    pub fn nodestone_client_add_provider(
        client: *mut NodestoneClient,
        provider: *const NodestoneProvider,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_provider_count(client: *mut NodestoneClient) -> usize;
    /// Copies one provider out, in resolution order. Out-of-range index zeroes
    /// `out_info` and fails with `NS_ERROR_INVALID_ARGUMENT`.
    pub fn nodestone_client_provider_at(
        client: *mut NodestoneClient,
        index: usize,
        out_info: *mut NodestoneProviderInfo,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_provider_info_free(info: *mut NodestoneProviderInfo);
    /// The revision cached for one namespace, or -1 when nothing is cached.
    pub fn nodestone_client_provider_revision(
        client: *mut NodestoneClient,
        namespace_id: *const c_char,
    ) -> c_longlong;

    // upload budget
    pub fn nodestone_client_set_upload_limits(
        client: *mut NodestoneClient,
        limits: *const NodestoneUploadLimits,
        out_error: *mut NodestoneError,
    ) -> c_int;
    pub fn nodestone_client_upload_limits(
        client: *mut NodestoneClient,
        out_limits: *mut NodestoneUploadLimits,
        out_error: *mut NodestoneError,
    ) -> c_int;
    /// Payload bytes uploaded during the current UTC day, across all torrents.
    pub fn nodestone_client_uploaded_today(client: *mut NodestoneClient) -> c_longlong;
    /// Payload bytes still allowed today, or -1 when no daily limit is set.
    /// Returns 0 once the budget is spent.
    pub fn nodestone_client_remaining_daily_upload(client: *mut NodestoneClient) -> c_longlong;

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
