//! High-level [`Archive`] reader.
//!
//! The API mirrors libzim's user-facing surface (Archive / Entry / Item / Blob)
//! using snake_case as is idiomatic in Rust. Methods are named to match the
//! C++ class methods one-for-one so swapping out a Rust libzim binding for
//! `zimru` should mostly require only a `use` change.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use lru::LruCache;
use memmap2::Mmap;
use rayon::prelude::*;

use crate::cluster::Cluster;
use crate::dirent::{ArticleEntry, Dirent};
use crate::error::{Error, Result};
use crate::header::{Header, HEADER_SIZE, NO_MAIN_PAGE};
use crate::mime::MimeList;
use crate::source::{Backend, Source};

/// Maximum redirect chain depth before bailing out.
const MAX_REDIRECTS: usize = 16;

/// Default content namespace for "new namespace" archives.
pub const NS_CONTENT_NEW: u8 = b'C';
/// Metadata namespace (new-style archives).
pub const NS_METADATA: u8 = b'M';
/// Well-known namespace (new-style archives).
pub const NS_WELLKNOWN: u8 = b'W';
/// Index namespace (search indexes etc.).
pub const NS_INDEX: u8 = b'X';
/// Articles namespace (legacy archives).
pub const NS_ARTICLES_LEGACY: u8 = b'A';

/// Default cluster-cache byte budget (sum of decompressed payload bytes
/// held resident at most). Sized for phone-class hosts: 64 MB is enough
/// to keep ~30 typical 2 MB clusters cached for hot-article reuse, but
/// won't dominate a 4 GB-RAM device. Override per-archive with
/// [`Archive::set_cluster_cache_max_bytes`] — bulk-iteration tools that
/// pass over the whole archive once can size up; memory-constrained
/// embedded callers can size down.
pub const DEFAULT_CLUSTER_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Byte-budget LRU cache for decompressed clusters. Wraps `LruCache`
/// (count-based) and adds eviction-by-bytes on every insert: clusters
/// are tracked by their decompressed payload length, and the LRU tail
/// is evicted until the resident-byte total is under budget. Keeps the
/// most-recently-used cluster pinned even if it exceeds the budget on
/// its own (otherwise a single oversized cluster would lock the cache
/// into a permanent miss).
#[derive(Debug)]
struct ClusterByteCache {
    inner: LruCache<u32, Arc<Cluster>>,
    max_bytes: usize,
    current_bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl ClusterByteCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            inner: LruCache::unbounded(),
            max_bytes,
            current_bytes: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    fn get(&mut self, idx: u32) -> Option<Arc<Cluster>> {
        match self.inner.get(&idx) {
            Some(c) => {
                self.hits += 1;
                Some(c.clone())
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    fn put(&mut self, idx: u32, cluster: Arc<Cluster>) {
        let size = cluster.payload().len();
        if let Some(prev) = self.inner.put(idx, cluster) {
            self.current_bytes = self.current_bytes.saturating_sub(prev.payload().len());
        }
        self.current_bytes = self.current_bytes.saturating_add(size);
        self.evict_to_budget();
    }

    fn resize(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
        self.evict_to_budget();
    }

    fn evict_to_budget(&mut self) {
        while self.current_bytes > self.max_bytes && self.inner.len() > 1 {
            if let Some((_, evicted)) = self.inner.pop_lru() {
                self.current_bytes = self.current_bytes.saturating_sub(evicted.payload().len());
                self.evictions += 1;
            } else {
                break;
            }
        }
    }

    fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    fn snapshot(&self) -> ClusterCacheStats {
        ClusterCacheStats {
            max_bytes: self.max_bytes as u64,
            current_bytes: self.current_bytes as u64,
            entries: self.inner.len() as u64,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }
}

/// Snapshot of the cluster cache's resident-byte budget, current
/// occupancy, and lifetime hit/miss/eviction counters. Returned by
/// [`Archive::cluster_cache_stats`]. Counters are monotonic; resetting
/// happens only when the archive is closed.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClusterCacheStats {
    pub max_bytes: u64,
    pub current_bytes: u64,
    pub entries: u64,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

#[derive(Debug)]
struct ArchiveCore {
    /// The archive's logical byte stream (one or more parts, mapped or
    /// read positionally). Its length bounds every offset taken from the
    /// file, including the trailing cluster's extent.
    source: Source,
    header: Header,
    mimes: MimeList,
    cluster_cache: Mutex<ClusterByteCache>,
    /// Cached title-order listing: dirent indices sorted by (namespace, title).
    /// Prefer the modern front-article subset at `X/listing/titleOrdered/v1`;
    /// otherwise use the full header/v0 table.
    title_listing: OnceLock<Arc<[u32]>>,
    /// Cached `(article_count, media_count)` for the content namespace,
    /// computed on first request via [`Archive::article_and_media_counts`].
    /// "article" is any item whose mimetype starts with `text/html`;
    /// "media" is any non-redirect, non-article entry. Redirects don't
    /// count toward either total.
    content_counts: OnceLock<(u64, u64)>,
    /// Cluster start offsets in ascending *file* order, built lazily.
    /// The ZIM format does not require cluster index order to match
    /// on-disk order (zimru's own writer emits clusters in completion
    /// order, and spliced streamed clusters land at the tail), so a
    /// cluster's extent must be bounded by the next-greater *offset*,
    /// not by `cluster_pointer(idx + 1)`.
    sorted_cluster_offsets: OnceLock<Vec<u64>>,
}

/// A read-only ZIM archive.
#[derive(Clone, Debug)]
pub struct Archive {
    core: Arc<ArchiveCore>,
}

/// Largest number of parts a split archive can have: the two-letter
/// suffixes `aa` through `zz` (26 × 26).
pub const MAX_SPLIT_PARTS: usize = 676;

impl Archive {
    /// Open the archive at `path`, memory mapped.
    ///
    /// Equivalent to [`Archive::open_with_backend`]`(path, Backend::Mmap)`,
    /// so split archives are recognised too: see
    /// [`Archive::resolve_parts`] for how `path` is resolved.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_backend(path, Backend::Mmap)
    }

    /// Open the archive at `path` with the chosen [`Backend`].
    ///
    /// `path` may name a single `.zim` file or a split archive; the part
    /// list is worked out by [`Archive::resolve_parts`] and the parts are
    /// opened in order and read as one logical stream (see
    /// [`Archive::from_parts`]).
    pub fn open_with_backend(path: impl AsRef<Path>, backend: Backend) -> Result<Self> {
        let files = Self::resolve_parts(path.as_ref())
            .iter()
            .map(File::open)
            .collect::<std::io::Result<Vec<_>>>()?;
        Self::from_parts(files, backend)
    }

    /// Work out the files that make up the archive named by `path`.
    ///
    /// Split archives are a plain byte-wise split of one archive into
    /// parts named with two-letter suffixes after `.zim`: `foo.zimaa`,
    /// `foo.zimab`, …, `foo.zimaz`, `foo.zimba`, … up to `foo.zimzz`
    /// (at most [`MAX_SPLIT_PARTS`]). Concatenating the parts in suffix
    /// order yields the original archive. Resolution rules:
    ///
    /// * `path` ends in `.zimaa` and exists: the split set starting there
    ///   (`.zimaa`, `.zimab`, … — discovery stops at the first missing
    ///   suffix).
    /// * `path` exists otherwise: just `path` (a single file — this wins
    ///   even if `<path>aa` also exists).
    /// * `path` does not exist, ends in `.zim`, and `<path>aa` exists:
    ///   the split set starting at `<path>aa`.
    /// * anything else: just `path` (so opening it reports the usual
    ///   not-found error).
    ///
    /// Suffix matching is case-sensitive. Only existence is checked here;
    /// the parts are validated when opened.
    pub fn resolve_parts(path: impl AsRef<Path>) -> Vec<PathBuf> {
        let path = path.as_ref();
        let bytes = path.as_os_str().as_encoded_bytes();
        let exists = path.exists();
        let stem: Option<OsString> = if exists && bytes.ends_with(b".zimaa") {
            // Strip the trailing "aa". The cut lies just after an ASCII
            // byte, so the remaining prefix is still a valid OsStr.
            let prefix = &bytes[..bytes.len() - 2];
            // SAFETY: `prefix` was obtained from `as_encoded_bytes` and is
            // split immediately after the ASCII `m` of `.zim`.
            Some(unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(prefix) }.to_owned())
        } else if !exists && bytes.ends_with(b".zim") {
            let mut first = path.as_os_str().to_owned();
            first.push("aa");
            Path::new(&first)
                .exists()
                .then(|| path.as_os_str().to_owned())
        } else {
            None
        };
        let Some(stem) = stem else {
            return vec![path.to_path_buf()];
        };
        let mut parts = Vec::new();
        'outer: for a in b'a'..=b'z' {
            for b in b'a'..=b'z' {
                let mut name = stem.clone();
                name.push(std::str::from_utf8(&[a, b]).unwrap());
                let p = PathBuf::from(name);
                if !p.exists() {
                    break 'outer;
                }
                parts.push(p);
            }
        }
        parts
    }

    /// Read an archive from an already-open file with the chosen
    /// [`Backend`]. Takes ownership of `file` (on Unix it may come from a
    /// raw descriptor via `File::from_raw_fd`); it is closed when the
    /// last clone of the archive is dropped.
    ///
    /// The archive never reopens anything by path and never seeks the
    /// handle: on Unix it only uses positional reads (`pread`). On
    /// Windows positional reads go through `seek_read`, which reads at an
    /// explicit offset but also moves the handle's file pointer; the
    /// archive does not depend on that pointer, but other users of a
    /// duplicated handle must not either.
    pub fn from_file(file: File, backend: Backend) -> Result<Self> {
        Self::from_parts(vec![file], backend)
    }

    /// Read a split archive from its parts, given as already-open files
    /// in order (`.zimaa`, `.zimab`, …). The parts are presented as one
    /// logical byte stream whose length is the sum of the part lengths;
    /// any read may span a part boundary. A single file is just a
    /// one-part archive.
    ///
    /// Ownership and seeking behave as for [`Archive::from_file`]. Fails
    /// with an [`Error::Io`] of kind `InvalidInput` when `files` is
    /// empty, when any part of a multi-part set is empty, or when the
    /// summed length overflows `u64`. A missing or truncated part is not
    /// detected here (the parts carry no framing); it surfaces as
    /// [`Error::Truncated`] or a checksum mismatch when the affected
    /// bytes are read.
    pub fn from_parts(files: impl IntoIterator<Item = File>, backend: Backend) -> Result<Self> {
        Self::from_source(Source::from_files(files.into_iter().collect(), backend)?)
    }

    /// Construct from an already-mapped buffer (useful for tests). The
    /// resulting archive has no file handle, so
    /// [`Archive::try_clone_part`] is unavailable.
    pub fn from_mmap(mmap: Mmap) -> Result<Self> {
        Self::from_source(Source::from_mmap(mmap))
    }

    fn from_source(source: Source) -> Result<Self> {
        let head = source.bytes(0, (HEADER_SIZE as u64).min(source.len()) as usize)?;
        let header = Header::parse(&head)?;
        drop(head);
        let mimes = source.with_window(header.mime_list_pos, |buf, pos| {
            MimeList::parse(buf, pos).map(|(mimes, _end)| mimes)
        })?;
        Ok(Archive {
            core: Arc::new(ArchiveCore {
                source,
                header,
                mimes,
                cluster_cache: Mutex::new(ClusterByteCache::new(DEFAULT_CLUSTER_CACHE_MAX_BYTES)),
                title_listing: OnceLock::new(),
                content_counts: OnceLock::new(),
                sorted_cluster_offsets: OnceLock::new(),
            }),
        })
    }

    /// The backend this archive reads through.
    pub fn backend(&self) -> Backend {
        self.core.source.backend()
    }

    /// Number of parts the archive was opened from: 1 for a single file,
    /// more for a split archive.
    pub fn part_count(&self) -> usize {
        self.core.source.part_count()
    }

    /// True when the archive was opened from more than one part.
    pub fn is_multipart(&self) -> bool {
        self.part_count() > 1
    }

    /// Byte length of part `index`, or `None` if out of range.
    pub fn part_size(&self, index: usize) -> Option<u64> {
        self.core.source.part_len(index)
    }

    /// A duplicate handle (`File::try_clone`) of part `index`, e.g. to
    /// give a search library its own descriptor together with an offset
    /// from [`Archive::blob_direct_access_part`]. The duplicate is owned
    /// by the caller and stays valid after the archive is dropped.
    ///
    /// The duplicate shares its file position with the archive's handle
    /// (both refer to the same open file description). The archive never
    /// relies on that position on Unix; on Windows its positional reads
    /// move it, so read the duplicate with positional reads too, not
    /// `seek` followed by `read`.
    ///
    /// Fails for an index out of range, or for an archive built with
    /// [`Archive::from_mmap`] (which has no handle).
    pub fn try_clone_part(&self, index: usize) -> Result<File> {
        self.core.source.try_clone_part(index)
    }

    pub fn header(&self) -> &Header {
        &self.core.header
    }

    pub fn uuid(&self) -> crate::Uuid {
        crate::Uuid::from_bytes(self.core.header.uuid)
    }

    /// Hint the OS that this archive will be scanned start-to-end.
    /// Calls `madvise(MADV_SEQUENTIAL)` on the entire mapping (or
    /// `posix_fadvise(POSIX_FADV_SEQUENTIAL)` on the files when reading
    /// with [`Backend::Pread`]), which
    /// (on Linux) doubles readahead and drops pages after they're
    /// touched, and (on macOS) enables `MADV_SEQUENTIAL`-equivalent
    /// pre-paging. Best-effort — failures are ignored.
    ///
    /// Use this before bulk operations that walk every dirent and
    /// every cluster (e.g. `zimrecreate`, `zimcheck`,
    /// `zimdump --all`). Don't call it for typical reader workloads
    /// — the default `MADV_NORMAL` is better for random access.
    pub fn advise_sequential_scan(&self) {
        self.core.source.advise_sequential();
    }

    /// Total number of dirents (articles + redirects + reserved).
    pub fn all_entry_count(&self) -> u32 {
        self.core.header.entry_count
    }

    /// Same as [`Archive::all_entry_count`] — included to match libzim naming.
    pub fn entry_count(&self) -> u32 {
        self.core.header.entry_count
    }

    pub fn cluster_count(&self) -> u32 {
        self.core.header.cluster_count
    }

    pub fn has_main_entry(&self) -> bool {
        self.core.header.has_main_page()
    }

    pub fn main_entry(&self) -> Result<Entry> {
        let idx = self.core.header.main_page;
        if idx == NO_MAIN_PAGE {
            return Err(Error::NoMainEntry);
        }
        self.entry_by_url_index(idx)
    }

    /// URL-pointer index of the archive's main entry, if any. `None`
    /// when the header carries no main-page pointer (the `main_page`
    /// header field is `0xFFFFFFFF`). Cheaper than [`Archive::main_entry`]
    /// — no dirent parse, no clone — for callers that only need the
    /// index (e.g. equality checks against `entry.index()` while
    /// iterating).
    pub fn main_entry_index(&self) -> Option<u32> {
        let idx = self.core.header.main_page;
        if idx == NO_MAIN_PAGE {
            None
        } else {
            Some(idx)
        }
    }

    pub fn has_checksum(&self) -> bool {
        self.core.header.has_checksum()
    }

    /// The 16-byte trailing MD5 checksum. Returns [`Error::NoChecksum`] if the
    /// archive doesn't have one.
    pub fn checksum(&self) -> Result<[u8; 16]> {
        if !self.has_checksum() {
            return Err(Error::NoChecksum);
        }
        let mut out = [0u8; 16];
        self.core
            .source
            .read_exact_at(self.core.header.checksum_pos, &mut out)?;
        Ok(out)
    }

    /// Verify the archive's MD5 checksum: the MD5 of every byte of the
    /// logical stream before the checksum position (across all parts of
    /// a split archive) must equal the stored checksum.
    pub fn check(&self) -> Result<bool> {
        use md5::{Digest, Md5};
        let pos = self.core.header.checksum_pos;
        if pos == 0
            || pos
                .checked_add(16)
                .is_none_or(|end| end > self.core.source.len())
        {
            return Err(Error::NoChecksum);
        }
        let mut h = Md5::new();
        // Hash everything before the checksum.
        self.core.source.for_each_chunk(0, pos, |c| h.update(c))?;
        let computed: [u8; 16] = h.finalize().into();
        let stored = self.checksum()?;
        Ok(computed == stored)
    }

    /// Return the full mime-type list (in declaration order).
    pub fn mime_list(&self) -> &MimeList {
        &self.core.mimes
    }

    /// Look up an entry by index in the URL-pointer list (i.e. the canonical
    /// path order).
    pub fn entry_by_url_index(&self, idx: u32) -> Result<Entry> {
        let off = self.url_pointer(idx)?;
        let dirent = self.dirent_at(off)?;
        Ok(Entry {
            archive: self.clone(),
            url_index: idx,
            dirent,
        })
    }

    /// Look up an entry by index in the title-pointer list (title order).
    pub fn entry_by_title_index(&self, idx: u32) -> Result<Entry> {
        let listing = self.title_listing()?;
        let url_index = *listing
            .get(idx as usize)
            .ok_or(Error::BadTitleIndex(idx, listing.len() as u32))?;
        self.entry_by_url_index(url_index)
    }

    /// Number of entries in the title-order listing. A modern v1 listing
    /// contains only the selected front articles, not all content or media.
    pub fn title_count(&self) -> Result<u32> {
        Ok(self.title_listing()?.len() as u32)
    }

    /// Returns the title-order listing as dirent indices.
    ///
    /// Modern archives prefer `X/listing/titleOrdered/v1`, the selected
    /// front-article subset, even when a full header title table also exists.
    /// Otherwise the full header table or older v0 listing is used.
    pub fn title_listing(&self) -> Result<Arc<[u32]>> {
        if let Some(cached) = self.core.title_listing.get() {
            return Ok(cached.clone());
        }
        let v = if self.core.header.uses_new_namespaces() {
            self.named_title_listing("listing/titleOrdered/v1")?
        } else {
            None
        };
        let v = match v {
            Some(v) => v,
            None if self.core.header.title_ptr_pos != u64::MAX => self.header_title_listing()?,
            None => match self.named_title_listing("listing/titleOrdered/v0")? {
                Some(v) => v,
                None => self
                    .named_title_listing("listing/titleOrdered")?
                    .ok_or(Error::EntryNotFound)?,
            },
        };
        let _ = self.core.title_listing.set(v.clone());
        Ok(v)
    }

    fn header_title_listing(&self) -> Result<Arc<[u32]>> {
        let bytes = self.read_table(self.core.header.title_ptr_pos, self.entry_count(), 4)?;
        Ok(bytes
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .collect())
    }

    fn named_title_listing(&self, path: &str) -> Result<Option<Arc<[u32]>>> {
        let entry = match self.entry_by_ns_path(NS_INDEX, path) {
            Ok(entry) => entry,
            Err(Error::EntryNotFound) => return Ok(None),
            Err(err) => return Err(err),
        };
        let blob = entry.get_item(true)?.get_data()?;
        let bytes = blob.data();
        if !bytes.len().is_multiple_of(4) || bytes.len() / 4 > self.entry_count() as usize {
            return Err(Error::Truncated(bytes.len() as u64));
        }
        Ok(Some(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_le_bytes)
                .collect(),
        ))
    }

    /// Modeled after libzim's `Archive::getEntryByPath(path)` — for "new
    /// namespace" archives this looks up `C/<path>`. Legacy paths may carry
    /// a namespace prefix such as `A/` or `-/`; unqualified paths use `A/`.
    pub fn get_entry_by_path(&self, path: &str) -> Result<Entry> {
        if self.core.header.uses_new_namespaces() {
            self.entry_by_ns_path(NS_CONTENT_NEW, path)
        } else if let Some((ns, rest)) = split_legacy_path(path) {
            self.entry_by_ns_path(ns, rest)
        } else {
            // Legacy archive without explicit namespace — try articles ns.
            self.entry_by_ns_path(NS_ARTICLES_LEGACY, path)
        }
    }

    pub fn has_entry_by_path(&self, path: &str) -> bool {
        self.get_entry_by_path(path).is_ok()
    }

    /// Look up by title in the content namespace.
    pub fn get_entry_by_title(&self, title: &str) -> Result<Entry> {
        let ns = if self.core.header.uses_new_namespaces() {
            NS_CONTENT_NEW
        } else {
            NS_ARTICLES_LEGACY
        };
        self.entry_by_ns_title(ns, title)
    }

    pub fn has_entry_by_title(&self, title: &str) -> bool {
        self.get_entry_by_title(title).is_ok()
    }

    /// Count entries in a single namespace by binary-searching for the
    /// namespace boundary in the URL pointer list. O(log n) — much faster
    /// than iterating every dirent when the caller only wants a count.
    pub fn entry_count_in_namespace(&self, ns: u8) -> Result<u32> {
        let n = self.core.header.entry_count;
        // Find first index where namespace >= ns.
        let lo_idx = self.lower_bound_ns(ns, n)?;
        // Find first index where namespace > ns (i.e. >= ns+1).
        let hi_idx = self.lower_bound_ns(ns.saturating_add(1), n)?;
        Ok(hi_idx.saturating_sub(lo_idx))
    }

    /// Byte length of the archive's logical stream: the file size for a
    /// single-file archive, the sum of all part sizes for a split one.
    pub fn file_len(&self) -> u64 {
        self.core.source.len()
    }

    /// Count "articles" (mimetype starts with `text/html`) and "media"
    /// (any other non-redirect item) for catalog purposes. Redirects
    /// don't count toward either total. Result is cached.
    ///
    /// On modern (new-namespace) archives all user content lives under
    /// `C/`, so this walks just that range. On legacy archives the user
    /// content is spread across `A` (articles), `I` (images/files),
    /// `J` (image text), `-` (layout: CSS/JS/fonts), and a few rarer
    /// per-article meta namespaces (`B`, `H`, `U`, `V`, `W`); the only
    /// namespaces explicitly *not* counted are `M` (metadata) and `X`
    /// (search indexes). The walk skips both regardless of namespace
    /// scheme so it stays robust to unusual legacy shapes.
    pub fn article_and_media_counts(&self) -> Result<(u64, u64)> {
        if let Some(&cached) = self.core.content_counts.get() {
            return Ok(cached);
        }
        let new_scheme = self.core.header.uses_new_namespaces();
        let range: Box<dyn Iterator<Item = u32>> = if new_scheme {
            Box::new(self.namespace_range(NS_CONTENT_NEW)?)
        } else {
            Box::new(0..self.all_entry_count())
        };
        let mut articles: u64 = 0;
        let mut media: u64 = 0;
        for idx in range {
            let entry = self.entry_by_url_index(idx)?;
            if !new_scheme {
                let ns = entry.namespace();
                if ns == NS_METADATA || ns == NS_INDEX {
                    continue;
                }
            }
            let mime_idx = match entry.dirent() {
                crate::Dirent::Article(a) => a.mimetype,
                crate::Dirent::Redirect(_) => continue,
            };
            let is_article = self
                .core
                .mimes
                .get(mime_idx)
                .map(|m| m.starts_with("text/html"))
                .unwrap_or(false);
            if is_article {
                articles += 1;
            } else {
                media += 1;
            }
        }
        let _ = self.core.content_counts.set((articles, media));
        Ok((articles, media))
    }

    /// Number of "article" entries (text/html items) in the content
    /// namespace. See [`Archive::article_and_media_counts`].
    pub fn article_count(&self) -> Result<u64> {
        Ok(self.article_and_media_counts()?.0)
    }

    /// Number of "media" entries (non-html, non-redirect items) in the
    /// content namespace. See [`Archive::article_and_media_counts`].
    pub fn media_count(&self) -> Result<u64> {
        Ok(self.article_and_media_counts()?.1)
    }

    /// Pick a uniformly-random entry suitable for serving as a user URL.
    /// Pseudo-random, seeded from the system clock + process id; not
    /// suitable for cryptographic use.
    ///
    /// On modern (new-namespace) archives all user content lives under
    /// `C/`, so this picks uniformly from that range. On legacy archives
    /// user content is spread across many namespaces (`A/I/J/-/B/H/U/V/W`
    /// — Kiwix OSM builds put vector tile data under `I/`); this picks
    /// uniformly from the whole entry space then rejects the metadata
    /// (`M/`) and search-index (`X/`) namespaces, retrying until a
    /// user-namespace entry is found. Probabilistic; converges in O(1)
    /// expected probes because `M/X` are typically << 1 % of entries on
    /// real archives.
    ///
    /// Returns [`Error::EntryNotFound`] when the archive is empty or
    /// every entry is in a non-user namespace.
    pub fn random_content_entry(&self) -> Result<Entry> {
        let mut x = pseudo_random_seed();
        if self.core.header.uses_new_namespaces() {
            let range = self.namespace_range(NS_CONTENT_NEW)?;
            if range.is_empty() {
                return Err(Error::EntryNotFound);
            }
            let span = range.end - range.start;
            let pick = range.start + (x % span as u64) as u32;
            return self.entry_by_url_index(pick);
        }
        // Legacy: walk the full entry space, skip metadata and index
        // namespaces. The mixer's avalanche means each retry probes a
        // different bucket, so even on adversarial archives where M/X
        // occupy a high fraction we converge in O(N) worst case.
        //
        // Retry budget: `max(n, 64)`. On small archives (e.g. n=5 in
        // tests with 2/5 entries in M/X) `x % n` only ranges over 5
        // values, so 5 mixed-state probes can collide and yield false
        // EntryNotFound at ~1 % per call. Bumping the floor to 64
        // drives that to (2/5)^64 ≈ 10⁻²⁵ without affecting large-
        // archive cost (where the M/X fraction is << 1 % and the very
        // first probe almost always succeeds).
        let n = self.core.header.entry_count;
        if n == 0 {
            return Err(Error::EntryNotFound);
        }
        let attempts = (n as u64).max(64);
        for _ in 0..attempts {
            let pick = (x % n as u64) as u32;
            let off = self.url_pointer(pick)?;
            let ns_byte = self.namespace_at(off)?;
            if ns_byte != NS_METADATA && ns_byte != NS_INDEX {
                return self.entry_by_url_index(pick);
            }
            // Advance the PRNG state for the next attempt.
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58476D1CE4E5B9);
            x ^= x >> 27;
        }
        Err(Error::EntryNotFound)
    }

    fn lower_bound_ns(&self, ns: u8, n: u32) -> Result<u32> {
        let mut lo = 0u32;
        let mut hi = n;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = self.url_pointer(mid)?;
            // Read the namespace byte directly without parsing the rest of
            // the dirent — it's at a fixed offset (3) inside every dirent.
            let dirent_ns = self.namespace_at(off)?;
            if dirent_ns < ns {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    /// Look up `(namespace, url)` directly via binary search of the URL ptr list.
    pub fn entry_by_ns_path(&self, ns: u8, url: &str) -> Result<Entry> {
        let n = self.core.header.entry_count;
        let mut lo = 0u32;
        let mut hi = n;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = self.url_pointer(mid)?;
            // Probe with `key_at` (no allocation) — only materialize the
            // full dirent on the matched leaf.
            let cmp = self.core.source.with_window(off, |buf, pos| {
                let (d_ns, d_url) = Dirent::key_at(buf, pos)?;
                Ok(match ns.cmp(&d_ns) {
                    Ordering::Equal => url.cmp(d_url),
                    other => other,
                })
            })?;
            match cmp {
                Ordering::Less => hi = mid,
                Ordering::Greater => lo = mid + 1,
                Ordering::Equal => {
                    let d = self.dirent_at(off)?;
                    return Ok(Entry {
                        archive: self.clone(),
                        url_index: mid,
                        dirent: d,
                    });
                }
            }
        }
        Err(Error::EntryNotFound)
    }

    /// Look up `(namespace, title)`. Search the title listing first, then
    /// fall back to a path-order scan for entries excluded from a modern
    /// front-article subset (including media and non-content namespaces).
    pub fn entry_by_ns_title(&self, ns: u8, title: &str) -> Result<Entry> {
        let listing = self.title_listing()?;
        if !listing.is_empty() {
            let mut lo = 0usize;
            let mut hi = listing.len();
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let url_idx = listing[mid];
                let off = self.url_pointer(url_idx)?;
                let cmp = self.core.source.with_window(off, |buf, pos| {
                    let (d_ns, d_title) = Dirent::title_key_at(buf, pos)?;
                    Ok(match ns.cmp(&d_ns) {
                        Ordering::Equal => title.cmp(d_title),
                        other => other,
                    })
                })?;
                match cmp {
                    Ordering::Less => hi = mid,
                    Ordering::Greater => lo = mid + 1,
                    Ordering::Equal => {
                        let d = self.dirent_at(off)?;
                        return Ok(Entry {
                            archive: self.clone(),
                            url_index: url_idx,
                            dirent: d,
                        });
                    }
                }
            }
        }
        // A full-table listing (header or v0 covering every entry) makes the
        // miss authoritative. Only a v1 front-article subset can hide the
        // requested entry, and only then is the linear scan justified.
        let n = self.core.header.entry_count;
        if listing.len() as u32 == n {
            return Err(Error::EntryNotFound);
        }
        for i in 0..n {
            let off = self.url_pointer(i)?;
            let d = self.dirent_at(off)?;
            if d.namespace() == ns && d.title() == title {
                return Ok(Entry {
                    archive: self.clone(),
                    url_index: i,
                    dirent: d,
                });
            }
        }
        Err(Error::EntryNotFound)
    }

    /// Half-open `[lo, hi)` range of *title-order* indices whose entries are
    /// in namespace `ns` and whose title begins with `prefix`. Returns
    /// `lo == hi` (an empty range) when nothing matches.
    ///
    /// Designed to back `SuggestionSearcher` fallbacks for ZIMs that lack a
    /// Xapian title index: callers iterate `lo..hi` and call
    /// [`Archive::entry_by_title_index`] on each to materialize entries.
    /// Two binary searches over [`Archive::title_listing`] using
    /// [`Dirent::title_key_at`] (no allocation per probe) — `O(log N)`
    /// regardless of prefix length or match count.
    ///
    /// With a modern v1 listing, only selected C-namespace front articles
    /// are covered. Full header/v0 listings span every namespace.
    pub fn title_prefix_range(&self, ns: u8, prefix: &str) -> Result<std::ops::Range<u32>> {
        let listing = self.title_listing()?;
        let lo = self.lower_bound_in_title_listing(&listing, ns, prefix.as_bytes())?;
        // The first key strictly greater than every UTF-8 string starting
        // with `prefix` is `prefix` followed by `0xFF` — `0xFF` never appears
        // in valid UTF-8 so this is a safe sentinel.
        let mut succ = Vec::with_capacity(prefix.len() + 1);
        succ.extend_from_slice(prefix.as_bytes());
        succ.push(0xFF);
        let hi = self.lower_bound_in_title_listing(&listing, ns, &succ)?;
        Ok(lo as u32..hi as u32)
    }

    /// First index in `listing` where the dirent's `(namespace, title)` is
    /// `>= (ns, key)`. Helper for [`Archive::title_prefix_range`].
    fn lower_bound_in_title_listing(&self, listing: &[u32], ns: u8, key: &[u8]) -> Result<usize> {
        let mut lo = 0usize;
        let mut hi = listing.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let url_idx = listing[mid];
            let off = self.url_pointer(url_idx)?;
            let cmp = self.core.source.with_window(off, |buf, pos| {
                let (d_ns, d_title) = Dirent::title_key_at(buf, pos)?;
                Ok(match d_ns.cmp(&ns) {
                    Ordering::Equal => d_title.as_bytes().cmp(key),
                    other => other,
                })
            })?;
            if cmp.is_lt() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    /// Iterate every entry in URL-pointer (path) order.
    pub fn iter_by_path(&self) -> EntryIter {
        EntryIter {
            archive: self.clone(),
            kind: IterKind::ByPath,
            i: 0,
            n: self.core.header.entry_count,
        }
    }

    /// Iterate the title listing. A modern v1 listing yields only selected
    /// front articles; full header/v0 listings include every entry.
    pub fn iter_by_title(&self) -> EntryIter {
        let n = self.title_listing().map(|v| v.len() as u32).unwrap_or(0);
        EntryIter {
            archive: self.clone(),
            kind: IterKind::ByTitle,
            i: 0,
            n,
        }
    }

    /// Get a metadata value by name (e.g. "Title", "Description", "Language").
    /// Looks the entry up in the `M` namespace and returns its content as bytes.
    pub fn get_metadata(&self, name: &str) -> Result<Vec<u8>> {
        let entry = self.entry_by_ns_path(NS_METADATA, name)?;
        let item = entry.get_item(true)?;
        Ok(item.get_data()?.to_vec())
    }

    /// List all metadata keys (entries in the `M` namespace). Binary-
    /// searches for the `M`-namespace range instead of scanning every
    /// dirent, so cost scales with the (small) metadata count, not the
    /// archive's entry count.
    pub fn get_metadata_keys(&self) -> Vec<String> {
        let Ok(range) = self.namespace_range(NS_METADATA) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity((range.end - range.start) as usize);
        for i in range {
            let Ok(off) = self.url_pointer(i) else {
                continue;
            };
            let Ok(url) = self
                .core
                .source
                .with_window(off, |buf, pos| Ok(Dirent::key_at(buf, pos)?.1.to_string()))
            else {
                continue;
            };
            out.push(url);
        }
        out
    }

    /// Enumerate every cover/thumbnail illustration recorded in the
    /// archive's metadata. ZIM stores these as `M/Illustration_<W>x<H>@<scale>`
    /// entries; this helper parses every such key and returns the
    /// `(width, height, scale)` tuples sorted ascending. Keys that don't
    /// match the pattern are silently skipped — callers get only valid
    /// illustration descriptors.
    pub fn illustrations(&self) -> Vec<(u32, u32, u32)> {
        let mut out: Vec<(u32, u32, u32)> = self
            .get_metadata_keys()
            .into_iter()
            .filter_map(|k| parse_illustration_key(&k))
            .collect();
        out.sort();
        out
    }

    // ============================================================
    // ---- Ergonomic convenience API (idiomatic Rust extras) ----
    // ============================================================
    //
    // Everything below is layered on top of the libzim-mirror methods and
    // designed around common read-only workflows: read one article as text,
    // enumerate all non-redirect content, iterate a path-prefix range,
    // process every blob in parallel, or get a one-shot snapshot of the
    // archive's header/counts. These shapes weren't possible (or were
    // much more verbose) in the original C++ libzim.

    /// One-liner: fetch the decompressed bytes of the entry at `path`,
    /// following any redirects. Equivalent to
    /// `archive.get_entry_by_path(path)?.get_item(true)?.get_data()?.to_vec()`.
    ///
    /// ```no_run
    /// # use zimru::Archive;
    /// let archive = Archive::open("wiki.zim")?;
    /// let bytes = archive.get_bytes("Albert_Einstein")?;
    /// # Ok::<(), zimru::Error>(())
    /// ```
    pub fn get_bytes(&self, path: &str) -> Result<Vec<u8>> {
        let entry = self.get_entry_by_path(path)?;
        let item = entry.get_item(true)?;
        Ok(item.get_data()?.to_vec())
    }

    /// One-liner: fetch the entry at `path` as a UTF-8 [`String`]. Fails
    /// with [`Error::BadUtf8`] if the content isn't valid UTF-8.
    pub fn get_text(&self, path: &str) -> Result<String> {
        let blob = self.get_bytes(path)?;
        String::from_utf8(blob).map_err(|_| Error::BadUtf8(0))
    }

    /// One-liner: fetch the [`Item`] for the entry at `path`, following
    /// any redirects.
    pub fn get_item(&self, path: &str) -> Result<Item> {
        self.get_entry_by_path(path)?.get_item(true)
    }

    /// Resolve the archive's main entry directly to an [`Item`], following
    /// the `W/mainPage` redirect if present.
    pub fn main_item(&self) -> Result<Item> {
        self.main_entry()?.get_item(true)
    }

    /// Just the path of the resolved main page (e.g. `"index"`), skipping
    /// the redirect chain. Useful for logging / info output.
    pub fn main_path(&self) -> Result<String> {
        let mut cur = self.main_entry()?;
        let mut depth = 0;
        while cur.is_redirect() {
            depth += 1;
            if depth > 16 {
                return Err(Error::RedirectLoop);
            }
            cur = cur.get_redirect_entry()?;
        }
        Ok(cur.path().to_string())
    }

    /// Read a metadata entry as a UTF-8 string. Shorthand for
    /// `String::from_utf8(archive.get_metadata(name)?)`.
    pub fn metadata_str(&self, name: &str) -> Result<String> {
        let bytes = self.get_metadata(name)?;
        String::from_utf8(bytes).map_err(|_| Error::BadUtf8(0))
    }

    /// Check whether a metadata key exists without reading its value.
    pub fn has_metadata(&self, name: &str) -> bool {
        self.entry_by_ns_path(NS_METADATA, name).is_ok()
    }

    /// The `(start, end)` URL-pointer range occupied by `namespace`. Entries
    /// `start..end` in URL-pointer order are exactly the ones in `namespace`.
    /// Runs in O(log n) via binary search on the namespace byte.
    pub fn namespace_range(&self, ns: u8) -> Result<std::ops::Range<u32>> {
        let n = self.core.header.entry_count;
        let start = self.lower_bound_ns(ns, n)?;
        let end = self.lower_bound_ns(ns.saturating_add(1), n)?;
        Ok(start..end)
    }

    /// Iterate only the non-redirect entries in path order.
    pub fn articles(&self) -> impl Iterator<Item = Result<Entry>> + '_ {
        self.iter_by_path().filter(|r| match r {
            Ok(e) => !e.is_redirect(),
            Err(_) => true, // surface errors up
        })
    }

    /// Iterate only the redirect entries in path order.
    pub fn redirects(&self) -> impl Iterator<Item = Result<Entry>> + '_ {
        self.iter_by_path().filter(|r| match r {
            Ok(e) => e.is_redirect(),
            Err(_) => true,
        })
    }

    /// Iterate only the content-namespace (`C`) entries in path order,
    /// skipping redirects. The canonical "every article" loop.
    ///
    /// ```no_run
    /// # use zimru::Archive;
    /// let archive = Archive::open("wiki.zim")?;
    /// for entry in archive.content_entries() {
    ///     let e = entry?;
    ///     println!("{}", e.path());
    /// }
    /// # Ok::<(), zimru::Error>(())
    /// ```
    pub fn content_entries(&self) -> EntryIter {
        let ns = if self.core.header.uses_new_namespaces() {
            NS_CONTENT_NEW
        } else {
            NS_ARTICLES_LEGACY
        };
        let range = self.namespace_range(ns).unwrap_or(0..0);
        EntryIter {
            archive: self.clone(),
            kind: IterKind::ByPath,
            i: range.start,
            n: range.end,
        }
    }

    /// Iterate every entry whose (namespace, url) starts with a given
    /// prefix. Binary-searches for the start, then walks forward while the
    /// prefix still matches — O(log n + k) where k is the number of matches.
    ///
    /// Common use: "all pages under `images/`" or "every X/listing/* entry".
    ///
    /// ```no_run
    /// # use zimru::Archive;
    /// let archive = Archive::open("wiki.zim")?;
    /// for entry in archive.by_prefix(b'X', "listing/") {
    ///     let e = entry?;
    ///     println!("{} → {}", e.path(), e.title());
    /// }
    /// # Ok::<(), zimru::Error>(())
    /// ```
    pub fn by_prefix<'a>(
        &'a self,
        ns: u8,
        prefix: &'a str,
    ) -> impl Iterator<Item = Result<Entry>> + 'a {
        let n = self.core.header.entry_count;
        // First index whose (ns, url) is >= (ns, prefix).
        let start = {
            let mut lo = 0u32;
            let mut hi = n;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let off = self.url_pointer(mid).unwrap_or(0);
                let d = self
                    .dirent_at(off)
                    .ok()
                    .map(|d| (d.namespace(), d.url().to_string()));
                let cmp = match d {
                    Some((dns, durl)) => dns.cmp(&ns).then_with(|| durl.as_str().cmp(prefix)),
                    None => Ordering::Greater,
                };
                match cmp {
                    Ordering::Less => lo = mid + 1,
                    _ => hi = mid,
                }
            }
            lo
        };
        PrefixIter {
            archive: self.clone(),
            ns,
            prefix: prefix.to_string(),
            i: start,
            n,
        }
    }

    /// Rayon-aware parallel iterator over every entry in URL-pointer order.
    ///
    /// Useful for embarrassingly-parallel scans that touch dirents only
    /// (e.g. counting redirects by namespace). When the inner closure needs
    /// blob content, prefer [`Archive::par_clusters`] instead — it
    /// decompresses each cluster exactly once, which is usually much faster.
    pub fn par_iter_by_path(&self) -> impl ParallelIterator<Item = Result<Entry>> + '_ {
        let n = self.core.header.entry_count;
        (0..n)
            .into_par_iter()
            .map(move |i| self.entry_by_url_index(i))
    }

    /// Run a closure over every decompressed cluster in parallel. Workers
    /// bypass the shared cluster cache, so memory usage stays bounded at
    /// roughly `num_threads × largest_cluster_size`. Used internally by
    /// `zimcheck -A` to hit 8× upstream throughput; exposed here so library
    /// users can build their own parallel content scans (e.g. full-text
    /// indexers, dedup scanners, stats collectors).
    ///
    /// The closure receives `(cluster_index, cluster)` and returns a `T`
    /// per cluster. Results come back in cluster-index order.
    pub fn par_clusters<T, F>(&self, f: F) -> Result<Vec<T>>
    where
        T: Send,
        F: Fn(u32, &Cluster) -> T + Sync + Send,
    {
        let n = self.core.header.cluster_count;
        let results: Vec<Result<T>> = (0..n)
            .into_par_iter()
            .map(|idx| {
                let c = self.cluster_uncached(idx)?;
                Ok(f(idx, &c))
            })
            .collect();
        results.into_iter().collect()
    }

    /// Compact summary of the archive's header + aggregate counts, handy
    /// for `--info` style commands and logging. Single allocation + one
    /// optional main-entry lookup.
    pub fn summary(&self) -> Summary {
        let h = &self.core.header;
        Summary {
            uuid: crate::Uuid::from_bytes(h.uuid),
            major_version: h.major_version,
            minor_version: h.minor_version,
            uses_new_namespaces: h.uses_new_namespaces(),
            entry_count: h.entry_count,
            content_entry_count: self
                .namespace_range(if h.uses_new_namespaces() {
                    NS_CONTENT_NEW
                } else {
                    NS_ARTICLES_LEGACY
                })
                .map(|r| r.end - r.start)
                .unwrap_or(0),
            cluster_count: h.cluster_count,
            mime_type_count: self.core.mimes.len(),
            has_main_entry: h.has_main_page(),
            main_path: self.main_path().ok(),
            has_checksum: h.has_checksum(),
        }
    }

    // ---- internal helpers ----

    /// Check that a pointer table of `count` entries of `width` bytes at
    /// `pos` lies entirely inside the archive.
    #[inline]
    fn check_table(&self, pos: u64, count: u32, width: usize) -> Result<()> {
        let length = (count as u64) * (width as u64);
        match pos.checked_add(length) {
            Some(end) if end <= self.core.source.len() => Ok(()),
            _ => Err(Error::Truncated(pos)),
        }
    }

    /// The whole pointer table at `pos` (borrowed from the mapping when
    /// possible).
    fn read_table(&self, pos: u64, count: u32, width: usize) -> Result<Cow<'_, [u8]>> {
        self.check_table(pos, count, width)?;
        let length = (count as u64) * (width as u64);
        let n = crate::source::to_usize(pos, length)?;
        self.core.source.bytes(pos, n)
    }

    /// Parse the dirent at logical offset `off`.
    #[inline]
    fn dirent_at(&self, off: u64) -> Result<Dirent> {
        self.core.source.with_window(off, Dirent::parse)
    }

    /// The namespace byte of the dirent at `off` — it sits at a fixed
    /// offset (3) inside every dirent, so no full parse is needed.
    #[inline]
    fn namespace_at(&self, off: u64) -> Result<u8> {
        let pos = off.checked_add(3).ok_or(Error::Truncated(off))?;
        self.core.source.u8_at(pos)
    }

    #[inline]
    fn url_pointer(&self, idx: u32) -> Result<u64> {
        let n = self.core.header.entry_count;
        if idx >= n {
            return Err(Error::BadUrlIndex(idx, n));
        }
        let pos = self.core.header.url_ptr_pos;
        self.check_table(pos, n, 8)?;
        self.core.source.u64_at(pos + idx as u64 * 8)
    }

    fn cluster_pointer(&self, idx: u32) -> Result<u64> {
        let n = self.core.header.cluster_count;
        if idx >= n {
            return Err(Error::BadClusterIndex(idx, n));
        }
        let pos = self.core.header.cluster_ptr_pos;
        self.check_table(pos, n, 8)?;
        self.core.source.u64_at(pos + idx as u64 * 8)
    }

    /// Public access to a decoded cluster by its index. The cluster is cached
    /// inside the archive so repeat calls for the same index are free.
    pub fn cluster(&self, idx: u32) -> Result<Arc<Cluster>> {
        self.load_cluster(idx)
    }

    /// Validate that cluster `idx` decodes and its blob-offset table is
    /// self-consistent, without touching the shared cache. Uncompressed
    /// clusters are checked against the offset table in place (no copy
    /// of the possibly multi-GB payload out of the mmap); compressed
    /// clusters are decoded once and every blob range walked.
    pub fn validate_cluster(&self, idx: u32) -> Result<()> {
        self.validate_cluster_references(idx, &[])
    }

    /// Validate a cluster's offset table and every supplied blob reference.
    /// Uncompressed payloads are checked in place; compressed payloads are
    /// decoded once, without populating the archive cache.
    pub fn validate_cluster_references(&self, idx: u32, blobs: &[u32]) -> Result<()> {
        let range = self.cluster_byte_range(idx)?;
        if let Some(raw) = self.mapped(&range) {
            if crate::cluster::validate_raw_offsets(raw)? {
                for &blob in blobs {
                    crate::cluster::raw_blob_range(raw, blob)?;
                }
                return Ok(());
            }
        } else if let Some(extended) =
            crate::cluster::uncompressed_layout(self.core.source.u8_at(range.start)?)?
        {
            // Positional reads: fetch just the offset table, not the
            // (possibly multi-GB) payload behind it.
            let body_start = range.start + 1;
            let body_len = range.end - body_start;
            let width = if extended { 8 } else { 4 };
            let head = self
                .core
                .source
                .bytes(body_start, (width as u64).min(body_len) as usize)?;
            let table_len = crate::cluster::offset_table_len(&head, body_len, extended)?;
            let table = self
                .core
                .source
                .bytes(body_start, crate::source::to_usize(body_start, table_len)?)?;
            crate::cluster::validate_offset_table(&table, body_len, extended)?;
            for &blob in blobs {
                crate::cluster::blob_range_with(extended, body_len, blob, |pos| {
                    crate::cluster::read_off(&table, pos, extended)
                })?;
            }
            return Ok(());
        }
        let c = Cluster::parse(&self.cluster_bytes(&range)?)?;
        for &blob in blobs {
            c.blob_range(blob)?;
        }
        Ok(())
    }

    /// Direct-access info for a single blob: where its bytes physically
    /// live in the on-disk ZIM file, when the surrounding cluster is
    /// stored uncompressed (compression-id 0 or 1). For compressed
    /// clusters, returns `is_direct = false` and zeroes for offset/size.
    ///
    /// Useful for handing fulltext/Xapian indexes (always stored
    /// uncompressed by convention) to libxapian via `Database(int fd)`
    /// + `lseek` without copying any bytes.
    ///
    /// `file_offset` is a position in the single underlying file, so a
    /// split archive ([`Archive::is_multipart`]) always reports
    /// `is_direct = false` here; use [`Archive::blob_direct_access_part`]
    /// to learn which part holds the blob.
    pub fn blob_direct_access(&self, cluster_idx: u32, blob_idx: u32) -> Result<DirectAccess> {
        Ok(match self.blob_location(cluster_idx, blob_idx)? {
            Some(r) if !self.is_multipart() => DirectAccess {
                is_direct: true,
                file_offset: r.start,
                size: r.end - r.start,
            },
            _ => DirectAccess {
                is_direct: false,
                file_offset: 0,
                size: 0,
            },
        })
    }

    /// Part-aware direct-access info for a single blob: which part of the
    /// archive holds its bytes, and where inside that part. Works for
    /// single-file archives too (part 0, `part_offset == file_offset`).
    ///
    /// Returns `is_direct = false` (and zeroes) when the blob is in a
    /// compressed cluster or when its bytes straddle two parts of a split
    /// archive. Pair with [`Archive::try_clone_part`] to give another
    /// library its own handle plus an absolute offset.
    pub fn blob_direct_access_part(
        &self,
        cluster_idx: u32,
        blob_idx: u32,
    ) -> Result<PartDirectAccess> {
        let located = self.blob_location(cluster_idx, blob_idx)?.and_then(|r| {
            let (part, rel) = self.core.source.locate_range(r.start, r.end)?;
            Some((r, part, rel))
        });
        Ok(match located {
            Some((r, part, rel)) => PartDirectAccess {
                is_direct: true,
                part_index: part as u32,
                part_offset: rel,
                logical_offset: r.start,
                size: r.end - r.start,
            },
            None => PartDirectAccess::default(),
        })
    }

    /// Logical byte range of a blob in an uncompressed cluster, or `None`
    /// for a compressed one. Answered straight from the stored bytes:
    /// the info byte gives the compression id, and for uncompressed
    /// clusters only the needed entries of the blob-offset table are
    /// read, in place from the mapping or with positional reads. Going
    /// through `self.cluster` here would copy (and cache) the entire
    /// payload — multi-GB for the conventionally-uncompressed Xapian
    /// index clusters — just to answer an offset/size query.
    fn blob_location(
        &self,
        cluster_idx: u32,
        blob_idx: u32,
    ) -> Result<Option<std::ops::Range<u64>>> {
        let range = self.cluster_byte_range(cluster_idx)?;
        // The cluster's payload starts immediately after the 1-byte info
        // byte at the start of the on-disk cluster.
        let body_start = range.start + 1;
        let body_len = range.end - body_start;
        let rel = if let Some(raw) = self.mapped(&range) {
            crate::cluster::raw_blob_range(raw, blob_idx)?.map(|r| r.start as u64..r.end as u64)
        } else {
            let info = self.core.source.u8_at(range.start)?;
            match crate::cluster::uncompressed_layout(info)? {
                None => None,
                Some(extended) => {
                    let width = if extended { 8 } else { 4 };
                    Some(crate::cluster::blob_range_with(
                        extended,
                        body_len,
                        blob_idx,
                        |pos| {
                            let p = pos as u64;
                            if p + width as u64 > body_len {
                                return Err(Error::Truncated(p));
                            }
                            let mut b = [0u8; 8];
                            self.core
                                .source
                                .read_exact_at(body_start + p, &mut b[..width])?;
                            Ok(u64::from_le_bytes(b))
                        },
                    )?)
                }
            }
        };
        Ok(rel.map(|r| body_start + r.start..body_start + r.end))
    }

    /// Absolute on-disk byte offset of cluster `idx` — the byte where
    /// the cluster's leading info-byte begins. Equal to
    /// [`Archive::cluster_byte_range`]`(idx).start`. Exposed as a
    /// standalone primitive for tools that walk the cluster region by
    /// offset alone (`zimsplit` choosing safe split points,
    /// `zimdump --list` printing per-cluster file positions) without
    /// needing the trailing offset.
    pub fn cluster_offset(&self, idx: u32) -> Result<u64> {
        self.cluster_pointer(idx)
    }

    /// Exclusive end of the cluster that starts at `start`: the
    /// smallest cluster offset strictly greater than `start`, or —
    /// for the cluster that comes last in *file* order — the nearest
    /// table/checksum boundary after it.
    ///
    /// Cluster index order is NOT guaranteed to match on-disk order
    /// (zimru's writer emits clusters in encode-completion order, and
    /// streamed huge items splice at the tail), so bounding cluster
    /// `idx` by `cluster_pointer(idx + 1)` would corrupt reads of any
    /// out-of-order cluster. The sorted offset list is built once per
    /// archive and shared.
    fn cluster_slice_end(&self, start: u64) -> Result<u64> {
        let offs = match self.core.sorted_cluster_offsets.get() {
            Some(offs) => offs,
            None => {
                let table =
                    self.read_table(self.core.header.cluster_ptr_pos, self.cluster_count(), 8)?;
                let mut v: Vec<u64> = table
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .copied()
                    .map(u64::from_le_bytes)
                    .collect();
                v.sort_unstable();
                self.core.sorted_cluster_offsets.get_or_init(|| v)
            }
        };
        let i = offs.partition_point(|&o| o <= start);
        let boundary = self.cluster_region_boundary_after(start);
        Ok(offs
            .get(i)
            .copied()
            .map_or(boundary, |next| next.min(boundary)))
    }

    /// Nearest header-table / checksum / EOF position after `start` —
    /// the end bound for the cluster that is last in file order.
    fn cluster_region_boundary_after(&self, start: u64) -> u64 {
        let h = &self.core.header;
        let file_len = self.core.source.len();
        let eof = if h.has_checksum() {
            h.checksum_pos.min(file_len)
        } else {
            file_len
        };
        [h.url_ptr_pos, h.title_ptr_pos, h.cluster_ptr_pos, eof]
            .into_iter()
            .filter(|&p| p > start)
            .min()
            .unwrap_or(eof)
    }

    /// On-disk byte range occupied by cluster `idx`, including its info
    /// byte. The returned range's length is the compressed size the cluster
    /// takes up in the file.
    pub fn cluster_byte_range(&self, idx: u32) -> Result<std::ops::Range<u64>> {
        let start = self.cluster_pointer(idx)?;
        let end = self.cluster_slice_end(start)?;
        if end <= start || end > self.core.source.len() {
            return Err(Error::Truncated(end));
        }
        Ok(start..end)
    }

    /// The bytes of `range` borrowed from a mapping, when they lie inside
    /// one mapped part (`None` for positional reads or a range spanning
    /// parts).
    fn mapped(&self, range: &std::ops::Range<u64>) -> Option<&[u8]> {
        let n = usize::try_from(range.end - range.start).ok()?;
        self.core.source.slice(range.start, n)
    }

    /// Raw on-disk bytes of the cluster occupying `range` (info byte
    /// included): borrowed from the mapping when possible, otherwise
    /// read into a buffer.
    fn cluster_bytes(&self, range: &std::ops::Range<u64>) -> Result<Cow<'_, [u8]>> {
        let n = crate::source::to_usize(range.start, range.end - range.start)?;
        self.core.source.bytes(range.start, n)
    }

    /// Raw on-disk bytes of cluster `idx` (info byte included), bounded
    /// by the next cluster in file order.
    fn cluster_raw(&self, idx: u32) -> Result<Cow<'_, [u8]>> {
        self.cluster_bytes(&self.cluster_byte_range(idx)?)
    }

    /// Decompress a cluster *without* touching the cache. Useful for parallel
    /// scans where each cluster is read exactly once and caching would only
    /// waste memory + add Mutex contention.
    pub fn cluster_uncached(&self, idx: u32) -> Result<Cluster> {
        Cluster::parse(&self.cluster_raw(idx)?)
    }

    fn load_cluster(&self, idx: u32) -> Result<Arc<Cluster>> {
        if let Some(c) = self.core.cluster_cache.lock().unwrap().get(idx) {
            return Ok(c);
        }
        let cluster = Arc::new(Cluster::parse(&self.cluster_raw(idx)?)?);
        self.core
            .cluster_cache
            .lock()
            .unwrap()
            .put(idx, cluster.clone());
        Ok(cluster)
    }

    /// Reconfigure the cluster cache's byte budget. The cache holds
    /// decompressed clusters; `max_bytes` is the upper bound on the
    /// summed payload sizes resident at once. Default is
    /// [`DEFAULT_CLUSTER_CACHE_MAX_BYTES`]. Existing entries that push
    /// the cache over the new budget are evicted in LRU order; a
    /// single most-recently-used cluster larger than the budget is
    /// kept pinned to avoid permanent misses.
    pub fn set_cluster_cache_max_bytes(&self, max_bytes: usize) {
        self.core.cluster_cache.lock().unwrap().resize(max_bytes);
    }

    /// Current cluster-cache byte budget. See
    /// [`Archive::set_cluster_cache_max_bytes`].
    pub fn cluster_cache_max_bytes(&self) -> usize {
        self.core.cluster_cache.lock().unwrap().max_bytes()
    }

    /// Snapshot of cluster-cache occupancy + lifetime counters. Useful
    /// for verifying that the cache is doing its job (hit:miss ratio
    /// for hot-article workloads), tuning [`Archive::set_cluster_cache_max_bytes`]
    /// against actual eviction pressure, or surfacing cache health to
    /// telemetry from a long-running server.
    pub fn cluster_cache_stats(&self) -> ClusterCacheStats {
        self.core.cluster_cache.lock().unwrap().snapshot()
    }

    // ============================================================
    // ----------- Structural integrity primitives ---------------
    // ============================================================
    //
    // Each `check_*` returns `Ok(true)` for a clean archive, `Ok(false)`
    // for a structural defect, and `Err(_)` only for a read failure
    // that prevents the check from running at all (truncated header,
    // unreadable mmap, …). `Ok(false)` means "we read the bytes; they
    // don't satisfy this invariant" — actionable for `zimcheck`-style
    // tools. The set is intentionally fine-grained so callers (the
    // shim's libzim-shaped `validate()` entry point being the
    // motivating one) can compose just the checks they need; the
    // archive-wide MD5 check stays separate as [`Archive::check`].

    /// Verify every URL-pointer-list entry resolves to a parseable
    /// dirent within file bounds. Catches a truncated dirent region or
    /// a corrupt url-pointer list entry that points off the end of the
    /// file or into the middle of another structure.
    pub fn check_dirent_ptrs(&self) -> Result<bool> {
        let n = self.core.header.entry_count;
        let file_len = self.core.source.len();
        for i in 0..n {
            let off = self.url_pointer(i)?;
            if off >= file_len {
                return Ok(false);
            }
            if self.dirent_at(off).is_err() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Verify every dirent appears in `(namespace, url)` order in the
    /// URL-pointer list. `entry_by_ns_path` is a binary search over
    /// this ordering; a `false` here would silently break every path
    /// lookup on the archive.
    pub fn check_dirent_order(&self) -> Result<bool> {
        let n = self.core.header.entry_count;
        // The previous key is kept in a reused buffer, so the walk does
        // not allocate per dirent on either backend.
        let mut prev_ns: Option<u8> = None;
        let mut prev_url = String::new();
        for i in 0..n {
            let off = self.url_pointer(i)?;
            let ordered = self.core.source.with_window(off, |buf, pos| {
                let (ns, url) = Dirent::key_at(buf, pos)?;
                let ordered = prev_ns
                    .is_none_or(|p| p.cmp(&ns).then_with(|| prev_url.as_str().cmp(url)).is_le());
                prev_ns = Some(ns);
                prev_url.clear();
                prev_url.push_str(url);
                Ok(ordered)
            })?;
            if !ordered {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Validate every available title table independently: the header and
    /// v0 tables must be full permutations of the URL indices, while v1 is
    /// a unique C-namespace subset. All tables must be title-sorted.
    pub fn check_title_index(&self) -> Result<bool> {
        let mut found = false;
        if self.core.header.title_ptr_pos != u64::MAX {
            found = true;
            if !self.valid_title_listing(&self.header_title_listing()?, false)? {
                return Ok(false);
            }
        }
        for (path, subset) in [
            ("listing/titleOrdered/v0", false),
            ("listing/titleOrdered", false),
            ("listing/titleOrdered/v1", true),
        ] {
            if let Some(listing) = self.named_title_listing(path)? {
                found = true;
                if !self.valid_title_listing(&listing, subset)? {
                    return Ok(false);
                }
            }
        }
        Ok(found)
    }

    fn valid_title_listing(&self, listing: &[u32], subset: bool) -> Result<bool> {
        if !subset && listing.len() != self.entry_count() as usize {
            return Ok(false);
        }
        // Bound allocation by the real URL table, not an unchecked header count.
        self.check_table(self.core.header.url_ptr_pos, self.entry_count(), 8)?;
        let mut seen = vec![false; self.entry_count() as usize];
        let mut prev_ns: Option<u8> = None;
        let mut prev_title = String::new();
        for &url_idx in listing {
            let Some(seen) = seen.get_mut(url_idx as usize) else {
                return Ok(false);
            };
            if std::mem::replace(seen, true) {
                return Ok(false);
            }
            let off = self.url_pointer(url_idx)?;
            let ok = self.core.source.with_window(off, |buf, pos| {
                let (ns, title) = Dirent::title_key_at(buf, pos)?;
                let ok = !(subset && ns != NS_CONTENT_NEW)
                    && prev_ns.is_none_or(|p| (p, prev_title.as_str()) <= (ns, title));
                prev_ns = Some(ns);
                prev_title.clear();
                prev_title.push_str(title);
                Ok(ok)
            })?;
            if !ok {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Verify every cluster-pointer-list entry is in-bounds for the
    /// file. Catches truncation between the end of the dirent region
    /// and the trailing checksum.
    pub fn check_cluster_ptrs(&self) -> Result<bool> {
        let n = self.core.header.cluster_count;
        let file_len = self.core.source.len();
        for i in 0..n {
            let off = self.cluster_pointer(i)?;
            // Full payload validation remains separate in `validate_cluster`.
            if off >= file_len {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Verify every article-dirent's mimetype index resolves inside
    /// the on-file mime-type list. A `false` here means a dirent will
    /// hand back `application/octet-stream` (or something stranger,
    /// depending on the consumer) instead of its true mimetype.
    pub fn check_mimetypes(&self) -> Result<bool> {
        let n = self.core.header.entry_count;
        let mime_count = self.core.mimes.len();
        for i in 0..n {
            let off = self.url_pointer(i)?;
            if let Dirent::Article(a) = self.dirent_at(off)? {
                // Reserved mimetype values 0xFFFE / 0xFFFD (linktarget,
                // deletedentry) are out-of-list by design; treat them
                // as legal so legacy archives that still carry them
                // don't trip the check.
                if a.mimetype == crate::dirent::MIME_LINKTARGET
                    || a.mimetype == crate::dirent::MIME_DELETED
                {
                    continue;
                }
                if (a.mimetype as usize) >= mime_count {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

/// Cheap PRNG seed: nanoseconds + pid run through SplitMix64's mixer.
/// Adequate for "give me a random article" — not for security.
fn pseudo_random_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mut x = nanos.wrapping_mul(0x9E3779B97F4A7C15)
        ^ (std::process::id() as u64).wrapping_mul(0xBF58476D1CE4E5B9);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58476D1CE4E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D049BB133111EB);
    x ^= x >> 31;
    x
}

/// Parse a `Illustration_<W>x<H>@<scale>` metadata key into its
/// `(width, height, scale)` components. Returns `None` if the key
/// doesn't match the pattern or any of the dimensions fail to parse
/// as a `u32`.
fn parse_illustration_key(name: &str) -> Option<(u32, u32, u32)> {
    let rest = name.strip_prefix("Illustration_")?;
    let (dims, scale) = rest.split_once('@')?;
    let (w, h) = dims.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?, scale.parse().ok()?))
}

fn split_legacy_path(path: &str) -> Option<(u8, &str)> {
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b'/' && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'-')
    {
        Some((bytes[0], &path[2..]))
    } else {
        None
    }
}

// ---- Entry / Item / Blob ----

#[derive(Clone, Debug)]
pub struct Entry {
    archive: Archive,
    url_index: u32,
    dirent: Dirent,
}

impl Entry {
    pub fn path(&self) -> &str {
        self.dirent.url()
    }

    pub fn title(&self) -> &str {
        self.dirent.title()
    }

    pub fn namespace(&self) -> u8 {
        self.dirent.namespace()
    }

    pub fn is_redirect(&self) -> bool {
        self.dirent.is_redirect()
    }

    pub fn index(&self) -> u32 {
        self.url_index
    }

    /// Borrow the raw [`Dirent`] backing this entry. Useful for callers that
    /// want to inspect the article's cluster/blob/mimetype without paying
    /// for the [`Item`] resolution path.
    pub fn dirent(&self) -> &Dirent {
        &self.dirent
    }

    /// Shortcut: `get_item(true)`, matching the most common workflow where
    /// users want the item and don't care about redirects.
    pub fn item(&self) -> Result<Item> {
        self.get_item(true)
    }

    /// Walk redirects to the final content entry (no-op if non-redirect).
    pub fn resolve(&self) -> Result<Entry> {
        let mut cur = self.clone();
        let mut hops = 0;
        while cur.is_redirect() {
            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(Error::RedirectLoop);
            }
            cur = cur.get_redirect_entry()?;
        }
        Ok(cur)
    }

    /// libzim parity: returns the [`Item`] for this entry. If `follow` is
    /// true, redirect chains are resolved transparently; otherwise calling
    /// this on a redirect returns [`Error::NotAnItem`].
    pub fn get_item(&self, follow: bool) -> Result<Item> {
        let mut entry = self.clone();
        let mut hops = 0;
        while entry.is_redirect() {
            if !follow {
                return Err(Error::NotAnItem);
            }
            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(Error::RedirectLoop);
            }
            entry = entry.get_redirect_entry()?;
        }
        let article = match entry.dirent {
            Dirent::Article(a) => a,
            Dirent::Redirect(_) => unreachable!(),
        };
        Ok(Item {
            archive: entry.archive,
            url_index: entry.url_index,
            article,
        })
    }

    /// Resolve a single redirect step. Returns Self on a non-redirect.
    pub fn get_redirect_entry(&self) -> Result<Entry> {
        if let Dirent::Redirect(r) = &self.dirent {
            self.archive.entry_by_url_index(r.redirect_index)
        } else {
            Ok(self.clone())
        }
    }
}

impl std::fmt::Display for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}{}/{} \"{}\"",
            if self.is_redirect() { "↪ " } else { "" },
            char::from(self.namespace()),
            self.path(),
            self.title()
        )
    }
}

/// Where an item's bytes physically live, per part of a (possibly split)
/// archive. Returned by [`Archive::blob_direct_access_part`]. When
/// `is_direct` is `false` (compressed cluster, or bytes straddling two
/// parts) every other field is zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PartDirectAccess {
    /// `true` iff the bytes are stored uncompressed and lie entirely
    /// inside one part, so they can be read straight from that part.
    pub is_direct: bool,
    /// Index of the part holding the bytes, in the order the parts were
    /// given (`.zimaa` is 0). Always 0 for a single-file archive.
    pub part_index: u32,
    /// Byte offset of the item inside that part.
    pub part_offset: u64,
    /// Byte offset of the item in the archive's logical stream (the
    /// concatenation of all parts).
    pub logical_offset: u64,
    /// Length of the item's bytes.
    pub size: u64,
}

/// Where an item's bytes physically live in the on-disk ZIM file,
/// returned by [`Archive::blob_direct_access`]. When `is_direct` is
/// `false` the item is stored in a compressed cluster and must be
/// fetched via the normal `get_data` path; offset/size are zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectAccess {
    /// `true` iff the item is in an uncompressed cluster and its
    /// bytes can be `pread`/`mmap`'d straight from the ZIM file.
    pub is_direct: bool,
    /// Absolute byte offset in the ZIM file at which the item's bytes
    /// begin. Only meaningful if `is_direct` is `true`.
    pub file_offset: u64,
    /// Length of the item's bytes on disk. Equals the decompressed
    /// size for uncompressed clusters. Only meaningful if `is_direct`
    /// is `true`.
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct Item {
    archive: Archive,
    url_index: u32,
    article: ArticleEntry,
}

impl Item {
    pub fn path(&self) -> &str {
        &self.article.url
    }

    pub fn title(&self) -> &str {
        self.article.title()
    }

    /// Single-byte namespace this item belongs to (e.g. `b'C'`, `b'A'`).
    /// On items reached via redirect-following lookups this is the
    /// resolved entry's namespace, which may differ from the source
    /// entry's namespace on legacy cross-namespace redirects.
    pub fn namespace(&self) -> u8 {
        self.article.namespace
    }

    pub fn mimetype(&self) -> &str {
        self.archive
            .core
            .mimes
            .get(self.article.mimetype)
            .unwrap_or("application/octet-stream")
    }

    pub fn index(&self) -> u32 {
        self.url_index
    }

    pub fn cluster_index(&self) -> u32 {
        self.article.cluster
    }

    pub fn blob_index(&self) -> u32 {
        self.article.blob
    }

    /// Borrow the archive this item came from. Useful for callers that
    /// want to call archive-level helpers (e.g. `blob_direct_access`)
    /// without having to thread the archive through separately.
    pub fn archive(&self) -> &Archive {
        &self.archive
    }

    /// Total decompressed size of the underlying blob in bytes.
    pub fn size(&self) -> Result<u64> {
        let blob = self.get_data()?;
        Ok(blob.size() as u64)
    }

    // ---- ergonomic content accessors ----

    /// Fetch the item's decompressed bytes. Shortcut for
    /// `item.get_data()?.to_vec()`.
    pub fn bytes(&self) -> Result<Vec<u8>> {
        Ok(self.get_data()?.to_vec())
    }

    /// Fetch the item's content as a UTF-8 [`String`]. Returns
    /// [`Error::BadUtf8`] if the content is not valid UTF-8.
    pub fn text(&self) -> Result<String> {
        let bytes = self.get_data()?;
        std::str::from_utf8(bytes.data())
            .map(str::to_owned)
            .map_err(|_| Error::BadUtf8(0))
    }

    /// True if the mimetype is `text/html` (with any charset parameter).
    pub fn is_html(&self) -> bool {
        let m = self.mimetype();
        m.starts_with("text/html") || m.starts_with("application/xhtml")
    }

    /// True if the mimetype starts with `text/`.
    pub fn is_text(&self) -> bool {
        self.mimetype().starts_with("text/")
    }

    /// True if the mimetype starts with `image/`.
    pub fn is_image(&self) -> bool {
        self.mimetype().starts_with("image/")
    }

    /// Fetch the blob bytes (decompressing the cluster if needed).
    pub fn get_data(&self) -> Result<Blob> {
        let (cluster, range) = self.pinned_blob()?;
        Ok(Blob {
            payload: cluster.payload().clone(),
            range,
        })
    }

    /// Pre-fault the OS page cache for this item's bytes. Designed for
    /// the libzim-shim P7 scenario: the shim hands Xapian a fresh fd
    /// at the offset of the embedded Xapian DB, Xapian then issues
    /// eager DB-validation reads scattered across the multi-GB DB. On
    /// a cold page cache every one of those reads is a disk seek —
    /// the 12-second hang on first `/search` after kiwix-serve restart
    /// on the 48 GB Wikipedia ZIM. The shim's `F_RDAHEAD=0` /
    /// `POSIX_FADV_RANDOM` mitigation moves the needle by only ~10 %
    /// because madvise/fadvise hints don't influence Xapian's own
    /// eager reads.
    ///
    /// This function:
    /// 1. Calls `madvise(MADV_WILLNEED)` on the item's region to ask
    ///    the kernel to start async read-ahead, then
    /// 2. Touches one byte per 4 KB page to force synchronous
    ///    fault-in.
    ///
    /// On return, every page in the region is resident — subsequent
    /// reads (whether through zimru's existing mmap or through any
    /// other fd onto the same file the OS page cache is keyed by
    /// inode, not mmap region) hit cache. Cost is O(region size) of
    /// disk I/O paid once.
    ///
    /// Direct-access only: silently no-ops on items in compressed
    /// clusters (the page-fault game only makes sense for
    /// uncompressed regions where the on-disk bytes are the same
    /// bytes the consumer will read).
    ///
    /// Suitable for kiwix-serve to call at startup (synchronous,
    /// blocks server boot but eliminates the first-search hang) or
    /// in a background thread (concurrent with other init).
    pub fn warmup(&self) -> Result<()> {
        let Some(range) = self
            .archive
            .blob_location(self.cluster_index(), self.blob_index())?
        else {
            return Ok(());
        };
        self.archive.core.source.warm(range.start, range.end)
    }

    /// Resolve the underlying cluster (kept alive by an `Arc`) and the
    /// byte range of this item within the decompressed payload, with
    /// no per-call wrapper allocation. Designed for zero-allocation
    /// FFI consumers — the C ABI's `zimru_item_blob_view` calls this
    /// to skip the per-call `Box::new(zimru_blob_t)` that the
    /// `get_data → zimru_blob_t` path pays.
    ///
    /// Pinning the cluster `Arc` keeps the decompressed payload alive
    /// even if the cluster cache evicts the entry mid-use, so callers
    /// can hold the returned slice across LRU pressure.
    pub fn pinned_blob(&self) -> Result<(Arc<Cluster>, std::ops::Range<usize>)> {
        let cluster = self.archive.load_cluster(self.article.cluster)?;
        let range = cluster.blob_range(self.article.blob).map_err(|e| match e {
            Error::BadBlobIndex { blob, count, .. } => Error::BadBlobIndex {
                cluster: self.article.cluster,
                blob,
                count,
            },
            other => other,
        })?;
        Ok((cluster, range))
    }
}

#[derive(Clone, Debug)]
pub struct Blob {
    payload: Arc<[u8]>,
    range: std::ops::Range<usize>,
}

impl Blob {
    pub fn data(&self) -> &[u8] {
        &self.payload[self.range.clone()]
    }

    pub fn size(&self) -> usize {
        self.range.len()
    }

    pub fn is_empty(&self) -> bool {
        self.range.is_empty()
    }

    pub fn to_vec(&self) -> Vec<u8> {
        self.data().to_vec()
    }

    /// Borrow the blob's bytes as `&str` if they're valid UTF-8. Zero-copy.
    pub fn as_str(&self) -> Result<&str> {
        std::str::from_utf8(self.data()).map_err(|_| Error::BadUtf8(0))
    }

    /// A `std::io::Read` cursor over the blob that starts at byte 0.
    /// Useful for passing blob content to streaming parsers (e.g. gzip
    /// inflaters, serde_json readers) without materializing a `Vec<u8>`.
    pub fn reader(&self) -> std::io::Cursor<&[u8]> {
        std::io::Cursor::new(self.data())
    }
}

impl std::ops::Deref for Blob {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.data()
    }
}

impl AsRef<[u8]> for Blob {
    fn as_ref(&self) -> &[u8] {
        self.data()
    }
}

#[derive(Clone, Copy, Debug)]
enum IterKind {
    ByPath,
    ByTitle,
}

pub struct EntryIter {
    archive: Archive,
    kind: IterKind,
    i: u32,
    n: u32,
}

impl Iterator for EntryIter {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.i >= self.n {
            return None;
        }
        let idx = self.i;
        self.i += 1;
        let res = match self.kind {
            IterKind::ByPath => self.archive.entry_by_url_index(idx),
            IterKind::ByTitle => self.archive.entry_by_title_index(idx),
        };
        Some(res)
    }
}

impl ExactSizeIterator for EntryIter {
    fn len(&self) -> usize {
        (self.n - self.i) as usize
    }
}

/// Iterator returned by [`Archive::by_prefix`] — yields every dirent whose
/// `(namespace, url)` starts with the given prefix, in URL-pointer order.
pub struct PrefixIter {
    archive: Archive,
    ns: u8,
    prefix: String,
    i: u32,
    n: u32,
}

impl Iterator for PrefixIter {
    type Item = Result<Entry>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.i >= self.n {
            return None;
        }
        let idx = self.i;
        self.i += 1;
        let entry = match self.archive.entry_by_url_index(idx) {
            Ok(e) => e,
            Err(e) => return Some(Err(e)),
        };
        // First (namespace, url) outside the prefix range ends iteration.
        if entry.namespace() != self.ns || !entry.path().starts_with(&self.prefix) {
            self.i = self.n;
            return None;
        }
        Some(Ok(entry))
    }
}

/// Snapshot of an archive's header + aggregate counts, returned by
/// [`Archive::summary`].
#[derive(Debug, Clone)]
pub struct Summary {
    pub uuid: crate::Uuid,
    pub major_version: u16,
    pub minor_version: u16,
    pub uses_new_namespaces: bool,
    pub entry_count: u32,
    pub content_entry_count: u32,
    pub cluster_count: u32,
    pub mime_type_count: usize,
    pub has_main_entry: bool,
    pub main_path: Option<String>,
    pub has_checksum: bool,
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "uuid            {}", self.uuid)?;
        writeln!(
            f,
            "version         {}.{}{}",
            self.major_version,
            self.minor_version,
            if self.uses_new_namespaces {
                " (new namespaces)"
            } else {
                " (legacy)"
            }
        )?;
        writeln!(
            f,
            "entries         {} total ({} content)",
            self.entry_count, self.content_entry_count
        )?;
        writeln!(f, "clusters        {}", self.cluster_count)?;
        writeln!(f, "mime types      {}", self.mime_type_count)?;
        if let Some(p) = &self.main_path {
            writeln!(f, "main page       {}", p)?;
        }
        writeln!(
            f,
            "checksum        {}",
            if self.has_checksum { "yes" } else { "no" }
        )?;
        Ok(())
    }
}
