#![forbid(unsafe_code)]
//! `zimwriterfs` — CLI parity with kiwix `zim-tools`' `zimwriterfs`.
//!
//! Packs every file under HTML_DIRECTORY into a single ZIM file. The main
//! page comes from `--welcome`, the illustration from `--illustration`,
//! and standard metadata (Title, Description, Creator, Publisher,
//! Language, Name, …) from individual flags. Mimetype is inferred from
//! the file extension, or from the content when that is not a known one.
//!
//! Usage matches upstream:
//!   zimwriterfs --welcome=index.html --illustration=icon48.png \
//!               --language=eng --title="My ZIM" --description="..." \
//!               --creator=Me --publisher=Kiwix --name=myzim \
//!               HTML_DIR OUT.zim

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use zimru::writer::{Creator, Item};
use zimru::Compression;

#[path = "_gzip_html.rs"]
mod gzip_html;
use gzip_html::inflate_gzip;

#[path = "_index_helper.rs"]
mod index_helper;
use index_helper::IndexHelper;

#[path = "_args.rs"]
mod args;
#[path = "_compression_level.rs"]
mod compression_level;
#[path = "_html.rs"]
mod html;

const VERSION: &str = "zimwriterfs (zimru) 0.1.0";
const COMPRESSION: Compression = Compression::Zstd;

#[derive(Default, Debug)]
struct Opts {
    welcome: Option<String>,
    illustration: Option<PathBuf>,
    language: Option<String>,
    name: Option<String>,
    title: Option<String>,
    description: Option<String>,
    creator: Option<String>,
    publisher: Option<String>,

    long_description: Option<String>,
    cluster_size_kb: Option<usize>,
    compression_level: Option<i32>,
    threads: Option<usize>,
    inflate_html: bool,
    redirects_file: Option<PathBuf>,
    without_ft_index: bool,
    /// zimru extension: drop the title index too. Upstream has no equivalent
    /// flag — its `-j` keeps the title index — so this is spelled out rather
    /// than folded into `-j`.
    without_indexes: bool,
    /// Optional explicit path to the xapianbuilder helper binary. If
    /// unset we look at $XAPIANBUILDER, then $PATH. A path given either
    /// way must exist; not finding the helper on $PATH is non-fatal, and
    /// the ZIM is built without search indexes.
    xapianbuilder_path: Option<PathBuf>,
    tags: Option<String>,
    source: Option<String>,
    flavour: Option<String>,
    scraper: Option<String>,
    skip_libmagic: bool,
    verbose: bool,
    /// Cluster routing strategy: "single" (default), "mime",
    /// "extension", or "path".
    cluster_by: Option<zimru::writer::ClusterStrategy>,
    /// Soft cap (MiB) on the bytes queued for compression, and separately
    /// on the input files read ahead in one batch. Zero (the default)
    /// means "saturate cores", trading higher peak RSS for higher CPU
    /// utilisation. A single larger file is still processed whole.
    max_memory_mb: Option<usize>,

    html_dir: Option<PathBuf>,
    zim_file: Option<PathBuf>,
}

fn main() -> ExitCode {
    let args = match args::utf8_args("zimwriterfs") {
        Ok(args) => args,
        Err(code) => return code,
    };
    let mut o = Opts::default();
    let mut i = 1;
    let mut positional = Vec::<String>::new();

    while i < args.len() {
        let a = &args[i];
        let (flag, inline) = split_flag(a);
        let next_val = |inline: Option<&str>, i: &mut usize| -> Result<String, ExitCode> {
            if let Some(v) = inline {
                return Ok(v.to_string());
            }
            *i += 1;
            match args.get(*i) {
                Some(v) => Ok(v.clone()),
                None => {
                    eprintln!("zimwriterfs: option `{flag}` requires a value");
                    Err(ExitCode::from(2))
                }
            }
        };
        match (flag, inline) {
            ("-h", _) | ("--help", _) => {
                print_help();
                return ExitCode::SUCCESS;
            }
            ("-V", _) | ("--version", _) => {
                println!("{VERSION}");
                return ExitCode::SUCCESS;
            }
            ("-v", _) | ("--verbose", _) => o.verbose = true,
            ("-x", _) | ("--inflateHtml", _) => o.inflate_html = true,
            ("-j", _) | ("--withoutFTIndex", _) => o.without_ft_index = true,
            ("--without-indexes", _) => o.without_indexes = true,
            ("--skip-libmagic-check", _) => o.skip_libmagic = true,
            ("-w", v) | ("--welcome", v) => match next_val(v, &mut i) {
                Ok(val) => o.welcome = Some(val),
                Err(code) => return code,
            },
            ("-I", v) | ("--illustration", v) => match next_val(v, &mut i) {
                Ok(val) => o.illustration = Some(PathBuf::from(val)),
                Err(code) => return code,
            },
            ("-l", v) | ("--language", v) => match next_val(v, &mut i) {
                Ok(val) => o.language = Some(val),
                Err(code) => return code,
            },
            ("-n", v) | ("--name", v) => match next_val(v, &mut i) {
                Ok(val) => o.name = Some(val),
                Err(code) => return code,
            },
            ("-t", v) | ("--title", v) => match next_val(v, &mut i) {
                Ok(val) => o.title = Some(val),
                Err(code) => return code,
            },
            ("-d", v) | ("--description", v) => match next_val(v, &mut i) {
                Ok(val) => o.description = Some(val),
                Err(code) => return code,
            },
            ("-c", v) | ("--creator", v) => match next_val(v, &mut i) {
                Ok(val) => o.creator = Some(val),
                Err(code) => return code,
            },
            ("-p", v) | ("--publisher", v) => match next_val(v, &mut i) {
                Ok(val) => o.publisher = Some(val),
                Err(code) => return code,
            },
            ("-L", v) | ("--longDescription", v) => match next_val(v, &mut i) {
                Ok(val) => o.long_description = Some(val),
                Err(code) => return code,
            },
            ("-m", v) | ("--clusterSize", v) => {
                let raw = match next_val(v, &mut i) {
                    Ok(val) => val,
                    Err(code) => return code,
                };
                match raw
                    .parse::<usize>()
                    .ok()
                    .filter(|&kb| kb >= 1 && kb.checked_mul(1024).is_some())
                {
                    Some(kb) => o.cluster_size_kb = Some(kb),
                    None => {
                        eprintln!("zimwriterfs: `{flag}` requires a positive integer KiB size; got `{raw}`");
                        return ExitCode::from(2);
                    }
                }
            }
            ("--compression-level", v) => {
                let raw = match next_val(v, &mut i) {
                    Ok(val) => val,
                    Err(code) => return code,
                };
                let Ok(level) = raw.parse::<i32>() else {
                    eprintln!("zimwriterfs: `{flag}` requires an integer; got `{raw}`");
                    return ExitCode::from(2);
                };
                if let Err(e) = compression_level::validate(COMPRESSION, level) {
                    eprintln!("zimwriterfs: {e}");
                    return ExitCode::from(2);
                }
                o.compression_level = Some(level);
            }
            ("-J", v) | ("--threads", v) => {
                let raw = match next_val(v, &mut i) {
                    Ok(val) => val,
                    Err(code) => return code,
                };
                match raw.parse::<usize>().ok().filter(|&n| n >= 1) {
                    Some(n) => o.threads = Some(n),
                    None => {
                        eprintln!(
                            "zimwriterfs: `{flag}` requires a positive thread count; got `{raw}`"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            ("-r", v) | ("--redirects", v) => match next_val(v, &mut i) {
                Ok(val) => o.redirects_file = Some(PathBuf::from(val)),
                Err(code) => return code,
            },
            ("-a", v) | ("--tags", v) => match next_val(v, &mut i) {
                Ok(val) => o.tags = Some(val),
                Err(code) => return code,
            },
            ("-e", v) | ("--source", v) => match next_val(v, &mut i) {
                Ok(val) => o.source = Some(val),
                Err(code) => return code,
            },
            ("-o", v) | ("--flavour", v) => match next_val(v, &mut i) {
                Ok(val) => o.flavour = Some(val),
                Err(code) => return code,
            },
            ("-s", v) | ("--scraper", v) => match next_val(v, &mut i) {
                Ok(val) => o.scraper = Some(val),
                Err(code) => return code,
            },
            ("--cluster-by", v) => {
                let raw = match next_val(v, &mut i) {
                    Ok(val) => val,
                    Err(code) => return code,
                };
                let strategy = match raw.as_str() {
                    "single" | "" => zimru::writer::ClusterStrategy::Single,
                    "mime" => zimru::writer::ClusterStrategy::ByMime,
                    "extension" | "ext" => zimru::writer::ClusterStrategy::ByExtension,
                    "path" | "path-segment" => zimru::writer::ClusterStrategy::ByFirstPathSegment,
                    other => {
                        eprintln!(
                            "zimwriterfs: --cluster-by must be one of single|mime|extension|path; got `{other}`"
                        );
                        return ExitCode::from(2);
                    }
                };
                o.cluster_by = Some(strategy);
            }
            ("--max-memory", v) => {
                let raw = match next_val(v, &mut i) {
                    Ok(val) => val,
                    Err(code) => return code,
                };
                match raw
                    .parse::<usize>()
                    .ok()
                    .filter(|&mb| mb.checked_mul(1024 * 1024).is_some())
                {
                    Some(mb) => o.max_memory_mb = Some(mb),
                    None => {
                        eprintln!(
                            "zimwriterfs: `{flag}` requires a non-negative integer MiB budget; got `{raw}`"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            ("--xapianbuilder-path", v) => match next_val(v, &mut i) {
                Ok(val) => o.xapianbuilder_path = Some(PathBuf::from(val)),
                Err(code) => return code,
            },
            (other, _) if other.starts_with('-') => {
                eprintln!("zimwriterfs: unknown option `{other}`");
                return ExitCode::from(2);
            }
            _ => positional.push(a.clone()),
        }
        i += 1;
    }

    if positional.len() == 2 {
        o.html_dir = Some(PathBuf::from(&positional[0]));
        o.zim_file = Some(PathBuf::from(&positional[1]));
    } else {
        print_help();
        return ExitCode::from(2);
    }

    for (name, present) in [
        ("--welcome", o.welcome.is_some()),
        ("--illustration", o.illustration.is_some()),
        ("--language", o.language.is_some()),
        ("--name", o.name.is_some()),
        ("--title", o.title.is_some()),
        ("--description", o.description.is_some()),
        ("--creator", o.creator.is_some()),
        ("--publisher", o.publisher.is_some()),
    ] {
        if !present {
            eprintln!("zimwriterfs: missing mandatory argument `{name}`");
            return ExitCode::from(2);
        }
    }

    // Configure rayon's global thread pool from -J/--threads if the
    // user specified it. Default (no flag) leaves rayon to size by
    // num_cpus(), which is the right thing on most hosts. We
    // intentionally don't error if the global pool was already
    // initialised — that just means the user invoked us in a
    // context where rayon was already set up.
    if let Some(n) = o.threads {
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .build_global();
    }

    match run(&o) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("zimwriterfs: {e}");
            ExitCode::FAILURE
        }
    }
}

fn split_flag(a: &str) -> (&str, Option<&str>) {
    if let Some(eq) = a.find('=') {
        if a.starts_with("--") || a.starts_with('-') {
            return (&a[..eq], Some(&a[eq + 1..]));
        }
    }
    (a, None)
}

fn print_help() {
    println!(
        "Usage: zimwriterfs [mandatory arguments] [optional arguments] HTML_DIR ZIM_FILE\n\nMandatory:\n  -w/--welcome PATH      main HTML page (relative to HTML_DIR)\n  -I/--illustration PATH 48×48 PNG illustration (relative)\n  -l/--language LANG     ISO639-3 language code (e.g. eng)\n  -n/--name NAME         version-independent identifier\n  -t/--title TITLE       ZIM title\n  -d/--description TEXT  short description\n  -c/--creator AUTHOR    content creator\n  -p/--publisher PUB     ZIM creator/publisher\n\nOptional:\n  -L/--longDescription TEXT\n  -m/--clusterSize KB    cluster size in KiB (default 2048)\n  --compression-level N  zstd compression level (1..=22, or 0 for the codec default)\n  -J/--threads N         rayon thread-pool size (default num_cpus)\n  --cluster-by STRATEGY  how items share clusters: single|mime|extension|path (default single)\n  --max-memory MB        soft cap on queued input and on compression backlog, in MiB (default 0: no cap)\n  -x/--inflateHtml       gunzip *.html files before packing\n  -j/--withoutFTIndex    don't build the fulltext index (title index still built)\n  --without-indexes      don't build the fulltext or title index\n  --xapianbuilder-path P override $PATH lookup of xapianbuilder helper\n  -r/--redirects PATH    TSV file: url\\ttitle\\ttarget_url\n  -a/--tags TAGS         semicolon-separated tags\n  -e/--source URL        source URL\n  -o/--flavour NAME      content flavour\n  -s/--scraper NAME      scraper tool name+version\n  --skip-libmagic-check  ignore libmagic; use file-extension mime detection (default in zimru)\n  -v/--verbose           print processing details\n  -V/--version           print version\n"
    );
}

fn run(o: &Opts) -> Result<(), zimru::Error> {
    let html_dir = o.html_dir.as_ref().unwrap();
    let zim_file = o.zim_file.as_ref().unwrap();
    if !html_dir.is_dir() {
        return Err(zimru::Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("HTML_DIR {} is not a directory", html_dir.display()),
        )));
    }
    let html_dir = fs::canonicalize(html_dir)?;
    let html_dir = html_dir.as_path();
    // Check both the destination's directory and any existing symlink target
    // before creating output. The archive and helper files must stay outside
    // the input tree, including when either path uses directory aliases.
    let output_parent = zim_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let output_parent = fs::canonicalize(output_parent)?;
    if output_parent.starts_with(html_dir)
        || fs::canonicalize(zim_file).is_ok_and(|p| p.starts_with(html_dir))
    {
        return Err(zimru::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "output ZIM must be outside HTML_DIR",
        )));
    }
    validate_regular_destination(zim_file)?;
    let index_tmp = make_index_tmp_dir(zim_file)?;
    let _index_tmp_cleanup = index_helper::TmpDirCleanup(index_tmp.clone());
    // Never truncate an existing output inode: it may be a hard link to an
    // input file. Publish by renaming a completed archive on the same volume.
    let staged_zim = index_tmp.join("archive.zim");

    let mut creator = Creator::new();
    creator.set_compression(COMPRESSION);
    if let Some(level) = o.compression_level {
        creator.set_compression_level(level);
    }
    if let Some(kb) = o.cluster_size_kb {
        creator.set_cluster_size_target(kb * 1024);
    }
    if let Some(mb) = o.max_memory_mb {
        creator.set_max_in_flight_bytes(mb * 1024 * 1024);
    }
    if let Some(s) = o.cluster_by {
        creator.set_cluster_strategy(s);
    }
    let welcome = o.welcome.as_deref().unwrap();
    let main_path =
        normalize_within(html_dir, &html_dir.join(welcome)).unwrap_or_else(|| welcome.to_owned());
    // Fail before packing anything, not when the finished archive turns out
    // to have no main page. A redirects file may still define the page.
    if o.redirects_file.is_none() && !html_dir.join(&main_path).is_file() {
        return Err(zimru::Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("--welcome {welcome}: no such file in HTML_DIR"),
        )));
    }
    creator.try_set_main_path(&main_path)?;

    // Switch to streaming mode now so each subsequent add_item /
    // add_metadata / add_illustration call bin-packs into the
    // in-flight cluster and stream-encodes-and-writes when the
    // cluster overflows. Peak RSS becomes O(cluster_size_target ×
    // thread_count) instead of O(total input size).
    creator.start_writing(&staged_zim)?;

    // Spin up xapianbuilder helpers (one each for fulltext + title)
    // unless the user opted out. The helpers run in parallel with the
    // ZIM writer; we feed each entry via stdin as we add it. On
    // finish() we stream the output files back in bounded chunks and
    // add them as X/* items before the creator finalises.
    let language = o.language.clone().unwrap_or_default();
    // `-j` matches upstream: it drops the fulltext index only. The title
    // index still gets built, because that is what upstream's `-j` output
    // contains and what kiwix's suggestion box reads.
    let mut indexer = if o.without_indexes {
        IndexHelper::disabled()
    } else {
        IndexHelper::spawn(
            &language,
            &index_tmp,
            o.xapianbuilder_path.as_deref(),
            o.verbose,
            !o.without_ft_index,
            true,
        )?
    };

    // Mandatory metadata.
    creator.try_add_metadata("Title", o.title.clone().unwrap())?;
    creator.try_add_metadata("Description", o.description.clone().unwrap())?;
    creator.try_add_metadata("Language", o.language.clone().unwrap())?;
    creator.try_add_metadata("Creator", o.creator.clone().unwrap())?;
    creator.try_add_metadata("Publisher", o.publisher.clone().unwrap())?;
    creator.try_add_metadata("Name", o.name.clone().unwrap())?;
    creator.try_add_metadata("Date", chrono_today_iso())?;

    // Optional metadata.
    if let Some(s) = &o.long_description {
        creator.try_add_metadata("LongDescription", s.clone())?;
    }
    if let Some(s) = &o.tags {
        creator.try_add_metadata("Tags", s.clone())?;
    }
    if let Some(s) = &o.source {
        creator.try_add_metadata("Source", s.clone())?;
    }
    if let Some(s) = &o.flavour {
        creator.try_add_metadata("Flavour", s.clone())?;
    }
    // Always emit M/Scraper. Real libzim's zimwriterfs writes its
    // own version string here ("zimwriterfs-3.x.x"); we emit the
    // user-provided value if any, otherwise fall back to our own
    // identifier so downstream tooling has something to read.
    let scraper = o.scraper.clone().unwrap_or_else(|| VERSION.to_string());
    creator.try_add_metadata("Scraper", scraper)?;

    // Illustration (must exist; mandatory upstream).
    let illu_path = html_dir.join(o.illustration.as_ref().unwrap());
    let illu_bytes = fs::read(&illu_path).map_err(|e| {
        zimru::Error::Io(std::io::Error::new(
            e.kind(),
            format!("--illustration {}: {e}", illu_path.display()),
        ))
    })?;
    creator.try_add_illustration(48, illu_bytes)?;

    // Walk HTML_DIR and ingest every file. The illustration is also kept
    // as a regular C entry so links from inside the archive that reference
    // it directly (e.g. `<link rel="icon" href="icon48.png">`) still
    // resolve — matches upstream zimwriterfs behavior.
    //
    // Two-tier processing:
    // - Small files (< STREAMING_THRESHOLD_BIN): read in parallel
    //   batches via rayon, push to creator in walk-order. Overlaps
    //   disk-wait across cores; the writer's per-item bookkeeping
    //   stays serial.
    // - Large files (>= threshold): processed one at a time via the
    //   chunked-streaming path. The Zstd writer can split a large item
    //   across bounded parallel jobs.
    use rayon::prelude::*;
    use std::io::Read as _;
    const STREAMING_THRESHOLD_BIN: u64 = 4 * 1024 * 1024;
    // Bumped from 64 to 256: more files queued in flight per
    // rayon batch keeps the disk queue deeper, capturing some of
    // io_uring's submission-batching win on spinning rust + NVMe
    // alike.
    const READ_BATCH: usize = 256;
    // A batch is held in memory whole. That is a few tens of MB on typical
    // inputs, but 256 files just below the streaming threshold would be
    // 1 GiB, so bound the bytes as well.
    const READ_BATCH_BYTES: u64 = 256 * 1024 * 1024;
    let read_batch_bytes = match o.max_memory_mb {
        None | Some(0) => READ_BATCH_BYTES,
        Some(mb) => (mb as u64)
            .saturating_mul(1024 * 1024)
            .min(READ_BATCH_BYTES),
    };
    let mut count = 0usize;

    // Resolve MIME before choosing full HTML processing versus media streaming.
    // Files without a known extension below STREAMING_THRESHOLD_BIN defer content sniffing
    // to the parallel Rayon `fs::read` batch so they are opened once instead of twice.
    struct PrepEntry {
        path: PathBuf,
        rel_str: String,
        size: u64,
        is_html: bool,
        mime: Option<String>,
    }
    let (entries, symlinks) = walk_dir(html_dir)?;
    let mut prepped: Vec<PrepEntry> = entries
        .into_iter()
        .map(|p| {
            let rel = p.strip_prefix(html_dir).unwrap();
            let rel = rel.to_str().expect("walk_dir yields UTF-8 names");
            let rel_str = if cfg!(windows) {
                rel.replace('\\', "/")
            } else {
                rel.to_owned()
            };
            let size = p.metadata()?.len();
            let (mime, is_html) = if let Some(m) = mime_for_path(&p) {
                (Some(m.to_string()), m.starts_with("text/html"))
            } else if size >= STREAMING_THRESHOLD_BIN {
                let mut f = fs::File::open(&p)?;
                let mut head = [0u8; 1024];
                let mut n = 0;
                while n < head.len() {
                    let read = f.read(&mut head[n..])?;
                    if read == 0 {
                        break;
                    }
                    n += read;
                }
                let m = sniff_mime(&head[..n])
                    .unwrap_or("application/octet-stream")
                    .to_string();
                let html = m.starts_with("text/html");
                (Some(m), html)
            } else {
                (None, false)
            };
            Ok::<_, std::io::Error>(PrepEntry {
                path: p,
                rel_str,
                size,
                is_html,
                mime,
            })
        })
        .collect::<Result<_, _>>()?;

    let needs_full_read = |e: &PrepEntry| e.is_html;

    // Processed payload after parallel read.
    struct ReadyItem {
        rel_str: String,
        title: String,
        mime: String,
        content: Vec<u8>,
    }

    let mut idx = 0usize;
    while idx < prepped.len() {
        let e = &prepped[idx];

        // Big non-HTML file → chunked-streaming path one-at-a-time.
        if !needs_full_read(e) && e.size >= STREAMING_THRESHOLD_BIN {
            let mut f = fs::File::open(&e.path)?;
            let mime = e.mime.as_deref().unwrap_or("application/octet-stream");
            let compress_hint = if should_compress(mime) {
                None
            } else {
                Some(false)
            };
            // Hint the kernel: we're about to read this whole
            // file sequentially. On Linux this turns on aggressive
            // readahead and drops pages behind us; on macOS it
            // enables F_RDAHEAD. Either way the next read() call
            // tends to find its bytes already warm in cache.
            zimru::io_hints::hint_sequential(&f);
            creator.begin_chunked_item(
                None,
                e.rel_str.clone(),
                e.rel_str.clone(),
                mime.to_string(),
                Some(e.size),
                compress_hint,
            )?;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                creator.chunked_item_chunk(&buf[..n])?;
            }
            creator.end_chunked_item()?;
            count += 1;
            idx += 1;
            if o.verbose && count.is_multiple_of(100) {
                eprintln!("[zimwriterfs] {count} items");
            }
            continue;
        }

        // Walk forward collecting a batch of small files (stop at
        // the next big file or end-of-list). Keep the batch all
        // either small-or-HTML so they share the parallel-read fate.
        let batch_start = idx;
        let mut batch_bytes = 0u64;
        while idx < prepped.len()
            && (idx - batch_start) < READ_BATCH
            && (needs_full_read(&prepped[idx]) || prepped[idx].size < STREAMING_THRESHOLD_BIN)
        {
            batch_bytes = batch_bytes.saturating_add(prepped[idx].size);
            if idx > batch_start && batch_bytes > read_batch_bytes {
                break;
            }
            idx += 1;
        }
        let batch = &prepped[batch_start..idx];

        // Parallel-read the batch into per-item contents. Errors
        // surface with the path so they're actionable.
        let items: Vec<ReadyItem> = batch
            .par_iter()
            .map(|e| -> Result<ReadyItem, zimru::Error> {
                let mut content = fs::read(&e.path)?;
                let (mime, is_html) = match &e.mime {
                    Some(m) => (m.clone(), e.is_html),
                    None => {
                        let sniffed = sniff_mime(&content[..content.len().min(1024)])
                            .unwrap_or("application/octet-stream")
                            .to_string();
                        let html = sniffed.starts_with("text/html");
                        (sniffed, html)
                    }
                };
                if o.inflate_html && is_html && content.starts_with(&[0x1f, 0x8b]) {
                    // Inflate so the packed item, title derivation, and
                    // fulltext indexing all see real HTML — the user
                    // asked for -x, so a corrupt .gz is a hard error,
                    // not a silent gzip-bytes-as-text/html item.
                    content = inflate_gzip(&content).map_err(|err| {
                        zimru::Error::Io(std::io::Error::other(format!(
                            "--inflateHtml {}: {err}",
                            e.path.display()
                        )))
                    })?;
                }
                // HTML gets its title from the <title> tag whether the
                // file was recognised by extension or by sniffing.
                let title = if is_html {
                    derive_title_from_bytes(&content).unwrap_or_else(|| e.rel_str.clone())
                } else {
                    e.rel_str.clone()
                };
                Ok(ReadyItem {
                    rel_str: e.rel_str.clone(),
                    title,
                    mime,
                    content,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Push to creator in walk-order so bin-packing stays
        // deterministic.
        for (it, entry) in items.into_iter().zip(&mut prepped[batch_start..idx]) {
            // Sniffing may just have settled this; redirects need it below.
            entry.is_html = it.mime.starts_with("text/html");
            // Feed the indexers BEFORE the content moves into the
            // creator (after which we no longer borrow it).
            indexer.feed_item(&it.rel_str, &it.title, &it.mime, &it.content, &language);
            let mut item = Item::new(it.rel_str, it.title, it.mime, it.content);
            if !should_compress(&item.mimetype) {
                item = item.with_compress(false);
            }
            creator.try_add_item(item).map_err(|e| {
                zimru::Error::Io(std::io::Error::other(format!("{}: {e}", entry.rel_str)))
            })?;
            count += 1;
            if o.verbose && count.is_multiple_of(100) {
                eprintln!("[zimwriterfs] {count} items");
            }
        }
    }

    // Resolve the entire graph first. Merely being a discovered symlink does
    // not make a target valid: every chain must terminate at an ingested file.
    let mut redirects: Vec<Redirect> = resolve_symlinks(
        html_dir,
        &symlinks,
        prepped.iter().map(|e| e.rel_str.as_str()),
    )
    .into_iter()
    .map(|(path, target)| Redirect {
        title: path.clone(),
        path,
        target,
    })
    .collect();

    // Optional redirects file (TSV: url \t title \t target_url).
    if let Some(rfile) = &o.redirects_file {
        let raw = fs::read_to_string(rfile)?;
        for (lineno, line) in raw.lines().enumerate() {
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let [path, title, target, ..] = line.split('\t').collect::<Vec<_>>()[..] else {
                eprintln!("zimwriterfs: redirect file line {} malformed (need 3 tab-separated fields): {line}", lineno + 1);
                continue;
            };
            redirects.push(Redirect {
                path: path.to_owned(),
                title: title.to_owned(),
                target: target.to_owned(),
            });
        }
    }
    for r in &redirects {
        creator.try_add_redirection(r.path.as_str(), r.title.as_str(), r.target.as_str())?;
        count += 1;
    }
    if indexer.is_active() {
        let front: HashSet<&str> = prepped
            .iter()
            .filter(|e| e.is_html)
            .map(|e| e.rel_str.as_str())
            .collect();
        for r in redirects_to(&redirects, &front) {
            indexer.feed_redirect(&r.path, &r.title, &r.target);
        }
    }

    // Done with the input list.
    drop(prepped);

    // Drain xapianbuilder children, ingest their output blobs, and
    // attach them to the ZIM as `X/fulltext/xapian` and
    // `X/title/xapian`. The X namespace is uncompressed by kiwix
    // convention so libzim/kiwix-serve can mmap and Database(int fd)
    // directly into the index.
    let blobs = indexer.finish(o.verbose)?;
    // A failure mid-stream leaves the writer with an in-flight chunked
    // item, so it must abort the build — continuing would finalize a
    // corrupt archive while exiting 0.
    for blob in blobs {
        blob.add_to(&mut creator)?;
    }

    if o.verbose {
        eprintln!("[zimwriterfs] {count} items collected; finalising…");
    }
    creator.finish_writing()?;
    validate_regular_destination(zim_file)?;
    fs::rename(&staged_zim, zim_file)?;
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(&output_parent) {
        let _ = dir.sync_all();
    }
    if o.verbose {
        eprintln!("[zimwriterfs] wrote {}", zim_file.display());
    }
    Ok(())
}

fn validate_regular_destination(path: &Path) -> Result<(), zimru::Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Err(zimru::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("output ZIM {} is a directory", path.display()),
        ))),
        Ok(meta) if !meta.file_type().is_file() => Err(zimru::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "output ZIM {} must be a regular file, not a symlink or special file",
                path.display()
            ),
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Recursively yield `(regular_files, symlinks)` under `dir`. Skips
/// dotfiles (matches upstream). Symlinks are reported separately so
/// the caller can turn them into redirect entries instead of either
/// silently dropping them or duplicating the target's content.
///
/// ZIM paths are UTF-8, so a name that is not cannot be packed as is, and
/// renaming it would break the links to it: that is an error.
fn walk_dir(dir: &Path) -> std::io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut out = Vec::new();
    let mut links = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            if name.to_str().is_none() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("file name is not valid UTF-8: {path:?}"),
                ));
            }
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                links.push(path);
            } else if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    links.sort();
    Ok((out, links))
}

fn resolve_symlinks<'a>(
    root: &Path,
    links: &[PathBuf],
    files: impl Iterator<Item = &'a str>,
) -> Vec<(String, String)> {
    let files: HashSet<&str> = files.collect();
    let graph: HashMap<String, Option<String>> = links
        .iter()
        .map(|link| {
            let rel = normalize_within(root, link).unwrap();
            let target = fs::read_link(link)
                .ok()
                .and_then(|target| normalize_within(root, &link.parent()?.join(target)));
            (rel, target)
        })
        .collect();
    let mut resolver = ChainResolver::new(&files, |link| graph.get(link)?.as_deref());
    let mut redirects = Vec::new();
    for link in links {
        let rel = normalize_within(root, link).unwrap();
        if let Some(target) = resolver.resolve(&rel) {
            redirects.push((rel, target.to_owned()));
        } else {
            eprintln!("zimwriterfs: skipping symlink {rel}: cyclic chain or target not ingested");
        }
    }
    redirects
}

struct Redirect {
    path: String,
    title: String,
    target: String,
}

/// The redirects whose chain ends at a member of `targets`.
fn redirects_to<'a>(redirects: &'a [Redirect], targets: &HashSet<&'a str>) -> Vec<&'a Redirect> {
    let graph: HashMap<&str, &str> = redirects
        .iter()
        .map(|r| (r.path.as_str(), r.target.as_str()))
        .collect();
    let mut resolver = ChainResolver::new(targets, |path| graph.get(path).copied());
    redirects
        .iter()
        .filter(|r| resolver.resolve(&r.path).is_some())
        .collect()
}

/// Follows links until they reach one of `terminals`. Outcomes are
/// remembered for the whole chain, so resolving every link is linear.
struct ChainResolver<'a, F> {
    terminals: &'a HashSet<&'a str>,
    next: F,
    resolved: HashMap<&'a str, Option<&'a str>>,
}

impl<'a, F: Fn(&str) -> Option<&'a str>> ChainResolver<'a, F> {
    fn new(terminals: &'a HashSet<&'a str>, next: F) -> Self {
        Self {
            terminals,
            next,
            resolved: HashMap::new(),
        }
    }

    /// `None` for a cycle or a chain that leaves the graph elsewhere.
    fn resolve(&mut self, start: &str) -> Option<&'a str> {
        let mut chain = HashSet::new();
        let mut current = (self.next)(start)?;
        let terminal = loop {
            if self.terminals.contains(current) {
                break Some(current);
            }
            if let Some(&known) = self.resolved.get(current) {
                break known;
            }
            if !chain.insert(current) {
                break None;
            }
            match (self.next)(current) {
                Some(target) => current = target,
                None => break None,
            }
        };
        self.resolved
            .extend(chain.into_iter().map(|link| (link, terminal)));
        terminal
    }
}

/// Normalise `p` (which may contain `.` / `..` components) and
/// re-express it relative to `root` with `/` separators. Returns
/// `None` if the path escapes `root` or normalises to nothing.
fn normalize_within(root: &Path, p: &Path) -> Option<String> {
    use std::path::Component;
    let rel = p.strip_prefix(root).ok()?;
    let mut stack: Vec<String> = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(x) => stack.push(x.to_string_lossy().into_owned()),
            Component::ParentDir => {
                stack.pop()?;
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    if stack.is_empty() {
        None
    } else {
        Some(stack.join("/"))
    }
}

/// Whether content of this mimetype belongs in a compressed cluster.
/// Mirrors upstream zimwriterfs/libzim behaviour: text-like formats
/// compress; already-compressed media (JPEG, PNG, WebP, WebM, Ogg,
/// fonts, archives …) goes into uncompressed clusters — recompressing
/// it costs most of the high-level zstd encode time on media-heavy
/// builds for a ~2% size gain.
fn should_compress(mime: &str) -> bool {
    let mime = mime.split(';').next().unwrap_or(mime).trim();
    if mime.starts_with("text/") {
        return true;
    }
    if mime.ends_with("+xml") || mime.ends_with("+json") {
        return true;
    }
    matches!(
        mime,
        "application/javascript"
            | "application/x-javascript"
            | "application/ecmascript"
            | "application/json"
            | "application/xml"
            | "application/wasm"
    )
}

/// Mimetype for a known file extension. `None` calls for [`sniff_mime`]:
/// whatever follows the last dot of `St. Louis` is not really an extension.
fn mime_for_path(p: &Path) -> Option<&'static str> {
    static TABLE: &[(&str, &str)] = &[
        ("html", "text/html"),
        ("htm", "text/html"),
        ("xhtml", "application/xhtml+xml"),
        ("css", "text/css"),
        ("js", "application/javascript"),
        ("mjs", "application/javascript"),
        ("json", "application/json"),
        ("xml", "application/xml"),
        ("svg", "image/svg+xml"),
        ("png", "image/png"),
        ("jpg", "image/jpeg"),
        ("jpeg", "image/jpeg"),
        ("gif", "image/gif"),
        ("webp", "image/webp"),
        ("ico", "image/x-icon"),
        ("bmp", "image/bmp"),
        ("pdf", "application/pdf"),
        ("epub", "application/epub+zip"),
        ("zip", "application/zip"),
        ("gz", "application/gzip"),
        ("woff", "font/woff"),
        ("woff2", "font/woff2"),
        ("ttf", "font/ttf"),
        ("otf", "font/otf"),
        ("mp3", "audio/mpeg"),
        ("ogg", "audio/ogg"),
        ("opus", "audio/ogg"),
        ("wav", "audio/wav"),
        ("mp4", "video/mp4"),
        ("webm", "video/webm"),
        ("ogv", "video/ogg"),
        ("txt", "text/plain"),
        ("md", "text/markdown"),
        ("csv", "text/csv"),
        ("tsv", "text/tab-separated-values"),
        ("vtt", "text/vtt"),
        ("wasm", "application/wasm"),
    ];
    // Built once — this runs per input file, so rebuilding the map on
    // every call was one HashMap allocation + ~38 hashes per file.
    static MAP: std::sync::OnceLock<HashMap<&'static str, &'static str>> =
        std::sync::OnceLock::new();
    let ext = p.extension()?.to_str()?.to_ascii_lowercase();
    MAP.get_or_init(|| TABLE.iter().copied().collect())
        .get(ext.as_str())
        .copied()
}

/// Best-effort content sniff for files whose extension didn't resolve
/// a mimetype. The big real-world case is `zimdump dump` output, where
/// every wiki article is an extensionless HTML file — upstream
/// zimwriterfs resolves those through libmagic; without sniffing they
/// were mislabelled `application/octet-stream`, which broke fulltext
/// indexing, title extraction, link checking, and (with mime-driven
/// cluster compression) routed all article text into raw clusters.
fn sniff_mime(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if head.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if head.starts_with(b"GIF8") {
        return Some("image/gif");
    }
    if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if head.starts_with(b"OggS") {
        return Some("audio/ogg");
    }
    if head.starts_with(b"%PDF") {
        return Some("application/pdf");
    }
    if head.starts_with(b"\x1f\x8b") {
        return Some("application/gzip");
    }
    // Text-ish sniff over the first KB. A NUL means binary, even when readable
    // text follows, as in a tar file whose first member is a web page.
    let window = &head[..head.len().min(1024)];
    if window.contains(&0) {
        return None;
    }
    let text = String::from_utf8_lossy(window);
    let lower = text.to_ascii_lowercase();
    let trimmed = lower.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    // Not `<header>`.
    let has_tag = |tag: &str| {
        trimmed.match_indices(tag).any(|(at, _)| {
            trimmed[at + tag.len()..]
                .starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
        })
    };
    if trimmed.starts_with("<!doctype html")
        || trimmed.starts_with("<html")
        || trimmed.starts_with('<') && (has_tag("<head") || has_tag("<body"))
    {
        return Some("text/html");
    }
    if trimmed.starts_with("<svg") {
        return Some("image/svg+xml");
    }
    if trimmed.starts_with("<?xml") {
        // Could be SVG with an XML prolog.
        return if lower.contains("<svg") {
            Some("image/svg+xml")
        } else {
            Some("application/xml")
        };
    }
    let utf8_ok = match std::str::from_utf8(window) {
        Ok(_) => true,
        // A multibyte char split at the window edge is fine.
        Err(e) => e.error_len().is_none(),
    };
    if !window.is_empty() && utf8_ok {
        return Some("text/plain");
    }
    None
}

/// Pull `<title>...</title>` out of an HTML body the caller already
/// has in memory, as plain text. Returns `None` on non-HTML and when
/// there is no title tag or nothing in it. This
/// is the in-memory variant — the per-walk loop reads each HTML
/// file's bytes once into a `Vec<u8>` for the body and reuses
/// those same bytes here, avoiding a second `fs::read` of the
/// same file (Wikipedia-shaped builds saved ~15 GB of redundant
/// disk reads on top-1000-articles when this was wired in).
fn derive_title_from_bytes(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    // Case-insensitive byte search — lowercasing the whole body just to
    // locate one tag allocated a full copy of every HTML file (tens of
    // GB of transient churn on a large build).
    let mut rest = text;
    let raw = loop {
        rest = &rest[html::find_ascii_ci(rest.as_bytes(), b"<title")? + "<title".len()..];
        // Not `<titlebar>`; attributes are fine.
        if rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/') {
            let body = &rest[rest.find('>')? + 1..];
            break &body[..html::find_ascii_ci(body.as_bytes(), b"</title")?];
        }
    };
    // Titles routinely wrap across lines inside the tag; collapse all
    // whitespace (including newlines/tabs) to single spaces, and drop other
    // control characters: the writer rejects both.
    let printable =
        html::decode_entities(raw).replace(|c: char| c.is_control() && !c.is_whitespace(), "");
    let title = printable.split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty()).then_some(title)
}

fn chrono_today_iso() -> String {
    // Avoid pulling in chrono; the date is stored as YYYY-MM-DD which we
    // can construct directly from SystemTime.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = now / 86_400;
    // Algorithm from Howard Hinnant's date library, public domain.
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Allocate a per-run temp directory next to the output ZIM for the
/// xapianbuilder children's output files. We avoid `std::env::temp_dir`
/// because Wikipedia-scale fulltext indexes can be tens of GB and many
/// systems put `/tmp` on a small ramdisk; co-locating with the ZIM
/// keeps bytes on the same filesystem the user already chose for the
/// big output.
fn make_index_tmp_dir(zim_file: &Path) -> Result<PathBuf, zimru::Error> {
    let parent = zim_file.parent().unwrap_or(Path::new("."));
    let stem = zim_file
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "zim".into());
    let pid = std::process::id();
    for attempt in 0u64.. {
        let dir = parent.join(format!(".{stem}.xapianbuilder.{pid}.{attempt}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    unreachable!()
}
