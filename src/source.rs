//! Byte source behind [`crate::Archive`].
//!
//! An archive is read from one logical byte stream made of one or more
//! *parts* laid end to end. A single `.zim` file is one part; a split
//! archive (`foo.zimaa`, `foo.zimab`, …) is several parts whose plain
//! concatenation is the original file. Every part is reached through one
//! of two backends:
//!
//! * [`Backend::Mmap`] — the part is memory-mapped and structures that lie
//!   inside a single part are parsed in place with no copy.
//! * [`Backend::Pread`] — the part is read with positional reads
//!   (`pread(2)` on Unix, `ReadFile` with an explicit offset on Windows).
//!   Nothing is mapped, so the archive does not consume address space
//!   (32-bit targets can read multi-gigabyte archives), and a file that
//!   is truncated or whose storage disappears produces an I/O error
//!   instead of a `SIGBUS`. Bytes are copied into buffers as needed.
//!
//! All offsets handed to this module come from the (untrusted) archive.
//! Every read is checked against the logical length first and fails with
//! [`Error::Truncated`] when it would run past the end; nothing here
//! panics on bad offsets.

use std::borrow::Cow;
use std::fs::File;
use std::io;

use memmap2::{Advice, Mmap};

use crate::error::{Error, Result};

/// How the bytes of an archive are reached. Chosen when opening (see
/// [`crate::Archive::open_with_backend`], [`crate::Archive::from_file`],
/// [`crate::Archive::from_parts`]); [`crate::Archive::open`] uses
/// [`Backend::Mmap`]. Both backends read split archives and give
/// identical results; they differ only in speed and failure behaviour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Backend {
    /// Memory-map every part (the default). Fastest: lookups and
    /// uncompressed blobs are served straight from the mapping without
    /// copying.
    #[default]
    Mmap,
    /// Read with positional reads and never map anything. Suited to
    /// 32-bit processes, which cannot map a multi-gigabyte archive, and
    /// to storage that may be truncated or disappear while the archive
    /// is open (removable media, network or document-provider storage),
    /// where a mapping would fault with `SIGBUS` but a read returns an
    /// error.
    Pread,
}

/// First window used to parse a NUL-terminated structure (dirent, MIME
/// list) through positional reads. Large enough for almost every dirent.
const WINDOW_INITIAL: usize = 1024;

/// Upper bound on the bytes read to parse one NUL-terminated structure
/// through positional reads. A dirent or MIME list longer than this is
/// reported as [`Error::Truncated`] by the positional-read path (the
/// mmap path has no such limit, but no real archive comes close).
pub(crate) const WINDOW_MAX: usize = 16 * 1024 * 1024;

/// Buffer size for streaming reads (checksum, warm-up).
const CHUNK: usize = 1 << 20;

#[derive(Debug)]
struct Part {
    /// Mapping of the whole part, when the mmap backend is in use (moved
    /// to [`Source::whole`] for a single-part archive).
    map: Option<Mmap>,
    /// The part's file handle. Kept for positional reads (pread backend)
    /// and so callers can obtain a duplicate handle. `None` only for an
    /// archive built from a caller-supplied mapping.
    file: Option<File>,
    len: u64,
}

/// The logical byte stream of an archive. See the module docs.
#[derive(Debug)]
pub(crate) struct Source {
    /// The mapping of a single-part, memory-mapped archive, kept inline
    /// so the hot lookup paths reach the bytes without going through the
    /// part list (they then behave exactly like a plain `&[u8]`). When
    /// set, `parts` has one entry whose own `map` is `None`.
    whole: Option<Mmap>,
    parts: Vec<Part>,
    /// Logical offset at which each part starts; `starts[0] == 0` and the
    /// sequence is strictly increasing (zero-length parts are rejected in
    /// multi-part sets).
    starts: Vec<u64>,
    len: u64,
    backend: Backend,
}

fn invalid_input(msg: String) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidInput, msg))
}

/// Error for a region the current platform cannot hold in memory (only
/// reachable on 32-bit targets).
fn too_large(off: u64, n: u64) -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::OutOfMemory,
        format!("{n}-byte region at offset {off} does not fit in memory on this platform"),
    ))
}

/// Convert a byte count taken from the archive to `usize`, failing
/// cleanly where it does not fit (32-bit targets).
pub(crate) fn to_usize(off: u64, n: u64) -> Result<usize> {
    usize::try_from(n).map_err(|_| too_large(off, n))
}

/// Map an I/O error from reading logical offset `pos`. A short read means
/// the file is shorter than it was when opened (truncated underneath
/// us), which is reported like any other out-of-range read.
fn read_error(e: io::Error, pos: u64) -> Error {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        Error::Truncated(pos)
    } else {
        Error::Io(e)
    }
}

/// Shift the offset carried by a parse error from buffer-relative to
/// logical, for buffers that start at logical offset `base`.
fn rebase<T>(r: Result<T>, base: u64) -> Result<T> {
    if base == 0 {
        return r;
    }
    r.map_err(|e| match e {
        Error::Truncated(x) => Error::Truncated(x.saturating_add(base)),
        Error::BadUtf8(x) => Error::BadUtf8(x.saturating_add(base)),
        other => other,
    })
}

impl Source {
    /// A single part backed by a caller-supplied mapping (no file handle).
    pub(crate) fn from_mmap(map: Mmap) -> Self {
        let len = map.len() as u64;
        Source {
            whole: Some(map),
            parts: vec![Part {
                map: None,
                file: None,
                len,
            }],
            starts: vec![0],
            len,
            backend: Backend::Mmap,
        }
    }

    /// Build a source from already-open files, in logical order. Takes
    /// ownership of the handles; they are never seeked (on Unix) and
    /// never reopened by path.
    ///
    /// Fails on an empty list, on a zero-length part in a multi-part set,
    /// and when the summed length overflows `u64`.
    pub(crate) fn from_files(files: Vec<File>, backend: Backend) -> Result<Self> {
        if files.is_empty() {
            return Err(invalid_input("no archive parts given".into()));
        }
        let multi = files.len() > 1;
        let mut parts = Vec::with_capacity(files.len());
        let mut starts = Vec::with_capacity(files.len());
        let mut total: u64 = 0;
        for (i, file) in files.into_iter().enumerate() {
            let meta_len = file.metadata()?.len();
            if multi && meta_len == 0 {
                return Err(invalid_input(format!("archive part {i} is empty")));
            }
            let map = match backend {
                // A zero-length single file has nothing to map; it fails
                // header parsing with `Truncated(0)` either way.
                Backend::Mmap if meta_len > 0 => Some(unsafe { Mmap::map(&file)? }),
                _ => None,
            };
            // Trust the mapping's length when there is one: the file may
            // have changed size between `metadata` and `map`.
            let len = map.as_ref().map_or(meta_len, |m| m.len() as u64);
            if multi && len == 0 {
                return Err(invalid_input(format!("archive part {i} is empty")));
            }
            starts.push(total);
            total = total.checked_add(len).ok_or_else(|| {
                invalid_input("total length of archive parts overflows u64".into())
            })?;
            parts.push(Part {
                map,
                file: Some(file),
                len,
            });
        }
        let whole = if parts.len() == 1 {
            parts[0].map.take()
        } else {
            None
        };
        Ok(Source {
            whole,
            parts,
            starts,
            len: total,
            backend,
        })
    }

    /// Logical length: the sum of all part lengths.
    #[inline]
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    pub(crate) fn backend(&self) -> Backend {
        self.backend
    }

    pub(crate) fn part_count(&self) -> usize {
        self.parts.len()
    }

    /// Length of part `i`, if it exists.
    pub(crate) fn part_len(&self, i: usize) -> Option<u64> {
        self.parts.get(i).map(|p| p.len)
    }

    /// Duplicate the file handle of part `i` (`File::try_clone`).
    pub(crate) fn try_clone_part(&self, i: usize) -> Result<File> {
        let part = self.parts.get(i).ok_or_else(|| {
            invalid_input(format!(
                "part index {i} out of range ({} parts)",
                self.parts.len()
            ))
        })?;
        match &part.file {
            Some(f) => Ok(f.try_clone()?),
            None => Err(Error::Io(io::Error::new(
                io::ErrorKind::Unsupported,
                "archive was built from a memory mapping and has no file handle",
            ))),
        }
    }

    /// The mapping of part `i`, if it is memory-mapped.
    #[inline]
    fn map_of(&self, i: usize) -> Option<&Mmap> {
        match &self.whole {
            Some(w) => Some(w),
            None => self.parts[i].map.as_ref(),
        }
    }

    /// Read `buf.len()` bytes at offset `rel` within part `i`. The caller
    /// has already checked that the range lies inside the part.
    fn read_part(&self, i: usize, rel: u64, buf: &mut [u8]) -> io::Result<()> {
        if let Some(map) = self.map_of(i) {
            let start = rel as usize;
            buf.copy_from_slice(&map[start..start + buf.len()]);
            return Ok(());
        }
        match &self.parts[i].file {
            Some(file) => pread_exact(file, rel, buf),
            None => Err(io::Error::other(
                "archive part has neither a mapping nor a file",
            )),
        }
    }

    /// Index of the part holding logical offset `off`, for
    /// `off <= self.len`. An offset on a boundary belongs to the part
    /// that starts there; `off == len` maps to the last part.
    #[inline]
    fn locate(&self, off: u64) -> usize {
        if self.parts.len() == 1 {
            return 0;
        }
        self.starts.partition_point(|&s| s <= off).saturating_sub(1)
    }

    /// Part index and offset within that part of the logical range
    /// `start..end`, when the range lies entirely inside one part. `None`
    /// when it spans a boundary or runs past the end. An empty range on
    /// a boundary is attributed to the part that starts there (or to the
    /// end of the last part, for `start == len`).
    pub(crate) fn locate_range(&self, start: u64, end: u64) -> Option<(usize, u64)> {
        if start > end || end > self.len {
            return None;
        }
        let i = self.locate(start);
        let rel = start - self.starts[i];
        (end - self.starts[i] <= self.parts[i].len).then_some((i, rel))
    }

    /// Check that `off..off + n` lies inside the stream.
    #[inline]
    fn check(&self, off: u64, n: usize) -> Result<()> {
        match off.checked_add(n as u64) {
            Some(end) if end <= self.len => Ok(()),
            _ => Err(Error::Truncated(off)),
        }
    }

    /// Borrow `off..off + n` without copying, when it lies inside a
    /// single mapped part. `None` otherwise (positional backend, range
    /// spanning parts, or out of range).
    #[inline]
    pub(crate) fn slice(&self, off: u64, n: usize) -> Option<&[u8]> {
        let end = off.checked_add(n as u64)?;
        if end > self.len {
            return None;
        }
        if let Some(w) = &self.whole {
            // `end <= len == w.len()`, so both casts are lossless.
            return w.get(off as usize..end as usize);
        }
        let i = self.locate(off);
        let part = &self.parts[i];
        let map = part.map.as_ref()?;
        let rel = off - self.starts[i];
        if end - self.starts[i] > part.len {
            return None;
        }
        map.get(rel as usize..rel as usize + n)
    }

    /// Fill `buf` from logical offset `off`. Reads may span parts. Fails
    /// with [`Error::Truncated`] if the range runs past the end.
    pub(crate) fn read_exact_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        self.check(off, buf.len())?;
        let mut done = 0usize;
        let mut i = self.locate(off);
        while done < buf.len() {
            let pos = off + done as u64;
            while pos >= self.starts[i] + self.parts[i].len {
                i += 1;
            }
            let rel = pos - self.starts[i];
            let take = (self.parts[i].len - rel).min((buf.len() - done) as u64) as usize;
            self.read_part(i, rel, &mut buf[done..done + take])
                .map_err(|e| read_error(e, pos))?;
            done += take;
        }
        Ok(())
    }

    /// The bytes `off..off + n`: borrowed from a mapping when possible,
    /// otherwise read into a fresh buffer. The allocation is fallible so
    /// an oversized region yields an error rather than an abort.
    pub(crate) fn bytes(&self, off: u64, n: usize) -> Result<Cow<'_, [u8]>> {
        if let Some(s) = self.slice(off, n) {
            return Ok(Cow::Borrowed(s));
        }
        self.check(off, n)?;
        let mut v = Vec::new();
        v.try_reserve_exact(n)
            .map_err(|_| too_large(off, n as u64))?;
        v.resize(n, 0);
        self.read_exact_at(off, &mut v)?;
        Ok(Cow::Owned(v))
    }

    /// Read one byte.
    #[inline]
    pub(crate) fn u8_at(&self, off: u64) -> Result<u8> {
        if let Some(s) = self.slice(off, 1) {
            return Ok(s[0]);
        }
        let mut b = [0u8; 1];
        self.read_exact_at(off, &mut b)?;
        Ok(b[0])
    }

    /// Read a little-endian `u64`.
    #[inline]
    pub(crate) fn u64_at(&self, off: u64) -> Result<u64> {
        if let Some(s) = self.slice(off, 8) {
            return Ok(u64::from_le_bytes(s.try_into().unwrap()));
        }
        let mut b = [0u8; 8];
        self.read_exact_at(off, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    /// Run a parser for a variable-length (NUL-terminated) structure that
    /// starts at logical offset `off`. `f(buf, pos)` parses the
    /// structure at `buf[pos..]`.
    ///
    /// On a mapped part, `f` sees the whole part mapping (zero copy). If
    /// that fails with [`Error::Truncated`] and another part follows, the
    /// structure may continue across the boundary, so it is retried on a
    /// copied window. On the positional backend, `f` sees a window read
    /// from `off`, starting at [`WINDOW_INITIAL`] bytes and growing until
    /// the parse stops reporting truncation, the window reaches the end
    /// of the stream, or it reaches [`WINDOW_MAX`]. Error offsets are
    /// reported as logical offsets.
    ///
    /// `f` may be called more than once, but only after a previous call
    /// returned an error.
    #[inline]
    pub(crate) fn with_window<T>(
        &self,
        off: u64,
        mut f: impl FnMut(&[u8], usize) -> Result<T>,
    ) -> Result<T> {
        if off >= self.len {
            return Err(Error::Truncated(off));
        }
        if let Some(w) = &self.whole {
            return f(w, off as usize);
        }
        let i = self.locate(off);
        if let Some(map) = &self.parts[i].map {
            let base = self.starts[i];
            match f(map, (off - base) as usize) {
                Err(Error::Truncated(_)) if i + 1 < self.parts.len() => {}
                r => return rebase(r, base),
            }
        }
        let avail = self.len - off;
        let mut win = (WINDOW_INITIAL as u64).min(avail) as usize;
        {
            let mut stack = [0u8; WINDOW_INITIAL];
            self.read_exact_at(off, &mut stack[..win])?;
            match f(&stack[..win], 0) {
                Err(Error::Truncated(_)) if (win as u64) < avail && win < WINDOW_MAX => {}
                r => return rebase(r, off),
            }
        }
        loop {
            win = (win.saturating_mul(8) as u64)
                .min(avail)
                .min(WINDOW_MAX as u64) as usize;
            let buf = self.bytes(off, win)?;
            match f(&buf, 0) {
                Err(Error::Truncated(_)) if (win as u64) < avail && win < WINDOW_MAX => {}
                r => return rebase(r, off),
            }
        }
    }

    /// Feed the bytes `start..end` to `f` in order, in chunks: whole
    /// mapped ranges are passed in place, positional reads go through a
    /// reused buffer of up to 1 MiB.
    pub(crate) fn for_each_chunk(
        &self,
        start: u64,
        end: u64,
        mut f: impl FnMut(&[u8]),
    ) -> Result<()> {
        if start > end || end > self.len {
            return Err(Error::Truncated(start.min(end)));
        }
        let mut buf: Vec<u8> = Vec::new();
        let mut pos = start;
        while pos < end {
            let i = self.locate(pos);
            let part = &self.parts[i];
            let rel = pos - self.starts[i];
            let take = (part.len - rel).min(end - pos);
            if let Some(map) = self.map_of(i) {
                f(&map[rel as usize..(rel + take) as usize]);
                pos += take;
                continue;
            }
            if buf.is_empty() {
                buf.resize(CHUNK.min(to_usize(pos, end - pos).unwrap_or(CHUNK)), 0);
            }
            let stop = pos + take;
            while pos < stop {
                let n = (stop - pos).min(buf.len() as u64) as usize;
                self.read_exact_at(pos, &mut buf[..n])?;
                f(&buf[..n]);
                pos += n as u64;
            }
        }
        Ok(())
    }

    /// Hint that the whole stream will be read sequentially:
    /// `madvise(MADV_SEQUENTIAL)` on mappings, `posix_fadvise` /
    /// `F_RDAHEAD` on files read positionally. Best effort.
    pub(crate) fn advise_sequential(&self) {
        for (i, part) in self.parts.iter().enumerate() {
            if let Some(map) = self.map_of(i) {
                let _ = map.advise(Advice::Sequential);
            } else if let Some(file) = &part.file {
                crate::io_hints::hint_sequential(file);
            }
        }
    }

    /// Bring `start..end` into the OS page cache. On mappings this asks
    /// for read-ahead (`MADV_WILLNEED`) and touches one byte per page; on
    /// positional parts it reads the range through a scratch buffer.
    pub(crate) fn warm(&self, start: u64, end: u64) -> Result<()> {
        if start > end || end > self.len {
            return Err(Error::Truncated(end));
        }
        const PAGE: usize = 4096;
        let mut pos = start;
        let mut buf: Vec<u8> = Vec::new();
        while pos < end {
            let i = self.locate(pos);
            let part = &self.parts[i];
            let rel = pos - self.starts[i];
            let take = (part.len - rel).min(end - pos);
            if let Some(map) = self.map_of(i) {
                let (r, n) = (rel as usize, take as usize);
                // Best-effort hint; the page touch below forces fault-in.
                let _ = map.advise_range(Advice::WillNeed, r, n);
                let region = &map[r..r + n];
                let mut acc: u64 = 0;
                let mut k = 0;
                while k < region.len() {
                    acc = acc.wrapping_add(region[k] as u64);
                    k += PAGE;
                }
                std::hint::black_box(acc);
                pos += take;
            } else {
                if buf.is_empty() {
                    buf.resize(CHUNK, 0);
                }
                let stop = pos + take;
                while pos < stop {
                    let n = (stop - pos).min(CHUNK as u64) as usize;
                    self.read_exact_at(pos, &mut buf[..n])?;
                    pos += n as u64;
                }
                std::hint::black_box(&buf);
            }
        }
        Ok(())
    }
}

/// Positional read that never moves a shared cursor (Unix).
#[cfg(unix)]
fn pread_exact(file: &File, off: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, off)
}

/// Positional read on Windows. `seek_read` reads at an explicit offset,
/// but — unlike `pread` — it also moves the handle's file pointer. The
/// archive never relies on that pointer, so concurrent reads stay
/// correct; anyone else using a duplicate of the handle (see
/// [`crate::Archive::try_clone_part`]) must not rely on it either.
#[cfg(windows)]
fn pread_exact(file: &File, mut off: u64, mut buf: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, off) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ))
            }
            Ok(n) => {
                buf = &mut buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn pread_exact(_file: &File, _off: u64, _buf: &mut [u8]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "positional reads are not supported on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(tag: &str) -> TempDir {
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p =
            std::env::temp_dir().join(format!("zimru-source-{tag}-{}-{ns}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 31 + 7) as u8).collect()
    }

    /// Split `bytes` at `cuts` into files and open them with `backend`.
    fn source(dir: &TempDir, bytes: &[u8], cuts: &[usize], backend: Backend) -> Source {
        let mut files = Vec::new();
        let mut prev = 0;
        for (k, &c) in cuts.iter().chain(std::iter::once(&bytes.len())).enumerate() {
            let p = dir.0.join(format!("part{k}"));
            let mut f = File::create(&p).unwrap();
            f.write_all(&bytes[prev..c]).unwrap();
            drop(f);
            files.push(File::open(&p).unwrap());
            prev = c;
        }
        Source::from_files(files, backend).unwrap()
    }

    fn layouts(n: usize) -> Vec<Vec<usize>> {
        vec![
            vec![],
            vec![1],
            vec![n - 1],
            vec![n / 2],
            vec![1, 2, 3],
            (1..n).step_by(7).collect(),
            (1..n).collect(),
        ]
    }

    #[test]
    fn every_range_matches_the_concatenation() {
        let dir = temp_dir("ranges");
        let bytes = data(64);
        for backend in [Backend::Mmap, Backend::Pread] {
            for cuts in layouts(bytes.len()) {
                let src = source(&dir, &bytes, &cuts, backend);
                assert_eq!(src.len(), 64);
                assert_eq!(src.part_count(), cuts.len() + 1);
                for off in 0..=64u64 {
                    for n in 0..=(64 - off as usize) {
                        let mut buf = vec![0u8; n];
                        src.read_exact_at(off, &mut buf).unwrap();
                        assert_eq!(buf, &bytes[off as usize..off as usize + n]);
                        let b = src.bytes(off, n).unwrap();
                        assert_eq!(&*b, &bytes[off as usize..off as usize + n]);
                    }
                    // One byte past the end always fails cleanly.
                    let n = 64 - off as usize + 1;
                    let mut buf = vec![0u8; n];
                    assert!(matches!(
                        src.read_exact_at(off, &mut buf),
                        Err(Error::Truncated(_))
                    ));
                }
            }
        }
    }

    #[test]
    fn zero_length_and_end_reads() {
        let dir = temp_dir("edges");
        let bytes = data(10);
        for backend in [Backend::Mmap, Backend::Pread] {
            let src = source(&dir, &bytes, &[3, 6], backend);
            // Zero-length reads at the start, every boundary and the end.
            for off in [0u64, 3, 6, 10] {
                src.read_exact_at(off, &mut []).unwrap();
                assert!(src.bytes(off, 0).unwrap().is_empty());
            }
            // Zero-length past the end, and anything starting past it.
            assert!(src.read_exact_at(11, &mut []).is_err());
            assert!(src.u8_at(10).is_err());
            // An 8-byte read spanning all three parts, ending exactly at
            // the end, and one byte too far.
            assert_eq!(
                src.u64_at(2).unwrap(),
                u64::from_le_bytes(bytes[2..10].try_into().unwrap())
            );
            assert!(src.u64_at(3).is_err());
            assert!(src.u64_at(u64::MAX).is_err());
            assert!(src.read_exact_at(u64::MAX, &mut [0u8; 2]).is_err());
            // A read ending exactly at the end succeeds.
            let mut tail = [0u8; 4];
            src.read_exact_at(6, &mut tail).unwrap();
            assert_eq!(&tail, &bytes[6..10]);
            // Boundary attribution.
            assert_eq!(src.locate_range(0, 3), Some((0, 0)));
            assert_eq!(src.locate_range(3, 3), Some((1, 0)));
            assert_eq!(src.locate_range(3, 6), Some((1, 0)));
            assert_eq!(src.locate_range(2, 4), None);
            assert_eq!(src.locate_range(9, 10), Some((2, 3)));
            assert_eq!(src.locate_range(10, 10), Some((2, 4)));
            assert_eq!(src.locate_range(10, 11), None);
            assert_eq!(src.locate_range(5, 4), None);
        }
    }

    #[test]
    fn window_parse_spans_boundaries_and_grows() {
        let dir = temp_dir("window");
        // A NUL-terminated string of 5000 bytes starting at offset 2.
        let mut bytes = vec![b'x', b'y'];
        bytes.extend(std::iter::repeat_n(b'a', 5000));
        bytes.push(0);
        bytes.extend_from_slice(b"tail\0");
        let parse = |buf: &[u8], pos: usize| crate::raw::cstr_at(buf, pos).map(|(s, _)| s.len());
        for backend in [Backend::Mmap, Backend::Pread] {
            for cuts in [vec![], vec![1], vec![3], vec![2500], vec![5002], vec![5003]] {
                let src = source(&dir, &bytes, &cuts, backend);
                assert_eq!(src.with_window(2, parse).unwrap(), 5000);
                assert_eq!(src.with_window(5003, parse).unwrap(), 4);
                // A string whose NUL is the very last byte parses.
                assert_eq!(src.with_window(bytes.len() as u64 - 2, parse).unwrap(), 1);
                assert!(matches!(
                    src.with_window(bytes.len() as u64, parse),
                    Err(Error::Truncated(_))
                ));
            }
        }
        // No terminator anywhere: reported as truncation, not a panic.
        let src = source(&dir, &[b'a'; 3000], &[1000], Backend::Pread);
        assert!(matches!(
            src.with_window(0, parse),
            Err(Error::Truncated(_))
        ));
    }

    #[test]
    fn chunked_iteration_and_warm_cover_ranges() {
        let dir = temp_dir("chunks");
        let bytes = data(3000);
        for backend in [Backend::Mmap, Backend::Pread] {
            let src = source(&dir, &bytes, &[1, 1000, 2999], backend);
            for (s, e) in [(0, 3000), (0, 0), (1000, 1000), (500, 2999), (2999, 3000)] {
                let mut out = Vec::new();
                src.for_each_chunk(s, e, |c| out.extend_from_slice(c))
                    .unwrap();
                assert_eq!(out, &bytes[s as usize..e as usize]);
                src.warm(s, e).unwrap();
            }
            assert!(src.for_each_chunk(0, 3001, |_| {}).is_err());
            assert!(src.warm(10, 3001).is_err());
        }
    }

    #[test]
    fn rejects_bad_part_sets() {
        let dir = temp_dir("reject");
        assert!(Source::from_files(Vec::new(), Backend::Pread).is_err());
        let full = dir.0.join("full");
        std::fs::write(&full, b"abc").unwrap();
        let empty = dir.0.join("empty");
        std::fs::write(&empty, b"").unwrap();
        for backend in [Backend::Mmap, Backend::Pread] {
            for order in [[&full, &empty], [&empty, &full]] {
                let files = order.iter().map(|p| File::open(p).unwrap()).collect();
                let err = Source::from_files(files, backend).unwrap_err();
                assert!(err.to_string().contains("empty"), "{err}");
            }
            // A lone empty file is accepted here and fails header parsing.
            let src = Source::from_files(vec![File::open(&empty).unwrap()], backend).unwrap();
            assert_eq!(src.len(), 0);
            assert!(src.u8_at(0).is_err());
        }
    }

    #[test]
    fn random_ranges_never_panic() {
        let dir = temp_dir("fuzz");
        let bytes = data(777);
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for backend in [Backend::Mmap, Backend::Pread] {
            let src = source(&dir, &bytes, &[100, 101, 500], backend);
            for _ in 0..20_000 {
                let off = match next() % 4 {
                    0 => next(),
                    1 => next() % 800,
                    2 => u64::MAX - next() % 16,
                    _ => [0, 100, 101, 500, 776, 777, 778][(next() % 7) as usize],
                };
                let n = (next() % 900) as usize;
                let mut buf = vec![0u8; n];
                let ok = src.read_exact_at(off, &mut buf).is_ok();
                let expect = off.checked_add(n as u64).is_some_and(|e| e <= 777);
                assert_eq!(ok, expect, "off={off} n={n}");
                if ok {
                    assert_eq!(buf, &bytes[off as usize..off as usize + n]);
                }
                assert_eq!(src.bytes(off, n).is_ok(), expect);
                let _ = src.with_window(off, |b, p| crate::raw::cstr_at(b, p).map(|_| ()));
                let _ = src.locate_range(off, off.saturating_add(n as u64));
            }
        }
    }

    #[test]
    fn clone_part_and_mmap_without_file() {
        let dir = temp_dir("clone");
        let bytes = data(20);
        let src = source(&dir, &bytes, &[5], Backend::Pread);
        let f = src.try_clone_part(1).unwrap();
        assert_eq!(f.metadata().unwrap().len(), 15);
        assert!(src.try_clone_part(2).is_err());
        let p = dir.0.join("m");
        std::fs::write(&p, &bytes).unwrap();
        let map = unsafe { Mmap::map(&File::open(&p).unwrap()).unwrap() };
        let src = Source::from_mmap(map);
        assert!(src.try_clone_part(0).is_err());
        assert_eq!(&*src.bytes(3, 4).unwrap(), &bytes[3..7]);
    }
}
