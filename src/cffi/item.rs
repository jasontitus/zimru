use std::ffi::{c_char, c_void, CString};
use std::sync::Arc;

use crate::cffi::blob::{zimru_blob_t, BLOB_VTABLE};
use crate::cffi::error::{ffi_catch, ffi_catch_infallible, null_argument, set_err, zimru_error_t};
use crate::{Cluster, Item};

/// Opaque item handle. Holds a Rust `Item` plus owned `CString`s for
/// `path` and `mimetype` so the C-side `const char*` returned by the
/// accessors stays valid for the item's lifetime.
pub struct zimru_item_t {
    pub(crate) inner: Item,
    path: CString,
    mimetype: CString,
}

pub(crate) struct ItemVtable;
pub(crate) const ITEM_VTABLE: ItemVtable = ItemVtable;

impl ItemVtable {
    pub(crate) fn box_item(&self, it: Item) -> *mut zimru_item_t {
        let path = CString::new(it.path()).unwrap_or_else(|_| CString::new("").unwrap());
        let mimetype = CString::new(it.mimetype()).unwrap_or_else(|_| CString::new("").unwrap());
        Box::into_raw(Box::new(zimru_item_t {
            inner: it,
            path,
            mimetype,
        }))
    }
}

/// Free a `zimru_item_t`.
#[no_mangle]
pub unsafe extern "C" fn zimru_item_free(it: *mut zimru_item_t) {
    ffi_catch_infallible((), || {
        if !it.is_null() {
            drop(Box::from_raw(it));
        }
    });
}

/// NUL-terminated path. Lifetime tied to the item.
#[no_mangle]
pub unsafe extern "C" fn zimru_item_path(it: *const zimru_item_t) -> *const c_char {
    ffi_catch_infallible(std::ptr::null(), || {
        if it.is_null() {
            return std::ptr::null();
        }
        (*it).path.as_ptr()
    })
}

/// NUL-terminated MIME type. Lifetime tied to the item.
#[no_mangle]
pub unsafe extern "C" fn zimru_item_mimetype(it: *const zimru_item_t) -> *const c_char {
    ffi_catch_infallible(std::ptr::null(), || {
        if it.is_null() {
            return std::ptr::null();
        }
        (*it).mimetype.as_ptr()
    })
}

/// Single-byte namespace of the resolved entry this item belongs to
/// (e.g. `'C'`, `'A'`, `'I'`). On items obtained via redirect-following
/// lookups this is the redirect *target's* namespace, which may differ
/// from the source entry's namespace on legacy cross-namespace
/// redirects. Returns `0` on a NULL item.
#[no_mangle]
pub unsafe extern "C" fn zimru_item_namespace(it: *const zimru_item_t) -> u8 {
    ffi_catch_infallible(0, || {
        if it.is_null() {
            return 0;
        }
        (*it).inner.namespace()
    })
}

/// Cluster index this item's bytes live in. Combine with
/// [`crate::cffi::archive::zimru_archive_cluster_offset`] to find where the cluster starts
/// in the file, or with [`zimru_item_blob_index`] +
/// [`zimru_item_direct_access`] to address the blob within the
/// cluster. Returns `0` on a NULL item — callers that care must not
/// call this without a non-NULL `it`.
#[no_mangle]
pub unsafe extern "C" fn zimru_item_cluster_index(it: *const zimru_item_t) -> u32 {
    ffi_catch_infallible(0, || {
        if it.is_null() {
            return 0;
        }
        (*it).inner.cluster_index()
    })
}

/// Blob index within the item's cluster. Together with
/// [`zimru_item_cluster_index`] this is the `(cluster, blob)` pair
/// `zimcheck` and similar tools use to talk about an item's physical
/// position. Returns `0` on a NULL item.
#[no_mangle]
pub unsafe extern "C" fn zimru_item_blob_index(it: *const zimru_item_t) -> u32 {
    ffi_catch_infallible(0, || {
        if it.is_null() {
            return 0;
        }
        (*it).inner.blob_index()
    })
}

/// Decompressed size of the item's data. Returns 0 with `*err` set if
/// the cluster cannot be decoded.
#[no_mangle]
pub unsafe extern "C" fn zimru_item_size(
    it: *const zimru_item_t,
    err: *mut *mut zimru_error_t,
) -> u64 {
    ffi_catch(err, 0, || {
        if it.is_null() {
            return 0;
        }
        match (*it).inner.size() {
            Ok(n) => n,
            Err(e) => {
                set_err(err, e);
                0
            }
        }
    })
}

/// Direct-access info for an item. POD struct populated by
/// [`zimru_item_direct_access`]; mirrors [`crate::DirectAccess`].
///
/// When `is_direct` is `true`, the range is relative to the original
/// archive source. Read it using `zimru_archive_read_at` on that archive or
/// `zimru_item_read_at` on this item. Reopening the pathname after an archive
/// replacement may select a different file.
///
/// When `is_direct` is `false`, the item lives in a compressed
/// cluster; fall back to [`zimru_item_get_data`] for normal access.
#[repr(C)]
pub struct zimru_direct_access_t {
    pub is_direct: bool,
    pub file_offset: u64,
    pub size: u64,
}

/// Populate `out` with direct-access info for the item. Safe on a
/// NULL `it` or `out` (no-op).
#[no_mangle]
pub unsafe extern "C" fn zimru_item_direct_access(
    it: *const zimru_item_t,
    out: *mut zimru_direct_access_t,
) {
    ffi_catch_infallible((), || {
        if it.is_null() || out.is_null() {
            return;
        }
        let cluster = (*it).inner.cluster_index();
        let blob = (*it).inner.blob_index();
        let info = (*it)
            .inner
            .archive()
            .blob_direct_access(cluster, blob)
            .unwrap_or(crate::DirectAccess {
                is_direct: false,
                file_offset: 0,
                size: 0,
            });
        (*out).is_direct = info.is_direct;
        (*out).file_offset = info.file_offset;
        (*out).size = info.size;
    });
}

/// Read the item's data as a heap-allocated blob handle. Caller frees
/// with `zimru_blob_free`.
#[no_mangle]
pub unsafe extern "C" fn zimru_item_get_data(
    it: *const zimru_item_t,
    err: *mut *mut zimru_error_t,
) -> *mut zimru_blob_t {
    ffi_catch(err, std::ptr::null_mut(), || {
        if it.is_null() {
            set_err(err, null_argument());
            return std::ptr::null_mut();
        }
        match (*it).inner.get_data() {
            Ok(blob) => BLOB_VTABLE.box_blob(blob),
            Err(e) => {
                set_err(err, e);
                std::ptr::null_mut()
            }
        }
    })
}

/// Pinned blob view: a borrowed `(data, size)` slice into the
/// item's decompressed cluster, plus an opaque pin handle that keeps
/// the underlying cluster alive even if the LRU cluster cache evicts
/// the entry. Designed for hot-path consumers (servers serving content
/// per-request) that would otherwise pay one heap allocation per call
/// for the `zimru_blob_t*` wrapper.
///
/// Populated by [`zimru_item_blob_view`]; released by
/// [`zimru_blob_view_release`]. Treat `_pin` as opaque — it is not a
/// data pointer.
#[repr(C)]
pub struct zimru_blob_view_t {
    pub data: *const u8,
    pub size: u64,
    /// Opaque cluster-pin handle. Pass to
    /// [`zimru_blob_view_release`]; do not dereference. NULL means the
    /// view has already been released (or was never populated).
    pub _pin: *const c_void,
}

/// Read item content starting at the item-relative byte `offset`, including
/// items in compressed clusters. Writes up to `len` bytes to `dst` and the
/// count to `out_read`. The count may be short, and is zero at EOF.
/// On failure returns false, sets the optional error, and reports the number
/// of bytes already copied. `dst` may be NULL when `len` is zero.
#[no_mangle]
pub unsafe extern "C" fn zimru_item_read_at(
    it: *const zimru_item_t,
    offset: u64,
    dst: *mut u8,
    len: usize,
    out_read: *mut usize,
    err: *mut *mut zimru_error_t,
) -> bool {
    ffi_catch(err, false, || {
        // One call copies in chunks. Resolve the item once, so a compressed
        // item is decoded once even when its cluster cannot be cached.
        let mut body = None;
        super::read::copy_read_at(it, offset, dst, len, out_read, err, |it, pos, buf| {
            let body = match &body {
                Some(body) => body,
                None => body.insert(it.inner.body()?),
            };
            it.inner.read_body_at(body, pos, buf)
        })
    })
}

/// Populate `out` with a borrowed view of the item's bytes plus a pin
/// handle that keeps them alive. Returns `false` with `*err` set on
/// any failure (cluster decode error, bad blob index, NULL inputs).
/// Avoids the extra blob-handle allocation of [`zimru_item_get_data`].
/// A cache miss still reads and materializes the cluster, including
/// decompression for compressed items. The pin must be released exactly once
/// with [`zimru_blob_view_release`].
/// Initialize a new view to all zeros, release it before repopulating it,
/// and keep the sole owning instance. A struct copy does not acquire a pin.
/// A failed call leaves the destination unchanged. A successful view can
/// outlive its item and archive.
#[no_mangle]
pub unsafe extern "C" fn zimru_item_blob_view(
    it: *const zimru_item_t,
    out: *mut zimru_blob_view_t,
    err: *mut *mut zimru_error_t,
) -> bool {
    ffi_catch(err, false, || {
        if it.is_null() || out.is_null() {
            set_err(err, null_argument());
            return false;
        }
        let (cluster, range) = match (*it).inner.pinned_blob() {
            Ok(t) => t,
            Err(e) => {
                set_err(err, e);
                return false;
            }
        };
        let payload = cluster.payload();
        (*out).data = payload[range.clone()].as_ptr();
        (*out).size = range.len() as u64;
        (*out)._pin = Arc::into_raw(cluster) as *const c_void;
        true
    })
}

/// Warm the OS page cache by reading this uncompressed item's region
/// sequentially from the original archive source. The operating system
/// controls how long the pages stay resident. Compressed items are skipped.
/// Returns false with an error on a NULL item or a read failure.
#[no_mangle]
pub unsafe extern "C" fn zimru_item_warmup(
    it: *const zimru_item_t,
    err: *mut *mut zimru_error_t,
) -> bool {
    ffi_catch(err, false, || {
        if it.is_null() {
            set_err(err, null_argument());
            return false;
        }
        match (*it).inner.warmup() {
            Ok(()) => true,
            Err(e) => {
                set_err(err, e);
                false
            }
        }
    })
}

/// Release the pin handle inside a [`zimru_blob_view_t`]. Safe to call
/// on a NULL `view` or a view whose `_pin` is already NULL (no-op).
/// After release the `data` and `size` fields are unchanged but
/// `data` must not be dereferenced.
#[no_mangle]
pub unsafe extern "C" fn zimru_blob_view_release(view: *mut zimru_blob_view_t) {
    ffi_catch_infallible((), || {
        if view.is_null() {
            return;
        }
        let pin = (*view)._pin;
        if !pin.is_null() {
            let arc = Arc::from_raw(pin as *const Cluster);
            drop(arc);
            (*view)._pin = std::ptr::null();
        }
    });
}

#[cfg(all(test, feature = "writer"))]
mod tests {
    use super::*;
    use crate::writer::{Creator, Item as NewItem};

    #[test]
    fn one_read_decodes_an_uncacheable_cluster_once() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let body: Vec<u8> = (0..400_000u32).map(|i| (i / 7) as u8).collect();
        let mut creator = Creator::new();
        creator.set_compression_level(1);
        creator.add_item(NewItem::text("big", "Big", body.clone()));
        creator.write_to(file.path()).unwrap();

        let archive = crate::Archive::open(file.path()).unwrap();
        archive.set_cluster_cache_max_bytes(0);
        let entry = archive.get_entry_by_path("big").unwrap();
        let item = ITEM_VTABLE.box_item(entry.get_item(true).unwrap());
        let misses = archive.cluster_cache_stats().misses;
        let mut out = vec![0; body.len()];
        let mut read = 0;
        unsafe {
            assert!(zimru_item_read_at(
                item,
                100,
                out.as_mut_ptr(),
                out.len(),
                &mut read,
                std::ptr::null_mut(),
            ));
            zimru_item_free(item);
        }
        assert_eq!(out[..read], body[100..]);
        assert_eq!(archive.cluster_cache_stats().misses - misses, 1);
    }
}
