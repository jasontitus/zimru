#![forbid(unsafe_code)]
//! `zimrecreate` — CLI parity with kiwix `zim-tools`' `zimrecreate`.
//!
//! Reads every entry (articles + redirects + metadata + illustrations
//! plus main page redirect) from the source archive and writes a new
//! archive using `zimru::writer::Creator`.
//!
//! ```text
//! Usage (matches upstream):
//!   zimrecreate ORIGIN_FILE OUTPUT_FILE [Options]
//!
//! Options:
//!   -v, --version              print software version
//!   -j, --withoutFTIndex       don't build the fulltext index (title index
//!                              still built)
//!   --without-indexes          build neither index (when omitted, indexes are
//!                              built via the external `xapianbuilder` helper
//!                              if it is on $PATH)
//!   --xapianbuilder-path P     override the $PATH lookup of that helper
//!   -J, --threads <number>     encode worker pool size (default: one per CPU)
//!   --compression none|zstd|xz choose cluster compression (default zstd)
//!   --compression-level N      compression level (zstd: 0..=22, xz: 0..=9)
//!   --cluster-size BYTES       cluster size target (default 2MiB)
//!   --cluster-by STRATEGY      single|mime|extension|path (default single)
//! ```

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use zimru::writer::{ClusterStrategy, Creator, Item};
use zimru::{Archive, Compression, Dirent, Entry};

#[path = "_index_helper.rs"]
mod index_helper;
use index_helper::IndexHelper;

#[path = "_args.rs"]
mod args;
#[path = "_compression_level.rs"]
mod compression_level;
#[path = "_namespaces.rs"]
mod namespaces;

const VERSION: &str = "zimrecreate (zimru) 0.1.0";

fn main() -> ExitCode {
    let args = match args::utf8_args("zimrecreate") {
        Ok(args) => args,
        Err(code) => return code,
    };
    let mut src: Option<String> = None;
    let mut dst: Option<String> = None;
    let mut compression = Compression::Zstd;
    let mut compression_level: Option<i32> = None;
    let mut cluster_target: Option<usize> = None;
    let mut cluster_strategy: ClusterStrategy = ClusterStrategy::Single;
    let mut without_ft_index = false;
    // zimru extension: upstream has no flag for "no indexes at all", since
    // its -j keeps the title index.
    let mut without_indexes = false;
    let mut xapianbuilder_path: Option<PathBuf> = None;

    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        let (flag, inline) = if let Some(eq) = a.find('=').filter(|_| a.starts_with('-')) {
            (&a[..eq], Some(&a[eq + 1..]))
        } else {
            (a.as_str(), None)
        };
        let next_val = |inline: Option<&str>, i: &mut usize| -> Result<String, ExitCode> {
            if let Some(v) = inline {
                return Ok(v.to_string());
            }
            *i += 1;
            match args.get(*i) {
                Some(v) => Ok(v.clone()),
                None => {
                    eprintln!("zimrecreate: option `{flag}` requires a value");
                    Err(ExitCode::from(2))
                }
            }
        };
        match flag {
            "-v" | "--version" => {
                println!("{VERSION}");
                return ExitCode::SUCCESS;
            }
            "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "-j" | "--withoutFTIndex" => without_ft_index = true,
            "--without-indexes" => without_indexes = true,
            "--xapianbuilder-path" => match next_val(inline, &mut i) {
                Ok(val) => xapianbuilder_path = Some(PathBuf::from(val)),
                Err(code) => return code,
            },
            "-J" | "--threads" => {
                let raw = match next_val(inline, &mut i) {
                    Ok(val) => val,
                    Err(code) => return code,
                };
                match raw.parse::<usize>().ok().filter(|&n| n >= 1) {
                    Some(n) => {
                        // Sizes the writer's encode worker pool (and the
                        // cluster-grouped source reads). Ignore failure —
                        // it just means a pool was already initialised.
                        let _ = rayon::ThreadPoolBuilder::new()
                            .num_threads(n)
                            .build_global();
                    }
                    None => {
                        eprintln!(
                            "zimrecreate: `{flag}` requires a positive thread count; got `{raw}`"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--compression" => {
                let raw = match next_val(inline, &mut i) {
                    Ok(val) => val,
                    Err(code) => return code,
                };
                match raw.as_str() {
                    "none" => compression = Compression::None,
                    "zstd" => compression = Compression::Zstd,
                    "xz" => compression = Compression::Xz,
                    other => {
                        eprintln!("zimrecreate: unknown --compression `{other}`");
                        return ExitCode::from(2);
                    }
                }
            }
            "--compression-level" => {
                let raw = match next_val(inline, &mut i) {
                    Ok(val) => val,
                    Err(code) => return code,
                };
                match raw.parse::<i32>() {
                    Ok(n) => compression_level = Some(n),
                    Err(_) => {
                        eprintln!(
                            "zimrecreate: --compression-level requires an integer; got `{raw}`"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--cluster-size" => {
                let raw = match next_val(inline, &mut i) {
                    Ok(val) => val,
                    Err(code) => return code,
                };
                match raw.parse::<usize>().ok().filter(|&n| n >= 1) {
                    Some(n) => cluster_target = Some(n),
                    None => {
                        eprintln!(
                            "zimrecreate: --cluster-size requires a positive byte size; got `{raw}`"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--cluster-by" => {
                let raw = match next_val(inline, &mut i) {
                    Ok(val) => val,
                    Err(code) => return code,
                };
                cluster_strategy = match raw.as_str() {
                    "single" | "" => ClusterStrategy::Single,
                    "mime" => ClusterStrategy::ByMime,
                    "extension" | "ext" => ClusterStrategy::ByExtension,
                    "path" | "path-segment" => ClusterStrategy::ByFirstPathSegment,
                    other => {
                        eprintln!(
                            "zimrecreate: --cluster-by must be one of single|mime|extension|path; got `{other}`"
                        );
                        return ExitCode::from(2);
                    }
                };
            }
            other if other.starts_with('-') => {
                eprintln!("zimrecreate: unknown option `{other}`");
                return ExitCode::from(2);
            }
            _ => {
                if src.is_none() {
                    src = Some(a.to_string());
                } else if dst.is_none() {
                    dst = Some(a.to_string());
                } else {
                    eprintln!("zimrecreate: unexpected positional argument `{a}`");
                    return ExitCode::from(2);
                }
            }
        }
        i += 1;
    }

    // After the loop: the valid range depends on `--compression`.
    if let Some(level) = compression_level {
        if let Err(e) = compression_level::validate(compression, level) {
            eprintln!("zimrecreate: {e}");
            return ExitCode::from(2);
        }
    }

    let (src, dst) = match (src, dst) {
        (Some(s), Some(d)) => (s, d),
        _ => {
            print_help();
            return ExitCode::from(2);
        }
    };

    match run(
        &src,
        &dst,
        compression,
        compression_level,
        cluster_target,
        cluster_strategy,
        without_ft_index,
        without_indexes,
        xapianbuilder_path.as_deref(),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("zimrecreate: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print_help() {
    println!(
        "\nzimrecreate recreates a ZIM file from an existing ZIM.\n\nUsage: zimrecreate ORIGIN_FILE OUTPUT_FILE [Options]\nOptions:\n\t-v, --version              print software version\n\t-j, --withoutFTIndex       skip the fulltext index (title index still built)\n\t--without-indexes          skip both the fulltext and title indexes\n\t-J, --threads <number>     encode worker pool size (default: one per CPU)\n\t--compression C            one of: none | zstd | xz  (default zstd)\n\t--compression-level N      compression level (zstd: 0..=22, xz: 0..=9)\n\t--cluster-size BYTES       cluster size target (default 2097152)\n\t--cluster-by S             how items share clusters: single | mime | extension | path  (default single)\n\t--xapianbuilder-path P     override $PATH lookup of the xapianbuilder helper\n"
    );
}

#[allow(clippy::too_many_arguments)]
fn run(
    src: &str,
    dst: &str,
    compression: Compression,
    compression_level: Option<i32>,
    cluster_target: Option<usize>,
    cluster_strategy: ClusterStrategy,
    without_ft_index: bool,
    without_indexes: bool,
    xapianbuilder_path: Option<&std::path::Path>,
) -> Result<(), zimru::Error> {
    ensure_distinct_output(Path::new(src), Path::new(dst))?;
    let source = Archive::open(src)?;
    // Keep all intermediate files beside the destination, but inside a
    // directory exclusively created by this invocation. Only a completed
    // archive is published; failures never truncate the source or destination.
    let output_tmp = make_output_tmp_dir(Path::new(dst))?;
    let _output_cleanup = index_helper::TmpDirCleanup(output_tmp.clone());
    let output_path = output_tmp.join("archive.zim");
    // We're about to walk every entry + every cluster end-to-end,
    // so hint the kernel to prefetch sequentially.
    source.advise_sequential_scan();
    let mut creator = Creator::new();
    creator.set_compression(compression);
    if let Some(level) = compression_level {
        creator.set_compression_level(level);
    }
    creator.set_uuid(source.uuid()); // preserve UUID so tooling can spot the relationship
    if let Some(n) = cluster_target {
        creator.set_cluster_size_target(n);
    }
    creator.set_cluster_strategy(cluster_strategy);

    // Forward the main path (if any).
    if source.has_main_entry() {
        let main = source.main_entry()?.resolve()?;
        let path = content_path(&source, &main)?.ok_or_else(|| {
            zimru::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "main entry is outside the content namespace",
            ))
        })?;
        creator.try_set_main_path(&path)?;
    }

    // Switch to streaming mode — bodies bin-pack into clusters and
    // stream-encode-write as we iterate the source. Peak RSS becomes
    // O(cluster_size_target × bucket_count) instead of O(total content).
    creator.start_writing(&output_path)?;

    // Pull the source's M/Language metadata so we can pass it to
    // xapianbuilder. Empty (the helper will skip stemming if so).
    let language = read_metadata_string(&source, "Language").unwrap_or_default();
    let index_tmp = output_tmp.join("indexes");
    std::fs::create_dir(&index_tmp)?;
    // `-j` matches upstream: it drops the fulltext index only. The title
    // index still gets built, because that is what upstream's `-j` output
    // contains and what kiwix's suggestion box reads.
    let mut indexer = if without_indexes {
        IndexHelper::disabled()
    } else {
        IndexHelper::spawn(
            &language,
            &index_tmp,
            xapianbuilder_path,
            false,
            !without_ft_index,
            true,
        )?
    };

    // Iterate every entry, partition by kind. We skip:
    //   W/mainPage         — added automatically via set_main_path above
    //   X/*                — search indexes we don't rebuild (matches --withoutFTIndex)
    //   M/Counter          — auto-regenerated by zimru's writer from the
    //                        rebuilt mime histogram; the source's value
    //                        would be stale after re-encode.
    //   M/Scraper          — let zimru stamp its own scraper string
    //                        (the recreate isn't libzim's output).
    let ml = source.mime_list();
    let mut seen_metadata = std::collections::HashSet::new();

    // A legacy URL includes its namespace. Retaining that prefix inside
    // modern C preserves relative links (A/home -> ../I/icon), and avoids
    // collisions between A/foo, I/foo and auxiliary B/U/V/W entries.

    // Pass 1 — dirents only (no cluster decompression): redirects and
    // small M-namespace entries are handled immediately; content
    // articles are collected as compact (cluster, blob, url_index)
    // triples for the cluster-grouped content pass below. Keeping the
    // path/title/mime Strings here instead would hold ~150–200 B per
    // entry for the whole archive (gigabytes on a 10M-entry Wikipedia),
    // undermining the streaming writer's bounded-RSS design; pass 2
    // re-resolves them from cached archive pages with one cheap dirent parse each.
    struct PendingContent {
        cluster: u32,
        blob: u32,
        url_index: u32,
    }
    let mut pending: Vec<PendingContent> = Vec::new();
    for entry in source.iter_by_path() {
        let entry = entry?;
        let path = entry.path();

        if entry.namespace() == b'M' {
            if path == "Counter" || path == "Scraper" {
                continue;
            }
            check_path(&entry)?;
            // M-namespace entries are few and tiny; fetch them directly.
            // One that redirects (an illustration stored as content, say)
            // becomes an item of its own, as upstream does too. Strip the
            // special illustration path back into add_illustration where
            // possible so the output is canonically shaped; everything
            // else keeps its original mimetype (favicons are binary —
            // recording them as text/plain would corrupt them for
            // downstream readers).
            let item = entry.get_item(true).map_err(|e| {
                zimru::Error::Io(std::io::Error::other(format!("metadata M/{path}: {e}")))
            })?;
            let data = item.bytes()?;
            if let Some(side) = parse_illustration_path(path) {
                creator.try_add_illustration(side, data)?;
            } else if seen_metadata.insert(path.to_string()) {
                creator.try_add_metadata_with_mimetype(path, item.mimetype(), data)?;
            }
            continue;
        }
        // What remains outside the content namespaces (`X/*`, and
        // `W/mainPage` on modern archives) is regenerated by the writer.
        let Some(path) = content_path(&source, &entry)? else {
            continue;
        };

        match entry.dirent() {
            Dirent::Redirect(r) => {
                // Look up the target's path so we can add it via the
                // public redirection API. `add_redirection` targets the
                // content namespace — a redirect whose target lives
                // elsewhere would be rewritten as C/<path>, never resolve,
                // and fail the build at finish_writing. Reject rather than
                // lose it.
                let target = source.entry_by_url_index(r.redirect_index)?;
                let target_path = content_path(&source, &target)?.ok_or_else(|| {
                    zimru::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("redirect {path} targets an entry outside the content namespace"),
                    ))
                })?;
                let title = clean_title(&entry);
                creator.try_add_redirection(path.clone(), &*title, target_path.clone())?;
                // Only redirects to front articles are indexed; those
                // pointing at assets would pollute the suggestion index.
                if indexer.is_active() && target.get_item(true)?.mimetype().starts_with("text/html")
                {
                    indexer.feed_redirect(&path, &title, &target_path);
                }
            }
            Dirent::Article(a) => pending.push(PendingContent {
                cluster: a.cluster,
                blob: a.blob,
                url_index: entry.index(),
            }),
        }
    }

    // Stamp M/Scraper. We skipped the source's value above because the
    // recreate isn't the original tool's output, but dropping it entirely
    // loses provenance and leaves the archive a metadata key short of both
    // the source and libzim's zimrecreate. Preserve the original value and
    // record that zimru repackaged it.
    let scraper = match read_metadata_string(&source, "Scraper") {
        Some(orig) if !orig.is_empty() => format!("{orig}; recreated by {VERSION}"),
        _ => VERSION.to_string(),
    };
    creator.try_add_metadata("Scraper", scraper)?;

    // Pass 2 — content, grouped by source cluster so each cluster is
    // decompressed exactly once. Iterating in URL order instead visits
    // clusters near-randomly (scrapers pack clusters in crawl order,
    // not URL order) and thrashes the cluster LRU into re-decoding the
    // same clusters dozens of times — on a 1.1 GB Wikipedia archive
    // that was >5 minutes of redundant zstd work. `cluster_uncached`
    // bypasses the shared cache, keeping memory at one decoded cluster.
    pending.sort_unstable_by_key(|p| (p.cluster, p.blob));
    let mut i = 0;
    while i < pending.len() {
        let cidx = pending[i].cluster;
        let cluster = source.cluster_uncached(cidx)?;
        // Preserve the source cluster's compression choice: items the
        // original writer left uncompressed (already-compressed media
        // — JPEG, WebM, fonts …) stay uncompressed. Recompressing them
        // costs the bulk of high-level zstd encode time for a ~2% size
        // gain, and upstream zimrecreate keeps them raw too.
        let keep_raw = cluster.compression() == Compression::None;
        while i < pending.len() && pending[i].cluster == cidx {
            let p = &pending[i];
            // Re-resolve path/title/mime from the source dirent — one
            // cached directory parse per item, in exchange for not
            // holding those Strings for the whole archive during pass 1.
            let entry = source.entry_by_url_index(p.url_index)?;
            let Dirent::Article(a) = entry.dirent() else {
                i += 1;
                continue;
            };
            let path = content_path(&source, &entry)?
                .expect("pending entries belong to the content namespace");
            let title = clean_title(&entry);
            let mime = ml.get(a.mimetype).unwrap_or("application/octet-stream");
            // The blob copy here is a known extra memcpy: the bytes
            // already live in the decoded cluster payload, but `Item`
            // owns its body, so threading a borrowed slice through the
            // writer would be a lifetime refactor of Item/Bucket/encode.
            let data = cluster.blob(p.blob)?.to_vec();
            indexer.feed_item(&path, &title, mime, &data, &language);
            let mut item = Item::new(path, title, mime.to_string(), data);
            if keep_raw {
                item = item.with_compress(false);
            }
            creator.try_add_item(item)?;
            i += 1;
        }
    }
    drop(pending);

    // Drain the helper, stream output blobs in as X/* items (the
    // fulltext DB can be multi-GB — never buffer it whole). A failure
    // mid-stream leaves the writer with an in-flight chunked item, so
    // it must abort the build — continuing would finalize a corrupt
    // archive while exiting 0.
    let blobs = indexer.finish(false)?;
    for blob in blobs {
        blob.add_to(&mut creator)?;
    }

    creator.finish_writing()?;
    ensure_distinct_output(Path::new(src), Path::new(dst))?;
    std::fs::rename(&output_path, dst)?;
    #[cfg(unix)]
    {
        let parent = Path::new(dst)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn read_metadata_string(archive: &Archive, name: &str) -> Option<String> {
    let bytes = archive.get_metadata(name).ok()?;
    String::from_utf8(bytes).ok()
}

/// Where a source entry lives in the output's `C` namespace, or `None` when
/// it is not user content.
fn content_path(source: &Archive, entry: &Entry) -> Result<Option<String>, zimru::Error> {
    if !namespaces::is_content(source, entry.namespace()) {
        return Ok(None);
    }
    check_path(entry)?;
    Ok(Some(namespaces::entry_path(source, entry)))
}

/// Refuse a path the writer cannot store. Unlike a title it must not be
/// cleaned, since links refer to it; the writer would refuse it as well, but
/// without saying which entry it belongs to.
fn check_path(entry: &Entry) -> Result<(), zimru::Error> {
    if entry.path().contains(char::is_control) {
        let name = format!("{}/{}", char::from(entry.namespace()), entry.path());
        return Err(zimru::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("path of entry {name:?} contains a control character"),
        )));
    }
    Ok(())
}

/// The title of `entry` in a form the writer accepts. Other writers store
/// titles with line breaks and the like; those are cleaned as `zimwriterfs`
/// cleans a `<title>`: white space collapses to single spaces, other control
/// characters are dropped. If nothing is left, the path stands in, as it does
/// for an empty title. Any other title is passed on untouched.
fn clean_title(entry: &Entry) -> Cow<'_, str> {
    let title = entry.title();
    if !title.contains(char::is_control) {
        return Cow::Borrowed(title);
    }
    let printable = title.replace(|c: char| c.is_control() && !c.is_whitespace(), "");
    let title = printable.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        Cow::Borrowed(entry.path())
    } else {
        Cow::Owned(title)
    }
}

fn ensure_distinct_output(source: &Path, destination: &Path) -> Result<(), zimru::Error> {
    let source_metadata = std::fs::metadata(source)?;
    let destination_metadata = match std::fs::symlink_metadata(destination) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if destination_metadata.is_dir() {
        return Err(zimru::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("destination {} is a directory", destination.display()),
        )));
    }
    if !destination_metadata.file_type().is_file() {
        return Err(zimru::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "destination {} must be a regular file, not a symlink or special file",
                destination.display()
            ),
        )));
    }
    #[cfg(unix)]
    let aliases = {
        use std::os::unix::fs::MetadataExt;
        source_metadata.dev() == destination_metadata.dev()
            && source_metadata.ino() == destination_metadata.ino()
    };
    // Without a portable file-identity API, refuse existing destinations
    // conservatively rather than risk replacing an alias of the input.
    #[cfg(not(unix))]
    let aliases = {
        let _ = (source_metadata, destination_metadata);
        true
    };
    if aliases {
        return Err(zimru::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "source and destination must be distinct files",
        )));
    }
    Ok(())
}

fn make_output_tmp_dir(destination: &Path) -> Result<PathBuf, zimru::Error> {
    let parent = destination.parent().unwrap_or(Path::new("."));
    let pid = std::process::id();
    for sequence in 0u64.. {
        let dir = parent.join(format!(".zimrecreate-{pid}-{sequence}"));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    unreachable!("temporary directory sequence exhausted")
}

fn parse_illustration_path(path: &str) -> Option<u32> {
    // Only "Illustration_NxN@1" maps onto `add_illustration` (whose key is
    // always `@1`); other scales are copied verbatim as metadata so they
    // neither collide with the @1 key nor get silently dropped.
    let rest = path.strip_prefix("Illustration_")?;
    let dims = rest.strip_suffix("@1")?;
    let (w, h) = dims.split_once('x')?;
    let w: u32 = w.parse().ok()?;
    let h: u32 = h.parse().ok()?;
    if w == h {
        Some(w)
    } else {
        None
    }
}
