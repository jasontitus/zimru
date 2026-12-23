//! Writer C ABI — wraps [`crate::writer::Creator`] so C callers can build
//! ZIM archives. This is the surface the libzim-shim's `zim::writer::*`
//! wrappers forward into, which in turn lets `zim-tools`' writer-side
//! binaries (`zimrecreate`, `zimwriterfs`, `zimdiff`, `zimpatch`) link
//! and run against the shim with no source changes.
//!
//! Lifecycle expected by callers:
//!
//! ```text
//! zimru_creator_new()
//!   → zimru_creator_set_*       (configuration; before any add_*)
//!   → zimru_creator_add_*       (item / metadata / illustration / redirect)
//!   → zimru_creator_write_to    (consumes the buffered work to disk)
//!   → zimru_creator_free        (the only legal call after write_to)
//! ```
//!
//! For bounded memory, call `zimru_creator_start_writing` after the
//! configuration and `zimru_creator_finish_writing` instead of `write_to`.
//!
//! After `zimru_creator_write_to` returns successfully the inner
//! [`Creator`] has been consumed; subsequent `set_*` / `add_*` /
//! `write_to` calls fail loudly rather than silently producing a
//! malformed second archive.
//!
//! Error protocol matches the rest of the C ABI: every fallible function
//! takes a `zimru_error_t **err` out-parameter, returns `false` (or NULL)
//! on failure, and the caller frees the error with `zimru_error_free`.

use std::ffi::{c_char, CStr};

use crate::cffi::error::{
    ffi_catch_infallible, invalid_argument, null_argument, set_err, zimru_error_t,
};
use crate::writer::{Creator, Item};
use crate::Compression;

/// Opaque writer handle. Owns a [`Creator`] until `zimru_creator_write_to`
/// consumes it. The chunked-item in-flight state lives on the underlying
/// `Creator`'s streamer (so the streaming-encode variant can take the
/// output file out from under the writer mid-item without aliasing).
pub struct zimru_creator_t {
    inner: Option<Creator>,
}

/// Catch panics across `extern "C"` writer calls, consuming `(*c).inner` if an
/// unexpected panic occurred so worker threads and staged temp files are torn
/// down cleanly and half-mutated writer state cannot be reused.
unsafe fn creator_catch<T>(
    c: *mut zimru_creator_t,
    err: *mut *mut zimru_error_t,
    fallback: T,
    f: impl FnOnce() -> T,
) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => {
            if !c.is_null() {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    (*c).inner = None;
                }));
            }
            set_err(
                err,
                crate::Error::Io(std::io::Error::other("internal panic in zimru C FFI")),
            );
            fallback
        }
    }
}

/// Resolve `c` to a `&mut Creator` or set `*err` and return `null_mut()`.
/// Centralises the NULL-check + already-finalized check that every
/// `set_*` / `add_*` entry point performs.
unsafe fn inner_mut(c: *mut zimru_creator_t, err: *mut *mut zimru_error_t) -> *mut Creator {
    if c.is_null() {
        set_err(err, null_argument());
        return std::ptr::null_mut();
    }
    match (*c).inner.as_mut() {
        Some(inner) => inner as *mut Creator,
        None => {
            set_err(
                err,
                crate::Error::Io(std::io::Error::other(
                    "zimru_creator: already finalized — call free, not set/add",
                )),
            );
            std::ptr::null_mut()
        }
    }
}

/// [`inner_mut`] for the settings that `start_writing` fixes. Sets `*err` and
/// returns NULL once the creator is streaming.
unsafe fn configurable_mut(
    c: *mut zimru_creator_t,
    setter: &str,
    err: *mut *mut zimru_error_t,
) -> *mut Creator {
    let inner = inner_mut(c, err);
    if !inner.is_null() && (*inner).is_streaming() {
        set_err(
            err,
            invalid_argument(format!("zimru_creator_{setter} called after start_writing")),
        );
        return std::ptr::null_mut();
    }
    inner
}

/// Convert a NUL-terminated C string to an owned `String`. Sets `*err`
/// on bad UTF-8 and returns `None`.
unsafe fn cstr_to_string(s: *const c_char, err: *mut *mut zimru_error_t) -> Option<String> {
    if s.is_null() {
        set_err(err, null_argument());
        return None;
    }
    match CStr::from_ptr(s).to_str() {
        Ok(s) => Some(s.to_string()),
        Err(_) => {
            set_err(err, crate::Error::BadUtf8(0));
            None
        }
    }
}

/// Copy `len` bytes from `data` into an owned `Vec<u8>`. Treats NULL +
/// zero-length as an empty vec; NULL + non-zero length is an error.
unsafe fn ptr_to_vec(data: *const u8, len: usize, err: *mut *mut zimru_error_t) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    if data.is_null() {
        set_err(err, null_argument());
        return None;
    }
    if len > isize::MAX as usize {
        set_err(err, invalid_argument("invalid input buffer"));
        return None;
    }
    Some(std::slice::from_raw_parts(data, len).to_vec())
}

/// Allocate a creator using Zstd and a 2 MiB cluster target. Zstd defaults
/// to level 19 when neither an explicit level nor `ZSTD_CLEVEL` is set.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_new() -> *mut zimru_creator_t {
    ffi_catch_infallible(std::ptr::null_mut(), || {
        Box::into_raw(Box::new(zimru_creator_t {
            inner: Some(Creator::new()),
        }))
    })
}

/// Free a creator. Safe to call on NULL. Discards any still-buffered
/// work if the creator was never finalized.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_free(c: *mut zimru_creator_t) {
    ffi_catch_infallible((), || {
        if !c.is_null() {
            drop(Box::from_raw(c));
        }
    });
}

/// Set the cluster compression algorithm by ZIM info-byte ID:
///
/// * `1` — uncompressed (`Compression::None`)
/// * `4` — xz / lzma2 (`Compression::Xz`)
/// * `5` — zstd, the default (`Compression::Zstd`)
///
/// Other IDs return `false` with `*err` set to
/// [`crate::cffi::error::zimru_error_code_t::UnsupportedCompression`].
/// Must be called before `zimru_creator_start_writing`; returns `false` with
/// `*err` set afterwards.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_set_compression(
    c: *mut zimru_creator_t,
    compression_id: u8,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let inner = configurable_mut(c, "set_compression", err);
        if inner.is_null() {
            return false;
        }
        let comp = match compression_id {
            1 => Compression::None,
            4 => Compression::Xz,
            5 => Compression::Zstd,
            other => {
                set_err(err, crate::Error::UnsupportedCompression(other));
                return false;
            }
        };
        (*inner).set_compression(comp);
        true
    })
}

/// Set the compression level for the active algorithm. Range and meaning
/// are algorithm-specific:
///
/// * Zstd — levels 1 through 22, negative fast levels, or 0 for codec default 3.
///   Default `19` when `ZSTD_CLEVEL` is unset.
/// * Xz — `0..=9`. Default `3`.
/// * None — ignored.
///
/// Must be called before `zimru_creator_start_writing`; returns `false` with
/// `*err` set afterwards.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_set_compression_level(
    c: *mut zimru_creator_t,
    level: i32,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let inner = configurable_mut(c, "set_compression_level", err);
        if inner.is_null() {
            return false;
        }
        (*inner).set_compression_level(level);
        true
    })
}

/// Set the per-cluster decompressed-payload byte target. The bin-packer
/// closes the current cluster once its accumulated payload would exceed
/// this. Default 2 MiB matches `zimwriterfs` / `zimrecreate`. Must be called
/// before `zimru_creator_start_writing`; returns `false` with `*err` set
/// afterwards.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_set_cluster_size_target(
    c: *mut zimru_creator_t,
    bytes: usize,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let inner = configurable_mut(c, "set_cluster_size_target", err);
        if inner.is_null() {
            return false;
        }
        (*inner).set_cluster_size_target(bytes);
        true
    })
}

/// Set the archive UUID. `uuid` must point to 16 readable bytes; the
/// bytes are copied (caller retains ownership). Valid until the archive is
/// finalized, including in streaming mode.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_set_uuid(
    c: *mut zimru_creator_t,
    uuid: *const u8,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        if uuid.is_null() {
            set_err(err, null_argument());
            return false;
        }
        let inner = inner_mut(c, err);
        if inner.is_null() {
            return false;
        }
        let mut bytes = [0u8; 16];
        std::ptr::copy_nonoverlapping(uuid, bytes.as_mut_ptr(), 16);
        (*inner).set_uuid(bytes);
        true
    })
}

/// Declare the archive's main page. A `W/mainPage` redirect to
/// `C/<main_path>` is written at finalize time, matching how libzim
/// readers locate the main page.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_set_main_path(
    c: *mut zimru_creator_t,
    main_path: *const c_char,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let Some(path) = cstr_to_string(main_path, err) else {
            return false;
        };
        let inner = inner_mut(c, err);
        if inner.is_null() {
            return false;
        }
        if let Err(e) = (*inner).try_set_main_path(path) {
            set_err(err, e);
            return false;
        }
        true
    })
}

/// Add a content-namespace item (stored at `C/<path>`). `content` /
/// `content_len` is copied — the caller retains ownership of the input
/// buffer. Empty payloads (`content_len == 0`) are permitted.
///
/// A duplicate namespace/path returns false and sets the optional error.
///
/// **Namespace-prefix shortcut.** A `path` of the form `"X/<rest>"`
/// (with non-empty `<rest>`) is routed to the `X` namespace with the
/// dirent URL set to `<rest>`. This is the surface the libzim-shim's
/// fulltext-index emission uses — `"X/fulltext/xapian"` becomes
/// `{ns:'X', url:"fulltext/xapian"}` so reader-side
/// `xapian_loader.cpp` finds it. Other namespaces (M, W, Z, …) are
/// **not** peeled here; use [`zimru_creator_add_item_in_namespace`]
/// for those.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_add_item(
    c: *mut zimru_creator_t,
    path: *const c_char,
    title: *const c_char,
    mimetype: *const c_char,
    content: *const u8,
    content_len: usize,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let Some(path_str) = cstr_to_string(path, err) else {
            return false;
        };
        let Some(title_str) = cstr_to_string(title, err) else {
            return false;
        };
        let Some(mime_str) = cstr_to_string(mimetype, err) else {
            return false;
        };
        let Some(bytes) = ptr_to_vec(content, content_len, err) else {
            return false;
        };
        let inner = inner_mut(c, err);
        if inner.is_null() {
            return false;
        }
        let item = if let Some(rest) = path_str.strip_prefix("X/") {
            if rest.is_empty() {
                Item::new(path_str, title_str, mime_str, bytes)
            } else {
                Item::in_namespace(b'X', rest.to_string(), title_str, mime_str, bytes)
            }
        } else {
            Item::new(path_str, title_str, mime_str, bytes)
        };
        if let Err(e) = (*inner).try_add_item(item) {
            set_err(err, e);
            return false;
        }
        true
    })
}

/// Add an item under an explicit namespace. `namespace` is the
/// single-byte ZIM namespace identifier (`'C'`, `'M'`, `'W'`, `'X'`,
/// `'Z'`, …); `url` is used verbatim as the dirent URL — no prefix
/// peeling. Use this when the caller already knows the target
/// namespace and wants to bypass [`zimru_creator_add_item`]'s
/// `"X/<rest>"` shortcut (or needs to write into a namespace other
/// than `C` or `X`).
///
/// Routing semantics:
///
/// * `'C'` (`0x43`) — same as [`zimru_creator_add_item`] without a
///   prefix. The default content namespace.
/// * `'M'` (`0x4D`) — metadata. [`zimru_creator_add_metadata`] is the
///   normal entry point but explicit-namespace works for callers that
///   need a non-default mimetype outside the metadata pipeline.
/// * `'X'` (`0x58`) — fulltext / title indexes (`X/fulltext/xapian`,
///   `X/title/xapian`). The libzim-shim writer uses this on
///   `finishZimCreation` after compacting its in-memory Glass DB.
/// * Other namespaces — accepted; the writer emits the dirent under
///   the requested namespace without further validation.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_add_item_in_namespace(
    c: *mut zimru_creator_t,
    namespace: u8,
    url: *const c_char,
    title: *const c_char,
    mimetype: *const c_char,
    content: *const u8,
    content_len: usize,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let Some(url_str) = cstr_to_string(url, err) else {
            return false;
        };
        let Some(title_str) = cstr_to_string(title, err) else {
            return false;
        };
        let Some(mime_str) = cstr_to_string(mimetype, err) else {
            return false;
        };
        let Some(bytes) = ptr_to_vec(content, content_len, err) else {
            return false;
        };
        let inner = inner_mut(c, err);
        if inner.is_null() {
            return false;
        }
        if let Err(e) = (*inner).try_add_item(Item::in_namespace(
            namespace, url_str, title_str, mime_str, bytes,
        )) {
            set_err(err, e);
            return false;
        }
        true
    })
}

/// Add a metadata entry under `M/<name>`. `mimetype` is recorded
/// verbatim in the dirent — typical values are
/// `text/plain;charset=utf-8` (Title, Language, Description, …) and
/// `image/png` (favicons on legacy archives).
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_add_metadata(
    c: *mut zimru_creator_t,
    name: *const c_char,
    mimetype: *const c_char,
    content: *const u8,
    content_len: usize,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let Some(name_str) = cstr_to_string(name, err) else {
            return false;
        };
        let Some(mime_str) = cstr_to_string(mimetype, err) else {
            return false;
        };
        let Some(bytes) = ptr_to_vec(content, content_len, err) else {
            return false;
        };
        let inner = inner_mut(c, err);
        if inner.is_null() {
            return false;
        }
        if let Err(e) = (*inner).try_add_metadata_with_mimetype(name_str, mime_str, bytes) {
            set_err(err, e);
            return false;
        }
        true
    })
}

/// Add a square illustration of `side` pixels, stored at
/// `M/Illustration_<side>x<side>@1`. `png` / `png_len` is copied — the
/// caller retains ownership.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_add_illustration(
    c: *mut zimru_creator_t,
    side: u32,
    png: *const u8,
    png_len: usize,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let Some(bytes) = ptr_to_vec(png, png_len, err) else {
            return false;
        };
        let inner = inner_mut(c, err);
        if inner.is_null() {
            return false;
        }
        if let Err(e) = (*inner).try_add_illustration(side, bytes) {
            set_err(err, e);
            return false;
        }
        true
    })
}

/// Add a content-namespace redirect: `C/<path>` → `C/<target_path>`.
/// The target is resolved at finalize time; an unresolved target is a
/// hard failure of `zimru_creator_write_to`.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_add_redirection(
    c: *mut zimru_creator_t,
    path: *const c_char,
    title: *const c_char,
    target_path: *const c_char,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let Some(path_str) = cstr_to_string(path, err) else {
            return false;
        };
        let Some(title_str) = cstr_to_string(title, err) else {
            return false;
        };
        let Some(target_str) = cstr_to_string(target_path, err) else {
            return false;
        };
        let inner = inner_mut(c, err);
        if inner.is_null() {
            return false;
        }
        if let Err(e) = (*inner).try_add_redirection(path_str, title_str, target_str) {
            set_err(err, e);
            return false;
        }
        true
    })
}

/// Add an alias entry. zimru does not yet implement true aliases (which
/// would be a type-preserving copy of the target dirent under a new
/// path/title); the implementation currently produces a redirect, which
/// downstream readers handle gracefully. Callers that *require* alias
/// semantics should test for a follow-up zimru release before relying
/// on this.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_add_alias(
    c: *mut zimru_creator_t,
    path: *const c_char,
    title: *const c_char,
    target_path: *const c_char,
    err: *mut *mut zimru_error_t,
) -> bool {
    zimru_creator_add_redirection(c, path, title, target_path, err)
}

/// Materialize the archive at `path`. Consumes the buffered work — on
/// success the only legal next call is `zimru_creator_free`. On failure
/// `*err` is set and the creator's inner state has still been consumed.
///
/// Output is staged next to `path` and renamed over it on success. After a
/// failure, a file at `path` is the one that was there before the call: do
/// not delete it.
///
/// On a creator in streaming mode, `path` must be the one passed to
/// `zimru_creator_start_writing`; the call then acts as
/// [`zimru_creator_finish_writing`]. With another `path` it returns `false`
/// with `*err` set and leaves the creator as it was.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_write_to(
    c: *mut zimru_creator_t,
    path: *const c_char,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        if c.is_null() {
            set_err(err, null_argument());
            return false;
        }
        let Some(path_str) = cstr_to_string(path, err) else {
            return false;
        };
        let path = std::path::PathBuf::from(path_str);
        if let Some(started) = (*c).inner.as_ref().and_then(Creator::streaming_path) {
            if started != path {
                set_err(
                    err,
                    invalid_argument(format!(
                        "zimru_creator_write_to: already writing to {}",
                        started.display()
                    )),
                );
                return false;
            }
        }
        let Some(creator) = (*c).inner.take() else {
            set_err(
                err,
                crate::Error::Io(std::io::Error::other(
                    "zimru_creator: already finalized — call free, not write_to",
                )),
            );
            return false;
        };
        match creator.write_to(path) {
            Ok(()) => true,
            Err(e) => {
                set_err(err, e);
                false
            }
        }
    })
}

/// Open `path` for streaming output and switch the creator to
/// streaming mode. After this call returns true, every
/// `add_item` / `add_metadata` / `add_redirection` /
/// `add_illustration` call bin-packs the content into the in-flight
/// cluster and stream-encodes-and-writes to disk as the cluster
/// fills. Peak memory also depends on individual item size, the writer's
/// queued work and per-entry metadata. This C API buffers chunked bodies
/// until `zimru_creator_end_item`, except large items begun with
/// [`zimru_creator_begin_item_exact`].
///
/// Any work already added via the buffered path before this call
/// is drained into the stream here.
///
/// After `start_writing` succeeds, call `add_*` and friends as
/// usual, then call [`zimru_creator_finish_writing`] to produce the
/// final archive. Output is staged next to `path`, which keeps its previous
/// contents until then. Freeing the creator first discards the staged output.
///
/// Errors:
///
/// * `path` is unreadable as UTF-8 → `*err` set, returns `false`.
/// * Output file can't be created → `*err` set, returns `false`. Work added
///   so far is kept, so the call can be repeated with another path.
/// * Already in streaming mode → `*err` set, returns `false`.
/// * Writing the buffered work fails → `*err` set, returns `false`. This ends
///   the build: later calls fail with the same cause, and only `free` is useful.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_start_writing(
    c: *mut zimru_creator_t,
    path: *const c_char,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let Some(path_str) = cstr_to_string(path, err) else {
            return false;
        };
        let inner = inner_mut(c, err);
        if inner.is_null() {
            return false;
        }
        match (*inner).start_writing(std::path::PathBuf::from(path_str)) {
            Ok(()) => true,
            Err(e) => {
                set_err(err, e);
                false
            }
        }
    })
}

/// Finalize a streaming-mode creator: encode the last cluster,
/// write the URL / title / cluster pointer tables and the dirent
/// region, fill the mime list at offset 80, write the final
/// header, append the MD5 trailer. Consumes the creator on
/// success.
///
/// Errors:
///
/// * Creator was never started via `start_writing` → `*err` set,
///   returns `false`. The creator handle remains valid; caller can
///   either `start_writing` it now or `free` it.
/// * An earlier call ended the build → `*err` set to that cause, returns
///   `false`. Inner creator is consumed.
/// * Mid-finalize I/O failure or unresolved redirect → `*err` set,
///   returns `false`. Inner creator is consumed; only legal next
///   call is `free`.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_finish_writing(
    c: *mut zimru_creator_t,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        if c.is_null() {
            set_err(err, null_argument());
            return false;
        }
        let Some(creator) = (*c).inner.as_ref() else {
            set_err(
                err,
                crate::Error::Io(std::io::Error::other(
                    "zimru_creator: already finalized — call free, not finish_writing",
                )),
            );
            return false;
        };
        if !creator.is_streaming() {
            set_err(
                err,
                crate::Error::Io(std::io::Error::other(
                    "zimru_creator: finish_writing called before start_writing",
                )),
            );
            return false;
        }
        let creator = (*c).inner.take().expect("creator checked above");
        match creator.finish_writing() {
            Ok(()) => true,
            Err(e) => {
                set_err(err, e);
                false
            }
        }
    })
}

/// Begin a chunked item — the caller will follow up with one or
/// more [`zimru_creator_item_chunk`] calls and a single
/// [`zimru_creator_end_item`] call to finalise. Useful for callers
/// with streaming content sources (e.g. libzim's
/// `ContentProvider::feed()`) that want to avoid slurping the
/// entire body into one buffer before handing it to zimru.
///
/// `path` honours the same `X/<rest>` namespace-prefix shortcut as
/// [`zimru_creator_add_item`]; pass `'X'` (or any single-byte
/// namespace) explicitly via `namespace` to bypass the prefix logic.
/// Pass `0` for `namespace` to use the default routing
/// (`X/...` peel, otherwise `'C'`).
///
/// `size_hint` is non-binding: the body may be shorter or longer.
/// Currently ignored; chunks are buffered until `end_item`. Pass `0`
/// when the size is unknown.
///
/// Errors:
///
/// * Creator not in streaming mode → `*err` set, returns `false`.
///   Call `start_writing` first.
/// * Another chunked item is already in flight → `*err` set,
///   returns `false`. Call `end_item` before starting a new one.
/// * Invalid or duplicate path → `*err` set, returns `false`. No item is
///   started.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_begin_item(
    c: *mut zimru_creator_t,
    namespace: u8,
    path: *const c_char,
    title: *const c_char,
    mimetype: *const c_char,
    size_hint: usize,
    err: *mut *mut zimru_error_t,
) -> bool {
    let _ = size_hint;
    begin_item_impl(c, namespace, path, title, mimetype, None, None, err)
}

/// Begin a chunked item with a known exact byte length, enabling the
/// bounded-memory streaming Zstandard / raw cluster path on large items
/// (>= 256 MiB by default) without buffering the full body in RAM.
///
/// `compress_override`: `-1` uses the creator default, `0` forces raw
/// storage, and `1` forces the creator's configured compression.
///
/// The chunks must add up to `exact_size`: a chunk beyond it is refused by
/// [`zimru_creator_item_chunk`], and [`zimru_creator_end_item`] refuses an
/// item that is still short. Other errors are as for
/// [`zimru_creator_begin_item`].
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_begin_item_exact(
    c: *mut zimru_creator_t,
    namespace: u8,
    path: *const c_char,
    title: *const c_char,
    mimetype: *const c_char,
    exact_size: u64,
    compress_override: i8,
    err: *mut *mut zimru_error_t,
) -> bool {
    let compress = match compress_override {
        -1 => None,
        0 => Some(false),
        1 => Some(true),
        other => {
            creator_catch(c, err, (), || {
                set_err(
                    err,
                    invalid_argument(format!(
                        "invalid compress_override {other}; expected -1 (default), 0 (raw), or 1 (compress)"
                    )),
                );
            });
            return false;
        }
    };
    begin_item_impl(
        c,
        namespace,
        path,
        title,
        mimetype,
        Some(exact_size),
        compress,
        err,
    )
}

#[allow(clippy::too_many_arguments)]
unsafe fn begin_item_impl(
    c: *mut zimru_creator_t,
    namespace: u8,
    path: *const c_char,
    title: *const c_char,
    mimetype: *const c_char,
    expected_size: Option<u64>,
    compress: Option<bool>,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let Some(path_str) = cstr_to_string(path, err) else {
            return false;
        };
        let Some(title_str) = cstr_to_string(title, err) else {
            return false;
        };
        let Some(mime_str) = cstr_to_string(mimetype, err) else {
            return false;
        };
        let inner = inner_mut(c, err);
        if inner.is_null() {
            return false;
        }
        let creator: &mut Creator = &mut *inner;

        let (resolved_ns, resolved_path) = if namespace == 0 {
            if let Some(rest) = path_str.strip_prefix("X/") {
                if rest.is_empty() {
                    (None, path_str)
                } else {
                    (Some(b'X'), rest.to_string())
                }
            } else {
                (None, path_str)
            }
        } else {
            (Some(namespace), path_str)
        };

        match creator.begin_chunked_item(
            resolved_ns,
            resolved_path,
            title_str,
            mime_str,
            expected_size,
            compress,
        ) {
            Ok(()) => true,
            Err(e) => {
                set_err(err, e);
                false
            }
        }
    })
}

/// Append a chunk of body bytes to the in-flight chunked item.
/// The bytes are copied or encoded before the call returns. An empty chunk
/// (`len == 0`, `chunk` may be NULL) adds no bytes to an active item.
///
/// Errors:
///
/// * No item in flight → `*err` set, returns `false`. Call
///   `begin_item` first.
/// * Chunk exceeds the size given to `begin_item_exact` → `*err` set, returns
///   `false`. No bytes are added; the item stays in flight.
/// * Encode or write error on a large item → `*err` set, returns `false`.
///   This ends the build; only `free` is useful.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_item_chunk(
    c: *mut zimru_creator_t,
    chunk: *const u8,
    len: usize,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        if len != 0 && chunk.is_null() {
            set_err(err, null_argument());
            return false;
        }
        if len > isize::MAX as usize {
            set_err(err, invalid_argument("invalid chunk buffer"));
            return false;
        }
        let inner = inner_mut(c, err);
        if inner.is_null() {
            return false;
        }
        let creator: &mut Creator = &mut *inner;
        let slice = if len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(chunk, len)
        };
        match creator.chunked_item_chunk(slice) {
            Ok(()) => true,
            Err(e) => {
                set_err(err, e);
                false
            }
        }
    })
}

/// Finalise the in-flight chunked item — pushes it through the
/// streaming bin-packer (same path as `add_item`). After this
/// returns successfully, no item is in flight; the caller can
/// `begin_item` again or proceed to `finish_writing`.
///
/// Errors:
///
/// * No item in flight → `*err` set, returns `false`.
/// * Fewer bytes than the size given to `begin_item_exact` → `*err` set,
///   returns `false`. The item stays in flight, so the missing bytes can
///   still be appended.
/// * Internal write/encode error during the (potentially
///   triggered) cluster flush → `*err` set, returns `false`. This ends the
///   build; only `free` is useful.
#[no_mangle]
pub unsafe extern "C" fn zimru_creator_end_item(
    c: *mut zimru_creator_t,
    err: *mut *mut zimru_error_t,
) -> bool {
    creator_catch(c, err, false, || {
        let inner = inner_mut(c, err);
        if inner.is_null() {
            return false;
        }
        let creator: &mut Creator = &mut *inner;
        match creator.end_chunked_item() {
            Ok(()) => true,
            Err(e) => {
                set_err(err, e);
                false
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cffi::error::{
        zimru_error_code, zimru_error_code_t, zimru_error_free, zimru_error_message,
    };
    use std::ffi::CString;
    use std::ptr::null_mut;

    /// Take the error in `slot`, returning its code and message.
    unsafe fn take(slot: &mut *mut zimru_error_t) -> (i32, String) {
        assert!(!slot.is_null(), "expected an error");
        let message = CStr::from_ptr(zimru_error_message(*slot));
        let taken = (
            zimru_error_code(*slot),
            message.to_string_lossy().into_owned(),
        );
        zimru_error_free(*slot);
        *slot = null_mut();
        taken
    }

    #[test]
    fn streaming_calls_that_cannot_take_effect_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let c_path = |name: &str| CString::new(dir.path().join(name).to_str().unwrap()).unwrap();
        let (started, other) = (c_path("started.zim"), c_path("other.zim"));
        let invalid = zimru_error_code_t::InvalidArgument as i32;
        let mut err = null_mut();
        unsafe {
            let c = zimru_creator_new();
            assert!(zimru_creator_set_compression(c, 4, &mut err));
            assert!(zimru_creator_set_compression_level(c, 1, &mut err));
            assert!(zimru_creator_set_cluster_size_target(c, 4096, &mut err));
            assert!(zimru_creator_start_writing(c, started.as_ptr(), &mut err));

            assert!(!zimru_creator_set_compression(c, 5, &mut err));
            assert_eq!(take(&mut err).0, invalid);
            assert!(!zimru_creator_set_compression_level(c, 2, &mut err));
            assert_eq!(take(&mut err).0, invalid);
            assert!(!zimru_creator_set_cluster_size_target(c, 1, &mut err));
            assert_eq!(take(&mut err).0, invalid);
            assert!(zimru_creator_set_uuid(c, [7; 16].as_ptr(), &mut err));

            assert!(!zimru_creator_write_to(c, other.as_ptr(), &mut err));
            let (code, message) = take(&mut err);
            assert_eq!(code, invalid);
            assert!(message.contains("started.zim"), "got {message}");
            // The refused calls left the build usable.
            assert!(zimru_creator_write_to(c, started.as_ptr(), &mut err));
            assert!(err.is_null());
            zimru_creator_free(c);
        }
        assert!(!dir.path().join("other.zim").exists());
        let archive = crate::Archive::open(dir.path().join("started.zim")).unwrap();
        assert_eq!(archive.uuid().into_bytes(), [7; 16]);
    }

    #[test]
    fn finish_after_a_failed_build_reports_the_cause() {
        let dir = tempfile::tempdir().unwrap();
        let path = CString::new(dir.path().join("out.zim").to_str().unwrap()).unwrap();
        let mut err = null_mut();
        unsafe {
            let c = zimru_creator_new();
            assert!(!zimru_creator_finish_writing(c, &mut err));
            assert!(take(&mut err).1.contains("before start_writing"));
            // Two types that each fit the MIME table, but not together.
            for name in ["a", "b"] {
                let mime = CString::new(format!("text/{}", name.repeat(40_000))).unwrap();
                let name = CString::new(name).unwrap();
                let (n, m) = (name.as_ptr(), mime.as_ptr());
                assert!(zimru_creator_add_item(
                    c,
                    n,
                    n,
                    m,
                    b"x".as_ptr(),
                    1,
                    &mut err
                ));
            }
            assert!(!zimru_creator_start_writing(c, path.as_ptr(), &mut err));
            let cause = take(&mut err).1;
            assert!(!zimru_creator_finish_writing(c, &mut err));
            let later = take(&mut err).1;
            assert!(later.contains(&cause), "{later:?} lacks {cause:?}");
            zimru_creator_free(c);
        }
    }

    #[test]
    fn null_arguments_are_invalid_arguments() {
        let mut err = null_mut();
        unsafe {
            assert!(!zimru_creator_write_to(
                null_mut(),
                std::ptr::null(),
                &mut err
            ));
            assert_eq!(take(&mut err).0, zimru_error_code_t::InvalidArgument as i32);
        }
    }
}
