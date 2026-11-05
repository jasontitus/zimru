use std::ffi::{c_char, c_int, CStr, CString};
use std::path::PathBuf;

use crate::cffi::entry::{zimru_entry_t, ENTRY_VTABLE};
use crate::cffi::error::{set_err, zimru_error_t};
use crate::cffi::item::zimru_part_direct_access_t;
use crate::{Archive, Backend};

/// Opaque handle wrapping a [`crate::Archive`] plus the caches used to
/// give C callers stable pointers.
pub struct zimru_archive_t {
    pub(crate) inner: Archive,
    /// Stable per-key storage for metadata values returned by
    /// `zimru_archive_metadata`: the raw bytes plus a trailing NUL,
    /// keyed by metadata name. One slot per distinct key — repeat calls
    /// return the cached pointer instead of appending, so a long-lived
    /// handle serving many metadata reads doesn't grow without bound.
    /// `Box<[u8]>` keeps the data pointer stable while the map grows.
    pub(crate) metadata_values: std::sync::Mutex<std::collections::HashMap<String, Box<[u8]>>>,
    /// Metadata key names (NUL-terminated), computed once on first use
    /// by `zimru_archive_metadata_key` — enumerating k keys is then k
    /// pointer reads instead of k full-archive scans.
    pub(crate) metadata_keys: std::sync::OnceLock<Vec<CString>>,
}

/// Box an opened archive as a C handle, or report the error. Shared by
/// every `zimru_archive_open*` entry point.
fn into_handle(
    result: crate::Result<Archive>,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_archive_t {
    match result {
        Ok(a) => Box::into_raw(Box::new(zimru_archive_t {
            inner: a,
            metadata_values: std::sync::Mutex::new(std::collections::HashMap::new()),
            metadata_keys: std::sync::OnceLock::new(),
        })),
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// Error for a bad argument (reported with code `Io`, like other
/// argument errors raised by the Rust API).
fn invalid_argument(msg: &str) -> crate::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, msg.to_string()).into()
}

/// Borrow a NUL-terminated UTF-8 path, or report why it is unusable.
unsafe fn path_arg(path: *const c_char) -> Result<PathBuf, crate::Error> {
    if path.is_null() {
        return Err(crate::Error::EntryNotFound);
    }
    CStr::from_ptr(path)
        .to_str()
        .map(PathBuf::from)
        .map_err(|_| crate::Error::BadUtf8(0))
}

/// Read backend selector for [`zimru_archive_open_with_backend`],
/// [`zimru_archive_open_parts`] and [`zimru_archive_open_fds`]; passed
/// as a `uint32_t`. Mirrors [`crate::Backend`].
#[repr(u32)]
pub enum zimru_backend_t {
    /// Memory-map the archive (the default of `zimru_archive_open`).
    Mmap = 0,
    /// Positional reads (`pread`), nothing mapped: for 32-bit processes
    /// and storage that may be truncated or disappear while open.
    Pread = 1,
}

fn backend_arg(backend: u32) -> Result<Backend, crate::Error> {
    match backend {
        b if b == zimru_backend_t::Mmap as u32 => Ok(Backend::Mmap),
        b if b == zimru_backend_t::Pread as u32 => Ok(Backend::Pread),
        _ => Err(invalid_argument("unknown zimru_backend_t value")),
    }
}

/// Open the archive at `path` (UTF-8, NUL-terminated), memory mapped.
/// Returns NULL on failure and sets `*err`. Same as
/// [`zimru_archive_open_with_backend`] with `zimru_backend_t_Mmap`, so a
/// split archive is recognised too.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_open(
    path: *const c_char,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_archive_t {
    zimru_archive_open_with_backend(path, zimru_backend_t::Mmap as u32, err)
}

/// Open the archive at `path` (UTF-8, NUL-terminated) with `backend` (a
/// `zimru_backend_t` value). `path` may name a single `.zim` file, the
/// first part of a split archive (`foo.zimaa`), or a missing `foo.zim`
/// whose split parts `foo.zimaa`, `foo.zimab`, … exist; parts are
/// discovered in suffix order up to the first missing one. Returns NULL
/// on failure and sets `*err`.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_open_with_backend(
    path: *const c_char,
    backend: u32,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_archive_t {
    let result = path_arg(path)
        .and_then(|p| Ok((p, backend_arg(backend)?)))
        .and_then(|(p, b)| Archive::open_with_backend(p, b));
    into_handle(result, err)
}

/// Open a split archive from an ordered array of `count` part paths
/// (UTF-8, NUL-terminated; `.zimaa` first). No discovery is done: the
/// parts are read, in the given order, as one logical byte stream. A
/// single path is a one-part archive. Returns NULL on failure (including
/// `count == 0`, a NULL path, an empty part, or a length overflow) and
/// sets `*err`.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_open_parts(
    paths: *const *const c_char,
    count: usize,
    backend: u32,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_archive_t {
    let result = (|| {
        let backend = backend_arg(backend)?;
        if paths.is_null() || count == 0 {
            return Err(invalid_argument("no archive parts given"));
        }
        let mut files = Vec::with_capacity(count);
        for &p in std::slice::from_raw_parts(paths, count) {
            files.push(std::fs::File::open(path_arg(p)?)?);
        }
        Archive::from_parts(files, backend)
    })();
    into_handle(result, err)
}

/// Open an archive from an ordered array of `count` already-open file
/// descriptors (one per part, `.zimaa` first; a single descriptor for a
/// plain `.zim`). Nothing is reopened by path.
///
/// Ownership: the caller keeps ownership of every descriptor in `fds`.
/// zimru duplicates each one (`fcntl(F_DUPFD_CLOEXEC)`) and only ever
/// uses its duplicates, with positional reads that never move the
/// shared file offset, so the caller may close its descriptors as soon
/// as this returns. The duplicates are closed by
/// [`zimru_archive_close`].
///
/// Unix only: elsewhere this always fails with an `Io` error. Returns
/// NULL on failure and sets `*err`.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_open_fds(
    fds: *const c_int,
    count: usize,
    backend: u32,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_archive_t {
    let result = (|| {
        let backend = backend_arg(backend)?;
        if fds.is_null() || count == 0 {
            return Err(invalid_argument("no archive parts given"));
        }
        dup_fds(std::slice::from_raw_parts(fds, count))
            .and_then(|files| Archive::from_parts(files, backend))
    })();
    into_handle(result, err)
}

#[cfg(unix)]
unsafe fn dup_fds(fds: &[c_int]) -> crate::Result<Vec<std::fs::File>> {
    use std::os::fd::BorrowedFd;
    fds.iter()
        .map(|&fd| {
            if fd < 0 {
                return Err(invalid_argument("negative file descriptor"));
            }
            // SAFETY: the caller guarantees `fd` is open for the duration
            // of the call; it is only borrowed long enough to duplicate.
            let owned = BorrowedFd::borrow_raw(fd).try_clone_to_owned()?;
            Ok(std::fs::File::from(owned))
        })
        .collect()
}

#[cfg(not(unix))]
unsafe fn dup_fds(_fds: &[c_int]) -> crate::Result<Vec<std::fs::File>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "opening from file descriptors is only supported on Unix",
    )
    .into())
}

/// The backend the archive reads through, as a `zimru_backend_t` value.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_backend(arc: *const zimru_archive_t) -> u32 {
    if arc.is_null() {
        return zimru_backend_t::Mmap as u32;
    }
    match (*arc).inner.backend() {
        Backend::Mmap => zimru_backend_t::Mmap as u32,
        Backend::Pread => zimru_backend_t::Pread as u32,
    }
}

/// Number of parts the archive was opened from (1 for a single file).
/// Returns 0 on a NULL archive.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_part_count(arc: *const zimru_archive_t) -> u32 {
    if arc.is_null() {
        return 0;
    }
    (*arc).inner.part_count() as u32
}

/// Byte length of part `idx`; 0 if `idx` is out of range or `arc` is
/// NULL.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_part_size(arc: *const zimru_archive_t, idx: u32) -> u64 {
    if arc.is_null() {
        return 0;
    }
    (*arc).inner.part_size(idx as usize).unwrap_or(0)
}

/// A new file descriptor duplicating part `idx` of the archive, owned by
/// the caller (close it with `close(2)`); it stays valid after the
/// archive is closed. Typically paired with
/// [`zimru_archive_blob_direct_access_part`] to hand a library its own
/// descriptor plus an absolute offset. The duplicate shares the file
/// offset with zimru's descriptor; zimru never uses that offset, and the
/// caller should prefer positional reads too. Returns -1 and sets `*err`
/// on failure (bad index, archive without a file, non-Unix platform).
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_part_dup_fd(
    arc: *const zimru_archive_t,
    idx: u32,
    err: *mut *mut zimru_error_t,
) -> c_int {
    if arc.is_null() {
        set_err(err, invalid_argument("NULL archive"));
        return -1;
    }
    match (*arc).inner.try_clone_part(idx as usize) {
        #[cfg(unix)]
        Ok(f) => std::os::fd::IntoRawFd::into_raw_fd(f),
        #[cfg(not(unix))]
        Ok(_) => {
            set_err(
                err,
                std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "file descriptors are only available on Unix",
                )
                .into(),
            );
            -1
        }
        Err(e) => {
            set_err(err, e);
            -1
        }
    }
}

/// Part-aware direct-access info for blob `blob` of cluster `cluster`:
/// which part holds the bytes and where inside it. `out->is_direct` is
/// false (other fields zero) for a compressed cluster or a blob that
/// straddles two parts. Returns false and sets `*err` if the cluster or
/// blob index is invalid; `out` is then left zeroed.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_blob_direct_access_part(
    arc: *const zimru_archive_t,
    cluster: u32,
    blob: u32,
    out: *mut zimru_part_direct_access_t,
    err: *mut *mut zimru_error_t,
) -> bool {
    if arc.is_null() || out.is_null() {
        set_err(err, invalid_argument("NULL archive or output pointer"));
        return false;
    }
    match (*arc).inner.blob_direct_access_part(cluster, blob) {
        Ok(info) => {
            *out = info.into();
            true
        }
        Err(e) => {
            *out = crate::PartDirectAccess::default().into();
            set_err(err, e);
            false
        }
    }
}

/// Close and free a `zimru_archive_t` previously returned by
/// `zimru_archive_open`.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_close(arc: *mut zimru_archive_t) {
    if !arc.is_null() {
        drop(Box::from_raw(arc));
    }
}

/// Total number of dirents (articles + redirects).
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_entry_count(arc: *const zimru_archive_t) -> u32 {
    if arc.is_null() {
        return 0;
    }
    (*arc).inner.entry_count()
}

/// Same as `zimru_archive_entry_count`, included for parity with libzim's
/// `getAllEntryCount`.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_all_entry_count(arc: *const zimru_archive_t) -> u32 {
    if arc.is_null() {
        return 0;
    }
    (*arc).inner.all_entry_count()
}

/// Number of clusters in the archive.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_cluster_count(arc: *const zimru_archive_t) -> u32 {
    if arc.is_null() {
        return 0;
    }
    (*arc).inner.cluster_count()
}

/// Copy the archive's 16-byte UUID into `out`. `out` must point to at
/// least 16 writable bytes.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_uuid(arc: *const zimru_archive_t, out: *mut u8) {
    if arc.is_null() || out.is_null() {
        return;
    }
    let bytes = (*arc).inner.uuid().into_bytes();
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, 16);
}

/// True iff the archive has a main entry pointer in its header.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_has_main_entry(arc: *const zimru_archive_t) -> bool {
    if arc.is_null() {
        return false;
    }
    (*arc).inner.has_main_entry()
}

/// True iff the archive carries a trailing MD5 checksum.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_has_checksum(arc: *const zimru_archive_t) -> bool {
    if arc.is_null() {
        return false;
    }
    (*arc).inner.has_checksum()
}

/// Verify the trailing MD5 checksum. Returns true on match, false on
/// mismatch, and false-with-`*err`-set on failure to even compute it.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_check(
    arc: *const zimru_archive_t,
    err: *mut *mut zimru_error_t,
) -> bool {
    if arc.is_null() {
        return false;
    }
    match (*arc).inner.check() {
        Ok(b) => b,
        Err(e) => {
            set_err(err, e);
            false
        }
    }
}

/// Look up a content entry by path (e.g. `"home"`) on modern archives.
/// Legacy archives require a full namespaced path (e.g. `"A/home"`).
/// Use [`zimru_archive_get_entry_by_ns_path`] for explicit namespaces.
/// Returns NULL with `*err` set if not found.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_get_entry_by_path(
    arc: *const zimru_archive_t,
    path: *const c_char,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_entry_t {
    if arc.is_null() || path.is_null() {
        set_err(err, crate::Error::EntryNotFound);
        return std::ptr::null_mut();
    }
    let path_str = match CStr::from_ptr(path).to_str() {
        Ok(s) => s,
        Err(_) => {
            set_err(err, crate::Error::BadUtf8(0));
            return std::ptr::null_mut();
        }
    };
    match (*arc).inner.get_entry_by_path(path_str) {
        Ok(e) => ENTRY_VTABLE.box_entry(e),
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// True iff an entry with this path exists. Equivalent to
/// `zimru_archive_get_entry_by_path` returning non-NULL, without the
/// allocation.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_has_entry_by_path(
    arc: *const zimru_archive_t,
    path: *const c_char,
) -> bool {
    if arc.is_null() || path.is_null() {
        return false;
    }
    let Ok(path_str) = CStr::from_ptr(path).to_str() else {
        return false;
    };
    (*arc).inner.has_entry_by_path(path_str)
}

/// Look up an entry by namespace + URL within that namespace
/// (e.g. ns=`'X'`, url=`"fulltext/xapian"`). This is the primitive
/// downstream callers need to reach the X / M / W namespaces on
/// new-scheme archives — `zimru_archive_get_entry_by_path` only looks
/// in the content namespace by design.
///
/// Returns NULL with `*err` set if not found.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_get_entry_by_ns_path(
    arc: *const zimru_archive_t,
    ns: u8,
    url: *const c_char,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_entry_t {
    if arc.is_null() || url.is_null() {
        set_err(err, crate::Error::EntryNotFound);
        return std::ptr::null_mut();
    }
    let url_str = match CStr::from_ptr(url).to_str() {
        Ok(s) => s,
        Err(_) => {
            set_err(err, crate::Error::BadUtf8(0));
            return std::ptr::null_mut();
        }
    };
    match (*arc).inner.entry_by_ns_path(ns, url_str) {
        Ok(e) => ENTRY_VTABLE.box_entry(e),
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// Look up an entry by its URL-pointer index (path order). Index range
/// is `[0, all_entry_count)`.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_entry_by_url_index(
    arc: *const zimru_archive_t,
    idx: u32,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_entry_t {
    if arc.is_null() {
        set_err(err, crate::Error::EntryNotFound);
        return std::ptr::null_mut();
    }
    match (*arc).inner.entry_by_url_index(idx) {
        Ok(e) => ENTRY_VTABLE.box_entry(e),
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// Look up an entry by its title-pointer index (title order). On modern
/// archives this only covers the content namespace; index range is
/// `[0, zimru_archive_title_count)`.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_entry_by_title_index(
    arc: *const zimru_archive_t,
    idx: u32,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_entry_t {
    if arc.is_null() {
        set_err(err, crate::Error::EntryNotFound);
        return std::ptr::null_mut();
    }
    match (*arc).inner.entry_by_title_index(idx) {
        Ok(e) => ENTRY_VTABLE.box_entry(e),
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// Number of entries in the title-order listing. On modern archives
/// this is the count of content-namespace entries only.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_title_count(
    arc: *const zimru_archive_t,
    err: *mut *mut zimru_error_t,
) -> u32 {
    if arc.is_null() {
        return 0;
    }
    match (*arc).inner.title_count() {
        Ok(n) => n,
        Err(e) => {
            set_err(err, e);
            0
        }
    }
}

/// Look up an entry by title in the content namespace. Returns NULL
/// with `*err` set if not found.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_get_entry_by_title(
    arc: *const zimru_archive_t,
    title: *const c_char,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_entry_t {
    if arc.is_null() || title.is_null() {
        set_err(err, crate::Error::EntryNotFound);
        return std::ptr::null_mut();
    }
    let title_str = match CStr::from_ptr(title).to_str() {
        Ok(s) => s,
        Err(_) => {
            set_err(err, crate::Error::BadUtf8(0));
            return std::ptr::null_mut();
        }
    };
    match (*arc).inner.get_entry_by_title(title_str) {
        Ok(e) => ENTRY_VTABLE.box_entry(e),
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// True iff this archive uses the modern single-character namespace
/// scheme (content under `C/`, metadata under `M/`, indexes under
/// `X/`, well-known under `W/`). Old archives put articles in `A/`.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_uses_new_namespaces(arc: *const zimru_archive_t) -> bool {
    if arc.is_null() {
        return false;
    }
    (*arc).inner.header().uses_new_namespaces()
}

/// True iff the archive was opened from a split `.zimaa`/`.zimab`/...
/// part set of more than one part rather than a single `.zim` file.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_is_multipart(arc: *const zimru_archive_t) -> bool {
    if arc.is_null() {
        return false;
    }
    (*arc).inner.is_multipart()
}

/// Reconfigure the cluster-cache byte budget. The cache holds
/// decompressed clusters; `max_bytes` caps the summed payload sizes
/// resident at once. The default is conservative (~64 MB) so memory-
/// constrained hosts (phones, embedded) don't pin hundreds of MB of
/// decompressed cluster data; bulk-iteration tools can size up.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_set_cluster_cache_max_bytes(
    arc: *const zimru_archive_t,
    max_bytes: usize,
) {
    if arc.is_null() {
        return;
    }
    (*arc).inner.set_cluster_cache_max_bytes(max_bytes);
}

/// Current cluster-cache byte budget. Returns `0` on a NULL archive.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_cluster_cache_max_bytes(
    arc: *const zimru_archive_t,
) -> usize {
    if arc.is_null() {
        return 0;
    }
    (*arc).inner.cluster_cache_max_bytes()
}

/// Snapshot of cluster-cache occupancy and lifetime counters. Mirrors
/// [`crate::ClusterCacheStats`]. Counters are monotonic over the
/// archive's lifetime — useful for verifying hot-article hit ratios,
/// tuning the byte budget against eviction pressure, or surfacing
/// cache health to long-running-server telemetry.
#[repr(C)]
pub struct zimru_cluster_cache_stats_t {
    pub max_bytes: u64,
    pub current_bytes: u64,
    pub entries: u64,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

/// Populate `out` with the cluster cache's current state. Safe on a
/// NULL `arc` or `out` (no-op).
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_cluster_cache_stats(
    arc: *const zimru_archive_t,
    out: *mut zimru_cluster_cache_stats_t,
) {
    if arc.is_null() || out.is_null() {
        return;
    }
    let s = (*arc).inner.cluster_cache_stats();
    (*out).max_bytes = s.max_bytes;
    (*out).current_bytes = s.current_bytes;
    (*out).entries = s.entries;
    (*out).hits = s.hits;
    (*out).misses = s.misses;
    (*out).evictions = s.evictions;
}

/// Cover / thumbnail descriptor returned by
/// [`zimru_archive_illustrations`]. Mirrors libzim's
/// `IllustrationInfo`: width and height in pixels, and a `scale`
/// factor (typically 1 or 2 for HiDPI variants).
#[repr(C)]
pub struct zimru_illustration_t {
    pub width: u32,
    pub height: u32,
    pub scale: u32,
}

/// Enumerate every illustration descriptor recorded in the archive's
/// metadata. ZIM stores covers/thumbnails as
/// `M/Illustration_<W>x<H>@<scale>` entries; this returns a heap-
/// allocated array sorted ascending. Sets `*out_count` and returns the
/// pointer; the caller frees with [`zimru_illustrations_free`]. On
/// archives with no illustrations sets `*out_count = 0` and returns
/// NULL (still safe to pass to free).
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_illustrations(
    arc: *const zimru_archive_t,
    out_count: *mut usize,
) -> *mut zimru_illustration_t {
    if arc.is_null() || out_count.is_null() {
        return std::ptr::null_mut();
    }
    let triples = (*arc).inner.illustrations();
    *out_count = triples.len();
    if triples.is_empty() {
        return std::ptr::null_mut();
    }
    let boxed: Box<[zimru_illustration_t]> = triples
        .into_iter()
        .map(|(width, height, scale)| zimru_illustration_t {
            width,
            height,
            scale,
        })
        .collect();
    // `into_boxed_slice` (which `collect::<Box<[_]>>` goes through) is
    // *guaranteed* to hand back an allocation whose size is exactly the
    // element count, reallocating if it has to. `shrink_to_fit`, which this
    // used to call, is explicitly best-effort: it may leave capacity > len,
    // and the matching free below then reconstructs the allocation with the
    // wrong size, which is undefined behaviour.
    Box::into_raw(boxed) as *mut zimru_illustration_t
}

/// Free an illustration array previously returned by
/// [`zimru_archive_illustrations`]. `count` must match the value
/// written into `*out_count`. Safe on a NULL pointer (no-op).
#[no_mangle]
pub unsafe extern "C" fn zimru_illustrations_free(ptr: *mut zimru_illustration_t, count: usize) {
    if !ptr.is_null() && count > 0 {
        // Mirror of the `Box<[_]>` the allocation was created as.
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
            ptr, count,
        )));
    }
}

/// Half-open title-order range `[*out_lo, *out_hi)` of entries in
/// namespace `ns` whose title starts with `prefix`. Returns `true` on
/// success (including empty matches, where `*out_lo == *out_hi`),
/// `false` with `*err` set on a parse failure. `prefix` is a
/// NUL-terminated UTF-8 string. Designed to back
/// `SuggestionSearcher` fallbacks; iterate the returned range and
/// resolve each index with `zimru_archive_entry_by_title_index`.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_title_prefix_range(
    arc: *const zimru_archive_t,
    ns: u8,
    prefix: *const c_char,
    out_lo: *mut u32,
    out_hi: *mut u32,
    err: *mut *mut zimru_error_t,
) -> bool {
    if arc.is_null() || prefix.is_null() || out_lo.is_null() || out_hi.is_null() {
        return false;
    }
    let prefix_str = match CStr::from_ptr(prefix).to_str() {
        Ok(s) => s,
        Err(_) => {
            set_err(err, crate::Error::BadUtf8(0));
            return false;
        }
    };
    match (*arc).inner.title_prefix_range(ns, prefix_str) {
        Ok(range) => {
            *out_lo = range.start;
            *out_hi = range.end;
            true
        }
        Err(e) => {
            set_err(err, e);
            false
        }
    }
}

/// Write the archive's trailing-MD5 checksum into `out` as a 32-byte
/// lowercase hex string (no NUL terminator, no hyphens). Returns
/// `false` with `*err` set if the archive has no checksum or the read
/// fails. `out` must point to at least 32 writable bytes.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_checksum_hex(
    arc: *const zimru_archive_t,
    out: *mut c_char,
    err: *mut *mut zimru_error_t,
) -> bool {
    if arc.is_null() || out.is_null() {
        return false;
    }
    let bytes = match (*arc).inner.checksum() {
        Ok(b) => b,
        Err(e) => {
            set_err(err, e);
            return false;
        }
    };
    static HEX: &[u8; 16] = b"0123456789abcdef";
    let out_bytes = std::slice::from_raw_parts_mut(out.cast::<u8>(), 32);
    for (i, &b) in bytes.iter().enumerate() {
        out_bytes[i * 2] = HEX[(b >> 4) as usize];
        out_bytes[i * 2 + 1] = HEX[(b & 0x0f) as usize];
    }
    true
}

/// Look up the archive's main entry. Returns NULL with `*err` set if the
/// archive has no main page.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_main_entry(
    arc: *const zimru_archive_t,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_entry_t {
    if arc.is_null() {
        set_err(err, crate::Error::NoMainEntry);
        return std::ptr::null_mut();
    }
    match (*arc).inner.main_entry() {
        Ok(e) => ENTRY_VTABLE.box_entry(e),
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// URL-pointer index of the archive's main entry, or
/// [`crate::header::NO_MAIN_PAGE`] (`0xFFFFFFFF`) when no main entry is set in the
/// header. Cheaper than [`zimru_archive_main_entry`] — avoids the
/// dirent parse and the entry-handle allocation — for callers that
/// only need the index (e.g. the libzim-shim's `getMainEntryIndex()`,
/// or zim-tools' equality checks against `entry.index()` while
/// iterating).
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_main_entry_index(arc: *const zimru_archive_t) -> u32 {
    if arc.is_null() {
        return crate::header::NO_MAIN_PAGE;
    }
    (*arc)
        .inner
        .main_entry_index()
        .unwrap_or(crate::header::NO_MAIN_PAGE)
}

/// Absolute on-disk byte offset of cluster `idx` (the byte where the
/// cluster's leading info-byte begins). Used by `zimsplit` /
/// `zimdump` to walk the cluster region by file position. Returns
/// `0` with `*err` set on out-of-range indices or read errors.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_cluster_offset(
    arc: *const zimru_archive_t,
    idx: u32,
    err: *mut *mut zimru_error_t,
) -> u64 {
    if arc.is_null() {
        set_err(err, crate::Error::BadClusterIndex(idx, 0));
        return 0;
    }
    match (*arc).inner.cluster_offset(idx) {
        Ok(off) => off,
        Err(e) => {
            set_err(err, e);
            0
        }
    }
}

/// Verify every URL-pointer-list entry resolves to a parseable dirent
/// within file bounds. Returns `true` on a clean archive, `false` on a
/// structural defect, `false` with `*err` set if the pointer list
/// itself can't be read. Designed as one of the per-check primitives
/// the libzim-shim's `IntegrityCheckList` / `validate()` aggregator
/// composes; callers that want a single yes/no can `&&` the set.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_check_dirent_ptrs(
    arc: *const zimru_archive_t,
    err: *mut *mut zimru_error_t,
) -> bool {
    if arc.is_null() {
        return false;
    }
    match (*arc).inner.check_dirent_ptrs() {
        Ok(b) => b,
        Err(e) => {
            set_err(err, e);
            false
        }
    }
}

/// Verify every dirent appears in `(namespace, url)` order in the
/// URL-pointer list. A `false` here would silently break every path
/// lookup on the archive (the binary search returns the wrong leaf or
/// `EntryNotFound`).
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_check_dirent_order(
    arc: *const zimru_archive_t,
    err: *mut *mut zimru_error_t,
) -> bool {
    if arc.is_null() {
        return false;
    }
    match (*arc).inner.check_dirent_order() {
        Ok(b) => b,
        Err(e) => {
            set_err(err, e);
            false
        }
    }
}

/// Verify the title-pointer list (legacy archives) or the modern
/// `X/listing/titleOrdered/v1` stream yields dirents in
/// `(namespace, title)` order. `entry_by_ns_title` is a binary search
/// over this ordering.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_check_title_index(
    arc: *const zimru_archive_t,
    err: *mut *mut zimru_error_t,
) -> bool {
    if arc.is_null() {
        return false;
    }
    match (*arc).inner.check_title_index() {
        Ok(b) => b,
        Err(e) => {
            set_err(err, e);
            false
        }
    }
}

/// Verify every cluster-pointer-list entry is in-bounds for the file.
/// Catches truncation between the end of the dirent region and the
/// trailing checksum.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_check_cluster_ptrs(
    arc: *const zimru_archive_t,
    err: *mut *mut zimru_error_t,
) -> bool {
    if arc.is_null() {
        return false;
    }
    match (*arc).inner.check_cluster_ptrs() {
        Ok(b) => b,
        Err(e) => {
            set_err(err, e);
            false
        }
    }
}

/// Verify every article-dirent's mimetype index resolves inside the
/// on-file mime-type list. Reserved values `0xFFFE` (linktarget) and
/// `0xFFFD` (deletedentry) are accepted as legal even though they sit
/// outside the list.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_check_mimetypes(
    arc: *const zimru_archive_t,
    err: *mut *mut zimru_error_t,
) -> bool {
    if arc.is_null() {
        return false;
    }
    match (*arc).inner.check_mimetypes() {
        Ok(b) => b,
        Err(e) => {
            set_err(err, e);
            false
        }
    }
}

/// Read a metadata value as raw bytes. Writes the byte count to `out_len`
/// and returns a borrowed pointer (lifetime tied to `arc`).
///
/// Returns NULL with `*err` set if the metadata key isn't present.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_metadata(
    arc: *const zimru_archive_t,
    name: *const c_char,
    out_len: *mut usize,
    err: *mut *mut zimru_error_t,
) -> *const u8 {
    if arc.is_null() || name.is_null() {
        set_err(err, crate::Error::EntryNotFound);
        return std::ptr::null();
    }
    let name_str = match CStr::from_ptr(name).to_str() {
        Ok(s) => s,
        Err(_) => {
            set_err(err, crate::Error::BadUtf8(0));
            return std::ptr::null();
        }
    };
    // Serve repeat reads of the same key from the per-key cache.
    let mut store = (*arc).metadata_values.lock().unwrap();
    if let Some(slot) = store.get(name_str) {
        if !out_len.is_null() {
            *out_len = slot.len() - 1;
        }
        return slot.as_ptr();
    }
    match (*arc).inner.get_metadata(name_str) {
        Ok(mut bytes) => {
            // Store the raw bytes verbatim (interior NULs included —
            // binary metadata like `M/Illustration_*` PNGs must round-
            // trip exactly) with a trailing NUL appended for C string
            // convenience; `*out_len` reports the original length.
            let len = bytes.len();
            bytes.push(0);
            let slot = store
                .entry(name_str.to_string())
                .or_insert_with(|| bytes.into_boxed_slice());
            if !out_len.is_null() {
                *out_len = len;
            }
            slot.as_ptr()
        }
        Err(e) => {
            set_err(err, e);
            std::ptr::null()
        }
    }
}

/// Byte length of the archive: the file size, or for a split archive
/// the sum of all part sizes.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_filesize(arc: *const zimru_archive_t) -> u64 {
    if arc.is_null() {
        return 0;
    }
    (*arc).inner.file_len()
}

/// Number of "article" entries — non-redirect content-namespace items
/// whose mimetype starts with `text/html`. Result is cached after the
/// first call (one O(N) walk over the content namespace). Returns 0
/// with `*err` set on read error.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_article_count(
    arc: *const zimru_archive_t,
    err: *mut *mut zimru_error_t,
) -> u64 {
    if arc.is_null() {
        return 0;
    }
    match (*arc).inner.article_count() {
        Ok(n) => n,
        Err(e) => {
            set_err(err, e);
            0
        }
    }
}

/// Number of "media" entries — non-redirect content-namespace items
/// that are NOT articles. Result shares the cache with
/// [`zimru_archive_article_count`].
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_media_count(
    arc: *const zimru_archive_t,
    err: *mut *mut zimru_error_t,
) -> u64 {
    if arc.is_null() {
        return 0;
    }
    match (*arc).inner.media_count() {
        Ok(n) => n,
        Err(e) => {
            set_err(err, e);
            0
        }
    }
}

/// Pick a pseudo-random entry from the content namespace. Suitable for
/// "random article" UI links; not for cryptographic use.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_random_entry(
    arc: *const zimru_archive_t,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_entry_t {
    if arc.is_null() {
        set_err(err, crate::Error::EntryNotFound);
        return std::ptr::null_mut();
    }
    match (*arc).inner.random_content_entry() {
        Ok(e) => ENTRY_VTABLE.box_entry(e),
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// Number of metadata keys in the archive. Derived from the same
/// cached key list `zimru_archive_metadata_key` indexes into, so the
/// documented `for (i = 0; i < count; i++)` enumeration can never see
/// an index the key lookup answers with NULL (a raw namespace-range
/// count could exceed the list when a corrupt dirent fails to parse).
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_metadata_keys_count(arc: *const zimru_archive_t) -> usize {
    if arc.is_null() {
        return 0;
    }
    cached_metadata_keys(&*arc).len()
}

/// Borrowed pointer to the i'th metadata key as a NUL-terminated string.
/// Lifetime tied to `arc`. Returns NULL if `idx` is out of range.
///
/// The key list is computed once on first call and cached on the
/// archive handle, so enumerating k keys costs one metadata-range walk
/// total instead of one per call.
#[no_mangle]
pub unsafe extern "C" fn zimru_archive_metadata_key(
    arc: *const zimru_archive_t,
    idx: usize,
) -> *const c_char {
    if arc.is_null() {
        return std::ptr::null();
    }
    match cached_metadata_keys(&*arc).get(idx) {
        Some(cs) => cs.as_ptr(),
        None => std::ptr::null(),
    }
}

/// The archive's metadata key names, computed once per handle. Shared
/// by `zimru_archive_metadata_keys_count` and
/// `zimru_archive_metadata_key` so count and list always agree.
fn cached_metadata_keys(arc: &zimru_archive_t) -> &Vec<CString> {
    arc.metadata_keys.get_or_init(|| {
        arc.inner
            .get_metadata_keys()
            .into_iter()
            .filter_map(|k| CString::new(k).ok())
            .collect()
    })
}
