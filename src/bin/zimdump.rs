#![forbid(unsafe_code)]

//! `zimdump` — CLI parity with kiwix `zim-tools`' `zimdump`.
//!
//! Subcommands (mirrors upstream):
//!
//! ```text
//! zimdump info    [--ns=N]                       <file>
//! zimdump list    [--details] [--idx=I|(--url=U [--ns=N])] <file>
//! zimdump show    (--idx=I|(--url=U [--ns=N]))   <file>
//! zimdump dump    --dir=DIR [--ns=N] [--redirect] <file>
//! zimdump analyze [--by-item]                    <file>   (zimru extension)
//! zimdump --help | --version
//! ```
//!
//! Exit codes: 0 = ok, 255 = no such entry, or `show` on a redirect (as
//! upstream), 2 = any other error.
//!
//! `analyze` is a zimru-only subcommand that has no upstream counterpart
//! (see issue #5). It prints either a per-cluster table (default) or a
//! per-item table (`--by-item`) showing where storage is going inside the
//! archive: compressed cluster size, decompressed payload, and ratio.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use zimru::{md5, Archive, Dirent, Entry, Error, Item, NS_CONTENT_NEW};

#[path = "_args.rs"]
mod args;
#[path = "_html.rs"]
mod html;
#[path = "_namespaces.rs"]
mod namespaces;

const VERSION: &str = "zimdump (zimru) 0.1.0\n+ libzim equivalent: zimru 0.1.0";

fn main() -> ExitCode {
    // Restore normal Unix pipeline termination before starting any workers.
    #[cfg(unix)]
    sigpipe::reset();
    let args = match args::utf8_args("zimdump") {
        Ok(args) => args,
        Err(code) => return code,
    };
    let sub = args.get(1).map(String::as_str);
    let res = match sub {
        Some("info") => cmd_info(&args[2..]),
        Some("list") => cmd_list(&args[2..]),
        Some("show") => cmd_show(&args[2..]),
        Some("dump") => cmd_dump(&args[2..]),
        Some("analyze") => cmd_analyze(&args[2..]),
        Some("-h") | Some("--help") | None => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        Some("--version") => {
            println!("{VERSION}");
            return ExitCode::SUCCESS;
        }
        Some(other) => {
            eprintln!("zimdump: unknown subcommand `{other}`");
            print_usage();
            return ExitCode::from(2);
        }
    };
    match res {
        Ok(code) => code,
        Err(Error::EntryNotFound) => {
            eprintln!("Entry not found");
            ExitCode::from(255)
        }
        Err(e) => {
            eprintln!("zimdump: {e}");
            ExitCode::from(2)
        }
    }
}

fn print_usage() {
    println!(
        "\nzimdump tool is used to inspect a zim file and also to dump its contents into the filesystem.\n\nUsage:\n  zimdump list [--details] [--idx=INDEX|([--url=URL] [--ns=N])] [--] <file>\n  zimdump dump --dir=DIR [--ns=N] [--redirect] [--] <file>\n  zimdump show (--idx=INDEX|(--url=URL [--ns=N])) [--] <file>\n  zimdump info [--ns=N] [--] <file>\n  zimdump analyze [--by-item] [--] <file>   (zimru extension)\n  zimdump -h | --help\n  zimdump --version\n"
    );
}

#[derive(Default)]
struct Opts {
    file: Option<String>,
    idx: Option<u32>,
    url: Option<String>,
    ns: Option<u8>,
    details: bool,
    dir: Option<PathBuf>,
    redirect: bool,
    by_item: bool,
}

fn parse_opts(args: &[String]) -> Result<Opts, Error> {
    let mut o = Opts::default();
    let mut i = 0;
    let mut positional: Vec<String> = Vec::new();
    while i < args.len() {
        let a = &args[i];
        if let Some(v) = a.strip_prefix("--idx=") {
            o.idx = Some(v.parse().map_err(|_| io_err("bad --idx"))?);
        } else if a == "--idx" {
            i += 1;
            o.idx = Some(
                args.get(i)
                    .ok_or_else(|| io_err("--idx needs a value"))?
                    .parse()
                    .map_err(|_| io_err("bad --idx"))?,
            );
        } else if let Some(v) = a.strip_prefix("--url=") {
            o.url = Some(v.to_string());
        } else if a == "--url" {
            i += 1;
            o.url = Some(
                args.get(i)
                    .ok_or_else(|| io_err("--url needs a value"))?
                    .clone(),
            );
        } else if let Some(v) = a.strip_prefix("--ns=") {
            o.ns = Some(parse_ns(v)?);
        } else if a == "--ns" {
            i += 1;
            o.ns = Some(parse_ns(
                args.get(i).ok_or_else(|| io_err("--ns needs a value"))?,
            )?);
        } else if let Some(v) = a.strip_prefix("--dir=") {
            o.dir = Some(PathBuf::from(v));
        } else if a == "--dir" {
            i += 1;
            o.dir = Some(PathBuf::from(
                args.get(i).ok_or_else(|| io_err("--dir needs a value"))?,
            ));
        } else if a == "--details" {
            o.details = true;
        } else if a == "--redirect" {
            o.redirect = true;
        } else if a == "--by-item" {
            o.by_item = true;
        } else if a == "--" {
            // rest are positional
            i += 1;
            while i < args.len() {
                positional.push(args[i].clone());
                i += 1;
            }
            break;
        } else if a.starts_with("--") {
            return Err(io_err(&format!("unknown option `{a}`")));
        } else {
            positional.push(a.clone());
        }
        i += 1;
    }
    if positional.len() == 1 {
        o.file = Some(positional.into_iter().next().unwrap());
    } else if positional.len() > 1 {
        return Err(io_err("expected exactly one <file> positional argument"));
    }
    Ok(o)
}

fn parse_ns(s: &str) -> Result<u8, Error> {
    if s.len() == 1 {
        Ok(s.as_bytes()[0])
    } else {
        Err(io_err(&format!(
            "--ns expects a single character, got `{s}`"
        )))
    }
}

fn open_archive(opts: &Opts) -> Result<Archive, Error> {
    let path = opts.file.as_ref().ok_or_else(|| io_err("missing <file>"))?;
    Archive::open(path)
}

// ---------------- subcommand: info ----------------

fn cmd_info(args: &[String]) -> Result<ExitCode, Error> {
    let opts = parse_opts(args)?;
    let arc = open_archive(&opts)?;
    let h = arc.header();
    let scope = Scope::new(&arc, opts.ns);
    println!("count-entries: {}", scope.range()?.len());
    println!("uuid: {}", format_uuid(&h.uuid));
    println!("cluster count: {}", h.cluster_count);
    if h.has_checksum() {
        let cs = arc.checksum()?;
        println!("checksum: {}", hex_lower(&cs));
    }
    // Main page url (the actual content target, follows the redirect)
    if arc.has_main_entry() {
        let main = arc.main_entry()?;
        let resolved = main.resolve()?;
        println!("main page: {}", namespaces::entry_path(&arc, &resolved));
    }
    let favicon = namespaces::favicon(&arc).and_then(|icon| icon.resolve().ok());
    let favicon = favicon.map_or("-".into(), |icon| namespaces::entry_path(&arc, &icon));
    println!("favicon: {favicon}");
    // Upstream zimdump info ends with a trailing blank line.
    println!();
    Ok(ExitCode::SUCCESS)
}

/// The entries a subcommand works on: one namespace, or all of them.
struct Scope<'a> {
    archive: &'a Archive,
    namespace: Option<u8>,
}

impl<'a> Scope<'a> {
    /// Without `--ns`, modern archives are limited to their single content
    /// namespace (as upstream 3.8.0 does; otherwise `M/Title` and `C/Title`
    /// would share a name). Legacy content is spread over several, so there
    /// the default is every namespace, under qualified paths.
    fn new(archive: &'a Archive, requested: Option<u8>) -> Self {
        let namespace = match requested {
            Some(ns) => Some(namespaces::effective_namespace(archive, ns)),
            None if namespaces::is_legacy(archive) => None,
            None => Some(NS_CONTENT_NEW),
        };
        Self { archive, namespace }
    }

    fn contains(&self, entry: &Entry) -> bool {
        self.namespace.is_none_or(|ns| ns == entry.namespace())
    }

    /// URL-pointer range covered. A namespace is one contiguous run.
    fn range(&self) -> Result<std::ops::Range<u32>, Error> {
        match self.namespace {
            Some(ns) => self.archive.namespace_range(ns),
            None => Ok(0..self.archive.entry_count()),
        }
    }

    fn entries(&self) -> Box<dyn Iterator<Item = Result<Entry, Error>> + 'a> {
        match self.namespace {
            Some(ns) => Box::new(self.archive.by_prefix(ns, "")),
            None => Box::new(self.archive.iter_by_path()),
        }
    }
}

/// The entry `--idx` selects. Entries have one archive-wide numbering, which
/// listings and redirect targets are shown with; `--ns` only narrows it.
fn entry_at(archive: &Archive, namespace: Option<u8>, idx: u32) -> Result<Entry, Error> {
    if idx >= archive.entry_count() {
        return Err(Error::EntryNotFound);
    }
    let entry = archive.entry_by_url_index(idx)?;
    match namespace.map(|ns| namespaces::effective_namespace(archive, ns)) {
        Some(namespace) if namespace != entry.namespace() => Err(Error::EntryNotFound),
        _ => Ok(entry),
    }
}

// ---------------- subcommand: list ----------------

fn cmd_list(args: &[String]) -> Result<ExitCode, Error> {
    let opts = parse_opts(args)?;
    let arc = open_archive(&opts)?;
    let scope = Scope::new(&arc, opts.ns);

    let mut sizes = ItemSizes::new(&arc);

    // One selected entry is always shown in full.
    if let Some(idx) = opts.idx {
        print_details(&arc, &entry_at(&arc, opts.ns, idx)?, &mut sizes)?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(url) = &opts.url {
        let e = namespaces::lookup(&arc, opts.ns, url)?;
        print_details(&arc, &e, &mut sizes)?;
        return Ok(ExitCode::SUCCESS);
    }
    for entry in scope.entries() {
        let entry = entry?;
        if opts.details {
            print_details(&arc, &entry, &mut sizes)?;
        } else {
            println!("{}", namespaces::entry_path(&arc, &entry));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Item sizes, remembered per cluster. A listing in path order visits clusters
/// at random, so asking each item would decode the same ones over and over.
struct ItemSizes<'a> {
    archive: &'a Archive,
    /// `None` for a cluster that cannot be read.
    clusters: HashMap<u32, Option<Vec<u64>>>,
    /// Number of sizes held, and allowed. Every item has a blob of its own, so
    /// only an archive with invented offset tables reaches the limit.
    held: usize,
    limit: usize,
}

impl<'a> ItemSizes<'a> {
    fn new(archive: &'a Archive) -> Self {
        Self {
            archive,
            clusters: HashMap::new(),
            held: 0,
            limit: (archive.entry_count() as usize)
                .saturating_mul(2)
                .max(1 << 16),
        }
    }

    fn get(&mut self, item: &Item) -> Option<u64> {
        let (cluster, blob) = (item.cluster_index(), item.blob_index() as usize);
        if let Some(sizes) = self.clusters.get(&cluster) {
            return sizes.as_ref()?.get(blob).copied();
        }
        let sizes = self.archive.cluster_blob_sizes(cluster).ok();
        let size = sizes.as_ref().and_then(|sizes| sizes.get(blob).copied());
        self.held += sizes.as_ref().map_or(0, Vec::len);
        if self.held > self.limit {
            self.clusters.clear();
            self.held = 0;
        } else {
            self.clusters.insert(cluster, sizes);
        }
        size
    }
}

fn print_details(archive: &Archive, e: &Entry, sizes: &mut ItemSizes) -> Result<(), Error> {
    println!("path: {}", namespaces::entry_path(archive, e));
    println!("* title:          {}", e.title());
    println!("* idx:            {}", e.index());
    if e.is_redirect() {
        println!("* type:           redirect");
        if let Ok(target) = e.get_redirect_entry() {
            println!("* redirect index: {}", target.index());
        }
    } else if let Ok(item) = e.get_item(false) {
        println!("* type:           item");
        println!("* mime-type:      {}", item.mimetype());
        if let Some(sz) = sizes.get(&item) {
            println!("* item size:      {sz}");
        }
    }
    Ok(())
}

// ---------------- subcommand: show ----------------

fn cmd_show(args: &[String]) -> Result<ExitCode, Error> {
    let opts = parse_opts(args)?;
    let arc = open_archive(&opts)?;
    let entry = if let Some(idx) = opts.idx {
        entry_at(&arc, opts.ns, idx)?
    } else if let Some(url) = &opts.url {
        namespaces::lookup(&arc, opts.ns, url)?
    } else {
        eprintln!("zimdump: --idx or --url required for `show`");
        return Ok(ExitCode::from(2));
    };
    if entry.is_redirect() {
        // Upstream message: "Entry <path> is a redirect." — on *stderr*,
        // with a failing exit status, since `show` produced no content.
        eprintln!(
            "Entry {} is a redirect.",
            namespaces::entry_path(&arc, &entry)
        );
        return Ok(ExitCode::from(255));
    }
    let item = entry.get_item(false)?;
    io::stdout().write_all(item.get_data()?.data())?;
    Ok(ExitCode::SUCCESS)
}

// ---------------- subcommand: analyze ----------------

fn cmd_analyze(args: &[String]) -> Result<ExitCode, Error> {
    let opts = parse_opts(args)?;
    let arc = open_archive(&opts)?;
    let n_clusters = arc.cluster_count();

    // First pass: per-cluster compressed size (cheap — pointer arithmetic)
    // and decompressed total (needs decoding each cluster once). For
    // `--by-item`, per-blob sizes are retained here so the item loop
    // below never has to re-decode a cluster: URL order visits clusters
    // near-randomly, so answering `item.size()` from the cluster cache
    // instead would thrash the LRU and re-decompress the same clusters
    // up to once per blob.
    struct ClusterInfo {
        compressed: u64,
        decompressed: u64,
        blob_count: u32,
        compression: zimru::Compression,
        blob_sizes: Vec<u64>,
    }
    let mut clusters: Vec<ClusterInfo> = Vec::with_capacity(n_clusters as usize);
    for idx in 0..n_clusters {
        let range = arc.cluster_byte_range(idx)?;
        let compressed = range.end - range.start;
        let c = arc.cluster_uncached(idx)?;
        let blob_sizes: Vec<u64> = (0..c.blob_count())
            .map(|b| c.blob(b).map(|d| d.len() as u64).unwrap_or(0))
            .collect();
        let decompressed: u64 = blob_sizes.iter().sum();
        clusters.push(ClusterInfo {
            compressed,
            decompressed,
            blob_count: c.blob_count(),
            compression: c.compression(),
            blob_sizes: if opts.by_item { blob_sizes } else { Vec::new() },
        });
    }

    if opts.by_item {
        println!(
            "{:<6} {:<6} {:<10} {:<8} {:<14} {:<6} {:<14} path",
            "clstr", "blob", "compress", "blobs", "decomp(B)", "share", "est_comp(B)"
        );
        for entry in arc.iter_by_path() {
            let e = entry?;
            let (cluster_idx, blob_idx) = match e.dirent() {
                Dirent::Article(a) => (a.cluster, a.blob),
                Dirent::Redirect(_) => continue,
            };
            // `cluster_idx` comes from an untrusted dirent field — a
            // corrupt archive can point past the cluster table, so skip
            // (never index) out-of-range values.
            let Some(info) = clusters.get(cluster_idx as usize) else {
                continue;
            };
            let blob_size = info.blob_sizes.get(blob_idx as usize).copied().unwrap_or(0);
            let share = if info.decompressed == 0 {
                0.0
            } else {
                blob_size as f64 / info.decompressed as f64
            };
            let est_compressed = (share * info.compressed as f64).round() as u64;
            let compression = format!("{:?}", info.compression).to_lowercase();
            let ns = char::from(e.namespace());
            let path = e.path();
            println!(
                "{cluster_idx:<6} {blob_idx:<6} {compression:<10} {:<8} {blob_size:<14} {share:<6.3} {est_compressed:<14} {ns}/{path}",
                info.blob_count,
            );
        }
        return Ok(ExitCode::SUCCESS);
    }

    // Per-cluster summary table.
    println!(
        "{:<6} {:<10} {:<8} {:<14} {:<14} ratio",
        "clstr", "compress", "blobs", "compressed(B)", "decompressed(B)"
    );
    let mut total_compressed: u64 = 0;
    let mut total_decompressed: u64 = 0;
    for (idx, info) in clusters.iter().enumerate() {
        let ratio = if info.decompressed == 0 {
            0.0
        } else {
            info.compressed as f64 / info.decompressed as f64
        };
        println!(
            "{:<6} {:<10} {:<8} {:<14} {:<14} {:.3}",
            idx,
            format!("{:?}", info.compression).to_lowercase(),
            info.blob_count,
            info.compressed,
            info.decompressed,
            ratio,
        );
        total_compressed += info.compressed;
        total_decompressed += info.decompressed;
    }
    let total_ratio = if total_decompressed == 0 {
        0.0
    } else {
        total_compressed as f64 / total_decompressed as f64
    };
    println!(
        "{:<6} {:<10} {:<8} {:<14} {:<14} {:.3}",
        "TOTAL", "-", "-", total_compressed, total_decompressed, total_ratio,
    );
    Ok(ExitCode::SUCCESS)
}

// ---------------- subcommand: dump ----------------

fn cmd_dump(args: &[String]) -> Result<ExitCode, Error> {
    use rayon::prelude::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    let opts = parse_opts(args)?;
    let arc = open_archive(&opts)?;
    let dir = opts
        .dir
        .clone()
        .ok_or_else(|| io_err("dump requires --dir=DIR"))?;
    // On legacy archives the namespace is the first directory of the export
    // (`A/Home`, `I/logo.png`): that keeps links between them working.
    let scope = Scope::new(&arc, opts.ns);
    // `foo`, `foo/` and `/foo` are distinct URLs, but one filename. The entry
    // with exactly that name gets it, else the first one. The others keep
    // their path as it is, which marks them for `_exceptions/`.
    let mut claimed: HashSet<String> = HashSet::new();
    let mut claims: HashMap<String, String> = HashMap::new();
    for entry in scope.entries() {
        let path = namespaces::entry_path(&arc, &entry?);
        let rel = safe_path(&path);
        if rel != path {
            claims.entry(rel).or_insert(path);
        }
    }
    if !claims.is_empty() {
        for entry in scope.entries() {
            let path = namespaces::entry_path(&arc, &entry?);
            if claims.contains_key(&path) {
                claimed.insert(path);
            }
        }
    }
    let dump_path = |e: &Entry| {
        let path = namespaces::entry_path(&arc, e);
        let rel = safe_path(&path);
        let taken = rel != path
            && (claimed.contains(&rel) || claims.get(&rel).is_some_and(|first| *first != path));
        if taken {
            path
        } else {
            rel
        }
    };

    // Filesystem path collisions are expected in real archives: an
    // entry `Foo` (a file) can coexist with `Foo/bar` (which needs
    // `Foo` to be a directory). Upstream zimdump resolves these by
    // writing the colliding entry to `DIR/_exceptions/` with the
    // path percent-escaped. Plan those destinations before publishing.
    let exceptions_dir = PathBuf::from("_exceptions");
    // Pass 1 — dirents only, no cluster decompression: partition into
    // articles keyed by (cluster, blob) and redirects with their
    // resolved target paths.
    let mut articles: Vec<(u32, u32, String)> = Vec::new();
    struct RedirectPlan {
        rel: String,
        target: String,
        /// The target is an exported file other than a page. A stub page
        /// cannot stand in for an image or a style sheet; a link can.
        is_file: bool,
    }
    let mut broken_redirects: Vec<(String, Error)> = Vec::new();
    let mut redirects: Vec<RedirectPlan> = Vec::new();
    for entry in scope.entries() {
        let e = entry?;
        match e.dirent() {
            Dirent::Article(a) => articles.push((a.cluster, a.blob, dump_path(&e))),
            Dirent::Redirect(_) => {
                let rel = dump_path(&e);
                // Straight to the end of the chain, unless it is a circle.
                let target = match e.resolve() {
                    Err(Error::RedirectLoop) => e.get_redirect_entry(),
                    end => end,
                };
                let target = match target {
                    Ok(target) => target,
                    Err(error) => {
                        broken_redirects.push((rel, error));
                        continue;
                    }
                };
                // A target that is not exported gets no link: its name may
                // well be that of another file, or of the link itself.
                let is_file = scope.contains(&target)
                    && target
                        .get_item(false)
                        .is_ok_and(|item| !html::is_html_mime(item.mimetype()));
                redirects.push(RedirectPlan {
                    rel,
                    target: dump_path(&target),
                    is_file,
                });
            }
        }
    }

    let paths = articles
        .iter()
        .map(|(_, _, r)| r.as_str())
        .chain(redirects.iter().map(|r| r.rel.as_str()));
    let mut plan = plan_dump(paths, &dir, &exceptions_dir)?;
    let exiled_redirects = plan.exiled.split_off(articles.len());
    let exiled_articles = plan.exiled;
    let root = match plan.root {
        Some(existing) => existing,
        None => DumpRoot::open(&dir, plan.temp_namespace, true)?,
    };
    let errors = AtomicUsize::new(0);
    let errlog: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let fallback_paths: Mutex<HashMap<String, String>> = Mutex::new(HashMap::new());
    let record_fallback = |rel: &str, exc: &std::path::Path| {
        fallback_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(rel.to_owned(), exc.to_string_lossy().into_owned());
        // Unlike `eprintln!`, do not abandon the export when messages cannot
        // be written, for example to a log on a full disk.
        let _ = writeln!(
            io::stderr(),
            "Wrote {}/{rel} to {}",
            dir.display(),
            dir.join(exc).display()
        );
    };
    let log_failure = |dest: &std::path::Path, err: &io::Error| {
        errors.fetch_add(1, Ordering::Relaxed);
        errlog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!("{}: {}", dest.display(), err));
    };
    for (rel, error) in broken_redirects {
        log_failure(Path::new(&rel), &io::Error::other(error));
    }
    // Write an entry at its natural path, or — when `exiled` says its
    // path is occupied by a shallower entry — directly under
    // `_exceptions/`. A collision that slips through anyway (unusual
    // filesystems) still falls back to `_exceptions/` at runtime.
    // `attempt` performs the actual filesystem operation (file write
    // or symlink creation) against a root-relative path.
    let write_with_fallback =
        |rel: &str, exiled: bool, attempt: &dyn Fn(&PathBuf) -> io::Result<()>| {
            let dest = PathBuf::from(rel);
            if exiled {
                let exc = exception_dest(&exceptions_dir, rel);
                match attempt(&exc).map(|()| exc) {
                    Ok(exc) => record_fallback(rel, &exc),
                    Err(err) => log_failure(&dest, &err),
                }
                return;
            }
            match attempt(&dest) {
                Ok(()) => {}
                Err(err) if !plan.fixed_fallbacks && is_collision(&err) => {
                    let exc = exception_dest(&exceptions_dir, rel);
                    match attempt(&exc).map(|()| exc) {
                        Ok(exc) => record_fallback(rel, &exc),
                        Err(err2) => log_failure(&dest, &err2),
                    }
                }
                Err(err) => log_failure(&dest, &err),
            }
        };

    // Redirects can refer forward to another redirect. Record statically
    // known relocations before emitting any links, then record runtime
    // article fallbacks as they are written.
    for (RedirectPlan { rel, .. }, &exiled) in redirects.iter().zip(&exiled_redirects) {
        if exiled {
            fallback_paths
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    rel.clone(),
                    exception_dest(&exceptions_dir, rel)
                        .to_string_lossy()
                        .into_owned(),
                );
        }
    }

    // Pass 2 — extract articles grouped by cluster so each cluster is
    // decompressed exactly once. URL order visits clusters in a near-
    // random sequence on real archives (the scraper packs clusters in
    // crawl order, not URL order), which used to thrash the LRU and
    // re-decompress the same clusters hundreds of times. Clusters are
    // processed in parallel; `cluster_uncached` bypasses the shared
    // cache so peak memory is one decompressed cluster per thread.
    let mut arts: Vec<(u32, u32, String, bool)> = articles
        .into_iter()
        .zip(exiled_articles)
        .map(|((c, b, r), e)| (c, b, r, e))
        .collect();
    arts.sort_unstable_by_key(|a| (a.0, a.1));
    // One group per source cluster: (blob_idx, rel_path, exiled).
    type ClusterGroup = (u32, Vec<(u32, String, bool)>);
    let mut groups: Vec<ClusterGroup> = Vec::new();
    for (cluster, blob, rel, exiled) in arts {
        match groups.last_mut() {
            Some((c, v)) if *c == cluster => v.push((blob, rel, exiled)),
            _ => groups.push((cluster, vec![(blob, rel, exiled)])),
        }
    }
    // An unreadable cluster or blob costs only the entries stored in it.
    groups.par_iter().for_each(|(cluster_idx, blobs)| {
        let cluster = arc.cluster_uncached(*cluster_idx);
        for (blob_idx, rel, exiled) in blobs {
            let data = match &cluster {
                Ok(cluster) => cluster.blob(*blob_idx).map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            match data {
                Ok(data) => write_with_fallback(rel, *exiled, &|dest| root.write(dest, data)),
                Err(e) => log_failure(Path::new(rel), &io::Error::other(e)),
            }
        }
    });

    // Pass 3 — redirects. Both symlinks and HTML links are relative to the
    // actual destination of the stub, including the exception directory when
    // a source path collides.
    for (redirect, exiled) in redirects.iter().zip(exiled_redirects) {
        let relocated_target = fallback_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&redirect.target)
            .cloned();
        let target = relocated_target.as_deref().unwrap_or(&redirect.target);
        write_with_fallback(&redirect.rel, exiled, &|dest| {
            let target = relative_target(dest, target);
            if redirect.is_file || opts.redirect {
                match root.symlink(dest, &target) {
                    // Not every filesystem has links; settle for a stub then,
                    // unless links were asked for.
                    Err(error) if !opts.redirect && !is_collision(&error) => {}
                    result => return result,
                }
            }
            let url = redirect_url(&target);
            let html = format!(
                "<!DOCTYPE html><html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=utf-8\" /><meta http-equiv=\"refresh\" content=\"0;url={url}\" /></head><body></body></html>"
            );
            root.write(dest, html.as_bytes())
        });
    }

    let lines = errlog
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut log = String::new();
    for line in &lines {
        let _ = writeln!(io::stderr(), "{line}");
        log.push_str(line);
        log.push('\n');
    }
    // Only written when something failed (a clean dump leaves no log, like
    // upstream). The log is untrusted filesystem output too: never open it
    // by an absolute path, follow an existing link, or suppress a write
    // failure.
    if !log.is_empty() {
        root.write(std::path::Path::new("dump_errors.log"), log.as_bytes())?;
    }
    if errors.into_inner() > 0 {
        Ok(ExitCode::from(2))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

struct DumpPlan {
    exiled: Vec<bool>,
    fixed_fallbacks: bool,
    temp_namespace: usize,
    root: Option<DumpRoot>,
}

fn plan_dump<'a>(
    paths: impl Iterator<Item = &'a str> + Clone,
    dir: &Path,
    exceptions: &Path,
) -> Result<DumpPlan, Error> {
    let mut natural = HashSet::new();
    let mut fixed_fallbacks = false;
    let mut temp_namespaces = HashSet::new();
    let temp_prefix = format!(".zimdump-{}-", std::process::id());
    for rel in paths.clone() {
        if !natural.insert(rel) {
            return Err(io_err(&format!("ambiguous dump destination: {rel}")));
        }
        let path = Path::new(rel);
        if path.starts_with("dump_errors.log") {
            return Err(io_err(&format!(
                "dump destination conflicts with dump_errors.log: {rel}"
            )));
        }
        fixed_fallbacks |= path.starts_with(exceptions);
        for component in rel.split('/') {
            if let Some((namespace, _)) = component
                .strip_prefix(&temp_prefix)
                .and_then(|s| s.split_once('-'))
            {
                if let Ok(n) = namespace.parse::<usize>() {
                    temp_namespaces.insert(n);
                }
            }
        }
    }
    // No archive entry or required directory can share a publication temp
    // name. Unrelated pre-existing temp names are handled by O_EXCL.
    let temp_namespace = (0..).find(|n| !temp_namespaces.contains(n)).unwrap();
    let root = match DumpRoot::open(dir, temp_namespace, false) {
        Ok(root) => Some(root),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let mut exiled = Vec::new();
    let mut destinations = HashSet::new();
    for rel in paths {
        // A shallow file keeps its name; nested archive entries are exiled,
        // and so are other spellings of a name that is taken (see `dump_path`).
        let path = Path::new(rel);
        let mut fallback = rel != safe_path(rel)
            || path
                .ancestors()
                .skip(1)
                .any(|parent| parent.to_str().is_some_and(|p| natural.contains(p)));
        // Literal entries in the exception namespace can coincide with the
        // actual fallback for a pre-existing filesystem conflict. Determine
        // these routes read-only and freeze them before publication.
        if fixed_fallbacks && !fallback {
            if let Some(root) = &root {
                fallback = root.needs_fallback(path)?;
            }
        }
        if fixed_fallbacks {
            let dest = if fallback {
                exception_dest(exceptions, rel)
            } else {
                path.to_owned()
            };
            if let Some(dest) = destinations.replace(dest) {
                return Err(io_err(&format!(
                    "ambiguous dump destination: {}",
                    dest.display()
                )));
            }
        }
        exiled.push(fallback);
    }
    let conflicting_parent = destinations
        .iter()
        .flat_map(|dest| dest.ancestors().skip(1))
        .filter(|parent| destinations.contains(*parent))
        .min();
    if let Some(parent) = conflicting_parent {
        return Err(io_err(&format!(
            "ambiguous dump destination: {} is both a file and a directory",
            parent.display()
        )));
    }
    Ok(DumpPlan {
        exiled,
        fixed_fallbacks,
        temp_namespace,
        root,
    })
}

/// A directory capability: all archive-controlled traversal uses `openat`
/// with `O_NOFOLLOW`, and publication replaces directory entries atomically.
/// Keeping directory descriptors open avoids check-then-follow races when
/// a parent path is replaced with a symlink. Replacing (rather than
/// truncating) final files also leaves external hard-link targets intact.
#[cfg(unix)]
struct DumpRoot(std::os::fd::OwnedFd, usize);

#[cfg(unix)]
impl DumpRoot {
    const DIR_FLAGS: rustix::fs::OFlags = rustix::fs::OFlags::RDONLY
        .union(rustix::fs::OFlags::DIRECTORY)
        .union(rustix::fs::OFlags::NOFOLLOW)
        .union(rustix::fs::OFlags::CLOEXEC);

    fn open(path: &Path, temp_namespace: usize, create: bool) -> io::Result<Self> {
        // The caller may select a symlinked root. Resolve it once, then walk
        // every archive-controlled component relative to this descriptor.
        if create {
            std::fs::create_dir_all(path)?;
        }
        let path = std::fs::canonicalize(path)?;
        Ok(Self(
            rustix::fs::open(path, Self::DIR_FLAGS, rustix::fs::Mode::empty())?,
            temp_namespace,
        ))
    }

    fn parent<'a>(
        &self,
        path: &'a Path,
        create: bool,
    ) -> io::Result<(std::os::fd::OwnedFd, &'a std::ffi::OsStr)> {
        use rustix::fs::{mkdirat, openat, Mode};
        use rustix::io::Errno;
        use std::path::Component;

        let mut parts = path.components().peekable();
        let mut dir = self.0.try_clone()?;
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "non-relative dump path",
                ));
            };
            if parts.peek().is_none() {
                return Ok((dir, name));
            }
            let open = || openat(&dir, name, Self::DIR_FLAGS, Mode::empty());
            dir = match open() {
                Ok(next) => next,
                Err(Errno::NOENT) if create => {
                    match mkdirat(&dir, name, Mode::from_raw_mode(0o777)) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(error) => return Err(error.into()),
                    }
                    // Another process may have won mkdirat. Reopen with the
                    // same no-follow flags so a link can never become a parent.
                    open()?
                }
                Err(error) => return Err(error.into()),
            };
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty dump path",
        ))
    }

    fn needs_fallback(&self, path: &Path) -> io::Result<bool> {
        use rustix::fs::{statat, AtFlags, FileType};
        let (parent, name) = match self.parent(path, false) {
            Ok(parent) => parent,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) if is_collision(&e) => return Ok(true),
            Err(e) => return Err(e),
        };
        match statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(FileType::from_raw_mode(stat.st_mode) == FileType::Directory),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn publish(
        &self,
        path: &std::path::Path,
        create: impl Fn(&std::os::fd::OwnedFd, &str) -> io::Result<()>,
    ) -> io::Result<()> {
        use rustix::fs::{renameat, unlinkat, AtFlags};
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (parent, name) = self.parent(path, true)?;
        loop {
            let temp = format!(
                ".zimdump-{}-{}-{}",
                std::process::id(),
                self.1,
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            match create(&parent, &temp) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                result => result?,
            }
            if let Err(error) = renameat(&parent, temp.as_str(), &parent, name) {
                let _ = unlinkat(&parent, temp.as_str(), AtFlags::empty());
                return Err(error.into());
            }
            return Ok(());
        }
    }

    fn write(&self, path: &std::path::Path, data: &[u8]) -> io::Result<()> {
        use rustix::fs::{openat, unlinkat, AtFlags, Mode, OFlags};

        self.publish(path, |parent, name| {
            let fd = openat(
                parent,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o666),
            )?;
            let mut file = std::fs::File::from(fd);
            let result = file.write_all(data);
            if result.is_err() {
                let _ = unlinkat(parent, name, AtFlags::empty());
            }
            result
        })
    }

    fn symlink(&self, path: &std::path::Path, target: &str) -> io::Result<()> {
        self.publish(path, |parent, name| {
            Ok(rustix::fs::symlinkat(target, parent, name)?)
        })
    }
}

// std::fs path-based writes cannot guarantee confinement against Windows
// reparse-point races. Refuse extraction rather than claim a lexical path
// filter provides that guarantee (or silently omit --redirect output).
#[cfg(not(unix))]
struct DumpRoot;

#[cfg(not(unix))]
impl DumpRoot {
    fn needs_fallback(&self, _: &Path) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn open(_: &Path, _: usize, _: bool) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "root-confined extraction is not supported on this platform",
        ))
    }

    fn write(&self, _: &std::path::Path, _: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "root-confined extraction is not supported on this platform",
        ))
    }

    fn symlink(&self, _: &std::path::Path, _: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "root-confined extraction is not supported on this platform",
        ))
    }
}

/// Express a root-relative target from the directory containing `dest`, by
/// the shortest path.
fn relative_target(dest: &std::path::Path, target: &str) -> String {
    let directory = dest.parent().unwrap_or(Path::new(""));
    let mut target = target;
    let mut levels = 0;
    let mut sharing = true;
    for component in directory.components() {
        let shared = component
            .as_os_str()
            .to_str()
            .and_then(|name| target.strip_prefix(name)?.strip_prefix('/'))
            .filter(|rest| sharing && !rest.is_empty());
        match shared {
            Some(rest) => target = rest,
            None => {
                sharing = false;
                levels += 1;
            }
        }
    }
    "../".repeat(levels) + target
}

/// Encode filesystem path bytes as a URL, not a query/fragment or scheme. The
/// result may hold `'` and so belongs in a double-quoted attribute.
fn redirect_url(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/!'()*".contains(&byte) {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(out, "%{byte:02X}").unwrap();
        }
    }
    out
}

/// True for errors caused by a file-vs-directory path collision:
/// a parent component exists as a regular file (`NotADirectory` /
/// `AlreadyExists` from create_dir_all) or the destination itself
/// exists as a directory (`IsADirectory`).
fn is_collision(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory | io::ErrorKind::IsADirectory
    )
}

/// `DIR/_exceptions/<escaped-rel-path>` — the fallback location for
/// entries whose natural path collides. `/` is escaped as `%2f` (and
/// `%` as `%25`) so the entry lands as a single flat file, matching
/// upstream zimdump.
fn exception_dest(exceptions_dir: &std::path::Path, rel: &str) -> PathBuf {
    let mut esc = String::with_capacity(rel.len());
    for c in rel.chars() {
        match c {
            '%' => esc.push_str("%25"),
            '/' => esc.push_str("%2f"),
            '\\' if cfg!(windows) => esc.push_str("%5c"),
            ':' if cfg!(windows) => esc.push_str("%3a"),
            _ => esc.push(c),
        }
    }
    // Escaping `/` stops multi-segment traversal, but a path that is
    // exactly "." or ".." survives it and would name the exceptions dir
    // or its parent. Neither is a file we may write.
    if esc.is_empty() || esc == "." || esc == ".." {
        esc.insert(0, '_');
    }
    exceptions_dir.join(&*fit_name(&esc))
}

/// Shorten a file name that common filesystems would refuse, as real archives
/// have them. Like upstream, cut it and mark the cut with `~`, but follow that
/// with a digest rather than a running number: the same name then always gets
/// the same replacement, so redirects and directories keep leading to it.
fn fit_name(name: &str) -> Cow<'_, str> {
    const MAX_BYTES: usize = 255;
    if name.len() <= MAX_BYTES {
        return Cow::Borrowed(name);
    }
    let mark = format!("~{}", &hex_lower(&md5::compute(name))[..8]);
    let mut end = MAX_BYTES - mark.len();
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(name[..end].to_owned() + &mark)
}

/// Sanitize an entry path for use relative to the dump root. Entry
/// paths come from the (untrusted) archive, so rebuild from the
/// segments, dropping empty ones, `.` and `..` — otherwise a crafted
/// path like `../../home/user/.bashrc` would traverse out of `--dir`
/// and overwrite arbitrary files.
///
/// On Windows, `\` is also a separator and `:` marks a drive-absolute
/// path (`PathBuf::join("C:\\…")` REPLACES the dump root entirely), so
/// both are neutralized there too. On Unix they are ordinary filename
/// bytes and are left alone to keep dump fidelity for real archive
/// paths like `Category:Foo`. Names that are too long are shortened.
fn safe_path(p: &str) -> String {
    let is_sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let out: Vec<Cow<str>> = p
        .split(is_sep)
        .filter(|seg| {
            !seg.is_empty() && *seg != "." && *seg != ".." && !(cfg!(windows) && seg.contains(':'))
        })
        .map(fit_name)
        .collect();
    if out.is_empty() {
        // A path made entirely of traversal segments still needs a
        // filename so the entry dumps somewhere inside the root.
        "_".to_string()
    } else {
        out.join("/")
    }
}

// ---------------- helpers ----------------

fn io_err(msg: &str) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidInput, msg.to_string()))
}

fn hex_lower(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", x);
    }
    s
}

fn format_uuid(u: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7], u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15],
    )
}
