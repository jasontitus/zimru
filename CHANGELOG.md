# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Security

- `cffi`: every `extern "C"` FFI entry point is wrapped in `std::panic::catch_unwind`
  so a Rust panic cannot unwind across the C ABI boundary, and
  `zimru_archive_metadata` recovers from poisoned locks instead of panicking.
- `archive`: `ArchiveLimits::cluster` applies caller-selected decode limits to
  every materializing read of an archive opened with
  `Archive::from_file_with_limits` or `Archive::from_positioned`. The default
  leaves only the format-wide caps, and the C ABI does not expose limits.
  `set_cluster_cache_max_bytes(0)` evicts the last cached cluster.
- `zimwriterfs -x/--inflateHtml`: bounds decompressed HTML output with `.take`
  so gzip bombs fail cleanly instead of exhausting memory.
- `writer`: `Creator::write_to` / `Streamer` now write to a sibling temporary
  file, `sync_all()`, and atomically rename on finalize (cleaning up on abort
  or drop instead of truncating the destination in place); entry-key
  deduplication uses `chksum-hash-sha2-256` instead of unkeyed MD5.
- Archive reads, writer checksums and post-write verification use the original
  file handle. The optional `legacy-mmap` feature retains `Archive::from_mmap`.
- Added per-archive admission and per-cluster decode limits, plus Rust and C
  range reads for large uncompressed items. The archive cache uses standard
  library collections and synchronization.
- Zstandard and XZ encoding and decoding use Rust codecs, with separate
  bounds on archive output, Zstandard history and XZ decoder memory.
  [Codec review](docs/rust-codecs.md)
- `zimdump dump`: entry paths from the archive are sanitized (`..` and `.`
  segments dropped), closing a path traversal that let a crafted ZIM write
  files outside `--dir`.
- `cluster`: decompressed cluster size is now capped (4 GiB standard /
  16 GiB extended), so a crafted xz/zstd cluster can no longer grow the
  decode buffer without bound or force a multi-GB allocation from a lying
  zstd frame header (decompression bomb).
- CI: third-party actions pinned to full commit SHAs, workflow token
  restricted with `permissions: contents: read`, Dependabot enabled for
  `github-actions`.

### Added
- `archive`: `Archive::cluster_blob_sizes` returns the size of every item in a
  cluster and, except with XZ compression, decodes only the start of it.
- `zimcheck -Q`/`--quick` reports at most one dangling target and one external
  link per entry.
- `archive`: `Archive::from_positioned` reads any `PositionedInput`, such as an
  application's view of a split archive; the top binary-search pages stay
  cached once a lookup has read them; `Cluster` shares its payload as
  `Arc<Vec<u8>>`; `get_bytes`, `Item::bytes` and `Item::text` read
  uncompressed items directly from the file.
- `writer` / `cffi`: `Streamer::finalize` streams tables through a bounded
  `BufWriter` instead of a single contiguous `Vec<u8>`, and
  `zimru_creator_begin_item_exact` gives C callers streaming compression for
  large items of known size.
- `cli` / `build`: `zimwriterfs`, `zimrecreate`, and `zimru` reject invalid
  numeric flags with exit code 2; `zimcheck -W` enforces its worker pool;
  `zimwriterfs`/`zimrecreate` fail when `--xapianbuilder-path` or
  `$XAPIANBUILDER` names no file, and when a helper that was found cannot
  start, exits non-zero, stops reading or produces no index. Without a
  configured path, a helper missing from `$PATH` still means an archive without
  search indexes. `build.rs` falls back to `OUT_DIR` for the generated header
  when the source tree is read-only.
- `writer`: `Creator::set_streaming_encode_threshold` to override the
  256 MiB chunked-item streaming-encode cutoff (used by tests and
  memory-constrained builds).
- `zimwriterfs`: `-x/--inflateHtml` validates gzip members and inflates
  gzipped `.html` inputs before packing.
- Title fallback lookups and content counts skip retired directory markers.
- The writer retains one open scratch file for streamed clusters on the
  output filesystem. Concurrent writers have independent files.
- CI: the `cffi` job now also runs `cffi_writer_smoke`, covering the
  `zimru_creator_*` C ABI.
- `writer`: continuous encode pipeline that overlaps compression with item
  production, plus preservation/selection of raw (uncompressed) clusters for
  incompressible content.
- `zimwriterfs`: content-sniffing of MIME types for extensionless files.
- `examples/writer_bench.rs`: standalone writer benchmark harness.
- Benchmark docs: high-compression results (1.49× faster than libzim at
  zstd 19) and a real-archive round-trip benchmark vs zim-tools on the
  1.1 GB Bashkir Wikipedia archive (`docs/bashkir-roundtrip-bench.md`).
- `reader`: `Archive::validate_cluster_references(cluster, &[blob])` checks
  blob references against a cluster's offset table with a single decode
  (uncompressed clusters are validated in place); `zimcheck -I` uses it to
  verify every article's cluster/blob reference.
- `zimru readall --content-md5`: length-framed digest of user entries
  (path, title, MIME, body, redirect target) that excludes regenerated
  `M`/`X`/`W` entries; `bench/recreate-suite.sh` compares this instead of
  concatenated blob bytes.
- Bench harnesses: `bench/verify-common.sh` parses `zimcheck -A` reports
  fail-closed; `ZIMRU_BUILD=0` skips the release build in
  `recreate-suite.sh` / `parity.sh` / `recreate-bench.sh`;
  `tests/benchmark_harnesses.rs` fault-injects stub upstream tools.

### Changed
- `zimcheck`, `zimdump` and `zimsplit` now follow zim-tools 3.8.0, compared
  black-box with the official binaries. [Remaining differences](docs/zim-tools-3.8.0.md)
  - `zimcheck -M` checks lengths, formats and MIME types of metadata values and
    requires `Illustration_48x48@1`, so archives that used to pass may fail.
  - `zimcheck -F` accepts `favicon.png` and the `I` namespace.
  - `zimcheck -U` resolves `.`, `..` and empty path segments like upstream, sees
    through one old namespace prefix (`../A/foo`), finds legacy content without
    its prefix, no longer skips long links or links holding `<`, `>` or `://`,
    warns about empty links, and shows links with character references decoded.
    `-X` reports every scheme but `data:`, `//host` links, and entries whose path
    starts with `_`.
  - `zimcheck -0` accepts empty support files (`-/…`) of legacy archives.
  - Messages and JSON entries of `-C`, `-F`, `-L`, `-M`, `-P` and `-R` match, and
    duplicates are paired with the copy stored first.
  - `zimdump list` with `--idx` or `--url` always prints details; `info` always
    prints a favicon line; `--ns=A` means content on modern archives in every
    subcommand; a missing entry prints `Entry not found` and exits with 255
    instead of 2, `show` without a selector with 2 instead of 1. `--idx` and the
    listed numbers count archive-wide on every archive, also with `--ns`.
  - `zimdump dump` points redirects at the end of the chain by the shortest path
    and writes a symbolic link, not an HTML stub, when the target is not a page:
    an HTML file in place of an image broke the pages that use it. Stubs leave
    `!`, `'`, `(`, `)` and `*` in the link unescaped.
  - `zimsplit --prefix` is used as given; `.zim` is no longer added.
- `cffi` (breaking): the constants in `zimru.h` now start with `ZIMRU_`, such as
  `ZIMRU_MAGIC`, `ZIMRU_NO_MAIN_PAGE` and `ZIMRU_NS_METADATA`, so they no longer
  clash with macros of other headers. C and C++ callers must rename them; the
  values, the functions and the Rust constants are unchanged.
- C ABI: `zimru_error_code_t_InvalidArgument` (16) reports NULL or unusable
  arguments, duplicate paths and writer calls out of order. These previously
  reported `EntryNotFound` or `Io`.
- `writer`: `set_compression`, `set_compression_level` and
  `set_cluster_size_target` panic after `start_writing`, like the other
  settings it fixes, instead of doing nothing; the C ABI returns an error.
  `set_uuid` now takes effect until the archive is finished.
- `writer`: `write_to(path)` after `start_writing(other)` is an error; it used
  to ignore `path` and report success. A call after a failed build reports the
  original failure. A relative output path is resolved when writing starts,
  so changing the working directory during a build has no effect.
- `zimrecreate`: reads source content grouped by cluster.
- `zimdump dump`: deterministic shallow-wins collision policy.
- `README` and inline code docs refreshed to match the current writer/tooling.
- `zimsplit`: parts are always cluster aligned; `--size` is a hard maximum
  and the split is planned (and rejected) before any output is created.
  `--force` only permits an indivisible region larger than `--size`; it
  never byte-splits a cluster or overwrites an existing file. Only
  `aa`..`zz` (676) parts are emitted.
  The suffix unit tests were replaced by CLI regressions
  (`tests/archive_cli_preservation.rs`); `zimsplit` no longer builds a
  test harness.
- `zimrecreate`: writes into an exclusively created temp directory beside
  the destination and renames on success; the source and any existing
  destination survive every failure. On non-Unix platforms an existing
  destination is refused (no portable file identity to prove it is not
  the source).
- `zimdump dump`: extraction is descriptor-relative (`openat` +
  `O_NOFOLLOW`, exclusive temp file, `renameat`) on Unix; a pre-existing
  symlink in the output tree can no longer redirect writes. On non-Unix
  platforms `dump` reports `Unsupported`.
- `zimcheck -I`: validates every dirent, the pointer/title/mimetype
  tables, main-page/layout/redirect references (including cycles) and
  every article's cluster/blob reference; content read failures are
  reported (text and JSON) instead of skipped.
- `zimwriterfs`: the output path must lie outside the source tree
  (symlink aliases are resolved); the archive is staged beside the output
  and renamed on success, so an output that hard-links a source file no
  longer truncates the source.
- `reader`: title iteration on archives with a v1 title listing yields the
  front-article subset even when full header/v0 tables coexist; ordinary
  title lookup still finds excluded entries.
- `writer`: item size hints from the C ABI (`zimru_creator_*_size_hint`)
  are nonbinding; the Rust `Some(size)` API is exact and rejects short or
  overrun bodies recoverably.

### Changed (performance)
- `zimcheck -I`, also as part of `-A`: computes the MD5 while clusters are
  decoded and reads the directory fewer times. With 4 threads it takes about
  40% less time than before on a warm cache; with one, as long as before.
- Zstandard decoding is about 40% faster: sequences are decoded in batches and
  executed in a loop of their own, so that cache misses of several matches
  overlap. Frames below about 500 bytes take 0.2 microseconds longer.
- The archive checksum is computed about 30% faster by the crate's own MD5
  (`src/md5.rs`), which replaces the `md5` dependency.
- `zimcheck -A`: checks whether a page is valid UTF-8 before converting it.
  With the two changes above, `-I` takes about 20% less time and `-A` 20% less
  on one thread.
- `writer`: dropping an unfinished `Creator` (and `zimru_creator_free`)
  discards queued clusters instead of compressing them first.
- `zimru_item_read_at` decodes a compressed cluster once per call when the
  cluster cache cannot hold it, not once per 64 KiB.
- `cluster`: Zstandard frames made of many tiny blocks no longer zero-fill up
  to 128 KiB per block, so such a cluster cannot cost far more CPU than its
  size suggests.
- `reader`: article and media counts read two fields per entry, so they no
  longer fail on a content record with unreadable strings. A missing title is
  looked for only within its namespace. Neither occupies the page slots
  reserved for lookups.
- `Archive::blob_direct_access` (and the C ABI's `zimru_item_direct_access`
  / `zimru_item_warmup`) answers from the on-disk offset table instead of
  decoding and caching the whole cluster — warming a multi-GB uncompressed
  Xapian-index cluster no longer copies it into RAM.
- `zimrecreate`: pass 1 keeps a compact `(cluster, blob, url_index)` per
  entry instead of three owned Strings, bounding peak RSS on multi-million-
  entry archives; the built Xapian indexes are streamed into the writer in
  bounded chunks instead of being slurped whole (also in `zimwriterfs`).
- `zimdump analyze --by-item`: per-blob sizes are retained from the first
  cluster pass, eliminating per-blob cluster re-decodes; `--idx` lookups
  use the O(log n) namespace range instead of a linear scan.
- Reader/tooling allocation churn: dirent parsing no longer allocates a
  second url copy for empty-title entries; `check_dirent_order` /
  `check_title_index` borrow keys from the mmap; `zimcheck`'s content scan
  stops cloning dirents and mimetype strings; `zimwriterfs` builds its
  mime table once and finds `<title>` without lowercasing whole bodies;
  the writer's non-`Single` bucket strategies reuse a scratch key buffer;
  cffi metadata key enumeration is cached (was O(k·n) full-archive scans)
  and the metadata count is O(log n).

### Fixed
- `zimdump list --details` reads the sizes of a cluster once, not once per item
  in it, and `zimcheck -U` looks links up in memory. `zimcheck` no longer keeps
  a record of every article without findings. On an archive of 3.1 GB with
  743,000 entries and with 4 cores, the listing went from 21 minutes to 5 seconds
  and `-U` from 190 to 21 seconds; `-U` needs less than a third of the memory.
- `reader`: redirect chains of more than 16 hops are followed, up to 1024.
- `zimdump dump`: one redirect to a missing entry no longer stops the export, and
  entries with file names of more than 255 bytes are saved under a shortened name
  instead of being left out. An unwritable stderr no longer stops it either.
- `zimwriterfs`: `.vtt` subtitles are stored as `text/vtt`, not `text/plain`.
- `zimrecreate`: a title with a line break or another control character, which
  the official `zimwriterfs` writes, no longer makes it refuse the archive.
- `reader`: namespace ranges and counts include entries in namespace byte
  `0xFF`.
- C ABI: an I/O error while listing metadata keys is no longer remembered as
  "no keys" for the life of the handle. Header comments no longer tell callers
  to delete the destination after a failed `zimru_creator_write_to`; that would
  remove the previous archive.
- Legacy archives: `zimcheck`, `zimdump` and `zimbench` cover every content
  namespace. `zimdump` lists and exports namespace-qualified paths, so `A/x`
  and `I/x` no longer collide and links between exported files work. `zimru
  get` falls back to the plain path when there is no such namespace entry, which
  finds the `A/Home` paths that `zimrecreate` writes into modern archives.
- `zimcheck`: decodes character references in links, checks pages that are not
  UTF-8, ignores script text, and reports links above the root and redirects
  to missing entries. Every error appears in the `-J` output. `-L` takes linear
  time on long redirect chains.
- `zimdump dump`: `foo/` or `/foo` beside `foo` goes to `_exceptions/` instead of
  stopping the export, and an unreadable cluster costs only its own entries.
- `zimwriterfs`: sniffs the type of files with an unknown extension (`St.
  Louis`), decodes character references in titles, bounds the bytes read ahead
  (`--max-memory` lowers the bound), and rejects a missing `--welcome` page and
  file names that are not UTF-8 before packing.
- `zimwriterfs` / `zimrecreate`: only HTML entries and redirects to them enter
  the title index. `zimrecreate` keeps metadata stored as a redirect.
  Compression levels outside the documented range (zstd 0 to 22, xz 0 to 9) are
  usage errors.
- `zimru` / `zimbench`: exit quietly when the reader closes the pipe. All tools
  report malformed, surplus or non-UTF-8 arguments with exit code 2.
- `bench/parity.sh` builds before it looks for the binaries;
  `creation-bench.sh` ignores scores when it compares search results.
- `bench/content-verify.sh`: accepts the two row shapes `zim-manifest` writes;
  it rejected the manifest of every archive with entries.
- `zimdump` / `zimwriterfs`: dump collisions and symlink round-trip; `dump` is
  now cluster-parallel.
- `writer`: dropped redundant finalize I/O and corrected temp-file placement.
- `zimrecreate`: legacy (v5 namespace) archives are namespace-normalized so
  their content is recreated instead of silently dropped; metadata keeps its
  original mimetype (PNG favicons were being re-labelled text/plain);
  a redirect whose target lies outside the content namespace fails the
  build with an explicit error instead of being silently rewritten to a
  dangling `C/` path.
- `writer`: the auto-generated `M/Counter` now counts still-pending bucket
  entries (it was empty on small archives and undercounted every build's
  tail) and counts only `C`-namespace articles, matching libzim; a
  caller-supplied `M/Counter` suppresses the auto-generated one even while
  it sits in an un-flushed bucket (previously the output could carry two
  `(M, Counter)` dirents); `finish_writing` refuses to finalize with a
  chunked item still in flight; interning more than 65,532 distinct
  mimetypes errors explicitly instead of silently wrapping.
- `zimcheck -I`: cluster validation actually decodes every cluster (the
  old `touch_cluster` was a no-op, letting corrupt payloads Pass on
  checksum-less archives).
- C ABI: `zimru_archive_metadata` returns binary metadata verbatim
  (interior NUL bytes were replaced with spaces while the reported length
  kept lying); the per-archive intern store no longer grows unboundedly on
  long-lived handles.
- `zimru`/`_index_helper` subprocess handling: child stderr is drained
  concurrently (deadlock), writes stop when the child exits early, and
  children + temp dirs are cleaned up on early error returns.
- `zimbench`: `-d 0` no longer panics with a divide-by-zero; random URLs
  are now sampled distinctly (partial Fisher–Yates) as documented.
- `zimsplit`: overflowing `--size` suffixes are rejected instead of
  silently wrapping.
- `raw`: offset arithmetic in the binary readers uses `checked_add`, so a
  crafted field near `usize::MAX` returns `Error::Truncated` instead of a
  debug-build panic.
- Tests: the streaming-encode smoke test now actually exercises the
  streaming path (it silently took the buffered path before); cffi smoke
  tests resolve the dylib for the current build profile instead of
  hard-coding `target/release`; bench harnesses abort when the build
  fails instead of misreporting DIFF/FAIL rows.
- `reader`: ZIM 6.0 archives are treated as legacy (`-/`, `A/`, `I/`
  namespaces) — the new-namespace boundary is 6.1, not 6.0; qualified
  legacy paths resolve; `checksum()` on a header claiming `u64::MAX`
  returns a clean error instead of overflowing; pointer-table bounds are
  checked before allocation; cluster offsets must be aligned, monotonic,
  and inside the payload; oversized zstd size declarations stream instead
  of pre-allocating.
- `reader`: the structural title check validates every present table
  (header, v0, v1) independently for sortedness, uniqueness, bounds and
  v1 `C`-namespace membership.
- `writer`: uncompressed article title listings (`X/listing/titleOrdered/v1`)
  carry the final URL indices and are always stored raw, as are all `X`
  items; directory/MIME strings with control characters or embedded NULs
  are rejected; a recoverable error before finalization starts (e.g. C ABI
  `finish_writing` before `start_writing`) leaves the buffered work
  intact; duplicate metadata is a recoverable
  error; the encode queue is bounded by actual retained bytes (Mutex +
  Condvar byte budget), not item count.
- `zimrecreate`: legacy 5.0/6.0 archives keep namespace-qualified content
  paths (`C/A/…`, `C/I/…`, `C/-/…`) so in-body links stay valid; main page,
  redirect targets and colliding paths map consistently.
- `zimdump dump --redirect`: HTML redirects compute depth from the actual
  fallback destination, percent-encode the URL and escape HTML.
- `zimwriterfs`: symlink chains are resolved once; dangling, cyclic,
  outside-tree and skipped-target chains are skipped consistently; MIME
  sniffing precedes HTML-vs-streaming routing, so large extensionless HTML
  is title-extracted and indexed while media stays chunked even under
  `--inflateHtml`; temp dirs are created exclusively and never remove
  pre-existing paths.
- Bench harnesses: `recreate-suite.sh` no longer reports MATCH on two
  empty `--quiet` digests; `content-verify.sh` rejects failed or truncated
  manifests (row count is cross-checked against `zimdump info`) and
  handles an empty archive explicitly; `parity.sh` compares exit status
  and normalized stderr as well as stdout, fails on missing executables
  and crashes (exit > 1), and no longer discards redundant-data findings;
  `creation-bench.sh` / `recreate-bench.sh` / `toolset-bench.sh` distinguish
  checker crashes and incomplete reports from findings and exit non-zero.
- Tests: cffi, zimdump analyze, zimwriterfs and CLI preservation suites use
  the Cargo-built binaries/dylib (`CARGO_BIN_EXE_*` / deps dir) and fail
  instead of silently skipping when a compiler or artifact is missing.
- C ABI: the Rust error enum is `zimru_error_code_t` (C spelling
  `zimru_error_code_t_<Variant>`); `zimru_error_code()` is unchanged.
- `zimwriterfs`: `<title>` text spanning multiple lines is whitespace-
  normalized instead of aborting the build as a control character.
- `zimrecreate`: only `Illustration_NxN@1` maps onto `add_illustration`;
  other scales (`@2`, …) are copied as metadata under their own key
  instead of colliding with the `@1` key. Legacy `Z/` (old Xapian index)
  is no longer re-packed as content; `zimru readall --content-md5` applies
  the same rule.
- `zimwriterfs` / `zimrecreate`: writer validation failures (control
  characters, invalid MIME, duplicate keys) are reported as clean errors
  (exit 1) via the `try_*` API instead of panics.
- `reader`: a title lookup miss against a full-table listing returns
  immediately instead of scanning every dirent.
- `writer`: duplicate-key detection keeps a fixed-size digest per entry
  rather than a second copy of every path.
- `cluster`: the xz decoder's memory limit is tied to the cluster cap, so
  a tiny cluster declaring a multi-GiB LZMA dictionary is rejected before
  allocation.
- `zimdump dump`: a `--dir` that is itself a symlink (e.g. macOS `/tmp`)
  is canonicalized once and accepted; archive-controlled components below
  it remain `O_NOFOLLOW`.
- Bench harnesses: commands are argv vectors / `printf %q`-escaped, and
  scratch directories default to `mktemp -d`, except that
  `cache_aware_compare.sh` keeps its patched tools in `SHIM_BINS_DIR`.
- `zimdump dump`: without `--ns`, modern archives dump only the `C`
  namespace (as `list`/`info` already did and as upstream 3.8.0 does), so
  `M/Title` no longer flattens onto `C/Title`; legacy archives still dump
  every namespace. `dump_errors.log` is written only when an entry failed.
  Verified on Linux against official zim-tools 3.8.0: dump trees identical
  on all three fixtures.
- `writer`: the auto-generated `M/Counter` folds MIME parameters onto the
  bare media type (`text/html; charset=iso-8859-1` counts as `text/html`),
  matching libzim and zimcheck's Counter grammar; previously such an item
  produced an invalid Counter entry on recreate.
- Known difference: `zimcheck -A` reports every dangling internal link;
  upstream 3.8.0 omits some on certain archives (see README tool table).

[Unreleased]: https://github.com/jasontitus/zimru/compare/main...HEAD
