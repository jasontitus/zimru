use std::ffi::{c_char, CString};

use crate::error::Error;

/// Opaque error type returned by every fallible C API entry point.
/// Intentionally NOT `#[repr(C)]` so cbindgen forward-declares it as an
/// opaque struct in the generated header (callers can only hold a
/// `zimru_error_t*`, never inspect the layout).
pub struct zimru_error_t {
    code: i32,
    message: CString,
}

/// Numeric error codes corresponding to [`crate::Error`] variants. Stable
/// across releases — new variants are added at the end.
#[repr(i32)]
pub enum zimru_error_code_t {
    Unknown = 0,
    Io = 1,
    BadMagic = 2,
    Truncated = 3,
    UnsupportedCompression = 4,
    UnsupportedVersion = 5,
    EntryNotFound = 6,
    NoMainEntry = 7,
    NoChecksum = 8,
    BadIndex = 9,
    Decompression = 10,
    RedirectLoop = 11,
    BadUtf8 = 12,
    BadMimeIndex = 13,
    ChecksumMismatch = 14,
    NotAnItem = 15,
    /// The call itself was invalid: a NULL or unusable argument, a duplicate
    /// path, or a writer call out of order. Text that is not UTF-8 is
    /// `BadUtf8`, and an unknown compression ID `UnsupportedCompression`.
    InvalidArgument = 16,
}

impl From<&Error> for zimru_error_code_t {
    fn from(e: &Error) -> Self {
        match e {
            // An OS error of the same kind (`EINVAL`) is a failed operation.
            Error::Io(e)
                if e.kind() == std::io::ErrorKind::InvalidInput && e.raw_os_error().is_none() =>
            {
                Self::InvalidArgument
            }
            Error::Io(_) => Self::Io,
            Error::BadMagic(_) => Self::BadMagic,
            Error::Truncated(_) => Self::Truncated,
            Error::UnsupportedCompression(_) => Self::UnsupportedCompression,
            Error::UnsupportedVersion { .. } => Self::UnsupportedVersion,
            Error::EntryNotFound => Self::EntryNotFound,
            Error::NoMainEntry => Self::NoMainEntry,
            Error::NoChecksum => Self::NoChecksum,
            Error::BadUrlIndex(_, _)
            | Error::BadTitleIndex(_, _)
            | Error::BadClusterIndex(_, _)
            | Error::BadBlobIndex { .. } => Self::BadIndex,
            Error::Decompression(_) => Self::Decompression,
            Error::RedirectLoop => Self::RedirectLoop,
            Error::BadUtf8(_) => Self::BadUtf8,
            Error::BadMimeIndex(_) => Self::BadMimeIndex,
            Error::ChecksumMismatch { .. } => Self::ChecksumMismatch,
            Error::NotAnItem => Self::NotAnItem,
        }
    }
}

/// An error that maps to [`zimru_error_code_t::InvalidArgument`].
pub(super) fn invalid_argument(message: impl Into<String>) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message.into(),
    ))
}

/// The error for a required pointer argument that is NULL.
pub(super) fn null_argument() -> Error {
    invalid_argument("required pointer argument is NULL")
}

/// Wrap a Rust error in a heap-allocated `zimru_error_t` and write it
/// through `out`. No-op if `out` is null. Internal helper used by every
/// fallible cffi entry point.
///
/// # Safety
/// A non-null `out` must be an aligned, exclusively writable pointer slot.
pub(super) unsafe fn set_err(out: *mut *mut zimru_error_t, err: Error) {
    if out.is_null() {
        return;
    }
    let code = zimru_error_code_t::from(&err) as i32;
    let msg = CString::new(err.to_string()).unwrap_or_else(|_| CString::new("error").unwrap());
    let boxed = Box::new(zimru_error_t { code, message: msg });
    unsafe {
        *out = Box::into_raw(boxed);
    }
}

/// Catch any unexpected Rust panic before it can unwind across an `extern "C"`
/// ABI boundary, recording an error into `out` when non-null.
pub(super) unsafe fn ffi_catch<T>(
    out: *mut *mut zimru_error_t,
    fallback: T,
    f: impl FnOnce() -> T,
) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => {
            set_err(
                out,
                Error::Io(std::io::Error::other("internal panic in zimru C FFI")),
            );
            fallback
        }
    }
}

/// Catch any unexpected Rust panic on an `extern "C"` entry point without an
/// error out-parameter, returning `fallback` instead of aborting the process.
pub(super) fn ffi_catch_infallible<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(fallback)
}

/// Get the human-readable message of a `zimru_error_t`. Pointer remains
/// valid until the error is freed.
#[no_mangle]
pub unsafe extern "C" fn zimru_error_message(err: *const zimru_error_t) -> *const c_char {
    ffi_catch_infallible(std::ptr::null(), || {
        if err.is_null() {
            return std::ptr::null();
        }
        (*err).message.as_ptr()
    })
}

/// Numeric error code (see [`zimru_error_code_t`]).
#[no_mangle]
pub unsafe extern "C" fn zimru_error_code(err: *const zimru_error_t) -> i32 {
    ffi_catch_infallible(zimru_error_code_t::Unknown as i32, || {
        if err.is_null() {
            return zimru_error_code_t::Unknown as i32;
        }
        (*err).code
    })
}

/// Free a `zimru_error_t` allocated by a previous fallible call.
#[no_mangle]
pub unsafe extern "C" fn zimru_error_free(err: *mut zimru_error_t) {
    ffi_catch_infallible((), || {
        if !err.is_null() {
            drop(Box::from_raw(err));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    #[test]
    fn invalid_calls_and_failed_operations_have_different_codes() {
        let code = |e: Error| zimru_error_code_t::from(&e) as i32;
        assert_eq!(
            code(null_argument()),
            zimru_error_code_t::InvalidArgument as i32
        );
        #[cfg(unix)]
        {
            let os = std::io::Error::from_raw_os_error(22); // EINVAL
            assert_eq!(os.kind(), std::io::ErrorKind::InvalidInput);
            assert_eq!(code(Error::Io(os)), zimru_error_code_t::Io as i32);
        }
    }

    #[test]
    fn ffi_catch_converts_panics_into_zimru_error_without_unwinding() {
        let mut err: *mut zimru_error_t = std::ptr::null_mut();
        let rc = unsafe {
            ffi_catch(&mut err, false, || -> bool {
                panic!("simulated internal panic");
            })
        };
        assert!(!rc);
        assert!(!err.is_null());
        unsafe {
            assert_eq!(zimru_error_code(err), zimru_error_code_t::Io as i32);
            let msg = CStr::from_ptr(zimru_error_message(err))
                .to_string_lossy()
                .into_owned();
            assert!(msg.contains("internal panic"), "got {msg}");
            zimru_error_free(err);
        }
        let fallback = ffi_catch_infallible(42usize, || -> usize {
            panic!("simulated infallible panic");
        });
        assert_eq!(fallback, 42);
    }
}
