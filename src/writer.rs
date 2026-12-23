//! ZIM file writer.
//!
//! Mirrors the shape of libzim's `Creator`:
//!
//! ```no_run
//! use zimru::writer::{Creator, Item};
//! let mut c = Creator::new();
//! c.try_set_main_path("home")?;
//! c.try_add_item(Item::html("home", "Home", "<h1>Hi</h1>"))?;
//! c.try_add_metadata("Title", "Demo")?;
//! c.try_add_metadata("Language", "eng")?;
//! c.write_to("demo.zim")?;
//! # Ok::<(), zimru::Error>(())
//! ```
//!
//! Output: version `6.3` (new namespaces: `C` for content, `M` metadata,
//! `W` well-known, `X` indexes), in-header URL + title pointer lists plus
//! `X/listing/titleOrdered/v1`, and a 16-byte MD5 trailer. Readable by
//! libzim 8+ and by `zimru` itself. Cross-validated with upstream `zimcheck -A`.
//!
//! Bin-packing strategy: items are grouped greedily until the running
//! payload reaches `cluster_size_target` bytes (default 2 MiB, matching
//! upstream `zimwriterfs`).

#[path = "writer/xz.rs"]
mod xz;

mod zstd;

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::cluster::Compression;
use crate::error::{Error, Result};
use crate::header::{HEADER_SIZE, MAGIC};

/// Default target size for one cluster's worth of decompressed payload
/// (2 MiB — same as libzim's zimwriterfs default).
pub const DEFAULT_CLUSTER_SIZE_TARGET: usize = 2 * 1024 * 1024;

/// Default zstd compression level when the caller pins none and no
/// `ZSTD_CLEVEL` env override is set. Callers can select a faster level via
/// [`Creator::set_compression_level`] or `ZSTD_CLEVEL`.
pub const DEFAULT_ZSTD_LEVEL: i32 = 19;

/// Default mimetype recorded for [`Creator::add_metadata`] entries when
/// the caller does not specify one. Most ZIM metadata keys are short
/// UTF-8 strings (Title, Language, Description, …); the explicit-mime
/// variant [`Creator::add_metadata_with_mimetype`] is for the handful
/// that aren't (e.g. the per-favicon PNG metadata used by old archives).
pub const DEFAULT_METADATA_MIMETYPE: &str = "text/plain;charset=utf-8";

/// A content item to add to the archive.
#[derive(Debug, Clone)]
pub struct Item {
    pub path: String,
    pub title: String,
    pub mimetype: String,
    pub content: Vec<u8>,
    /// Override the on-disk namespace. `None` = content namespace `'C'`,
    /// which is what every existing call site uses. `Some(ns)` routes the
    /// item to a non-default namespace — the current consumer is the
    /// libzim-shim's fulltext-index emission, which writes
    /// `{ns:'X', url:"fulltext/xapian"}`.
    pub namespace: Option<u8>,
    /// Per-item compression override. `None` = use the Creator's
    /// default compression for this item's cluster. `Some(true)` =
    /// force the cluster to use the Creator's compression. `Some(false)`
    /// = force the cluster to be uncompressed regardless of Creator
    /// default. Items differing in effective compression land in
    /// separate clusters, so a single ZIM can mix compressed and raw
    /// content (use case: streetzim's >500 MB routing chunks that bust
    /// PWA fzstd's per-cluster decompression cap).
    /// Index/listing items in namespace `X` are always uncompressed, as
    /// required by the public Search_indexes format, regardless of this flag.
    pub compress: Option<bool>,
}

impl Item {
    pub fn new(
        path: impl Into<String>,
        title: impl Into<String>,
        mimetype: impl Into<String>,
        content: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            path: path.into(),
            title: title.into(),
            mimetype: mimetype.into(),
            content: content.into(),
            namespace: None,
            compress: None,
        }
    }
    /// Construct an item that lands in `namespace` rather than `'C'`.
    /// `path` is used as the dirent URL (no prefix peeling — pass the
    /// raw URL the reader will look up). Same content semantics as
    /// [`Item::new`] otherwise.
    pub fn in_namespace(
        namespace: u8,
        path: impl Into<String>,
        title: impl Into<String>,
        mimetype: impl Into<String>,
        content: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            path: path.into(),
            title: title.into(),
            mimetype: mimetype.into(),
            content: content.into(),
            namespace: Some(namespace),
            compress: None,
        }
    }
    pub fn html(
        path: impl Into<String>,
        title: impl Into<String>,
        content: impl Into<Vec<u8>>,
    ) -> Self {
        Self::new(path, title, "text/html", content)
    }
    pub fn text(
        path: impl Into<String>,
        title: impl Into<String>,
        content: impl Into<Vec<u8>>,
    ) -> Self {
        Self::new(path, title, "text/plain", content)
    }
    pub fn png(
        path: impl Into<String>,
        title: impl Into<String>,
        content: impl Into<Vec<u8>>,
    ) -> Self {
        Self::new(path, title, "image/png", content)
    }

    /// Builder-style setter for the per-item compression override.
    pub fn with_compress(mut self, compress: bool) -> Self {
        self.compress = Some(compress);
        self
    }
}

/// Resolve an item's effective cluster compression given the
/// Creator's default. `compress = Some(false)` always wins (raw); the
/// other branches use the default verbatim.
fn effective_compression(
    default: Compression,
    compress: Option<bool>,
    namespace: Option<u8>,
) -> Compression {
    // Search_indexes requires every X-namespace index/listing to be raw.
    if namespace == Some(b'X') || compress == Some(false) {
        Compression::None
    } else {
        default
    }
}

/// One-character tag used to disambiguate buckets that share a
/// strategy key but differ in target compression. Keeps `bucket_key`
/// returning a single `String` (cheap BTreeMap key) instead of a
/// composite tuple.
fn compression_tag(c: Compression) -> &'static str {
    match c {
        Compression::None => "n",
        Compression::Zstd => "z",
        Compression::Xz => "x",
    }
}

/// A redirect alias. Resolved to a URL-pointer index at finalize time.
#[derive(Debug, Clone)]
pub struct Redirection {
    pub path: String,
    pub title: String,
    pub target_path: String,
}

/// One metadata entry buffered by [`Creator`]. Carries a per-entry mimetype
/// so non-text metadata (PNG favicons on legacy archives, etc.) round-trips
/// faithfully — the historical default is [`DEFAULT_METADATA_MIMETYPE`].
#[derive(Debug, Clone)]
pub struct MetadataEntry {
    pub name: String,
    pub mimetype: String,
    pub value: Vec<u8>,
}

/// Per-build statistics emitted by the streaming writer at finalize
/// time. Held by the writer and printed to stderr if the
/// `ZIMRU_STATS=1` env var is set, or always when the binary
/// passed `--verbose`-style instrumentation is wired in. The user-
/// visible breakdown lets us pin where wall-time and bytes-out are
/// going on a multi-GB build:
///
/// * how many items took each routing path
///   (`add_item` buffered, chunked-buffered, chunked-streamed),
/// * how many clusters of each flavour ended up on disk
///   (pipeline-encoded buckets, streamed huge items),
/// * total time spent in each phase
///   (pipeline encode busy-time summed across workers,
///   streaming-encode, table write, MD5 trailer, post-write
///   verify),
/// * raw input bytes vs compressed output bytes (compression
///   ratio).
#[derive(Default, Debug)]
pub struct BuildStats {
    pub items_buffered: u64,
    pub items_streamed: u64,
    pub raw_bytes_total: u64,
    pub clusters_buffered: u64,
    pub clusters_streamed: u64,
    pub bytes_clusters_written: u64,
    /// Peak allocated blob bytes queued or being processed by the encode pipeline.
    /// A cluster larger than the configured limit runs alone.
    pub peak_in_flight_bytes: usize,
    pub parallel_encode: Duration,
    pub streaming_encode: Duration,
    pub table_write: Duration,
    pub md5_pass: Duration,
    pub verify_pass: Duration,
}

impl BuildStats {
    fn print_summary(&self, started: Instant, output_size: u64) {
        let total = started.elapsed();
        let pct = |d: Duration| -> f64 {
            if total.is_zero() {
                0.0
            } else {
                100.0 * d.as_secs_f64() / total.as_secs_f64()
            }
        };
        let mb = |b: u64| -> f64 { b as f64 / (1024.0 * 1024.0) };
        let ratio = if self.raw_bytes_total > 0 {
            mb(self.bytes_clusters_written) / mb(self.raw_bytes_total)
        } else {
            0.0
        };
        eprintln!("--- zimru BuildStats ---");
        eprintln!("  total wall:           {:>8.2}s", total.as_secs_f64());
        // Note: encode batches run on a background thread overlapped
        // with item production, so this line can legitimately show a
        // high percentage without dominating wall time.
        eprintln!(
            "  parallel encode (bg): {:>8.2}s ({:.1}%)  buffered clusters: {}",
            self.parallel_encode.as_secs_f64(),
            pct(self.parallel_encode),
            self.clusters_buffered
        );
        eprintln!(
            "  streaming encode:     {:>8.2}s ({:.1}%)  streamed clusters: {}",
            self.streaming_encode.as_secs_f64(),
            pct(self.streaming_encode),
            self.clusters_streamed
        );
        eprintln!(
            "  table+dirent write:   {:>8.2}s ({:.1}%)",
            self.table_write.as_secs_f64(),
            pct(self.table_write)
        );
        eprintln!(
            "  MD5 trailer:          {:>8.2}s ({:.1}%)",
            self.md5_pass.as_secs_f64(),
            pct(self.md5_pass)
        );
        eprintln!(
            "  post-write verify:    {:>8.2}s ({:.1}%)",
            self.verify_pass.as_secs_f64(),
            pct(self.verify_pass)
        );
        eprintln!(
            "  items: buffered={}  streamed={}  raw_input={:.1} MB",
            self.items_buffered,
            self.items_streamed,
            mb(self.raw_bytes_total)
        );
        eprintln!(
            "  output: file={:.1} MB  cluster_bytes={:.1} MB  ratio={:.3}",
            mb(output_size),
            mb(self.bytes_clusters_written),
            ratio
        );
        eprintln!(
            "  peak in-flight raw:   {:.1} MB",
            mb(self.peak_in_flight_bytes as u64)
        );
    }
}

/// Threshold for switching from buffered-chunked-item mode (which
/// accumulates chunks into a single `Vec<u8>`, then runs the normal
/// bin-packer) to streaming-encode mode (which dedicates a fresh
/// cluster to the item and streams its bytes through a zstd encoder
/// straight to disk).
///
/// Trade-off (originally measured on `texas-unpacked` at zstd 19):
///
/// * **Buffered path**: each item gets its own cluster (since it
///   busts the 2 MiB bin-pack target) and is handed to the
///   continuous encode pipeline, where one worker per CPU
///   compresses clusters concurrently. Allocated blob bytes are bounded by
///   the pipeline's byte budget, except that one oversized cluster runs alone.
/// * **Streaming-encode path**: one pledged Zstandard frame is written to a
///   temporary file in bounded batches of independently compressed blocks.
///   Memory depends on the compression level and worker count.
///
/// The default cutoff is 256 MiB. Large known-size items use a dedicated
/// streaming encoder; smaller items use the byte-budgeted cluster pipeline.
pub(crate) const STREAMING_ENCODE_THRESHOLD: usize = 256 * 1024 * 1024;

/// Builder for a chunked-input item — see [`Creator::begin_item`].
/// Holds the partially-accumulated body until `finish()` is called,
/// at which point the assembled item is pushed through the same
/// streaming bin-packer as `add_item`. The borrow on the parent
/// `Creator` keeps misuse compile-checked: only one chunked item
/// is in flight at a time.
pub struct ItemBuilder<'a> {
    creator: &'a mut Creator,
    path: String,
    title: String,
    mimetype: String,
    namespace: Option<u8>,
    content: Vec<u8>,
    compress: Option<bool>,
}

impl ItemBuilder<'_> {
    /// Append a chunk of body bytes to the in-flight item.
    pub fn write_chunk(&mut self, chunk: &[u8]) {
        self.content.extend_from_slice(chunk);
    }

    /// Set the per-item compression override before finishing. See
    /// [`Item::compress`] for semantics.
    pub fn set_compress(&mut self, compress: Option<bool>) -> &mut Self {
        self.compress = compress;
        self
    }

    /// Finalise the item — pushes it through the streaming
    /// bin-packer. After this call the builder is consumed; the
    /// caller can call `begin_item` again for the next item.
    pub fn finish(self) -> Result<()> {
        let item = Item {
            path: self.path,
            title: self.title,
            mimetype: self.mimetype,
            content: self.content,
            namespace: self.namespace,
            compress: self.compress,
        };
        self.creator.try_add_item(item)
    }
}

/// Metadata for a chunked item before its body bytes accumulate.
pub(crate) struct ChunkedMeta {
    pub namespace: Option<u8>,
    pub path: String,
    pub title: String,
    pub mimetype: String,
    /// Per-item compression override (see [`Item::compress`]). The
    /// streaming-encode dispatch in `begin_chunked_item` resolves this
    /// against the Creator's default to pick between zstd-encode (the
    /// historical path) and a raw passthrough.
    pub compress: Option<bool>,
}

/// In-flight state for a chunked item between `begin_item` and
/// `end_item`. Either accumulating into a `Vec<u8>` (small / unknown
/// size) or streaming straight through a zstd encoder into a
/// dedicated cluster on disk (huge known size).
enum ChunkedInFlight {
    /// Buffered: chunks append to `content`. At `finish` time the
    /// assembled body goes through `Streamer::push_item` like a
    /// regular `add_item` call.
    Buffered {
        meta: ChunkedMeta,
        content: Vec<u8>,
        expected_size: Option<u64>,
    },
    /// A single pledged frame streamed into a scratch file. When complete,
    /// the file is spliced into the output at its reserved cluster index.
    StreamingZstd {
        meta: ChunkedMeta,
        encoder: zstd::Encoder<File>,
        scratch_offset: u64,
        cluster_idx: u32,
        bytes_written: u64,
        expected_size: u64,
        mime_idx: u16,
    },
    /// Streaming raw: chunks pass straight through to the scratch file
    /// with no encoder. It uses the same finalize-splice contract as
    /// `StreamingZstd`. Used when an item has `compress: Some(false)`
    /// (or the Creator default is `Compression::None`); the cluster
    /// header is written with `info_byte = 1` (raw, type-1).
    StreamingRaw {
        meta: ChunkedMeta,
        temp_file: File,
        scratch_offset: u64,
        cluster_idx: u32,
        bytes_written: u64,
        expected_size: u64,
        mime_idx: u16,
    },
}

/// A finished cluster awaiting its final on-disk position.
struct StreamedCluster {
    index: u32,
    bytes: u64,
}

/// A queued cluster and its byte-budget reservation. Sequence is local to
/// the pipeline because streamed clusters can leave gaps in cluster indices.
type EncodeJob = (u64, u32, Vec<Vec<u8>>, Compression, BytePermit);

#[derive(Default)]
struct ByteBudgetState {
    used: usize,
    peak: usize,
}

struct ByteBudget {
    limit: usize,
    state: Mutex<ByteBudgetState>,
    available: Condvar,
}

impl ByteBudget {
    fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            state: Mutex::new(ByteBudgetState::default()),
            available: Condvar::new(),
        }
    }

    fn acquire(self: &Arc<Self>, bytes: usize) -> BytePermit {
        let mut state = self.state.lock();
        // Oversized jobs run alone. Subtraction avoids overflow both for
        // oversized jobs and for a caller-supplied usize::MAX limit.
        while state.used != 0 && bytes > self.limit.saturating_sub(state.used) {
            self.available.wait(&mut state);
        }
        state.used += bytes;
        state.peak = state.peak.max(state.used);
        BytePermit {
            budget: self.clone(),
            bytes,
        }
    }
}

/// Held until the ordered writer consumes the encoded cluster: this also
/// bounds out-of-order completions while an earlier cluster is still encoding.
struct BytePermit {
    budget: Arc<ByteBudget>,
    bytes: usize,
}

impl Drop for BytePermit {
    fn drop(&mut self) {
        let mut state = self.budget.state.lock();
        state.used -= self.bytes;
        self.budget.available.notify_all();
    }
}

/// What the pipeline's writer thread hands back at shutdown:
/// `(file, advanced_file_pos, (cluster_idx, offset) pairs,
/// cluster_count, bytes_written)`.
type PipelineWriterDone = (File, u64, Vec<(u32, u64)>, u64, u64);

/// Continuous encode pipeline with byte-based backpressure. Workers encode
/// concurrently; the writer appends in submission order for reproducible files.
/// Every handle is joined even if encoding or writing fails.
struct EncodePipeline {
    job_tx: Option<std::sync::mpsc::SyncSender<EncodeJob>>,
    budget: Arc<ByteBudget>,
    /// Set when the build is abandoned, so queued clusters are discarded
    /// rather than compressed for a file that will be deleted.
    cancelled: Arc<AtomicBool>,
    next_sequence: u64,
    workers: Vec<std::thread::JoinHandle<Duration>>,
    writer: Option<std::thread::JoinHandle<Result<PipelineWriterDone>>>,
}

impl Drop for EncodePipeline {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.job_tx.take();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// Reserved bytes after the 80-byte header for the mime-type list.
/// Real libzim asserts `mimelistPos == 80`; the streaming writer pins
/// it there and writes the actual mime list at finalize time, padded
/// to this size. Empirically, real-world mime lists are <1 KB; 64 KB
/// gives generous headroom and is irrelevant on big ZIMs (0.0016 % of
/// a 4 GB output).
pub(crate) const MIME_LIST_RESERVE: usize = 64 * 1024;

/// Choice of how the streaming writer decides which "in-flight
/// cluster" each item joins. Different choices group similar
/// content into the same cluster so zstd's match-finder can reuse
/// dictionary entries across adjacent items.
///
/// Trade-off: more buckets → more in-flight clusters → more peak
/// RAM (`buckets × cluster_size_target`) and potentially smaller
/// per-cluster averages (less dictionary warmup → worse
/// compression on under-filled clusters). Empirically, gains are
/// largest on ZIMs with non-trivial mime / extension diversity.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ClusterStrategy {
    /// One in-flight cluster, items packed in `add_item` order
    /// (URL-sort order if the caller is the buffered API). Default.
    #[default]
    Single,
    /// One in-flight cluster per distinct mime type. HTML items go
    /// together, JSON items go together, PNG items go together, and
    /// so on.
    ByMime,
    /// One in-flight cluster per file-extension (the bytes after
    /// the last `.` in the path, or `""` for paths without an
    /// extension).
    ByExtension,
    /// One in-flight cluster per first path segment (the bytes
    /// before the first `/`, or the whole path if it has none).
    /// Useful for ZIMs whose directory layout reflects content
    /// types (`wiki/...`, `maps/...`, `images/...`).
    ByFirstPathSegment,
}

/// High-level ZIM file builder. Two usage modes:
///
/// * **Buffered** — call `add_*` then `write_to(path)`. Every body
///   stays in RAM until finalize. Convenient for tests.
/// * **Streaming** — call `start_writing(path)`, then `add_*`, then
///   `finish_writing()`. Bodies are bin-packed into clusters and
///   stream-encoded-and-written as items arrive. Resident data includes dirent
///   metadata, producer buckets, the byte-budgeted encode pipeline, and encoder
///   state. See [`Creator::set_max_in_flight_bytes`] for the pipeline limit.
pub struct Creator {
    items: Vec<Item>,
    redirections: Vec<Redirection>,
    metadata: Vec<MetadataEntry>,
    illustrations: Vec<(u32, Vec<u8>)>,
    entry_keys: HashSet<[u8; 32]>,
    main_path: Option<String>,
    compression: Compression,
    compression_level: Option<i32>,
    cluster_size_target: usize,
    /// Limit on allocated blob bytes queued or in flight in the encode pipeline.
    /// Zero selects a default based on worker count and cluster target size.
    max_in_flight_bytes: usize,
    uuid: [u8; 16],
    cluster_strategy: ClusterStrategy,
    /// Chunked items whose `expected_size` is at least this many bytes
    /// take the bounded-memory streaming-encode path instead of being
    /// buffered. See [`STREAMING_ENCODE_THRESHOLD`] for the default and
    /// the trade-off; overridable via
    /// [`Creator::set_streaming_encode_threshold`].
    streaming_encode_threshold: usize,

    /// Set when `start_writing` is called. Once set, all `add_*` and
    /// `set_main_path` calls route directly into the streamer; any
    /// previously-buffered work was already drained into it at
    /// `start_writing` time.
    stream: Option<Streamer>,
}

impl Default for Creator {
    fn default() -> Self {
        Self::new()
    }
}

impl Creator {
    pub fn new() -> Self {
        Creator {
            items: Vec::new(),
            redirections: Vec::new(),
            metadata: Vec::new(),
            illustrations: Vec::new(),
            entry_keys: HashSet::new(),
            main_path: None,
            compression: Compression::Zstd,
            compression_level: None,
            cluster_size_target: DEFAULT_CLUSTER_SIZE_TARGET,
            max_in_flight_bytes: 0,
            uuid: default_uuid(),
            cluster_strategy: ClusterStrategy::Single,
            streaming_encode_threshold: STREAMING_ENCODE_THRESHOLD,
            stream: None,
        }
    }

    /// Override the chunked-item size cutoff above which bodies take the
    /// bounded-memory streaming-encode path instead of being buffered
    /// (default: 256 MiB). Mainly for
    /// tests and memory-constrained builds; must be called before
    /// [`Creator::start_writing`].
    pub fn set_streaming_encode_threshold(&mut self, bytes: usize) -> &mut Self {
        self.assert_configurable("set_streaming_encode_threshold");
        self.streaming_encode_threshold = bytes;
        self
    }

    /// Pick how items are grouped into clusters during streaming.
    /// See [`ClusterStrategy`] for the choices. Must be called
    /// before [`Creator::start_writing`] (or [`Creator::write_to`]);
    /// changing strategy mid-write is unsupported and will panic.
    pub fn set_cluster_strategy(&mut self, s: ClusterStrategy) -> &mut Self {
        self.assert_configurable("set_cluster_strategy");
        self.cluster_strategy = s;
        self
    }

    /// 256-bit SHA-256 digest of `(namespace, path)`: duplicate detection
    /// must not retain a second copy of every path for the whole build
    /// (hundreds of MB on multi-million-entry recreates), and SHA-256 resists
    /// chosen-prefix collisions on untrusted input filenames.
    fn entry_key_digest(namespace: u8, path: &str) -> [u8; 32] {
        let mut h = chksum_hash_sha2_256::new();
        h.update([namespace]);
        h.update(path.as_bytes());
        let mut out = [0u8; 32];
        out.copy_from_slice(h.digest().as_ref());
        out
    }

    fn ensure_writable(&self) -> Result<()> {
        if let Some(stream) = &self.stream {
            stream.ensure_writable()?;
        }
        Ok(())
    }

    fn check_entry_key(&self, namespace: u8, path: &str) -> Result<()> {
        self.ensure_writable()?;
        if self
            .entry_keys
            .contains(&Self::entry_key_digest(namespace, path))
        {
            return Err(invalid_input(format!(
                "duplicate entry key {}/{}",
                char::from(namespace),
                path
            )));
        }
        Ok(())
    }

    fn record_entry_key(&mut self, namespace: u8, path: &str) {
        self.entry_keys
            .insert(Self::entry_key_digest(namespace, path));
    }

    /// Add an item, panicking on invalid input or an I/O error.
    /// Use [`Creator::try_add_item`] to handle these errors.
    pub fn add_item(&mut self, item: Item) -> &mut Self {
        // Errors panic because the `&mut Self` builder return shape has
        // nowhere to put them. Callers that need to handle failure —
        // notably the C ABI, where a panic unwinding out of an
        // `extern "C"` function is undefined behaviour — use
        // [`try_add_item`] instead.
        if let Err(e) = self.try_add_item(item) {
            panic!("add_item: {e}");
        }
        self
    }

    /// Fallible sibling of [`Creator::add_item`], for callers that cannot
    /// tolerate a panic.
    ///
    /// In streaming mode adding an item does real work — it bin-packs the
    /// body into the current cluster and may encode and write that cluster
    /// out — so it can fail on a full disk or an I/O error partway through
    /// a build.
    /// Paths and titles must not contain control characters; MIME types must
    /// be valid media types. Duplicate `(namespace, path)` keys are rejected
    /// before altering either the buffered or streaming build.
    pub fn try_add_item(&mut self, item: Item) -> Result<()> {
        let namespace = item.namespace.unwrap_or(b'C');
        validate_article(namespace, &item.path, &item.title, &item.mimetype)?;
        self.check_entry_key(namespace, &item.path)?;
        let key = Self::entry_key_digest(namespace, &item.path);
        if let Some(s) = self.stream.as_mut() {
            s.push_item(item)?;
        } else {
            self.items.push(item);
        }
        self.entry_keys.insert(key);
        Ok(())
    }

    /// True once [`Creator::start_writing`] has opened the output, including
    /// after an error has ended the build. Compression and cluster settings
    /// are fixed from then on.
    pub fn is_streaming(&self) -> bool {
        self.stream.is_some()
    }

    /// The path given to [`Creator::start_writing`], once it has succeeded.
    #[cfg(feature = "cffi")]
    pub(crate) fn streaming_path(&self) -> Option<&Path> {
        self.stream.as_ref().map(|s| s.output_path.as_path())
    }

    #[track_caller]
    fn assert_configurable(&self, setter: &str) {
        assert!(!self.is_streaming(), "{setter} called after start_writing");
    }

    /// Streaming-mode push that propagates errors (unlike
    /// `add_item`'s panic-on-error). Used by the chunked C ABI
    /// after assembling an item from chunks. Errors if streaming
    /// mode hasn't been started.
    #[doc(hidden)]
    pub fn push_streaming_item(&mut self, item: Item) -> Result<()> {
        if self.stream.is_none() {
            return Err(invalid_input("push_streaming_item before start_writing"));
        }
        self.try_add_item(item)
    }

    /// C-ABI-shape chunked-item begin. Internally dispatches between
    /// buffered (small / unknown size) and streaming-encode (huge,
    /// zstd-compressed *or* raw passthrough) paths based on
    /// `expected_size` and the effective compression. Streaming-encode
    /// bounds peak memory at ~zstd encoder state regardless of body
    /// size; the raw-passthrough variant is even cheaper.
    /// `Some(size)` is an exact contract on every route, not a hint. A short
    /// `end_chunked_item` call leaves the item open for additional chunks;
    /// an oversized chunk is rejected without appending any of its bytes.
    #[doc(hidden)]
    pub fn begin_chunked_item(
        &mut self,
        namespace: Option<u8>,
        path: String,
        title: String,
        mimetype: String,
        expected_size: Option<u64>,
        compress: Option<bool>,
    ) -> Result<()> {
        validate_article(namespace.unwrap_or(b'C'), &path, &title, &mimetype)?;
        self.check_entry_key(namespace.unwrap_or(b'C'), &path)?;
        let key = Self::entry_key_digest(namespace.unwrap_or(b'C'), &path);
        let s = self.stream.as_mut().ok_or_else(|| {
            Error::Io(std::io::Error::other(
                "begin_chunked_item before start_writing",
            ))
        })?;
        s.begin_chunked_item(
            ChunkedMeta {
                namespace,
                path,
                title,
                mimetype,
                compress,
            },
            expected_size,
        )?;
        self.entry_keys.insert(key);
        Ok(())
    }

    /// Append a chunk to the in-flight chunked item. See
    /// [`Creator::begin_chunked_item`].
    #[doc(hidden)]
    pub fn chunked_item_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        let s = self.stream.as_mut().ok_or_else(|| {
            Error::Io(std::io::Error::other(
                "chunked_item_chunk before start_writing",
            ))
        })?;
        s.chunked_item_chunk(chunk)
    }

    /// Finalise the in-flight chunked item.
    #[doc(hidden)]
    pub fn end_chunked_item(&mut self) -> Result<()> {
        let s = self.stream.as_mut().ok_or_else(|| {
            Error::Io(std::io::Error::other(
                "end_chunked_item before start_writing",
            ))
        })?;
        s.end_chunked_item()
    }

    /// Begin a chunked item — for callers that have a streaming
    /// content source (e.g. `ContentProvider::feed()` chunks from
    /// libzim-shim) and don't want to slurp the body into one
    /// `Vec<u8>` before handing it off. Memory peak on the *caller*
    /// side becomes one chunk; zimru still accumulates the item's
    /// bytes internally until cluster flush.
    ///
    /// Returns a builder that owns the in-flight item state. Caller
    /// pushes chunks via [`ItemBuilder::write_chunk`] and finishes
    /// with [`ItemBuilder::finish`].
    ///
    /// Requires streaming mode (`start_writing` must have been
    /// called); buffered-mode chunked items aren't supported.
    pub fn begin_item(
        &mut self,
        path: impl Into<String>,
        title: impl Into<String>,
        mimetype: impl Into<String>,
        namespace: Option<u8>,
        size_hint: Option<usize>,
    ) -> Result<ItemBuilder<'_>> {
        if self.stream.is_none() {
            return Err(Error::Io(std::io::Error::other(
                "begin_item requires start_writing first",
            )));
        }
        let path = path.into();
        let title = title.into();
        let mimetype = mimetype.into();
        validate_article(namespace.unwrap_or(b'C'), &path, &title, &mimetype)?;
        self.check_entry_key(namespace.unwrap_or(b'C'), &path)?;
        let mut content = Vec::new();
        if let Some(n) = size_hint {
            content
                .try_reserve(n)
                .map_err(|e| invalid_input(e.to_string()))?;
        }
        Ok(ItemBuilder {
            creator: self,
            path,
            title,
            mimetype,
            namespace,
            content,
            compress: None,
        })
    }

    /// Add a content redirect, panicking on invalid strings or duplicate keys.
    /// Use [`Creator::try_add_redirection`] to handle these errors.
    pub fn add_redirection(
        &mut self,
        path: impl Into<String>,
        title: impl Into<String>,
        target: impl Into<String>,
    ) -> &mut Self {
        self.try_add_redirection(path, title, target)
            .unwrap_or_else(|e| panic!("add_redirection: {e}"));
        self
    }

    /// Fallible sibling of [`Creator::add_redirection`].
    pub fn try_add_redirection(
        &mut self,
        path: impl Into<String>,
        title: impl Into<String>,
        target: impl Into<String>,
    ) -> Result<()> {
        let r = Redirection {
            path: path.into(),
            title: title.into(),
            target_path: target.into(),
        };
        validate_entry(b'C', &r.path, &r.title)?;
        validate_text("redirect target", &r.target_path)?;
        self.check_entry_key(b'C', &r.path)?;
        self.record_entry_key(b'C', &r.path);
        if let Some(s) = self.stream.as_mut() {
            s.redirections.push(r);
        } else {
            self.redirections.push(r);
        }
        Ok(())
    }

    /// Metadata entry, stored in the `M` namespace. The recorded mimetype
    /// is [`DEFAULT_METADATA_MIMETYPE`] (`text/plain;charset=utf-8`) — for
    /// non-text metadata (PNG favicons on legacy archives, etc.) call
    /// [`Creator::add_metadata_with_mimetype`] instead.
    pub fn add_metadata(
        &mut self,
        name: impl Into<String>,
        value: impl Into<Vec<u8>>,
    ) -> &mut Self {
        self.add_metadata_with_mimetype(name, DEFAULT_METADATA_MIMETYPE, value)
    }

    /// Fallible sibling of [`Creator::add_metadata`].
    pub fn try_add_metadata(
        &mut self,
        name: impl Into<String>,
        value: impl Into<Vec<u8>>,
    ) -> Result<()> {
        self.try_add_metadata_with_mimetype(name, DEFAULT_METADATA_MIMETYPE, value)
    }

    /// Metadata entry with an explicit mimetype. The mimetype is stored
    /// verbatim in the dirent's mimetype index — callers are responsible
    /// for choosing a value that downstream readers will recognise.
    /// Panics on invalid strings or duplicate keys; use the fallible sibling
    /// [`Creator::try_add_metadata_with_mimetype`] to handle these errors.
    pub fn add_metadata_with_mimetype(
        &mut self,
        name: impl Into<String>,
        mimetype: impl Into<String>,
        value: impl Into<Vec<u8>>,
    ) -> &mut Self {
        self.try_add_metadata_with_mimetype(name, mimetype, value)
            .unwrap_or_else(|e| panic!("add_metadata_with_mimetype: {e}"));
        self
    }

    /// Fallible sibling of [`Creator::add_metadata_with_mimetype`].
    pub fn try_add_metadata_with_mimetype(
        &mut self,
        name: impl Into<String>,
        mimetype: impl Into<String>,
        value: impl Into<Vec<u8>>,
    ) -> Result<()> {
        let m = MetadataEntry {
            name: name.into(),
            mimetype: mimetype.into(),
            value: value.into(),
        };
        validate_article(b'M', &m.name, &m.name, &m.mimetype)?;
        self.check_entry_key(b'M', &m.name)?;
        self.record_entry_key(b'M', &m.name);
        if let Some(s) = self.stream.as_mut() {
            s.metadata.push(m);
        } else {
            self.metadata.push(m);
        }
        Ok(())
    }

    /// ZIM illustration (PNG) of the given side length. Stored at
    /// `M/Illustration_NxN@1`.
    /// Panics on duplicate keys; use [`Creator::try_add_illustration`] to
    /// handle these errors.
    pub fn add_illustration(&mut self, side: u32, png: impl Into<Vec<u8>>) -> &mut Self {
        self.try_add_illustration(side, png)
            .unwrap_or_else(|e| panic!("add_illustration: {e}"));
        self
    }

    /// Fallible sibling of [`Creator::add_illustration`].
    pub fn try_add_illustration(&mut self, side: u32, png: impl Into<Vec<u8>>) -> Result<()> {
        let path = format!("Illustration_{side}x{side}@1");
        self.check_entry_key(b'M', &path)?;
        self.record_entry_key(b'M', &path);
        let il = (side, png.into());
        if let Some(s) = self.stream.as_mut() {
            s.illustrations.push(il);
        } else {
            self.illustrations.push(il);
        }
        Ok(())
    }

    /// Declare the archive's main page. A `W/mainPage` redirect to this
    /// path is written at finalize time, matching how upstream tools
    /// expect to find the main page.
    /// Panics on invalid strings or a conflicting `W/mainPage` entry; use
    /// [`Creator::try_set_main_path`] to handle these errors.
    pub fn set_main_path(&mut self, path: impl Into<String>) -> &mut Self {
        self.try_set_main_path(path)
            .unwrap_or_else(|e| panic!("set_main_path: {e}"));
        self
    }

    /// Fallible sibling of [`Creator::set_main_path`].
    pub fn try_set_main_path(&mut self, path: impl Into<String>) -> Result<()> {
        let p: String = path.into();
        validate_text("main path", &p)?;
        self.ensure_writable()?;
        let already_set = self
            .stream
            .as_ref()
            .map_or(self.main_path.is_some(), |s| s.main_path.is_some());
        if !already_set {
            self.check_entry_key(b'W', "mainPage")?;
            self.record_entry_key(b'W', "mainPage");
        }
        if let Some(s) = self.stream.as_mut() {
            s.main_path = Some(p);
        } else {
            self.main_path = Some(p);
        }
        Ok(())
    }

    /// Select the compression for clusters that do not override it. Must be
    /// called before [`Creator::start_writing`]; panics afterwards.
    pub fn set_compression(&mut self, c: Compression) -> &mut Self {
        self.assert_configurable("set_compression");
        self.compression = c;
        self
    }

    /// Set the compression level for the active algorithm.
    ///
    /// Range and meaning depend on the algorithm:
    /// * `Compression::Zstd` — accepts `1..=22` (libzstd's normal range, plus
    ///   negative "fast" levels). The default is `19` ([`DEFAULT_ZSTD_LEVEL`]).
    /// * `Compression::Xz`   — accepts `0..=9`. The default is `3`.
    /// * `Compression::None` — ignored.
    ///
    /// Without a call the default for the algorithm applies. Must be called
    /// before [`Creator::start_writing`]; panics afterwards.
    pub fn set_compression_level(&mut self, level: i32) -> &mut Self {
        self.assert_configurable("set_compression_level");
        self.compression_level = Some(level);
        self
    }

    /// Set the decompressed size at which a cluster is closed. Must be called
    /// before [`Creator::start_writing`]; panics afterwards.
    pub fn set_cluster_size_target(&mut self, bytes: usize) -> &mut Self {
        self.assert_configurable("set_cluster_size_target");
        self.cluster_size_target = bytes.max(1);
        self
    }

    /// Limit allocated blob bytes queued or being processed by the encode
    /// pipeline, including active workers. Zero selects a default of three
    /// target-sized clusters per worker.
    ///
    /// Backpressure uses actual blob allocation sizes, not the number of
    /// clusters. A single cluster larger than the limit is admitted only
    /// when the pipeline is otherwise empty, so oversized items cannot
    /// deadlock. Encoder state, encoded output, caller-owned data, and the
    /// producer's current buckets are separate from this limit.
    /// Must be called before [`Creator::start_writing`].
    pub fn set_max_in_flight_bytes(&mut self, bytes: usize) -> &mut Self {
        self.assert_configurable("set_max_in_flight_bytes");
        self.max_in_flight_bytes = bytes;
        self
    }

    /// Set the archive UUID. It is written when the build finishes, so this is
    /// also valid while streaming.
    pub fn set_uuid(&mut self, uuid: impl Into<crate::Uuid>) -> &mut Self {
        self.uuid = uuid.into().into_bytes();
        if let Some(stream) = self.stream.as_mut() {
            stream.uuid = self.uuid;
        }
        self
    }

    /// Materialize the archive to `path`. Consumes the builder.
    ///
    /// Two routes through this:
    ///
    /// * If `start_writing` was already called with the same `path`, this is
    ///   equivalent to [`Creator::finish_writing`]. A different `path` is an
    ///   error: the archive could only appear somewhere else.
    /// * If `start_writing` was not called, all `add_*` work is in
    ///   in-RAM buffers; this opens the file at `path`, drains the
    ///   buffers through the streaming pipeline, and finalizes. Same
    ///   bytes on disk, but peak RSS = sum-of-bodies + cluster encode
    ///   overhead. Use [`Creator::start_writing`] +
    ///   [`Creator::finish_writing`] for production builds where
    ///   memory matters.
    pub fn write_to(mut self, path: impl AsRef<Path>) -> Result<()> {
        if let Some(stream) = &self.stream {
            if stream.output_path != path.as_ref() {
                return Err(invalid_input(format!(
                    "write_to({}) after start_writing({})",
                    path.as_ref().display(),
                    stream.output_path.display()
                )));
            }
            return self.finish_writing();
        }
        self.start_writing(path)?;
        self.finish_writing()
    }

    /// Open the output file and switch to streaming mode. Subsequent
    /// `add_*` calls bin-pack into the in-flight cluster and stream-
    /// encode-write to disk as the cluster fills, dropping body
    /// references immediately. Buffered work added before this call
    /// is drained into the streamer here. If opening or reserving the output
    /// fails, the buffered work and main page are preserved for another path.
    /// A failure after draining begins ends this build.
    pub fn start_writing(&mut self, path: impl AsRef<Path>) -> Result<()> {
        if self.stream.is_some() {
            return Err(Error::Io(std::io::Error::other(
                "Creator::start_writing called twice",
            )));
        }
        let stream = Streamer::open(
            path.as_ref(),
            self.compression,
            self.compression_level,
            self.cluster_size_target,
            self.max_in_flight_bytes,
            self.uuid,
            self.cluster_strategy,
            self.streaming_encode_threshold,
        )?;
        let s = self.stream.insert(stream);
        s.main_path = self.main_path.take();
        for item in self.items.drain(..) {
            if let Err(err) = s.push_item(item) {
                // Bodies already moved into the stream cannot be replayed.
                s.abort(&err);
                return Err(err);
            }
        }
        s.redirections.append(&mut self.redirections);
        s.metadata.append(&mut self.metadata);
        s.illustrations.append(&mut self.illustrations);
        Ok(())
    }

    /// Drain buffered metadata / illustrations / redirections into
    /// clusters, write the URL/title/cluster pointer tables and
    /// dirents, write the mime list at offset 80, write the final
    /// header, compute the MD5 trailer. Consumes the Creator.
    pub fn finish_writing(mut self) -> Result<()> {
        let s = self.stream.take().ok_or_else(|| {
            Error::Io(std::io::Error::other(
                "Creator::finish_writing called before start_writing",
            ))
        })?;
        s.finalize()
    }
}

// ---------- internals ----------

#[derive(Debug, Clone)]
enum RawDirent {
    Article {
        namespace: u8,
        url: String,
        title: String,
        mime_idx: u16,
        cluster: u32,
        blob: u32,
    },
    Redirect {
        namespace: u8,
        url: String,
        title: String,
        target_ns: u8,
        target_url: String,
        resolved_index: Option<u32>,
    },
}

impl RawDirent {
    fn namespace(&self) -> u8 {
        match self {
            RawDirent::Article { namespace, .. } | RawDirent::Redirect { namespace, .. } => {
                *namespace
            }
        }
    }
    fn url(&self) -> &str {
        match self {
            RawDirent::Article { url, .. } | RawDirent::Redirect { url, .. } => url,
        }
    }
    fn title(&self) -> &str {
        match self {
            RawDirent::Article { title, .. } | RawDirent::Redirect { title, .. } => title,
        }
    }
}

fn invalid_input(message: impl Into<String>) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message.into(),
    ))
}

fn validate_text(field: &str, value: &str) -> Result<()> {
    if value.chars().any(char::is_control) {
        return Err(invalid_input(format!(
            "{field} contains a control character"
        )));
    }
    Ok(())
}

fn validate_entry(namespace: u8, path: &str, title: &str) -> Result<()> {
    if !namespace.is_ascii_graphic() {
        return Err(invalid_input("namespace must be a printable ASCII byte"));
    }
    validate_text("path", path)?;
    validate_text("title", title)
}

fn validate_article(namespace: u8, path: &str, title: &str, mime: &str) -> Result<()> {
    validate_entry(namespace, path, title)?;
    validate_mime(mime)
}

fn validate_mime(mime: &str) -> Result<()> {
    fn token(input: &mut &[u8]) -> bool {
        let len = input
            .iter()
            .take_while(|&&b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
            .count();
        *input = &input[len..];
        len != 0
    }
    let invalid = || invalid_input(format!("invalid MIME type: {mime:?}"));
    if mime.len() > MIME_LIST_RESERVE - 2
        || !mime.is_ascii()
        || mime.bytes().any(|b| b.is_ascii_control())
    {
        return Err(invalid());
    }
    let mut rest = mime.as_bytes();
    if !token(&mut rest) || rest.first() != Some(&b'/') {
        return Err(invalid());
    }
    rest = &rest[1..];
    if !token(&mut rest) {
        return Err(invalid());
    }
    loop {
        rest = rest.trim_ascii_start();
        if rest.is_empty() {
            return Ok(());
        }
        if rest[0] != b';' {
            return Err(invalid());
        }
        rest = rest[1..].trim_ascii_start();
        if !token(&mut rest) {
            return Err(invalid());
        }
        rest = rest.trim_ascii_start();
        if rest.first() != Some(&b'=') {
            return Err(invalid());
        }
        rest = rest[1..].trim_ascii_start();
        if rest.first() == Some(&b'"') {
            rest = &rest[1..];
            loop {
                match rest.first() {
                    Some(b'"') => {
                        rest = &rest[1..];
                        break;
                    }
                    Some(b'\\') if rest.len() >= 2 => rest = &rest[2..],
                    Some(b'\\') | None => return Err(invalid()),
                    Some(_) => rest = &rest[1..],
                }
            }
        } else if !token(&mut rest) {
            return Err(invalid());
        }
    }
}

fn intern_mime(m: &str, mimes: &mut Vec<String>, index: &mut BTreeMap<String, u16>) -> Result<u16> {
    if let Some(&i) = index.get(m) {
        return Ok(i);
    }
    // Mime indices share the dirent u16 field with the reserved values
    // 0xFFFD..=0xFFFF (deletedentry/linktarget/redirect), so the list
    // must stay below 0xFFFD entries — reject explicitly rather than
    // letting the `as u16` cast wrap into a colliding index.
    if mimes.len() >= crate::dirent::MIME_DELETED as usize {
        return Err(Error::Io(std::io::Error::other(format!(
            "too many distinct mimetypes (limit {})",
            crate::dirent::MIME_DELETED
        ))));
    }
    let encoded_size = mimes.iter().map(|mime| mime.len() + 1).sum::<usize>() + m.len() + 2;
    if encoded_size > MIME_LIST_RESERVE {
        return Err(invalid_input(
            "MIME list exceeds the reserved serialization space",
        ));
    }
    let i = mimes.len() as u16;
    mimes.push(m.to_string());
    index.insert(m.to_string(), i);
    Ok(i)
}

/// Build the `M/Counter` body: `mime=count;mime=count;…`. Counts
/// only content-namespace (`C`) article dirents — redirect dirents
/// have no body / no mime, and metadata / index entries are excluded
/// to match libzim's Counter semantics (and zimcheck's counter
/// validation). Media-type parameters are folded away: an item typed
/// `text/html; charset=iso-8859-1` counts under `text/html`, since the
/// Counter grammar checked by zimcheck admits neither `;` nor spaces
/// inside a key. `article_mimes` must yield the `(namespace,
/// mime_idx)` of every article that will land in the archive —
/// committed dirents AND still-pending bucket entries, since Counter
/// is generated before the final flush. Keys appear in the order their
/// first mime was interned, matching the trailing mime list.
fn build_counter_string(
    mimes: &[String],
    article_mimes: impl Iterator<Item = (u8, u16)>,
) -> String {
    let mut counts: Vec<u64> = vec![0; mimes.len()];
    for (ns, mime_idx) in article_mimes {
        if ns != b'C' {
            continue;
        }
        let i = mime_idx as usize;
        if i < counts.len() {
            counts[i] += 1;
        }
    }
    // Fold parameterised variants onto their bare media type, keeping
    // first-seen order.
    let mut keys: Vec<(&str, u64)> = Vec::new();
    for (i, m) in mimes.iter().enumerate() {
        if counts[i] == 0 {
            continue;
        }
        let key = m.split(';').next().unwrap_or(m).trim();
        match keys.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => *n += counts[i],
            None => keys.push((key, counts[i])),
        }
    }
    let mut out = String::new();
    for (i, (key, n)) in keys.iter().enumerate() {
        if i > 0 {
            out.push(';');
        }
        out.push_str(key);
        out.push('=');
        out.push_str(&n.to_string());
    }
    out
}

// ---------- streaming ----------

/// Stream-write engine. Owns the output file and per-build state that
/// changes as items arrive. Created by `Creator::start_writing`,
/// finalised by `Creator::finish_writing`.
///
/// On-disk layout this writer produces:
///
/// ```text
/// [header (80 B placeholder)]
/// [mime list, pinned at offset 80, padded to MIME_LIST_RESERVE]
/// [clusters, stream-encoded as items arrive]
/// [URL pointer list]
/// [title pointer list]
/// [cluster pointer list]
/// [dirents]
/// [16-byte MD5 trailer]
/// ```
///
/// vs. the buffered writer's layout (mime / url_ptrs / title_ptrs /
/// cluster_ptrs / dirents BEFORE clusters), this puts everything
/// known-late at the tail so we can stream forward without seeking
/// back. Real libzim's only positional invariant is `mime_list_pos
/// == 80`, which we honour via the reserved region.
struct Streamer {
    /// Either this field or the encode pipeline owns the staged output handle.
    /// Both are absent after an irreversible error; only a fresh Creator can start over.
    file: Option<File>,
    /// Unlinks the staged sibling temporary file on drop unless `finalize`
    /// succeeds and atomically persists it onto `output_path`.
    staged_temp: Option<tempfile::TempPath>,
    /// Message of the error that ended this build, if one has.
    failure: Option<String>,
    file_pos: u64,
    output_path: std::path::PathBuf,

    compression: Compression,
    compression_level: Option<i32>,
    cluster_size_target: usize,
    /// Byte-based pipeline limit; zero selects the worker/target-sized default.
    max_in_flight_bytes: usize,
    uuid: [u8; 16],
    main_path: Option<String>,
    cluster_strategy: ClusterStrategy,
    /// Chunked-item size cutoff for the streaming-encode path. See
    /// [`Creator::set_streaming_encode_threshold`].
    streaming_threshold: usize,

    // Mime list, accumulating as items arrive.
    mimes: Vec<String>,
    mime_index: BTreeMap<String, u16>,

    // One in-flight cluster per bucket key (`""` for `Single` mode,
    // mime / extension / first path segment for the others). When a
    // bucket exceeds `cluster_size_target` it is flushed independently
    // of the others — its blobs are handed to the encode pipeline
    // and its dirents are committed with the freshly-allocated
    // `cluster_idx`.
    buckets: BTreeMap<String, Bucket>,

    /// Reusable scratch buffer for composing bucket keys, so the
    /// per-item hot path (`push_item`) does not allocate a fresh key
    /// String for the non-`Single` cluster strategies.
    key_scratch: String,

    // Per-cluster offsets in the output file. Each closed cluster
    // gets a slot here; the slot is filled with the actual offset
    // when its encoded bytes are written. `cluster_offsets.len()`
    // doubles as the next cluster_idx allocator at flush time.
    cluster_offsets: Vec<u64>,

    // Dirents committed for items whose cluster has been flushed.
    // Small (~50 B/item).
    dirents: Vec<RawDirent>,

    // Buffered until finalize — small data.
    redirections: Vec<Redirection>,
    metadata: Vec<MetadataEntry>,
    illustrations: Vec<(u32, Vec<u8>)>,

    // The single in-flight chunked item between `begin_chunked_item`
    // and `end_chunked_item` (if any). Held on the streamer so the
    // streaming-encode variant can swap the file out while the
    // encoder owns it.
    in_flight: Option<ChunkedInFlight>,

    /// The scratch file contains completed clusters in allocation order. One
    /// in-flight item temporarily owns the file while it appends its cluster.
    streamed_data: Option<File>,
    streamed_clusters: Vec<StreamedCluster>,

    /// The continuous encode pipeline, if running. While it runs it
    /// owns the output `File` (`self.file` is `None`); the producer
    /// thread keeps accepting items and feeding cluster jobs without
    /// ever blocking on compression (except for channel
    /// backpressure). Shut down — and the file taken back — before
    /// any other code path needs the file.
    pipeline: Option<EncodePipeline>,

    // Per-build telemetry. Updated at every routing decision and
    // every encode call. Printed to stderr at finalize time if
    // `ZIMRU_STATS` is set in the environment.
    started: Instant,
    stats: BuildStats,
}

/// One in-flight cluster's worth of un-flushed work for a single
/// bucket. Lives inside [`Streamer::buckets`].
struct Bucket {
    /// Raw blob bytes for items pushed to this bucket since the
    /// last flush. Encoded into one cluster on the next flush.
    blobs: Vec<Vec<u8>>,
    /// Sum of `blobs[i].len()`, the trigger for flush.
    size_bytes: usize,
    /// Per-item dirent metadata for the items currently in `blobs`.
    /// `cluster_idx` is filled at flush time (when we know which
    /// cluster index this bucket's contents will become); `blob_idx`
    /// is the position within `blobs` and is final.
    pending: Vec<PendingArticle>,
    /// Compression for this bucket's eventual cluster. Set when the
    /// bucket key is constructed (encodes the compression tag) and
    /// kept in sync via the `compression_tag` prefix; reading it from
    /// the bucket avoids re-parsing the key at flush time.
    compression: Compression,
}

impl Bucket {
    fn with_compression(c: Compression) -> Self {
        Self {
            blobs: Vec::new(),
            size_bytes: 0,
            pending: Vec::new(),
            compression: c,
        }
    }
}

struct PendingArticle {
    namespace: u8,
    url: String,
    title: String,
    mime_idx: u16,
    blob_idx: u32,
}

fn validate_regular_output_target(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty output path").into());
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("output path {} is a directory", path.display()),
            )
            .into());
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "output path {} must be a regular file, not a symlink or special file",
                    path.display()
                ),
            )
            .into());
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

impl Streamer {
    fn ensure_writable(&self) -> Result<()> {
        if self.file.is_none() && self.pipeline.is_none() {
            return Err(Error::Io(io::Error::other(match &self.failure {
                Some(cause) => format!("archive build previously failed: {cause}"),
                None => "archive build previously failed".to_string(),
            })));
        }
        Ok(())
    }

    /// End the build irreversibly. The first `cause` is kept, so a later call
    /// reports what went wrong instead of only that something did.
    fn abort(&mut self, cause: &Error) {
        if self.failure.is_none() {
            self.failure = Some(cause.to_string());
        }
        // Dropping a pipeline joins its workers and releases its output file.
        self.pipeline.take();
        self.file.take();
        self.staged_temp.take();
        self.in_flight.take();
        self.streamed_data.take();
        self.streamed_clusters.clear();
    }

    fn file_mut(&mut self) -> Result<&mut File> {
        self.file
            .as_mut()
            .ok_or_else(|| Error::Io(std::io::Error::other("output file unavailable")))
    }

    /// Spin up the encode pipeline: hand the output file to a writer
    /// thread and start one encode worker per CPU. Called lazily on
    /// the first cluster flush.
    fn start_pipeline(&mut self) -> Result<()> {
        use std::sync::mpsc::sync_channel;
        let mut file = self.file.take().ok_or_else(|| {
            Error::Io(std::io::Error::other(
                "output file unavailable at pipeline start",
            ))
        })?;
        let threads = rayon::current_num_threads().max(1);
        let limit = if self.max_in_flight_bytes == 0 {
            self.cluster_size_target
                .saturating_mul(threads)
                .saturating_mul(3)
        } else {
            self.max_in_flight_bytes
        };
        let budget = Arc::new(ByteBudget::new(limit));
        let (job_tx, job_rx) = sync_channel::<EncodeJob>(threads * 2);
        let (out_tx, out_rx) = sync_channel::<(u64, u32, Result<Vec<u8>>, BytePermit)>(threads * 2);
        let job_rx = Arc::new(Mutex::new(job_rx));
        let level = self.compression_level;

        // Establish ownership before spawning. A later OS spawn failure drops
        // the sender and joins every worker already waiting for its first job.
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut pipeline = EncodePipeline {
            job_tx: Some(job_tx),
            budget,
            cancelled: cancelled.clone(),
            next_sequence: 0,
            workers: Vec::with_capacity(threads),
            writer: None,
        };
        for _ in 0..threads {
            let job_rx = job_rx.clone();
            let out_tx = out_tx.clone();
            let cancelled = cancelled.clone();
            let worker = std::thread::Builder::new().spawn(move || -> Duration {
                let mut busy = Duration::ZERO;
                loop {
                    // Hold the lock only for the recv handshake, not
                    // while encoding.
                    let job = match job_rx.lock().recv() {
                        Ok(j) => j,
                        Err(_) => break, // producer closed — done
                    };
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    let (sequence, idx, blobs, comp, permit) = job;
                    let t = Instant::now();
                    let encoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        encode_cluster(&blobs, comp, level)
                    }))
                    .unwrap_or_else(|_| {
                        Err(Error::Io(std::io::Error::other("encode worker panicked")))
                    });
                    busy += t.elapsed();
                    drop(blobs);
                    if out_tx.send((sequence, idx, encoded, permit)).is_err() {
                        break; // writer died (error already recorded there)
                    }
                }
                busy
            })?;
            pipeline.workers.push(worker);
        }
        drop(out_tx); // writer's recv ends when the last worker exits

        let file_pos = self.file_pos;
        let writer = std::thread::Builder::new().spawn(move || -> Result<PipelineWriterDone> {
            let mut pos = file_pos;
            let mut offsets: Vec<(u32, u64)> = Vec::new();
            let mut bytes_written = 0u64;
            let mut next_sequence = 0;
            let mut pending = BTreeMap::new();
            while let Ok((sequence, idx, encoded, permit)) = out_rx.recv() {
                pending.insert(sequence, (idx, encoded?, permit));
                while let Some((idx, bytes, permit)) = pending.remove(&next_sequence) {
                    offsets.push((idx, pos));
                    file.write_all(&bytes)?;
                    pos += bytes.len() as u64;
                    bytes_written += bytes.len() as u64;
                    next_sequence += 1;
                    drop(bytes);
                    drop(permit);
                }
            }
            if !pending.is_empty() {
                return Err(Error::Io(std::io::Error::other("missing encoded cluster")));
            }
            let clusters = offsets.len() as u64;
            Ok((file, pos, offsets, clusters, bytes_written))
        })?;
        pipeline.writer = Some(writer);
        self.pipeline = Some(pipeline);
        Ok(())
    }

    /// Submit a cluster, waiting for its actual allocated blob bytes to fit
    /// the pipeline budget before it can become queued or active work.
    fn send_cluster(&mut self, idx: u32, blobs: Vec<Vec<u8>>, comp: Compression) -> Result<()> {
        if self.pipeline.is_none() {
            self.start_pipeline()?;
        }
        let p = self.pipeline.as_mut().expect("pipeline running");
        let bytes = blobs.iter().try_fold(0usize, |total, blob| {
            total
                .checked_add(blob.capacity())
                .ok_or_else(|| invalid_input("cluster allocation size overflow"))
        })?;
        let permit = p.budget.acquire(bytes);
        let sequence = p.next_sequence;
        p.next_sequence += 1;
        if p.job_tx
            .as_ref()
            .expect("pipeline sender")
            .send((sequence, idx, blobs, comp, permit))
            .is_err()
        {
            // Workers/writer went away — shut down to surface the
            // underlying encode/write error.
            self.shutdown_pipeline()?;
            return Err(Error::Io(std::io::Error::other(
                "encode pipeline terminated unexpectedly",
            )));
        }
        Ok(())
    }

    /// Stop the encode pipeline (if running): close the job channel,
    /// join every worker and the writer thread, take the file back,
    /// and fold the results into `cluster_offsets` / `file_pos` /
    /// stats. Must be called before any access to `self.file`.
    fn shutdown_pipeline(&mut self) -> Result<()> {
        if let Some(mut p) = self.pipeline.take() {
            p.job_tx.take();
            let mut busy = Duration::ZERO;
            let mut worker_panicked = false;
            for worker in p.workers.drain(..) {
                match worker.join() {
                    Ok(duration) => busy += duration,
                    Err(_) => worker_panicked = true,
                }
            }
            // Join the writer even when a worker failed.
            let result = p
                .writer
                .take()
                .expect("pipeline writer")
                .join()
                .map_err(|_| Error::Io(std::io::Error::other("cluster writer panicked")))?;
            if worker_panicked {
                return Err(Error::Io(std::io::Error::other("encode worker panicked")));
            }
            let (file, file_pos, offsets, clusters, bytes_written) = result?;
            self.stats.peak_in_flight_bytes = self
                .stats
                .peak_in_flight_bytes
                .max(p.budget.state.lock().peak);
            self.file = Some(file);
            self.file_pos = file_pos;
            for (idx, off) in offsets {
                self.cluster_offsets[idx as usize] = off;
            }
            self.stats.parallel_encode += busy;
            self.stats.clusters_buffered += clusters;
            self.stats.bytes_clusters_written += bytes_written;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn open(
        path: &Path,
        compression: Compression,
        compression_level: Option<i32>,
        cluster_size_target: usize,
        max_in_flight_bytes: usize,
        uuid: [u8; 16],
        cluster_strategy: ClusterStrategy,
        streaming_threshold: usize,
    ) -> Result<Self> {
        validate_regular_output_target(path)?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        // Stage into a sibling temporary file on the destination filesystem so
        // an existing archive at `path` stays intact and failed builds never
        // strand a truncated zero-header file at `path`. On Unix, request mode
        // 0o666 so `open(2)` masks with `~umask` (e.g. 0o644) rather than
        // tempfile's private 0o600 default.
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o666));
        }
        let (mut file, temp_path) = builder.tempfile_in(parent)?.into_parts();
        // Reserve [0, 80) for the header placeholder + [80, 80 +
        // MIME_LIST_RESERVE) for the mime list. We'll fill both at
        // finalize time once we know the final values.
        file.write_all(&[0u8; HEADER_SIZE])?;
        let zeros = vec![0u8; MIME_LIST_RESERVE];
        file.write_all(&zeros)?;
        Ok(Streamer {
            file: Some(file),
            staged_temp: Some(temp_path),
            failure: None,
            file_pos: HEADER_SIZE as u64 + MIME_LIST_RESERVE as u64,
            output_path: path.to_path_buf(),
            compression,
            compression_level,
            cluster_size_target,
            max_in_flight_bytes,
            uuid,
            main_path: None,
            cluster_strategy,
            streaming_threshold,
            mimes: Vec::new(),
            mime_index: BTreeMap::new(),
            buckets: BTreeMap::new(),
            key_scratch: String::new(),
            cluster_offsets: Vec::new(),
            dirents: Vec::new(),
            redirections: Vec::new(),
            metadata: Vec::new(),
            illustrations: Vec::new(),
            in_flight: None,
            streamed_data: None,
            streamed_clusters: Vec::new(),
            pipeline: None,
            started: Instant::now(),
            stats: BuildStats::default(),
        })
    }

    /// Open a chunked item. If `expected_size > STREAMING_ENCODE_THRESHOLD`
    /// the body is streamed to its own dedicated cluster — zstd-encoded
    /// when the item's effective compression is zstd, raw passthrough
    /// when it's `Compression::None`. Otherwise chunks accumulate in
    /// a `Vec<u8>` and the assembled item runs through the normal
    /// bin-packer (where it joins a bucket of compatible-compression
    /// items).
    fn begin_chunked_item(&mut self, meta: ChunkedMeta, expected_size: Option<u64>) -> Result<()> {
        self.ensure_writable()?;
        if self.in_flight.is_some() {
            return Err(Error::Io(std::io::Error::other(
                "begin_chunked_item: another chunked item is already in flight",
            )));
        }
        validate_article(
            meta.namespace.unwrap_or(b'C'),
            &meta.path,
            &meta.title,
            &meta.mimetype,
        )?;
        if expected_size.is_some_and(|size| size > u64::MAX - 16) {
            return Err(invalid_input("chunked item size overflows cluster offsets"));
        }
        let comp = effective_compression(self.compression, meta.compress, meta.namespace);
        let big_enough = expected_size.is_some_and(|s| s >= self.streaming_threshold as u64);
        let stream_zstd = big_enough && matches!(comp, Compression::Zstd);
        let stream_raw = big_enough && matches!(comp, Compression::None);

        if stream_zstd || stream_raw {
            let expected = expected_size.unwrap();

            // Allocate cluster_idx now (placeholder offset filled in
            // at finalize, when we splice the temp file's bytes into
            // the main output). No need to drain or flush anything
            // here: the streaming target is the retained scratch file,
            // so the in-flight buckets / encode pipeline can keep
            // doing whatever they were doing — they write to
            // `self.file`, we write somewhere else.
            let cluster_idx = u32::try_from(self.cluster_offsets.len())
                .map_err(|_| invalid_input("cluster count exceeds u32::MAX"))?;

            // Intern this item's mime so we can record it in the dirent.
            let mime_idx = intern_mime(&meta.mimetype, &mut self.mimes, &mut self.mime_index)?;

            // Build the cluster's in-band header: ptr table with one
            // blob. ptr[0] = header_len (start of blob 0), ptr[1] =
            // header_len + expected_size (end). Choose 4-byte vs
            // 8-byte ptrs by whether the total (header+blob) overflows
            // u32.
            let extended_4 = (8u64 + expected) > u32::MAX as u64;
            let ptr_size: u64 = if extended_4 { 8 } else { 4 };
            let header_len = 2 * ptr_size;
            let mut header = Vec::with_capacity(header_len as usize);
            push_offset(&mut header, header_len, extended_4);
            push_offset(&mut header, header_len + expected, extended_4);

            // Compression info-byte: zstd id (5) for the encoded
            // path or `1` (raw) for the passthrough path; OR with
            // the extended bit when blob offsets need 8 bytes.
            let info_byte: u8 = if stream_zstd { 5 } else { 1 } | if extended_4 { 0x10 } else { 0 };

            // Use one unnamed scratch file on the output filesystem for the
            // whole build. The pipeline can write to the output concurrently.
            // Large streamed articles won't consume the system temp volume.
            let scratch_item = (|| -> Result<ChunkedInFlight> {
                let mut temp_file = match self.streamed_data.take() {
                    Some(file) => file,
                    None => {
                        let dir = self
                            .output_path
                            .parent()
                            .filter(|p| !p.as_os_str().is_empty())
                            .unwrap_or_else(|| Path::new("."));
                        tempfile::tempfile_in(dir)?
                    }
                };
                let scratch_offset = temp_file.stream_position()?;
                temp_file.write_all(&[info_byte])?;
                if stream_zstd {
                    let mut encoder = zstd::Encoder::new(
                        temp_file,
                        header_len + expected,
                        zstd_level(self.compression_level),
                        rayon::current_num_threads(),
                    )?;
                    encoder.write_all(&header)?;
                    Ok(ChunkedInFlight::StreamingZstd {
                        meta,
                        encoder,
                        scratch_offset,
                        cluster_idx,
                        bytes_written: 0,
                        expected_size: expected,
                        mime_idx,
                    })
                } else {
                    temp_file.write_all(&header)?;
                    Ok(ChunkedInFlight::StreamingRaw {
                        meta,
                        temp_file,
                        scratch_offset,
                        cluster_idx,
                        bytes_written: 0,
                        expected_size: expected,
                        mime_idx,
                    })
                }
            })();
            self.in_flight = match scratch_item {
                Ok(item) => Some(item),
                Err(error) => {
                    self.abort(&error);
                    return Err(error);
                }
            };
            self.cluster_offsets.push(0);
            self.stats.items_streamed += 1;
            self.stats.raw_bytes_total = self.stats.raw_bytes_total.saturating_add(expected);
            return Ok(());
        }

        // Buffered path — accumulate chunks into a Vec, push as a
        // regular item at end_chunked_item time. The per-item compress
        // flag rides through `meta` and is honoured at push_item.
        let capacity = expected_size
            .map(usize::try_from)
            .transpose()
            .map_err(|_| invalid_input("chunked item does not fit address space"))?
            .unwrap_or(0);
        let mut content = Vec::new();
        content
            .try_reserve(capacity)
            .map_err(|e| invalid_input(e.to_string()))?;
        self.in_flight = Some(ChunkedInFlight::Buffered {
            meta,
            content,
            expected_size,
        });
        Ok(())
    }

    fn chunked_item_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        self.ensure_writable()?;
        match self.in_flight.as_mut() {
            None => Err(Error::Io(std::io::Error::other(
                "chunked_item_chunk: no item in flight",
            ))),
            Some(ChunkedInFlight::Buffered {
                content,
                expected_size,
                ..
            }) => {
                if expected_size.is_some_and(|size| {
                    chunk.len() as u64 > size.saturating_sub(content.len() as u64)
                }) {
                    return Err(invalid_input("chunked body exceeds expected size"));
                }
                content.extend_from_slice(chunk);
                Ok(())
            }
            Some(ChunkedInFlight::StreamingZstd {
                encoder,
                bytes_written,
                expected_size,
                ..
            }) => {
                if chunk.len() as u64 > expected_size.saturating_sub(*bytes_written) {
                    return Err(invalid_input("chunked body exceeds expected size"));
                }
                let phase_start = Instant::now();
                let r = encoder
                    .write_all(chunk)
                    .map_err(|e| Error::Decompression(format!("zstd chunk write: {e}")));
                self.stats.streaming_encode += phase_start.elapsed();
                if let Err(err) = r {
                    self.abort(&err);
                    return Err(err);
                }
                if let Some(ChunkedInFlight::StreamingZstd { bytes_written, .. }) =
                    self.in_flight.as_mut()
                {
                    *bytes_written += chunk.len() as u64;
                }
                Ok(())
            }
            Some(ChunkedInFlight::StreamingRaw {
                temp_file,
                bytes_written,
                expected_size,
                ..
            }) => {
                if chunk.len() as u64 > expected_size.saturating_sub(*bytes_written) {
                    return Err(invalid_input("chunked body exceeds expected size"));
                }
                let phase_start = Instant::now();
                let r = temp_file
                    .write_all(chunk)
                    .map_err(|e| Error::Io(std::io::Error::other(format!("raw chunk write: {e}"))));
                self.stats.streaming_encode += phase_start.elapsed();
                if let Err(err) = r {
                    self.abort(&err);
                    return Err(err);
                }
                *bytes_written += chunk.len() as u64;
                Ok(())
            }
        }
    }

    fn end_chunked_item(&mut self) -> Result<()> {
        self.ensure_writable()?;
        // Keep an incomplete item open so callers can append missing bytes and
        // retry. Taking it first would strand a streaming cluster-offset slot.
        let lengths = match self.in_flight.as_ref() {
            Some(ChunkedInFlight::Buffered {
                content,
                expected_size: Some(size),
                ..
            }) => Some((content.len() as u64, *size)),
            Some(ChunkedInFlight::StreamingZstd {
                bytes_written,
                expected_size,
                ..
            })
            | Some(ChunkedInFlight::StreamingRaw {
                bytes_written,
                expected_size,
                ..
            }) => Some((*bytes_written, *expected_size)),
            _ => None,
        };
        if let Some((actual, expected)) = lengths {
            if actual != expected {
                return Err(invalid_input(format!(
                    "chunked body size mismatch: got {actual}, expected {expected}"
                )));
            }
        }
        let (meta, file, scratch_offset, cluster_idx, mime_idx) = match self.in_flight.take() {
            None => {
                return Err(Error::Io(std::io::Error::other(
                    "end_chunked_item: no item in flight",
                )))
            }
            Some(ChunkedInFlight::Buffered { meta, content, .. }) => {
                let result = self.push_item(Item {
                    path: meta.path,
                    title: meta.title,
                    mimetype: meta.mimetype,
                    content,
                    namespace: meta.namespace,
                    compress: meta.compress,
                });
                if let Err(error) = &result {
                    self.abort(error);
                }
                return result;
            }
            Some(ChunkedInFlight::StreamingZstd {
                meta,
                encoder,
                scratch_offset,
                cluster_idx,
                mime_idx,
                ..
            }) => (
                meta,
                encoder.finish(),
                scratch_offset,
                cluster_idx,
                mime_idx,
            ),
            Some(ChunkedInFlight::StreamingRaw {
                meta,
                temp_file,
                scratch_offset,
                cluster_idx,
                mime_idx,
                ..
            }) => (meta, Ok(temp_file), scratch_offset, cluster_idx, mime_idx),
        };
        let (file, bytes) = match file.and_then(|mut file| {
            let bytes = file
                .stream_position()?
                .checked_sub(scratch_offset)
                .ok_or_else(|| io::Error::other("streamed cluster moved before its start"))?;
            Ok((file, bytes))
        }) {
            Ok(completed) => completed,
            Err(error) => {
                let error = error.into();
                self.abort(&error);
                return Err(error);
            }
        };
        let title = if meta.title.is_empty() {
            meta.path.clone()
        } else {
            meta.title
        };
        self.dirents.push(RawDirent::Article {
            namespace: meta.namespace.unwrap_or(b'C'),
            url: meta.path,
            title,
            mime_idx,
            cluster: cluster_idx,
            blob: 0,
        });
        self.streamed_clusters.push(StreamedCluster {
            index: cluster_idx,
            bytes,
        });
        self.streamed_data = Some(file);
        Ok(())
    }

    /// Append the completed streaming clusters, filling their reserved offsets.
    fn drain_streamed_clusters(&mut self) -> Result<()> {
        // The splice below appends at `file_pos`, so every pipeline
        // cluster must land first. This also reclaims the file
        // handle for the finalize steps that follow.
        self.shutdown_pipeline()?;
        let phase_start = Instant::now();
        let Some(mut source) = self.streamed_data.take() else {
            if self.streamed_clusters.is_empty() {
                return Ok(());
            }
            return Err(io::Error::other("streamed cluster scratch file unavailable").into());
        };
        source.seek(SeekFrom::Start(0))?;
        for cluster in std::mem::take(&mut self.streamed_clusters) {
            self.cluster_offsets[cluster.index as usize] = self.file_pos;
            let copied = io::copy(
                &mut Read::take(&mut source, cluster.bytes),
                self.file_mut()?,
            )?;
            if copied != cluster.bytes {
                return Err(Error::Io(std::io::Error::other(
                    "streamed cluster size changed",
                )));
            }
            self.file_pos += copied;
            self.stats.clusters_streamed += 1;
            self.stats.bytes_clusters_written += copied;
        }
        if source.stream_position()? != source.metadata()?.len() {
            return Err(io::Error::other("unexpected data after streamed clusters").into());
        }
        self.stats.streaming_encode += phase_start.elapsed();
        Ok(())
    }

    /// Pick which bucket an item joins under the active strategy.
    /// Pure function of `path`, `mimetype`, and the item's effective
    /// compression — so two items with the same strategy key but
    /// different effective compressions land in distinct buckets and
    /// therefore distinct clusters. The compression tag goes first so
    /// the BTreeMap iteration order interleaves cleanly when both
    /// compressed and raw clusters exist.
    fn bucket_key<'k>(
        &self,
        scratch: &'k mut String,
        path: &str,
        mimetype: &str,
        compression: Compression,
    ) -> &'k str {
        // Fast path for the default strategy: the key is one of three
        // static strings, so nothing is written into the scratch buffer.
        let strat: &str = match self.cluster_strategy {
            ClusterStrategy::Single => {
                return match compression {
                    Compression::None => "n|",
                    Compression::Zstd => "z|",
                    Compression::Xz => "x|",
                };
            }
            ClusterStrategy::ByMime => mimetype,
            ClusterStrategy::ByExtension => match path.rsplit_once('.') {
                Some((_, ext)) if !ext.contains('/') => ext,
                _ => "",
            },
            ClusterStrategy::ByFirstPathSegment => match path.split_once('/') {
                Some((head, _)) => head,
                None => path,
            },
        };
        // Compose into the caller's reusable scratch buffer — this is
        // the per-item hot path, and a `format!` here would mean one
        // heap alloc/free per item at multi-million-item scale.
        scratch.clear();
        scratch.push_str(compression_tag(compression));
        scratch.push('|');
        scratch.push_str(strat);
        scratch.as_str()
    }

    /// Stream-process one item: bin-pack its body into the bucket
    /// it belongs to, flush that bucket if it overflows, record the
    /// pending dirent (committed at the bucket's next flush).
    fn push_item(&mut self, item: Item) -> Result<()> {
        validate_article(
            item.namespace.unwrap_or(b'C'),
            &item.path,
            &item.title,
            &item.mimetype,
        )?;
        let mime_idx = intern_mime(&item.mimetype, &mut self.mimes, &mut self.mime_index)?;
        let title = if item.title.is_empty() {
            item.path.clone()
        } else {
            item.title
        };
        let body = item.content;
        let body_len = body.len();
        self.stats.items_buffered += 1;
        self.stats.raw_bytes_total = self.stats.raw_bytes_total.saturating_add(body_len as u64);
        let comp = effective_compression(self.compression, item.compress, item.namespace);
        // Take the scratch buffer out of `self` so composing the key can
        // borrow it while the rest of `self` stays free for the calls
        // below; it goes back at the end, keeping its capacity.
        let mut scratch = std::mem::take(&mut self.key_scratch);
        let key = self.bucket_key(&mut scratch, &item.path, &item.mimetype, comp);

        // Ensure the bucket exists, then check overflow against
        // *this* bucket's running size (not a global running size).
        let needs_flush = match self.buckets.get(key) {
            Some(b) => !b.blobs.is_empty() && b.size_bytes + body_len > self.cluster_size_target,
            None => false,
        };
        if needs_flush {
            self.flush_bucket(key)?;
        }

        if !self.buckets.contains_key(key) {
            self.buckets
                .insert(key.to_string(), Bucket::with_compression(comp));
        }
        let bucket = self.buckets.get_mut(key).expect("just inserted");
        let blob_idx = bucket.blobs.len() as u32;
        bucket.blobs.push(body);
        bucket.size_bytes += body_len;
        bucket.pending.push(PendingArticle {
            namespace: item.namespace.unwrap_or(b'C'),
            url: item.path,
            title,
            mime_idx,
            blob_idx,
        });
        if bucket.size_bytes >= self.cluster_size_target {
            self.flush_bucket(key)?;
        }
        self.key_scratch = scratch;
        Ok(())
    }

    /// Allocate a cluster_idx for this bucket's accumulated blobs,
    /// commit the bucket's pending dirents with that cluster_idx,
    /// and hand the raw blobs to the encode pipeline, which
    /// compresses on worker threads and writes from its own writer
    /// thread; everything is on disk after `shutdown_pipeline`.
    fn flush_bucket(&mut self, key: &str) -> Result<()> {
        let bucket = match self.buckets.remove(key) {
            Some(b) if !b.blobs.is_empty() => b,
            // Empty bucket — nothing to do; reinsert empty so the
            // map shape is stable across call patterns. Carry the
            // bucket's recorded compression forward so the next item
            // landing in this key keeps the same target compression.
            Some(b) => {
                self.buckets
                    .insert(key.to_string(), Bucket::with_compression(b.compression));
                return Ok(());
            }
            None => return Ok(()),
        };
        let cluster_idx = u32::try_from(self.cluster_offsets.len())
            .map_err(|_| invalid_input("cluster count exceeds u32::MAX"))?;
        // Reserve the slot now (offset filled in when we write).
        self.cluster_offsets.push(0);
        // Commit dirents — this cluster_idx is final regardless of
        // when the encode completes.
        for pa in bucket.pending {
            self.dirents.push(RawDirent::Article {
                namespace: pa.namespace,
                url: pa.url,
                title: pa.title,
                mime_idx: pa.mime_idx,
                cluster: cluster_idx,
                blob: pa.blob_idx,
            });
        }
        // Hand the cluster to the continuous encode pipeline. The
        // bounded job channel provides the memory backpressure that
        // the old batch-drain trigger used to.
        let compression = bucket.compression;
        if let Err(err) = self.send_cluster(cluster_idx, bucket.blobs, compression) {
            self.abort(&err);
            return Err(err);
        }
        // Reinsert empty bucket for reuse without map churn — keep
        // the same compression so subsequent items with this key
        // continue to land in compatible clusters.
        self.buckets
            .insert(key.to_string(), Bucket::with_compression(compression));
        Ok(())
    }

    /// Flush every non-empty bucket into the encode pipeline, in
    /// deterministic key order. Called at finalize after all add_*
    /// work is done (the pipeline keeps running; `shutdown_pipeline`
    /// is what lands everything on disk).
    fn flush_all_buckets(&mut self) -> Result<()> {
        let keys: Vec<String> = self
            .buckets
            .iter()
            .filter(|(_, b)| !b.blobs.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            self.flush_bucket(&k)?;
        }
        Ok(())
    }

    /// Finish the build: drain metadata/illustrations/redirections
    /// into clusters and dirents, sort, render tables, fill mime
    /// list, write final header, MD5.
    fn finalize(mut self) -> Result<()> {
        self.ensure_writable()?;
        // A chunked item that was begun but never end_chunked_item'd
        // means a dirent is missing and (on the streaming path) a
        // cluster_offsets slot would stay at its placeholder 0 —
        // refuse to finalize into a silently-corrupt archive.
        if self.in_flight.is_some() {
            return Err(Error::Io(std::io::Error::other(
                "finish_writing: a chunked item is still in flight (begin_chunked_item without end_chunked_item)",
            )));
        }
        // 1. Funnel buffered metadata + illustrations through the
        //    same bin-packing path as items so they share clusters
        //    with the tail of the user-content stream.
        let metadata = std::mem::take(&mut self.metadata);
        for m in metadata {
            self.push_item(Item {
                path: m.name.clone(),
                title: m.name,
                mimetype: m.mimetype,
                content: m.value,
                namespace: Some(b'M'),
                compress: None,
            })?;
        }

        let illustrations = std::mem::take(&mut self.illustrations);
        for (side, png) in illustrations {
            let url = format!("Illustration_{side}x{side}@1");
            self.push_item(Item {
                path: url.clone(),
                title: url,
                mimetype: "image/png".to_string(),
                content: png,
                namespace: Some(b'M'),
                compress: None,
            })?;
        }

        // 2a. Auto-emit `M/Counter` (mime histogram) before the
        //     final flush so it bin-packs into the same trailing
        //     cluster as other small metadata. Format matches
        //     real libzim: `mime=count;mime=count;…` (semicolon-
        //     separated, no trailing semicolon, mimes in mime-list
        //     index order). zimcheck consumes this for its mime
        //     report and some kiwix tooling reads it for stats.
        // Skip if a caller already added an `M/Counter` entry of
        // their own (e.g. zimrecreate forwarding the source ZIM's
        // value, or a test that wants exact bytes). We always
        // trust caller-supplied metadata over our auto-generated
        // version.
        // Caller-supplied metadata was pushed through `push_item` in
        // step 1 and is typically still sitting un-flushed in a bucket's
        // `pending` list at this point (buckets flush in step 2b), so
        // committed dirents alone are not enough — scan both.
        let counter_already_set = self
            .dirents
            .iter()
            .any(|d| d.namespace() == b'M' && d.url() == "Counter")
            || self
                .buckets
                .values()
                .flat_map(|b| b.pending.iter())
                .any(|pa| pa.namespace == b'M' && pa.url == "Counter");
        if !counter_already_set {
            // Count committed dirents AND every bucket's pending
            // articles: at this point most (on small archives, all)
            // content is still sitting in un-flushed buckets, so
            // counting `self.dirents` alone produced an empty or
            // heavily undercounted histogram.
            let committed = self.dirents.iter().filter_map(|d| match d {
                RawDirent::Article {
                    namespace,
                    mime_idx,
                    ..
                } => Some((*namespace, *mime_idx)),
                RawDirent::Redirect { .. } => None,
            });
            let pending = self
                .buckets
                .values()
                .flat_map(|b| b.pending.iter())
                .map(|pa| (pa.namespace, pa.mime_idx));
            let counter_str = build_counter_string(&self.mimes, committed.chain(pending));
            self.push_item(Item {
                path: "Counter".to_string(),
                title: "Counter".to_string(),
                mimetype: "text/plain;charset=utf-8".to_string(),
                content: counter_str.into_bytes(),
                namespace: Some(b'M'),
                compress: None,
            })?;
        }

        // 2b. Close every still-open bucket — one cluster per
        //     non-empty bucket, in deterministic key order.
        self.flush_all_buckets()?;

        // 3. Build redirect dirents (no content). Includes the
        //    optional W/mainPage redirect.
        let mut pending_redirects: Vec<RawDirent> = Vec::new();
        let redirections = std::mem::take(&mut self.redirections);
        for r in redirections {
            let title = if r.title.is_empty() {
                r.path.clone()
            } else {
                r.title
            };
            pending_redirects.push(RawDirent::Redirect {
                namespace: b'C',
                url: r.path,
                title,
                target_ns: b'C',
                target_url: r.target_path,
                resolved_index: None,
            });
        }
        if let Some(m) = &self.main_path {
            pending_redirects.push(RawDirent::Redirect {
                namespace: b'W',
                url: "mainPage".to_string(),
                title: "mainPage".to_string(),
                target_ns: b'C',
                target_url: m.clone(),
                resolved_index: None,
            });
        }
        self.dirents.extend(pending_redirects);

        // Reserve the auto-listing's dirent before sorting. Every index below
        // therefore refers to the final URL list, even with custom namespaces.
        let generate_listing = !self
            .dirents
            .iter()
            .any(|d| d.namespace() == b'X' && d.url() == "listing/titleOrdered/v1");
        if generate_listing {
            let mime_idx = intern_mime(
                "application/octet-stream+zimlisting",
                &mut self.mimes,
                &mut self.mime_index,
            )?;
            self.dirents.push(RawDirent::Article {
                namespace: b'X',
                url: "listing/titleOrdered/v1".to_string(),
                title: "listing/titleOrdered/v1".to_string(),
                mime_idx,
                cluster: u32::MAX,
                blob: 0,
            });
        }

        // 4. Sort dirents by (ns, url) → URL-pointer order.
        self.dirents.sort_unstable_by(|a, b| {
            a.namespace()
                .cmp(&b.namespace())
                .then_with(|| a.url().cmp(b.url()))
        });
        if self.dirents.windows(2).any(|pair| {
            pair[0].namespace() == pair[1].namespace() && pair[0].url() == pair[1].url()
        }) {
            return Err(invalid_input("duplicate archive entry key"));
        }
        let entry_count = u32::try_from(self.dirents.len())
            .map_err(|_| invalid_input("entry count exceeds u32::MAX"))?;

        // 5. Resolve redirect targets to URL-pointer-order indices.
        //    Two passes (collect then apply) so the binary search can
        //    borrow the sorted dirents without cloning each target URL.
        let resolutions: Vec<(usize, Option<u32>)> = self
            .dirents
            .iter()
            .enumerate()
            .filter_map(|(i, d)| match d {
                RawDirent::Redirect {
                    target_ns,
                    target_url,
                    ..
                } => {
                    let resolved = self
                        .dirents
                        .binary_search_by(|d| {
                            d.namespace()
                                .cmp(target_ns)
                                .then_with(|| d.url().cmp(target_url.as_str()))
                        })
                        .ok()
                        .map(|j| j as u32);
                    Some((i, resolved))
                }
                RawDirent::Article { .. } => None,
            })
            .collect();
        for (i, resolved) in resolutions {
            match &mut self.dirents[i] {
                RawDirent::Redirect { resolved_index, .. } => *resolved_index = resolved,
                _ => unreachable!(),
            }
        }
        for d in &self.dirents {
            if let RawDirent::Redirect {
                resolved_index: None,
                url,
                target_ns,
                target_url,
                ..
            } = d
            {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "redirect {} -> {}/{} has no target",
                        url,
                        char::from(*target_ns),
                        target_url
                    ),
                )));
            }
        }

        // v1 is an article-only listing, unlike the full v0 header table.
        // Follow redirect chains once, memoizing eligibility and detecting
        // cycles without quadratic walks or recursion on adversarial input.
        let mut eligibility = vec![0u8; self.dirents.len()];
        let mut chain = Vec::new();
        for start in 0..self.dirents.len() {
            let mut current = start;
            let eligible = loop {
                match eligibility[current] {
                    1 => return Err(invalid_input("redirect cycle")),
                    2 => break false,
                    3 => break true,
                    _ => {}
                }
                eligibility[current] = 1;
                chain.push(current);
                match &self.dirents[current] {
                    RawDirent::Article {
                        namespace,
                        mime_idx,
                        ..
                    } => {
                        let media_type = self.mimes[*mime_idx as usize]
                            .split(';')
                            .next()
                            .unwrap()
                            .trim();
                        break *namespace == b'C' && media_type.eq_ignore_ascii_case("text/html");
                    }
                    RawDirent::Redirect { resolved_index, .. } => {
                        current = resolved_index.expect("redirect targets resolved") as usize;
                    }
                }
            };
            for idx in chain.drain(..) {
                eligibility[idx] = if eligible { 3 } else { 2 };
            }
        }
        if generate_listing {
            let mut title_order: Vec<u32> = self
                .dirents
                .iter()
                .enumerate()
                .filter(|(idx, d)| d.namespace() == b'C' && eligibility[*idx] == 3)
                .map(|(idx, _)| idx as u32)
                .collect();
            title_order.sort_unstable_by(|&a, &b| {
                self.dirents[a as usize]
                    .title()
                    .cmp(self.dirents[b as usize].title())
                    .then_with(|| a.cmp(&b))
            });
            let mut listing_bytes = Vec::with_capacity(title_order.len() * 4);
            for idx in title_order {
                listing_bytes.extend_from_slice(&idx.to_le_bytes());
            }
            let cluster_idx = u32::try_from(self.cluster_offsets.len())
                .map_err(|_| invalid_input("cluster count exceeds u32::MAX"))?;
            self.cluster_offsets.push(0);
            let listing = self
                .dirents
                .iter_mut()
                .find(|d| d.namespace() == b'X' && d.url() == "listing/titleOrdered/v1")
                .expect("listing placeholder");
            if let RawDirent::Article { cluster, .. } = listing {
                *cluster = cluster_idx;
            }
            self.stats.items_buffered += 1;
            self.stats.raw_bytes_total = self
                .stats
                .raw_bytes_total
                .saturating_add(listing_bytes.len() as u64);
            self.send_cluster(cluster_idx, vec![listing_bytes], Compression::None)?;
        }

        // Append the completed streaming clusters in their reserved order.
        self.drain_streamed_clusters()?;

        // 6d. Final title-pointer order — over all dirents
        //     including the listing entry. This is what gets
        //     written to the title pointer table.
        let mut title_order: Vec<u32> = (0..entry_count).collect();
        title_order.sort_unstable_by(|&a, &b| {
            let da = &self.dirents[a as usize];
            let db = &self.dirents[b as usize];
            da.namespace()
                .cmp(&db.namespace())
                .then_with(|| da.title().cmp(db.title()))
        });

        // 7. Compute layout positions for the trailing tables.
        let cluster_count = u32::try_from(self.cluster_offsets.len())
            .map_err(|_| invalid_input("cluster count exceeds u32::MAX"))?;

        let url_ptr_pos = self.file_pos;
        let title_ptr_pos = url_ptr_pos + (entry_count as u64) * 8;
        let cluster_ptr_pos = title_ptr_pos + (entry_count as u64) * 4;
        let dirents_pos = cluster_ptr_pos + (cluster_count as u64) * 8;

        // 8. Compute each dirent's absolute offset from its encoded
        //    size alone — the bytes are streamed straight through an
        //    8 MiB BufWriter in step 10, so neither per-dirent Vecs nor
        //    a multi-gigabyte whole-table staging Vec is allocated.
        let mut dirent_offsets: Vec<u64> = Vec::with_capacity(self.dirents.len());
        let mut cursor = dirents_pos;
        for d in &self.dirents {
            dirent_offsets.push(cursor);
            cursor += dirent_len(d) as u64;
        }
        let checksum_pos = cursor;

        // 9. Find main page index (in URL order).
        let main_page_idx = if self.main_path.is_some() {
            self.dirents
                .binary_search_by(|d| {
                    d.namespace()
                        .cmp(&b'W')
                        .then_with(|| d.url().cmp("mainPage"))
                })
                .ok()
                .map(|i| i as u32)
                .unwrap_or(u32::MAX)
        } else {
            u32::MAX
        };

        // 10. Stream the trailing tables in one forward buffered pass.
        //
        // An 8 MiB BufWriter gives the same kernel-syscall amortization as a
        // contiguous whole-table Vec while capping peak finalize buffer RAM at
        // 8 MiB instead of O(total dirent + pointer table bytes).
        let table_phase = Instant::now();
        let cluster_offsets = std::mem::take(&mut self.cluster_offsets);
        {
            let file = self
                .file
                .as_mut()
                .ok_or_else(|| Error::Io(std::io::Error::other("output file unavailable")))?;
            let mut buffered = std::io::BufWriter::with_capacity(8 * 1024 * 1024, file);
            for off in &dirent_offsets {
                buffered.write_all(&off.to_le_bytes())?;
            }
            drop(dirent_offsets);
            for idx in &title_order {
                buffered.write_all(&idx.to_le_bytes())?;
            }
            drop(title_order);
            for off in &cluster_offsets {
                buffered.write_all(&off.to_le_bytes())?;
            }
            drop(cluster_offsets);
            let mut dirent_scratch = Vec::with_capacity(256);
            for d in &self.dirents {
                dirent_scratch.clear();
                encode_dirent_into(d, &mut dirent_scratch);
                buffered.write_all(&dirent_scratch)?;
            }
            buffered.flush()?;
        }
        self.stats.table_write += table_phase.elapsed();

        // 11. Encode the mime list and write at offset 80 (the rest
        //     of the reserved region stays zeros, which is harmless —
        //     readers stop at the double-NUL terminator).
        let mime_list_bytes = encode_mime_list(&self.mimes);
        if mime_list_bytes.len() > MIME_LIST_RESERVE {
            return Err(Error::Io(std::io::Error::other(format!(
                "mime list ({} bytes) exceeds reserved region ({} bytes)",
                mime_list_bytes.len(),
                MIME_LIST_RESERVE
            ))));
        }
        self.file_mut()?.seek(SeekFrom::Start(HEADER_SIZE as u64))?;
        self.file_mut()?.write_all(&mime_list_bytes)?;

        // 12. Write final header at offset 0.
        let final_header = encode_header(&HeaderFields {
            major_version: 6,
            minor_version: 3,
            uuid: self.uuid,
            entry_count,
            cluster_count,
            url_ptr_pos,
            title_ptr_pos,
            cluster_ptr_pos,
            mime_list_pos: HEADER_SIZE as u64,
            main_page: main_page_idx,
            checksum_pos,
        });
        self.file_mut()?.seek(SeekFrom::Start(0))?;
        self.file_mut()?.write_all(&final_header)?;
        self.file_mut()?.flush()?;

        // Hash the final on-disk bytes through the same open handle.
        let md5_phase = Instant::now();
        let file = self.file_mut()?;
        file.seek(SeekFrom::Start(0))?;
        crate::io_hints::hint_sequential(file);
        let mut hash = md5::Context::new();
        let count = std::io::copy(
            &mut std::io::Read::take(&mut *file, checksum_pos),
            &mut hash,
        )?;
        if count != checksum_pos {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "output truncated while computing checksum",
            )
            .into());
        }
        let digest = hash.finalize().0;
        self.file_mut()?.seek(SeekFrom::Start(checksum_pos))?;
        self.file_mut()?.write_all(&digest)?;
        self.file_mut()?.sync_all()?;
        self.stats.md5_pass += md5_phase.elapsed();

        // Verify the same staged file we wrote before publishing it onto
        // `output_path`, then close the file handle so Windows rename succeeds.
        let output = self.file.take().ok_or_else(|| {
            std::io::Error::other("missing output handle during post-write verification")
        })?;
        let staged_temp = self.staged_temp.take().ok_or_else(|| {
            std::io::Error::other("missing staged temp path during post-write verification")
        })?;
        let output_path = std::mem::take(&mut self.output_path);
        let started = self.started;
        let mut stats = std::mem::take(&mut self.stats);
        drop(self);

        let verify_phase = Instant::now();
        let archive = crate::archive::Archive::from_file(output)?;
        verify_archive(&archive)?;
        let final_len = archive.file_len();
        drop(archive);
        stats.verify_pass += verify_phase.elapsed();

        validate_regular_output_target(&output_path)?;
        staged_temp
            .persist(&output_path)
            .map_err(|e| Error::Io(e.error))?;
        #[cfg(unix)]
        {
            let parent = output_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }

        // Print only when the user explicitly asks via env var, so
        // routine cargo-test runs stay quiet.
        if std::env::var_os("ZIMRU_STATS").is_some() {
            stats.print_summary(started, final_len);
        }
        Ok(())
    }
}

impl Drop for Streamer {
    fn drop(&mut self) {
        // `finalize` has already drained the pipeline of a successful build;
        // one still running here belongs to an abandoned build. It must release
        // the staged file before the temporary path is unlinked.
        self.pipeline.take();
        self.in_flight.take();
    }
}

/// Re-open `path` and run zimru's structural integrity checks.
/// Returns `Err` with a descriptive message on the first failure.
///
/// Deliberately NOT in this list: the MD5 check (`Archive::check`).
/// Finalize step 13 already computed the trailer by hashing the
/// final on-disk bytes, so re-reading the whole file to compare a
/// hash against itself can only detect disk corruption occurring in
/// the milliseconds between the two passes — not worth a second
/// full-file read on every build. `zimcheck -C` remains available
/// for callers who want an explicit checksum pass.
fn verify_archive(arc: &crate::archive::Archive) -> Result<()> {
    type Check = dyn Fn(&crate::archive::Archive) -> Result<bool>;
    let checks: &[(&str, &Check)] = &[
        ("dirent_ptrs", &|a| a.check_dirent_ptrs()),
        ("dirent_order", &|a| a.check_dirent_order()),
        ("title_index", &|a| a.check_title_index()),
        ("cluster_ptrs", &|a| a.check_cluster_ptrs()),
        ("mimetypes", &|a| a.check_mimetypes()),
    ];
    for (name, check) in checks {
        let ok = check(arc).map_err(|e| {
            Error::Io(std::io::Error::other(format!(
                "post-write verify: {name} failed during check: {e}"
            )))
        })?;
        if !ok {
            return Err(Error::Io(std::io::Error::other(format!(
                "post-write verify: {name} reported the archive is malformed"
            ))));
        }
    }
    Ok(())
}

struct HeaderFields {
    major_version: u16,
    minor_version: u16,
    uuid: [u8; 16],
    entry_count: u32,
    cluster_count: u32,
    url_ptr_pos: u64,
    title_ptr_pos: u64,
    cluster_ptr_pos: u64,
    mime_list_pos: u64,
    main_page: u32,
    checksum_pos: u64,
}

fn encode_header(h: &HeaderFields) -> Vec<u8> {
    let mut buf = vec![0u8; HEADER_SIZE];
    buf[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    buf[4..6].copy_from_slice(&h.major_version.to_le_bytes());
    buf[6..8].copy_from_slice(&h.minor_version.to_le_bytes());
    buf[8..24].copy_from_slice(&h.uuid);
    buf[24..28].copy_from_slice(&h.entry_count.to_le_bytes());
    buf[28..32].copy_from_slice(&h.cluster_count.to_le_bytes());
    buf[32..40].copy_from_slice(&h.url_ptr_pos.to_le_bytes());
    buf[40..48].copy_from_slice(&h.title_ptr_pos.to_le_bytes());
    buf[48..56].copy_from_slice(&h.cluster_ptr_pos.to_le_bytes());
    buf[56..64].copy_from_slice(&h.mime_list_pos.to_le_bytes());
    buf[64..68].copy_from_slice(&h.main_page.to_le_bytes());
    buf[68..72].copy_from_slice(&u32::MAX.to_le_bytes()); // layout_page (deprecated)
    buf[72..80].copy_from_slice(&h.checksum_pos.to_le_bytes());
    buf
}

fn encode_mime_list(mimes: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for m in mimes {
        out.extend_from_slice(m.as_bytes());
        out.push(0);
    }
    out.push(0); // terminator
    out
}

/// Exact on-disk size of `encode_dirent_into(d)`'s output. Kept in
/// lockstep with that function so dirent offsets can be computed
/// without rendering.
fn dirent_len(d: &RawDirent) -> usize {
    let (url, title, fixed) = match d {
        // mime(2) + param_len(1) + ns(1) + revision(4) + cluster(4) + blob(4)
        RawDirent::Article { url, title, .. } => (url, title, 16),
        // mime(2) + param_len(1) + ns(1) + revision(4) + redirect_index(4)
        RawDirent::Redirect { url, title, .. } => (url, title, 12),
    };
    let title_len = if title != url { title.len() } else { 0 };
    fixed + url.len() + 1 + title_len + 1
}

fn encode_dirent_into(d: &RawDirent, out: &mut Vec<u8>) {
    match d {
        RawDirent::Article {
            namespace,
            url,
            title,
            mime_idx,
            cluster,
            blob,
        } => {
            out.extend_from_slice(&mime_idx.to_le_bytes());
            out.push(0); // parameter_len
            out.push(*namespace);
            out.extend_from_slice(&0u32.to_le_bytes()); // revision
            out.extend_from_slice(&cluster.to_le_bytes());
            out.extend_from_slice(&blob.to_le_bytes());
            out.extend_from_slice(url.as_bytes());
            out.push(0);
            if title != url {
                out.extend_from_slice(title.as_bytes());
            }
            out.push(0);
        }
        RawDirent::Redirect {
            namespace,
            url,
            title,
            resolved_index,
            ..
        } => {
            let idx = resolved_index.unwrap_or(0);
            out.extend_from_slice(&0xFFFFu16.to_le_bytes());
            out.push(0);
            out.push(*namespace);
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&idx.to_le_bytes());
            out.extend_from_slice(url.as_bytes());
            out.push(0);
            if title != url {
                out.extend_from_slice(title.as_bytes());
            }
            out.push(0);
        }
    }
}

fn zstd_level(explicit: Option<i32>) -> i32 {
    explicit
        .or_else(|| std::env::var("ZSTD_CLEVEL").ok()?.parse().ok())
        .unwrap_or(DEFAULT_ZSTD_LEVEL)
}

fn encode_cluster(
    blobs: &[Vec<u8>],
    compression: Compression,
    level: Option<i32>,
) -> Result<Vec<u8>> {
    let too_large = || io::Error::new(io::ErrorKind::InvalidInput, "cluster size overflow");
    let count = blobs.len().checked_add(1).ok_or_else(too_large)?;
    let data_bytes = blobs
        .iter()
        .try_fold(0usize, |sum, blob| sum.checked_add(blob.len()))
        .ok_or_else(too_large)?;
    let short_table = count.checked_mul(4).ok_or_else(too_large)?;
    let short_payload = short_table.checked_add(data_bytes).ok_or_else(too_large)?;
    let extended = short_payload > u32::MAX as usize;
    let header_len = if extended {
        short_table.checked_mul(2).ok_or_else(too_large)?
    } else {
        short_table
    };
    let payload_len = header_len.checked_add(data_bytes).ok_or_else(too_large)?;
    if payload_len >= isize::MAX as usize {
        return Err(too_large().into());
    }
    let ext_bit = if extended { 0x10u8 } else { 0 };

    // Raw clusters: assemble info byte + offsets + blobs straight
    // into the output — no intermediate payload buffer, no copy.
    if matches!(compression, Compression::None) {
        let mut bytes = Vec::with_capacity(1 + payload_len);
        bytes.push(1u8 | ext_bit);
        let mut cursor: u64 = header_len as u64;
        for b in blobs {
            push_offset(&mut bytes, cursor, extended);
            cursor += b.len() as u64;
        }
        push_offset(&mut bytes, cursor, extended);
        for b in blobs {
            bytes.extend_from_slice(b);
        }
        return Ok(bytes);
    }

    // Only materialize offsets. Feed the blobs directly to each encoder,
    // rather than duplicating the entire raw cluster while it is in flight.
    let mut header = Vec::with_capacity(header_len);
    let mut cursor: u64 = header_len as u64;
    for b in blobs {
        push_offset(&mut header, cursor, extended);
        cursor += b.len() as u64;
    }
    push_offset(&mut header, cursor, extended);

    match compression {
        Compression::None => unreachable!("handled above"),
        Compression::Zstd => {
            let mut out = Vec::with_capacity(1 + payload_len / 4);
            out.push(5u8 | ext_bit);
            let mut encoder = zstd::Encoder::new(out, payload_len as u64, zstd_level(level), 1)?;
            encoder.write_all(&header)?;
            for blob in blobs {
                encoder.write_all(blob)?;
            }
            Ok(encoder.finish()?)
        }
        Compression::Xz => {
            let lvl = level.unwrap_or(3).clamp(0, 9) as u32;
            // Seed the output with the info byte and let the encoder
            // append — skips the prepend-copy of the compressed body.
            let mut out = Vec::with_capacity(1 + payload_len / 4);
            out.push(4u8 | ext_bit);
            xz::encode(out, lvl, &header, blobs, payload_len).map_err(Error::Io)
        }
    }
}

fn push_offset(v: &mut Vec<u8>, x: u64, extended: bool) {
    if extended {
        v.extend_from_slice(&x.to_le_bytes());
    } else {
        v.extend_from_slice(&(x as u32).to_le_bytes());
    }
}

fn default_uuid() -> [u8; 16] {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let pid = std::process::id() as u64;
    let mut u = [0u8; 16];
    u[..8].copy_from_slice(&nanos.to_le_bytes());
    u[8..].copy_from_slice(&pid.wrapping_mul(0x9E3779B97F4A7C15).to_le_bytes());
    u
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_xz_decoder_reads_writer_offsets_and_all_blobs() {
        use std::io::Read as _;

        let blobs = [Vec::new(), b"first".to_vec(), vec![b'z'; 100_000]];
        let mut expected: Vec<u8> = [16_u32, 16, 21, 100_021]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        for blob in &blobs {
            expected.extend_from_slice(blob);
        }
        for level in 0..=9 {
            let encoded = encode_cluster(&blobs, Compression::Xz, Some(level)).unwrap();
            let (&cluster_info, xz) = encoded.split_first().unwrap();
            assert_eq!(cluster_info, 4);
            assert_eq!(xz[7], 4); // XZ stream flags select CRC64.
            let mut decoded = Vec::new();
            xz2::read::XzDecoder::new(xz)
                .read_to_end(&mut decoded)
                .unwrap();
            assert_eq!(decoded, expected, "XZ preset {level}");
        }
    }

    fn output_path(tag: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "zimru-writer-{tag}-{}-{stamp}.zim",
            std::process::id()
        ))
    }

    #[test]
    fn pipeline_accounts_allocations_and_admits_oversized_clusters_alone() {
        let path = output_path("budget");
        let mut creator = Creator::new();
        creator.set_compression_level(1);
        creator.set_cluster_size_target(1);
        creator.set_max_in_flight_bytes(512);
        creator.start_writing(&path).unwrap();
        for i in 0..24 {
            let mut body = Vec::with_capacity(384);
            body.extend_from_slice(b"small body");
            creator
                .try_add_item(Item::text(format!("normal-{i}"), "", body))
                .unwrap();
        }
        let streamer = creator.stream.as_mut().unwrap();
        streamer.shutdown_pipeline().unwrap();
        assert!(
            streamer.stats.peak_in_flight_bytes >= 384,
            "account allocation, not payload length"
        );
        assert!(
            streamer.stats.peak_in_flight_bytes <= 512,
            "queued and active jobs share one byte cap"
        );
        for i in 0..8 {
            let mut body = Vec::with_capacity(8192);
            body.push(i);
            creator
                .try_add_item(Item::text(format!("oversized-{i}"), "", body))
                .unwrap();
        }
        let streamer = creator.stream.as_mut().unwrap();
        streamer.shutdown_pipeline().unwrap();
        assert_eq!(
            streamer.stats.peak_in_flight_bytes, 8192,
            "oversized allocations must never overlap"
        );
        creator.finish_writing().unwrap();
        let archive = crate::Archive::open(&path).unwrap();
        for i in 0u8..8 {
            assert_eq!(archive.get_bytes(&format!("oversized-{i}")).unwrap(), [i]);
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn failed_open_preserves_buffered_entries_and_main_page_for_retry() {
        let path = output_path("retry-open");
        let mut creator = Creator::new();
        creator
            .set_main_path("home")
            .add_item(Item::text("home", "Home", b"welcome"))
            .add_metadata("Language", b"eng");
        assert!(creator.start_writing(path.join("unavailable.zim")).is_err());

        creator.start_writing(&path).unwrap();
        creator.finish_writing().unwrap();
        let archive = crate::Archive::open(&path).unwrap();
        assert_eq!(archive.main_path().unwrap(), "home");
        assert_eq!(archive.get_bytes("home").unwrap(), b"welcome");
        assert_eq!(archive.get_metadata("Language").unwrap(), b"eng");
        drop(archive);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn partial_buffered_drain_cannot_restart_or_finalize() {
        let path = output_path("drain-failure");
        let mut creator = Creator::new();
        // Each MIME fits independently. Interning both during the buffered
        // drain reaches the archive's aggregate MIME-table capacity.
        for name in ["first", "second"] {
            let mime = format!("text/{}{name}", "a".repeat(MIME_LIST_RESERVE / 2));
            creator
                .try_add_item(Item::new(name, "", mime, b"body"))
                .unwrap();
        }
        assert!(creator.start_writing(&path).is_err());
        assert!(creator.start_writing(&path).is_err());
        assert!(creator
            .try_add_item(Item::text("next", "", b"body"))
            .is_err());
        let error = creator.finish_writing().unwrap_err().to_string();
        assert!(
            error.contains("previously failed") && error.contains("MIME"),
            "a later call reports the first failure, got: {error}"
        );
        assert!(
            !path.exists(),
            "failed build must not leave a partial file at target path"
        );
    }

    #[test]
    fn dropping_a_build_discards_queued_clusters() {
        const CLUSTER_BYTES: usize = 512 * 1024;
        // As many clusters as the workers and their queue hold together, so
        // the build is dropped while most of them still wait.
        let clusters = 3 * rayon::current_num_threads();
        let mut state = 1u64;
        // Incompressible bytes: output size shows how many were encoded.
        let mut body = || -> Vec<u8> {
            (0..CLUSTER_BYTES / 8)
                .flat_map(|_| {
                    state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                    (state ^ (state >> 29)).to_le_bytes()
                })
                .collect()
        };
        let bodies: Vec<_> = (0..clusters).map(|_| body()).collect();
        let path = output_path("abandoned");
        let mut creator = Creator::new();
        creator
            .set_compression_level(19)
            .set_cluster_size_target(1)
            .set_max_in_flight_bytes(1 << 30);
        creator.start_writing(&path).unwrap();
        let output = creator.stream.as_ref().unwrap().file.as_ref().unwrap();
        let output = output.try_clone().unwrap();
        for (i, body) in bodies.into_iter().enumerate() {
            creator
                .try_add_item(Item::text(format!("item-{i}"), "", body))
                .unwrap();
        }
        drop(creator);
        let written = output.metadata().unwrap().len();
        assert!(
            written < (clusters * CLUSTER_BYTES * 3 / 4) as u64,
            "{written} bytes were written for an abandoned archive"
        );
        assert!(!path.exists());
    }

    #[test]
    fn write_to_refuses_a_path_other_than_the_started_one() {
        let (started, other) = (output_path("started"), output_path("other"));
        let mut creator = Creator::new();
        creator.start_writing(&started).unwrap();
        creator.add_item(Item::text("home", "Home", "body"));
        assert!(creator.write_to(&other).is_err());
        assert!(!started.exists() && !other.exists());

        let mut creator = Creator::new();
        creator.start_writing(&started).unwrap();
        creator.add_item(Item::text("home", "Home", "body"));
        creator.write_to(&started).unwrap();
        assert_eq!(
            crate::Archive::open(&started)
                .unwrap()
                .get_text("home")
                .unwrap(),
            "body"
        );
        std::fs::remove_file(started).unwrap();
    }

    #[test]
    fn uuid_set_while_streaming_is_written() {
        let path = output_path("uuid");
        let mut creator = Creator::new();
        creator.set_uuid([1; 16]);
        creator.start_writing(&path).unwrap();
        creator.set_uuid([2; 16]);
        creator.finish_writing().unwrap();
        let archive = crate::Archive::open(&path).unwrap();
        assert_eq!(archive.uuid().into_bytes(), [2; 16]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn settings_fixed_by_start_writing_cannot_be_changed_later() {
        type Setter = fn(&mut Creator) -> &mut Creator;
        let setters: [Setter; 3] = [
            |c| c.set_compression(Compression::None),
            |c| c.set_compression_level(1),
            |c| c.set_cluster_size_target(1),
        ];
        for setter in setters {
            let mut creator = Creator::new();
            setter(&mut creator);
            creator.start_writing(output_path("fixed")).unwrap();
            let late = std::panic::AssertUnwindSafe(|| {
                setter(&mut creator);
            });
            assert!(std::panic::catch_unwind(late).is_err());
        }
    }

    #[test]
    fn failed_scratch_write_ends_the_build() {
        let path = output_path("chunk-failure");
        let mut creator = Creator::new();
        creator
            .set_compression(Compression::None)
            .set_streaming_encode_threshold(1);
        creator.start_writing(&path).unwrap();
        creator
            .begin_chunked_item(
                None,
                "home".into(),
                "".into(),
                "text/plain".into(),
                Some(4),
                None,
            )
            .unwrap();
        creator.chunked_item_chunk(b"done").unwrap();
        creator.end_chunked_item().unwrap();
        creator
            .begin_chunked_item(
                None,
                "other".into(),
                "".into(),
                "text/plain".into(),
                Some(4),
                None,
            )
            .unwrap();
        let Some(ChunkedInFlight::StreamingRaw { temp_file, .. }) =
            creator.stream.as_mut().unwrap().in_flight.as_mut()
        else {
            panic!("expected a streamed raw item");
        };
        *temp_file = File::open(file!()).unwrap();
        assert!(creator.chunked_item_chunk(b"data").is_err());
        let stream = creator.stream.as_ref().unwrap();
        assert!(stream.in_flight.is_none());
        assert!(stream.streamed_data.is_none());
        assert!(stream.streamed_clusters.is_empty());
        assert!(creator.end_chunked_item().is_err());
        assert!(creator.finish_writing().is_err());
        assert!(
            !path.exists(),
            "failed build must not leave a partial file at target path"
        );
    }

    #[test]
    fn pipeline_write_failure_joins_workers_and_releases_every_reservation() {
        let path = output_path("pipeline-failure");
        let mut creator = Creator::new();
        creator.set_cluster_size_target(1);
        creator.set_max_in_flight_bytes(32);
        creator.start_writing(&path).unwrap();
        let streamer = creator.stream.as_mut().unwrap();
        // Force an actual I/O failure in the background writer, not a mock.
        streamer.file = Some(File::open(file!()).unwrap());
        streamer
            .push_item(Item::text("fails", "", b"body"))
            .unwrap();
        let budget = streamer.pipeline.as_ref().unwrap().budget.clone();
        assert!(streamer.shutdown_pipeline().is_err());
        assert_eq!(
            budget.state.lock().used,
            0,
            "failed output releases all byte permits"
        );
        assert!(creator
            .try_add_item(Item::text("retry", "", b"data"))
            .is_err());
        assert!(creator.finish_writing().is_err());
        assert!(
            !path.exists(),
            "failed build must not leave a partial file at target path"
        );
    }

    #[test]
    fn failed_finalize_preserves_preexisting_target_archive() {
        let path = output_path("preserve-existing");
        std::fs::write(&path, b"preexisting-valid-bytes").unwrap();
        let mut creator = Creator::new();
        creator.add_item(Item::text("real", "Real", "present"));
        creator.add_redirection("broken", "Broken", "missing-target");
        assert!(creator.write_to(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"preexisting-valid-bytes");
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unix_written_archive_respects_umask_and_rejects_symlink_targets() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let probe = output_path("umask-probe");
        File::create(&probe).unwrap();
        let expected_mode = std::fs::metadata(&probe).unwrap().permissions().mode() & 0o777;
        std::fs::remove_file(&probe).unwrap();

        let archive_path = output_path("umask-archive");
        let mut creator = Creator::new();
        creator.add_item(Item::text("home", "Home", "hello"));
        creator.write_to(&archive_path).unwrap();
        let actual_mode = std::fs::metadata(&archive_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            actual_mode, expected_mode,
            "archive permissions {actual_mode:o} did not match umask {expected_mode:o}"
        );

        let target = output_path("symlink-target");
        std::fs::write(&target, b"keep-target").unwrap();
        let link = output_path("symlink-dest");
        symlink(&target, &link).unwrap();
        let mut c2 = Creator::new();
        c2.add_item(Item::text("home", "Home", "replacement"));
        assert!(c2.write_to(&link).is_err());
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep-target");

        std::fs::remove_file(archive_path).unwrap();
        std::fs::remove_file(link).unwrap();
        std::fs::remove_file(target).unwrap();
    }
}
