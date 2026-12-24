#![forbid(unsafe_code)]

//! `zimcheck` — CLI parity with kiwix `zim-tools`' `zimcheck`.
//!
//! Implements (and prints messages matching) every check upstream supports
//! that does not rely on a write side or the Xapian search index:
//!
//! | flag | check     | implemented |
//! |------|-----------|-------------|
//! | -C   | checksum  | ✓ (md5 of bytes preceding the trailing 16-byte digest) |
//! | -I   | integrity | ✓ (header sanity, every cluster parses, every dirent parses, all pointer lists in-bounds) |
//! | -0   | empty     | ✓ (any item with size 0 in `C`, or in `A`, `C` or `I` of a legacy archive) |
//! | -M   | metadata  | ✓ (mandatory keys, value lengths and formats, MIME types) |
//! | -F   | favicon   | ✓ (M/Illustration_48x48@1, or favicon[.png] in `-` or `I`) |
//! | -P   | main page | ✓ (header has main, follows redirect, item resolves) |
//! | -R   | redundant | ✓ (md5 every blob; report duplicates) |
//! | -L   | redirect  | ✓ (loops detected and reported) |
//! | -U   | url_internal | ✓ (href/src targets in HTML that are missing, absolute or out of bounds; empty ones are warnings) |
//! | -X   | url_external | ✓ (src targets outside the archive; no network IO) |
//!
//! Rules and messages follow zim-tools 3.8.0, observed by running it; the
//! intended differences are listed in `docs/zim-tools-3.8.0.md`.
//!
//! Output:
//!   default = upstream-style `[INFO]` / `[WARNING]` / `[ERROR]` lines plus a
//!            final `[INFO] Overall Test Status: Pass|Fail`.
//!   -J     = JSON (matches upstream's top-level shape: zimcheck_version,
//!            checks, file_name, file_uuid, status, logs).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::process::ExitCode;
use std::time::Instant;

use rayon::prelude::*;
use unicode_segmentation::UnicodeSegmentation;
use zimru::{md5, Archive, DirectoryRecord, Dirent, Error, NS_METADATA};

#[path = "_args.rs"]
mod args;
#[path = "_html.rs"]
mod html;
#[path = "_namespaces.rs"]
mod namespaces;

const VERSION: &str = "0.1.0";

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Check {
    Checksum,
    Integrity,
    Empty,
    Metadata,
    Favicon,
    MainPage,
    Redundant,
    UrlInternal,
    UrlExternal,
    UrlEmpty,
    Redirect,
}

impl Check {
    fn name(self) -> &'static str {
        match self {
            Check::Checksum => "checksum",
            Check::Integrity => "integrity",
            Check::Empty => "empty",
            Check::Metadata => "metadata",
            Check::Favicon => "favicon",
            Check::MainPage => "main_page",
            Check::Redundant => "redundant",
            Check::UrlInternal => "url_internal",
            Check::UrlExternal => "url_external",
            Check::UrlEmpty => "url_empty",
            Check::Redirect => "redirect",
        }
    }
    /// What the text report calls the check in front of its findings.
    fn title(self) -> &'static str {
        match self {
            Check::Checksum => "Checksum",
            Check::Integrity => "Integrity",
            Check::Empty => "Empty Article",
            Check::Metadata => "Metadata",
            Check::Favicon => "Favicon",
            Check::MainPage => "Main Page",
            Check::Redundant => "Redundant Data",
            Check::UrlInternal => "Internal URL",
            Check::UrlExternal => "External URL",
            Check::UrlEmpty => "Empty link",
            Check::Redirect => "Redirect Loop",
        }
    }
    fn all() -> Vec<Check> {
        vec![
            Check::Checksum,
            Check::Integrity,
            Check::Empty,
            Check::Metadata,
            Check::Favicon,
            Check::MainPage,
            Check::Redundant,
            Check::UrlInternal,
            Check::UrlExternal,
            Check::UrlEmpty,
            Check::Redirect,
        ]
    }
}

#[derive(Default)]
struct Opts {
    checks: HashSet<Check>,
    all: bool,
    json: bool,
    quick: bool,
    file: Option<String>,
}

fn main() -> ExitCode {
    // Restore normal Unix pipeline termination before starting any workers.
    #[cfg(unix)]
    sigpipe::reset();
    let args = match args::utf8_args("zimcheck") {
        Ok(args) => split_short_flags(args),
        Err(code) => return code,
    };
    let mut o = Opts::default();
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "-V" | "--version" => {
                println!("zimcheck (zimru) {VERSION}");
                return ExitCode::SUCCESS;
            }
            "-H" | "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "-A" | "--all" => o.all = true,
            "-C" | "--checksum" => {
                o.checks.insert(Check::Checksum);
            }
            "-I" | "--integrity" => {
                o.checks.insert(Check::Integrity);
            }
            "-0" | "--empty" => {
                o.checks.insert(Check::Empty);
            }
            "-M" | "--metadata" => {
                o.checks.insert(Check::Metadata);
            }
            "-F" | "--favicon" => {
                o.checks.insert(Check::Favicon);
            }
            "-P" | "--main" => {
                o.checks.insert(Check::MainPage);
            }
            "-R" | "--redundant" => {
                o.checks.insert(Check::Redundant);
            }
            "-U" | "--url_internal" => {
                o.checks.insert(Check::UrlInternal);
            }
            "-X" | "--url_external" => {
                o.checks.insert(Check::UrlExternal);
            }
            "-L" | "--redirect_loop" => {
                o.checks.insert(Check::Redirect);
            }
            // Findings are always detailed and there is no progress report;
            // accepted so upstream command lines keep working (see --help).
            "-D" | "--details" | "-B" | "--progress" => {}
            "-J" | "--json" => o.json = true,
            "-Q" | "--quick" => o.quick = true,
            _ if a.starts_with("-W") || a == "--threads" || a.starts_with("--threads=") => {
                let raw = if let Some(rest) = a.strip_prefix("--threads=") {
                    rest
                } else if let Some(rest) = a.strip_prefix("-W") {
                    if rest.is_empty() {
                        i += 1;
                        match args.get(i) {
                            Some(v) => v.as_str(),
                            None => {
                                eprintln!("zimcheck: option `{a}` requires a thread count");
                                return ExitCode::from(2);
                            }
                        }
                    } else {
                        rest.strip_prefix('=').unwrap_or(rest)
                    }
                } else {
                    i += 1;
                    match args.get(i) {
                        Some(v) => v.as_str(),
                        None => {
                            eprintln!("zimcheck: option `{a}` requires a thread count");
                            return ExitCode::from(2);
                        }
                    }
                };
                match raw.parse::<usize>().ok().filter(|&n| n >= 1) {
                    Some(n) => {
                        let _ = rayon::ThreadPoolBuilder::new()
                            .num_threads(n)
                            .build_global();
                    }
                    None => {
                        eprintln!("zimcheck: invalid thread count `{raw}`");
                        return ExitCode::from(2);
                    }
                }
            }
            _ if a.starts_with('-') => {
                eprintln!("zimcheck: unknown option `{a}`");
                return ExitCode::from(2);
            }
            _ => {
                if o.file.is_some() {
                    eprintln!("zimcheck: unexpected positional argument `{a}`");
                    return ExitCode::from(2);
                }
                o.file = Some(a.clone());
            }
        }
        i += 1;
    }
    let file = match o.file.clone() {
        Some(f) => f,
        None => {
            print_help();
            return ExitCode::from(2);
        }
    };

    if o.all || o.checks.is_empty() {
        for c in Check::all() {
            o.checks.insert(c);
        }
    }
    let runner = match Archive::open(&file) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[ERROR] Cannot open ZIM: {e}");
            return ExitCode::from(2);
        }
    };
    // Every check walks dirents and (in -A / -C) cluster bodies in
    // forward order, so a sequential-scan advisory pays off here.
    runner.advise_sequential_scan();
    let report = run_checks(&file, &runner, &o);
    let pass = report.pass;
    if o.json {
        report.print_json();
    } else {
        report.print_text();
    }
    if pass {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Expand combined value-less short flags: `-CI` means `-C -I`.
fn split_short_flags(args: Vec<String>) -> Vec<String> {
    let combined = |arg: &str| {
        arg.len() > 2
            && arg.strip_prefix('-').is_some_and(|flags| {
                flags
                    .bytes()
                    .all(|flag| b"ACI0MFPRUXLDBJQHhV".contains(&flag))
            })
    };
    args.into_iter()
        .flat_map(|arg| {
            if combined(&arg) {
                arg[1..].chars().map(|flag| format!("-{flag}")).collect()
            } else {
                vec![arg]
            }
        })
        .collect()
}

fn print_help() {
    println!(
        "Zimcheck checks the quality of a ZIM file.\n\nUsage:\n  zimcheck [options] [ZIMFILE]\n\nOptions:\n -A --all             run all tests. Default if no flags are given.\n -0 --empty           Empty content\n -C --checksum        Internal CheckSum Test\n -I --integrity       Low-level correctness/integrity checks\n -M --metadata        MetaData Entries\n -F --favicon         Favicon\n -P --main            Main page\n -R --redundant       Redundant data check\n -U --url_internal    URL check - Internal URLs\n -X --url_external    URL check - External URLs\n -D --details         accepted for compatibility, no effect (details are always shown)\n -B --progress        accepted for compatibility, no effect\n -J --json            Output in JSON format\n -Q --quick           Report at most one dangling and one external link per ZIM entry\n -H --help            Displays Help\n -V --version         Displays software version\n -L --redirect_loop   Checks for the existence of redirect loops\n -W --threads=N       count of threads to utilize (default: all logical CPUs)\n"
    );
}

/// Structured payload attached to each log entry, so the JSON output can
/// reproduce the per-check field shapes upstream emits.
enum JsonExtra {
    Plain,
    Checksum {
        archive_checksum: String,
    },
    MainPage {
        index: u32,
    },
    /// `-M` findings carry the message twice: once as `message`, once as
    /// `error` (upstream 3.8.0 emits both keys).
    Metadata,
    Empty {
        path: String,
    },
    EmptyLinks {
        article: String,
        count: usize,
    },
    Redundant {
        path1: String,
        path2: String,
    },
    /// One dangling-link group: every raw link in the article that
    /// normalizes to the same (missing) `normalized_link`.
    UrlInternal {
        article: String,
        links: Vec<String>,
        normalized_link: String,
    },
    /// A link that is invalid inside a ZIM whether or not its target
    /// exists: an absolute path (`/foo`), or one leading above the root.
    UrlInternalInvalid {
        article: String,
        link: String,
    },
    Redirect {
        entry_path: String,
    },
    UrlExternal {
        article: String,
        url: String,
    },
}

struct JsonLog {
    check: Check,
    level: &'static str, // "WARNING" or "ERROR"
    message: String,
    extra: JsonExtra,
}

#[derive(Default)]
struct Report {
    file_name: String,
    file_uuid: String,
    pass: bool,
    checks: Vec<Check>,
    /// Warnings emitted BEFORE the per-check phase (e.g. "integrity skipped"
    /// from libzim's preamble). Printed right after the preamble `[INFO]`s.
    preamble_warns: Vec<String>,
    /// Every output line in emission order, prefix included. zim-tools 3.8.0
    /// interleaves findings with the phase headers that produced them, so
    /// a single ordered stream is what reproduces the report.
    lines: Vec<String>,
    /// Structured entries used by the JSON renderer (in detection order).
    entries: Vec<JsonLog>,
    elapsed_secs: u64,
}

impl Report {
    fn add_preamble_warn<S: Into<String>>(&mut self, s: S) {
        self.preamble_warns.push(s.into());
    }
    fn add_info(&mut self, text: &str) {
        self.lines.push(format!("[INFO] {text}"));
    }
    /// A finding that does not fail the archive.
    fn add_warning(&mut self, check: Check, message: String, extra: JsonExtra) {
        self.add_finding(check, "WARNING", message, extra);
    }
    fn add_error(&mut self, check: Check, message: String, extra: JsonExtra) {
        self.add_finding(check, "ERROR", message, extra);
    }
    /// Record a finding in both reports. As upstream, a message that ends in
    /// a newline leaves a blank line in the text report.
    fn add_finding(
        &mut self,
        check: Check,
        level: &'static str,
        message: String,
        extra: JsonExtra,
    ) {
        self.lines
            .push(format!("[{level}] {}: {message}", check.title()));
        self.entries.push(JsonLog {
            check,
            level,
            message,
            extra,
        });
    }
    fn has_errors(&self) -> bool {
        self.entries.iter().any(|entry| entry.level == "ERROR")
    }

    fn print_text(&self) {
        println!("[INFO] Checking zim file {}", self.file_name);
        println!("[INFO] Zimcheck version is {VERSION}");
        for w in &self.preamble_warns {
            println!("[WARNING] {w}");
        }
        for line in &self.lines {
            println!("{line}");
        }
        println!(
            "[INFO] Overall Test Status: {}",
            if self.pass { "Pass" } else { "Fail" }
        );
        if self.elapsed_secs < 3 {
            println!("[INFO] Total time taken by zimcheck: <3 seconds.");
        } else {
            println!(
                "[INFO] Total time taken by zimcheck: {} seconds.",
                self.elapsed_secs
            );
        }
    }

    fn print_json(&self) {
        // Hand-rolled JSON to avoid pulling serde just for this.
        let esc = |s: &str| -> String {
            let mut out = String::with_capacity(s.len() + 2);
            for c in s.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => {
                        out.push_str(&format!("\\u{:04x}", c as u32));
                    }
                    c => out.push(c),
                }
            }
            out
        };
        println!("{{");
        println!("  \"zimcheck_version\" : \"{VERSION}\",");
        print!("  \"checks\" : [");
        for (i, c) in self.checks.iter().enumerate() {
            if i > 0 {
                print!(",");
            }
            print!("\n    \"{}\"", c.name());
        }
        println!("\n  ],");
        println!("  \"file_name\" : \"{}\",", esc(&self.file_name));
        println!("  \"file_uuid\" : \"{}\",", esc(&self.file_uuid));
        if self.entries.is_empty() {
            println!("  \"logs\" : [");
            println!("  ],");
        } else {
            println!("  \"logs\" : [");
            for (i, e) in self.entries.iter().enumerate() {
                if i > 0 {
                    println!(",");
                }
                println!("    {{");
                println!("      \"check\" : \"{}\",", e.check.name());
                println!("      \"level\" : \"{}\",", e.level);
                match &e.extra {
                    JsonExtra::Plain => {
                        println!("      \"message\" : \"{}\"", esc(&e.message));
                    }
                    JsonExtra::Checksum { archive_checksum } => {
                        println!("      \"message\" : \"{}\",", esc(&e.message));
                        println!("      \"archive_checksum\" : \"{archive_checksum}\"");
                    }
                    JsonExtra::MainPage { index } => {
                        println!("      \"message\" : \"{}\",", esc(&e.message));
                        println!("      \"main_page_index\" : \"{index}\"");
                    }
                    JsonExtra::EmptyLinks { article, count } => {
                        println!("      \"message\" : \"{}\",", esc(&e.message));
                        println!("      \"count\" : \"{count}\",");
                        println!("      \"path\" : \"{}\"", esc(article));
                    }
                    JsonExtra::Metadata => {
                        println!("      \"message\" : \"{}\",", esc(&e.message));
                        println!("      \"error\" : \"{}\"", esc(&e.message));
                    }
                    JsonExtra::Empty { path } => {
                        println!("      \"message\" : \"{}\",", esc(&e.message));
                        println!("      \"path\" : \"{}\"", esc(path));
                    }
                    JsonExtra::Redundant { path1, path2 } => {
                        println!("      \"message\" : \"{}\",", esc(&e.message));
                        println!("      \"path1\" : \"{}\",", esc(path1));
                        println!("      \"path2\" : \"{}\"", esc(path2));
                    }
                    JsonExtra::UrlInternal {
                        article,
                        links,
                        normalized_link,
                    } => {
                        println!("      \"message\" : \"{}\",", esc(&e.message));
                        println!("      \"links\" : [");
                        for (j, l) in links.iter().enumerate() {
                            let comma = if j + 1 == links.len() { "" } else { "," };
                            println!("        \"{}\"{comma}", esc(l));
                        }
                        println!("      ],");
                        println!("      \"normalized_link\" : \"{}\",", esc(normalized_link));
                        println!("      \"path\" : \"{}\"", esc(article));
                    }
                    JsonExtra::Redirect { entry_path } => {
                        println!("      \"message\" : \"{}\",", esc(&e.message));
                        println!("      \"entry_path\" : \"{}\"", esc(entry_path));
                    }
                    JsonExtra::UrlInternalInvalid { article, link } => {
                        println!("      \"message\" : \"{}\",", esc(&e.message));
                        println!("      \"link\" : \"{}\",", esc(link));
                        println!("      \"path\" : \"{}\"", esc(article));
                    }
                    JsonExtra::UrlExternal { article, url } => {
                        println!("      \"message\" : \"{}\",", esc(&e.message));
                        println!("      \"link\" : \"{}\",", esc(url));
                        println!("      \"path\" : \"{}\"", esc(article));
                    }
                }
                print!("    }}");
            }
            println!("\n  ],");
        }
        println!(
            "  \"status\" : {}",
            if self.pass { "true" } else { "false" }
        );
        println!("}}");
    }
}

fn run_checks(file: &str, arc: &Archive, o: &Opts) -> Report {
    let started = Instant::now();
    let mut report = Report {
        file_name: file.to_string(),
        file_uuid: format_uuid(&arc.header().uuid),
        checks: Check::all()
            .into_iter()
            .filter(|c| o.checks.contains(c))
            .collect(),
        ..Default::default()
    };

    // Upstream prints the "integrity skipped" WARNING whenever integrity is
    // not selected explicitly — including for -M, -F, -P, -L, -C alone.
    // It's a preamble warning, printed before the per-check INFO lines.
    if !o.checks.contains(&Check::Integrity) {
        report.add_preamble_warn(
            "Integrity check is skipped. Any detected errors may in fact be due to corrupted/invalid data."
                .to_string(),
        );
    }

    if o.checks.contains(&Check::Integrity) {
        report.add_info("Verifying ZIM-archive structure integrity...");
        if let Err(e) = check_integrity(arc) {
            let message = format!("ZIM file's low level structure is invalid: {e}");
            report.lines.push(format!("  [ERROR] {message}"));
            report.entries.push(JsonLog {
                check: Check::Integrity,
                level: "ERROR",
                message,
                extra: JsonExtra::Plain,
            });
        }
        // libzim runs checksum as part of integrity, skipping a separate step.
        if o.checks.contains(&Check::Checksum) {
            report.add_info(
                "Avoiding redundant checksum test (already performed by the integrity check).",
            );
        }
    } else if o.checks.contains(&Check::Checksum) {
        report.add_info("Verifying Internal Checksum...");
        match arc.check() {
            Ok(true) => {}
            Ok(false) => {
                report
                    .lines
                    .push("  [ERROR] Wrong Checksum in ZIM archive".to_string());
                let stored = arc.checksum().map(|digest| hex_lower(&digest));
                let archive_checksum = stored.unwrap_or_else(|e| e.to_string());
                report.add_error(
                    Check::Checksum,
                    format!("ZIM Archive Checksum in archive: {archive_checksum}\n"),
                    JsonExtra::Checksum { archive_checksum },
                );
            }
            Err(e) => report.add_error(
                Check::Checksum,
                format!("cannot verify: {e}"),
                JsonExtra::Plain,
            ),
        }
    }

    if o.checks.contains(&Check::Metadata) {
        report.add_info("Checking metadata...");
        check_metadata(arc, &mut report);
    }
    if o.checks.contains(&Check::Favicon) {
        report.add_info("Searching for Favicon...");
        check_favicon(arc, &mut report);
    }
    if o.checks.contains(&Check::MainPage) {
        report.add_info("Searching for main page...");
        check_main_page(arc, &mut report);
    }
    // -------- combined per-blob scan --------
    // empty / redundant / internal-url / external-url all need to read every
    // content blob; doing them in a single per-cluster parallel pass
    // (rather than four sequential iterations) is the biggest win on -A.
    let wanted = Wanted {
        empty: o.checks.contains(&Check::Empty),
        redundant: o.checks.contains(&Check::Redundant),
        internal: o.checks.contains(&Check::UrlInternal),
        external: o.checks.contains(&Check::UrlExternal),
    };

    // Upstream prints the content-phase header whenever ANY of the four
    // per-blob checks is selected (including `-R` alone), then emits that
    // phase's findings inline before moving to the next header.
    if wanted.empty || wanted.redundant || wanted.internal || wanted.external {
        report.add_info("Verifying Articles' content...");
        let scan = scan_content(arc, wanted);
        emit_per_entry_findings(&scan.findings, &mut report, o.quick);
        if wanted.redundant {
            report.add_info("Searching for redundant articles...");
            report
                .lines
                .push("  Verifying Similar Articles for redundancies...".to_string());
            emit_redundant(arc, scan.payloads, &mut report);
        }
    }
    if o.checks.contains(&Check::Redirect) {
        report.add_info("Checking for redirect loops...");
        check_redirect_loops(arc, &mut report);
    }

    let elapsed = started.elapsed();
    report.elapsed_secs = elapsed.as_secs();
    report.pass = !report.has_errors();
    report
}

type CheckResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// The MD5 of the file cannot be split over threads, so it is computed while
/// the others decode clusters. A structural error is more specific than a
/// wrong checksum and is reported first.
fn check_integrity(arc: &Archive) -> CheckResult {
    let (structure, checksum) = rayon::join(
        || check_structure(arc),
        || {
            if arc.has_checksum() {
                arc.check()
            } else {
                Ok(true)
            }
        },
    );
    structure?;
    if !checksum? {
        return Err("checksum mismatch".into());
    }
    Ok(())
}

fn check_structure(arc: &Archive) -> CheckResult {
    let h = arc.header();
    let n = h.entry_count;
    type Check = fn(&Archive) -> zimru::Result<bool>;
    // The pass over all entries below covers directory pointers and MIME types.
    let checks: [(Check, &str); 3] = [
        (Archive::check_dirent_order, "directory order"),
        (Archive::check_title_index, "title indices"),
        (Archive::check_cluster_ptrs, "cluster pointers"),
    ];
    let results: Vec<_> = checks.par_iter().map(|(check, _)| check(arc)).collect();
    for (valid, (_, name)) in results.into_iter().zip(checks) {
        if !valid? {
            return Err(format!("invalid {name}").into());
        }
    }
    for index in [h.main_page, h.layout_page] {
        if index != u32::MAX {
            arc.entry_by_url_index(index)?;
        }
    }
    let mut references: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut redirects = vec![None; n as usize];
    // Parse every dirent, including ones omitted by article/title listings.
    // A valid cluster table does not make an article's cluster/blob valid.
    for i in 0..n {
        let entry = arc.entry_by_url_index(i)?;
        match entry.dirent() {
            Dirent::Article(article) => {
                if article.cluster >= h.cluster_count {
                    return Err(Error::BadClusterIndex(article.cluster, h.cluster_count).into());
                }
                if arc.mime_list().get(article.mimetype).is_none() {
                    return Err(Error::BadMimeIndex(article.mimetype).into());
                }
                references
                    .entry(article.cluster)
                    .or_default()
                    .push(article.blob);
            }
            Dirent::Redirect(redirect) => {
                if redirect.redirect_index >= n {
                    return Err(Error::BadUrlIndex(redirect.redirect_index, n).into());
                }
                redirects[i as usize] = Some(redirect.redirect_index);
            }
        }
    }
    if walk_redirects(&redirects).contains(&Walk::Loops) {
        return Err(Error::RedirectLoop.into());
    }
    // Every cluster, including unreferenced ones, is validated. References
    // are checked in the same pass to decode compressed clusters only once.
    // Select failures by cluster index, independent of parallel scheduling.
    let first_err = (0..h.cluster_count)
        .into_par_iter()
        .filter_map(|c| {
            let blobs = references.get(&c).map(Vec::as_slice).unwrap_or(&[]);
            arc.validate_cluster_references(c, blobs)
                .err()
                .map(|e| (c, e))
        })
        .min_by_key(|(c, _)| *c);
    if let Some((_, e)) = first_err {
        return Err(e.into());
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Walk {
    Unvisited,
    /// On the chain currently being followed.
    Active,
    Ends,
    Loops,
}

/// Classify every entry of the redirect graph (`None` for non-redirects) by
/// whether following it terminates. Visits each entry once, so a chain costs
/// linear time and needs no arbitrary depth limit. Out-of-range targets
/// count as terminating; callers report those themselves.
fn walk_redirects(redirects: &[Option<u32>]) -> Vec<Walk> {
    let next = |index: usize| {
        redirects[index]
            .map(|target| target as usize)
            .filter(|&target| target < redirects.len())
    };
    let mut state = vec![Walk::Unvisited; redirects.len()];
    for start in 0..redirects.len() {
        let mut current = Some(start);
        let outcome = loop {
            let Some(index) = current else {
                break Walk::Ends;
            };
            match state[index] {
                Walk::Unvisited => state[index] = Walk::Active,
                Walk::Active => break Walk::Loops,
                known => break known,
            }
            current = next(index);
        };
        current = Some(start);
        while let Some(index) = current.filter(|&index| state[index] == Walk::Active) {
            state[index] = outcome;
            current = next(index);
        }
    }
    state
}

const REQUIRED_METADATA: &[&str] = &[
    "Name",
    "Title",
    "Language",
    "Creator",
    "Publisher",
    "Date",
    "Description",
    "Illustration_48x48@1",
];

/// What zim-tools 3.8.0 requires of the value of one metadata key. Lengths
/// count user-perceived characters.
struct MetadataRule {
    key: &'static str,
    min: usize,
    max: usize,
    format: Option<Format>,
}

/// A regular expression, reported verbatim, and its implementation.
type Format = (&'static str, fn(&[u8]) -> bool);

const fn rule(key: &'static str, min: usize, max: usize) -> MetadataRule {
    MetadataRule {
        key,
        min,
        max,
        format: None,
    }
}

const ANY: usize = usize::MAX;

/// Every key with a rule, in path order. Keys left out may hold anything.
const METADATA_RULES: &[MetadataRule] = &[
    MetadataRule {
        format: Some((COUNTER_REGEX_SRC, |value| {
            std::str::from_utf8(value).is_ok_and(counter_matches)
        })),
        ..rule("Counter", 0, ANY)
    },
    rule("Creator", 1, ANY),
    MetadataRule {
        format: Some((r"^\d\d\d\d-\d\d-\d\d$", is_date)),
        ..rule("Date", 10, 10)
    },
    rule("Description", 1, 80),
    rule("Flavour", 0, ANY),
    MetadataRule {
        format: Some((r"^\x89PNG\x0d\x0a\x1a\x0a", |value| {
            value.starts_with(b"\x89PNG\r\n\x1a\n")
        })),
        ..rule("Illustration_48x48@1", 0, ANY)
    },
    MetadataRule {
        format: Some((r"^\w{3}(,\w{3})*$", is_language_list)),
        ..rule("Language", 3, ANY)
    },
    rule("License", 0, ANY),
    rule("LongDescription", 0, 4000),
    rule("Name", 1, ANY),
    rule("Publisher", 1, ANY),
    rule("Relation", 0, ANY),
    rule("Scraper", 0, ANY),
    rule("Source", 0, ANY),
    rule("Tags", 0, ANY),
    rule("Title", 1, 30),
];

fn is_date(value: &[u8]) -> bool {
    value.len() == 10
        && value.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        })
}

fn is_language_list(value: &[u8]) -> bool {
    value
        .split(|b| *b == b',')
        .all(|code| code.len() == 3 && code.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_'))
}

/// The number of user-perceived characters (extended grapheme clusters);
/// each malformed UTF-8 sequence counts as one.
fn character_count(value: &[u8]) -> usize {
    value
        .utf8_chunks()
        .map(|chunk| {
            chunk.valid().graphemes(true).count() + usize::from(!chunk.invalid().is_empty())
        })
        .sum()
}

/// The shape zim-tools 3.8.0 requires of `M/Counter`. Reported verbatim in
/// the error message, so it is kept as the literal regex source rather than
/// being described in prose.
const COUNTER_REGEX_SRC: &str =
    r"^([a-zA-Z]+/[a-zA-Z0-9.\-+]+=\d+)(;[a-zA-Z0-9]+/[a-zA-Z0-9.\-+]+=\d+)*;?$";

/// `true` when `s` matches [`COUNTER_REGEX_SRC`]. Hand-rolled rather than
/// pulling in a regex crate for one fixed pattern: the grammar is
/// `mime=count` pairs joined by `;`, with an optional trailing `;`.
///
/// Real archives fail this routinely — a Counter listing
/// `image/svg+xml; charset=utf-8; profile="…"=676` carries mimetype
/// parameters whose spaces, `=` and `;` the grammar has no room for — which
/// is exactly why upstream started flagging it.
fn counter_matches(s: &str) -> bool {
    let mut rest = s;
    if let Some(stripped) = rest.strip_suffix(';') {
        rest = stripped;
    }
    if rest.is_empty() {
        return false;
    }
    for (i, pair) in rest.split(';').enumerate() {
        let Some((mime, count)) = pair.split_once('=') else {
            return false;
        };
        let Some((typ, sub)) = mime.split_once('/') else {
            return false;
        };
        // The first pair's type is [a-zA-Z]+, later ones [a-zA-Z0-9]+.
        let type_ok = if i == 0 {
            !typ.is_empty() && typ.bytes().all(|b| b.is_ascii_alphabetic())
        } else {
            !typ.is_empty() && typ.bytes().all(|b| b.is_ascii_alphanumeric())
        };
        if !type_ok {
            return false;
        }
        if sub.is_empty()
            || !sub
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        {
            return false;
        }
        if count.is_empty() || !count.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    true
}

/// The value and MIME type of a metadata key, `None` when it does not exist.
fn read_metadata(arc: &Archive, key: &str) -> Result<Option<(Vec<u8>, String)>, Error> {
    let entry = match arc.entry_by_ns_path(NS_METADATA, key) {
        Ok(entry) => entry,
        Err(Error::EntryNotFound) => return Ok(None),
        Err(error) => return Err(error),
    };
    let item = entry.get_item(true)?;
    Ok(Some((item.bytes()?, item.mimetype().to_string())))
}

fn check_metadata(arc: &Archive, report: &mut Report) {
    let mut errors = Vec::new();
    for key in REQUIRED_METADATA {
        if matches!(
            arc.entry_by_ns_path(NS_METADATA, key),
            Err(Error::EntryNotFound)
        ) {
            errors.push(format!("Missing mandatory metadata: {key}"));
        }
    }
    let mut description_len = None;
    let mut long_description_len = None;
    for rule in METADATA_RULES {
        let key = rule.key;
        let (value, mime) = match read_metadata(arc, key) {
            Ok(Some(found)) => found,
            Ok(None) => continue,
            Err(error) => {
                errors.push(format!("{key} cannot be read: {error}"));
                continue;
            }
        };
        match key {
            "Description" => description_len = Some(value.len()),
            "LongDescription" => long_description_len = Some(value.len()),
            _ => {}
        }
        if rule.min > 0 || rule.max < ANY {
            let length = character_count(&value);
            if length < rule.min {
                errors.push(format!(
                    "{key} must contain at least {} characters",
                    rule.min
                ));
            }
            if length > rule.max {
                errors.push(format!(
                    "{key} must contain at most {} characters",
                    rule.max
                ));
            }
        }
        if let Some((pattern, matches)) = rule.format {
            if !matches(&value) {
                errors.push(format!("{key} doesn't match regex: {pattern}"));
            }
        }
        let allowed: &[&str] = if key.starts_with("Illustration_") {
            &["image/png"]
        } else {
            &["text/plain", "text/plain;charset=utf-8"]
        };
        if !allowed.iter().any(|a| a.eq_ignore_ascii_case(&mime)) {
            errors.push(format!("{key} has wrong MIME type: {mime}"));
        }
    }
    // Upstream compares the two only when nothing else is wrong.
    if let (true, Some(short), Some(long)) =
        (errors.is_empty(), description_len, long_description_len)
    {
        if (1..short).contains(&long) {
            errors.push("LongDescription shouldn't be shorter than Description".to_string());
        }
    }
    for message in errors {
        report.add_error(Check::Metadata, message, JsonExtra::Metadata);
    }
}

fn check_favicon(arc: &Archive, report: &mut Report) {
    if namespaces::favicon(arc).is_none() {
        report.add_error(
            Check::Favicon,
            "Favicon is missing".to_string(),
            JsonExtra::Plain,
        );
    }
}

fn check_main_page(arc: &Archive, report: &mut Report) {
    let index = arc.header().main_page;
    let mut message = format!("Main Page Index stored in Archive Header: {index}");
    if arc.has_main_entry() {
        match arc.main_entry().and_then(|main| main.get_item(true)) {
            Ok(_) => return,
            Err(error) => message.push_str(&format!(" ({error})")),
        }
    }
    report.add_error(Check::MainPage, message, JsonExtra::MainPage { index });
}

/// The per-blob checks a scan has to do.
#[derive(Clone, Copy)]
struct Wanted {
    empty: bool,
    redundant: bool,
    internal: bool,
    external: bool,
}

/// The content paths of an archive. Nearly every link of a page leads to one,
/// and this spares it a search of the directory on disk. A 64-bit digest with a
/// random key stands for each path: large archives hold tens of millions.
#[derive(Default)]
struct PathSet {
    hasher: RandomState,
    digests: HashSet<u64>,
}

impl PathSet {
    fn insert(&mut self, path: &str) {
        self.digests.insert(self.hasher.hash_one(path));
    }

    fn contains(&self, path: &str) -> bool {
        self.digests.contains(&self.hasher.hash_one(path))
    }
}

/// A single article's findings from the combined content scan.
#[derive(Default)]
struct PerEntryFinding {
    url_index: u32,
    path: String,
    is_empty: bool,
    read_error: Option<String>,
    /// Number of links without a target. There is no flag of its own for
    /// these: they are counted along with the internal links.
    empty_links: usize,
    /// `(link, normalized target)`, character references decoded, for every in-archive link whose target is missing.
    dangling: Vec<(String, String)>,
    /// `(link, reason)` for links that are invalid inside a ZIM whether or
    /// not the target resolves.
    invalid: Vec<(String, &'static str)>,
    /// `src=` URLs that leave the archive (external dependencies).
    external: Vec<String>,
}

impl PerEntryFinding {
    fn is_clean(&self) -> bool {
        !self.is_empty
            && self.read_error.is_none()
            && self.empty_links == 0
            && self.dangling.is_empty()
            && self.invalid.is_empty()
            && self.external.is_empty()
    }
}

/// What the redundancy check remembers of an article.
struct Payload {
    size: usize,
    digest: [u8; 16],
    cluster: u32,
    url_index: u32,
}

/// Results of the content scan. Archives hold millions of entries, so the
/// articles without findings leave no more than a [`Payload`].
#[derive(Default)]
struct Scan {
    findings: Vec<PerEntryFinding>,
    payloads: Vec<Payload>,
}

/// One pass over every content article that runs all of empty / redundant
/// / internal-URL / external-URL checks together, parallelizing by cluster.
///
/// Each worker decompresses one cluster (without going through the archive's
/// shared cache), then iterates its blobs. The findings are then sorted into
/// URL-pointer order, so that the report is deterministic and matches upstream's
/// article ordering.
fn scan_content(arc: &Archive, wanted: Wanted) -> Scan {
    // (cluster_index, blob_index, dirent metadata, url-pointer index)
    struct BlobRef {
        url_index: u32,
        path: String,
        is_html: bool,
        may_be_empty: bool,
        blob: u32,
    }
    let mime_list = arc.mime_list();
    let mut by_cluster: HashMap<u32, Vec<BlobRef>> = HashMap::new();
    let mut failures = Vec::new();
    let mut paths = PathSet::default();
    for (index, entry) in arc.iter_by_path().enumerate() {
        let e = match entry {
            Ok(entry) => entry,
            Err(error) => {
                failures.push(PerEntryFinding {
                    url_index: index as u32,
                    path: format!("directory entry {index}"),
                    read_error: Some(error.to_string()),
                    ..Default::default()
                });
                continue;
            }
        };
        if !namespaces::is_content(arc, e.namespace()) {
            continue;
        }
        if wanted.internal {
            paths.insert(&namespaces::entry_path(arc, &e));
        }
        if e.is_redirect() {
            continue;
        }
        // Borrow the dirent (cloning it would copy url + title Strings
        // per entry) and reduce the mimetype to the one bit this scan
        // needs, instead of allocating a mimetype String per entry.
        let Dirent::Article(a) = e.dirent() else {
            continue;
        };
        let Some(mime) = mime_list.get(a.mimetype) else {
            failures.push(PerEntryFinding {
                url_index: e.index(),
                path: namespaces::entry_path(arc, &e),
                read_error: Some(Error::BadMimeIndex(a.mimetype).to_string()),
                ..Default::default()
            });
            continue;
        };
        let is_html = html::is_html_mime(mime);
        // Old archives keep scripts and other support files in `-`, where
        // upstream accepts empty ones.
        let may_be_empty = !matches!(e.namespace(), b'A' | b'C' | b'I');
        by_cluster.entry(a.cluster).or_default().push(BlobRef {
            url_index: e.index(),
            path: namespaces::entry_path(arc, &e),
            is_html,
            may_be_empty,
            blob: a.blob,
        });
    }
    // Sort each per-cluster slice by url_index so the final aggregation walks
    // entries in URL-pointer order (matching upstream output for the empty
    // and url-internal checks).
    for v in by_cluster.values_mut() {
        v.sort_by_key(|b| b.url_index);
    }
    let cluster_keys: Vec<u32> = {
        let mut k: Vec<u32> = by_cluster.keys().copied().collect();
        k.sort();
        k
    };

    // Parallel work across clusters.
    let mut scan = cluster_keys
        .par_iter()
        .map(|&cidx| {
            let blobs = by_cluster.get(&cidx).expect("cluster present");
            let cluster = match arc.cluster_uncached(cidx) {
                Ok(c) => c,
                Err(error) => {
                    let findings = blobs
                        .iter()
                        .map(|b| PerEntryFinding {
                            url_index: b.url_index,
                            path: b.path.clone(),
                            read_error: Some(format!("cluster {cidx}: {error}")),
                            ..Default::default()
                        })
                        .collect();
                    return Scan {
                        findings,
                        payloads: Vec::new(),
                    };
                }
            };
            let mut out = Scan::default();
            for b in blobs {
                let mut f = PerEntryFinding {
                    url_index: b.url_index,
                    ..Default::default()
                };
                let bytes = match cluster.blob(b.blob) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        f.read_error = Some(format!("cluster {cidx}, blob {}: {error}", b.blob));
                        f.path.clone_from(&b.path);
                        out.findings.push(f);
                        continue;
                    }
                };
                f.is_empty = wanted.empty && bytes.is_empty() && !b.may_be_empty;
                if wanted.redundant && !bytes.is_empty() {
                    out.payloads.push(Payload {
                        size: bytes.len(),
                        digest: md5::compute(bytes),
                        cluster: cidx,
                        url_index: b.url_index,
                    });
                }
                if (wanted.internal || wanted.external) && b.is_html {
                    // Links are ASCII-delimited, so a page in another encoding
                    // is still worth scanning.
                    // Checking first is several times faster than converting,
                    // which walks even valid text byte by byte.
                    let text = std::str::from_utf8(bytes)
                        .map_or_else(|_| String::from_utf8_lossy(bytes), Cow::Borrowed);
                    for (kind, link) in extract_link_targets(&text) {
                        let decoded = html::decode_entities(link);
                        let link = normalize_url_whitespace(&decoded);
                        if link.is_empty() {
                            f.empty_links += usize::from(wanted.internal);
                            continue;
                        }
                        if wanted.external && kind == "src" && is_external(&link) {
                            f.external.push(link.to_string());
                        }
                        if wanted.internal {
                            classify_internal_link(arc, &paths, &b.path, &link, &mut f);
                        }
                    }
                }
                if !f.is_clean() {
                    f.path.clone_from(&b.path);
                    out.findings.push(f);
                }
            }
            out
        })
        .reduce(Scan::default, |mut acc, mut part| {
            acc.findings.append(&mut part.findings);
            acc.payloads.append(&mut part.payloads);
            acc
        });

    // Aggregate in url-pointer order so the report is deterministic.
    scan.findings.append(&mut failures);
    scan.findings.sort_by_key(|f| f.url_index);
    scan
}

/// Drop what a browser ignores in a URL: surrounding white space, and line
/// breaks and tabs anywhere.
fn normalize_url_whitespace(url: &str) -> Cow<'_, str> {
    let url = url.trim_ascii();
    if url.contains(['\t', '\n', '\r']) {
        Cow::Owned(url.replace(['\t', '\n', '\r'], ""))
    } else {
        Cow::Borrowed(url)
    }
}

/// Whether a resource at `url` has to be fetched from outside the archive.
fn is_external(url: &str) -> bool {
    let is_data = url
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"));
    url.starts_with("//") || (has_scheme(url) && !is_data)
}

/// Classify one non-empty link from article `base`, a qualified path, as an
/// invalid link, a dangling in-archive link, or fine.
fn classify_internal_link(
    arc: &Archive,
    paths: &PathSet,
    base: &str,
    link: &str,
    f: &mut PerEntryFinding,
) {
    // Protocol-relative (`//host/x`) and scheme'd (`mailto:`, `data:`, …)
    // links leave the archive; a bare `#frag` or `?query` stays on the page.
    if link.starts_with("//") || link.starts_with(['#', '?']) || has_scheme(link) {
        return;
    }
    if link.starts_with('/') {
        // Reported regardless of whether the target resolves.
        f.invalid.push((link.to_string(), "an absolute path link"));
        return;
    }
    let path = percent_decode(normalize_link_target(link));
    let Some(resolved) = resolve_relative(base, &path) else {
        f.invalid.push((link.to_string(), "out of bounds"));
        return;
    };
    if !paths.contains(&resolved) && namespaces::find_content(arc, &resolved).is_err() {
        f.dangling.push((link.to_string(), resolved));
    }
}

/// Strip the trailing fragment-or-query component from a link, matching
/// zim-tools 3.8.0: it cuts at the **last** `#` or `?` in the string, not at
/// the first. The distinction is observable — `a.html?x=1#f` normalizes to
/// `a.html?x=1` (only `#f` is removed), while `a.html#sec?q` normalizes to
/// `a.html#sec`. Both then fail to resolve, which is why upstream reports
/// links carrying both markers as dangling even when the underlying article
/// exists. Reproducing the rule (rather than stripping both markers, which
/// is what a naive reading suggests) is what keeps `-U`/`-A` finding counts
/// equal to upstream's.
fn normalize_link_target(target: &str) -> &str {
    match target.rfind(['#', '?']) {
        Some(i) => &target[..i],
        None => target,
    }
}

/// Emit the per-article findings of the content phase in URL-pointer order,
/// interleaved the way 3.8.0 prints them. `quick` keeps only the first
/// dangling target and the first external link of each article.
fn emit_per_entry_findings(findings: &[PerEntryFinding], report: &mut Report, quick: bool) {
    let limit = if quick { 1 } else { usize::MAX };
    for f in findings {
        let path = &f.path;
        if let Some(error) = &f.read_error {
            let check = [
                Check::Integrity,
                Check::Empty,
                Check::Redundant,
                Check::UrlInternal,
                Check::UrlExternal,
            ]
            .into_iter()
            .find(|check| report.checks.contains(check))
            .expect("content check selected");
            let message = format!("Cannot read article {path}: {error}");
            report.add_error(check, message, JsonExtra::Plain);
            continue;
        }
        if f.is_empty {
            report.add_error(
                Check::Empty,
                format!("Entry {path} is empty"),
                JsonExtra::Empty { path: path.clone() },
            );
        }
        for (link, reason) in &f.invalid {
            report.add_error(
                Check::UrlInternal,
                format!("{link} is {reason}. Article: {path}"),
                JsonExtra::UrlInternalInvalid {
                    article: path.clone(),
                    link: link.clone(),
                },
            );
        }
        if f.empty_links > 0 {
            report.add_warning(
                Check::UrlEmpty,
                format!("Found {} empty links in article: {path}", f.empty_links),
                JsonExtra::EmptyLinks {
                    article: path.clone(),
                    count: f.empty_links,
                },
            );
        }
        // One block per distinct target, in ascending order, listing every
        // link that leads to it in document order.
        let mut groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (link, target) in &f.dangling {
            groups.entry(target).or_default().push(link);
        }
        for (target, links) in groups.into_iter().take(limit) {
            let mut message = format!("Dangling link(s) in article '{path}':\n");
            for link in &links {
                message.push_str(&format!("  - '{link}' (resolves to '{target}')\n"));
            }
            report.add_error(
                Check::UrlInternal,
                message,
                JsonExtra::UrlInternal {
                    article: path.clone(),
                    links: links.iter().map(|link| link.to_string()).collect(),
                    normalized_link: target.to_string(),
                },
            );
        }
        for url in f.external.iter().take(limit) {
            report.add_error(
                Check::UrlExternal,
                format!("{url} is an external dependence in article {path}"),
                JsonExtra::UrlExternal {
                    article: path.clone(),
                    url: url.clone(),
                },
            );
        }
    }
}

/// Report every article whose payload repeats that of an earlier one, paired
/// with the first article that has it. As upstream, articles count in the
/// order of their clusters, and by path within one.
fn emit_redundant(arc: &Archive, mut payloads: Vec<Payload>, report: &mut Report) {
    payloads.sort_unstable_by_key(|p| (p.size, p.digest, p.cluster, p.url_index));
    let mut groups: Vec<&[Payload]> = payloads
        .chunk_by(|a, b| (a.size, a.digest) == (b.size, b.digest))
        .filter(|group| group.len() > 1)
        .collect();
    groups.sort_by_key(|group| (group[0].size, group[0].cluster, group[0].url_index));
    let path = |payload: &Payload| match arc.entry_by_url_index(payload.url_index) {
        Ok(entry) => namespaces::entry_path(arc, &entry),
        Err(_) => format!("directory entry {}", payload.url_index),
    };
    for group in groups {
        let original = path(&group[0]);
        for copy in &group[1..] {
            let copy = path(copy);
            report.add_warning(
                Check::Redundant,
                format!("{original} and {copy}"),
                JsonExtra::Redundant {
                    path1: original.clone(),
                    path2: copy,
                },
            );
        }
    }
}

fn check_redirect_loops(arc: &Archive, report: &mut Report) {
    let n = arc.entry_count();
    let mut redirects = Vec::with_capacity(n as usize);
    for (index, entry) in arc.iter_by_path().enumerate() {
        redirects.push(match entry {
            Ok(entry) => match entry.dirent() {
                Dirent::Redirect(redirect) => Some(redirect.redirect_index),
                Dirent::Article(_) => None,
            },
            // Old archives may hold deleted-entry markers; those are not
            // redirects. Anything else unreadable might be one.
            Err(error) => {
                let record = arc.directory_record(index as u32);
                if !matches!(record, Ok(DirectoryRecord::Retired { .. })) {
                    report.add_error(
                        Check::Redirect,
                        format!("Cannot read directory entry {index}: {error}"),
                        JsonExtra::Plain,
                    );
                }
                None
            }
        });
    }
    let states = walk_redirects(&redirects);
    for (index, (target, state)) in redirects.iter().zip(states).enumerate() {
        let Some(target) = target else { continue };
        let problem = if *target >= n {
            format!("Redirect to missing entry {target}")
        } else if state == Walk::Loops {
            "Redirect loop exists".to_string()
        } else {
            continue;
        };
        let path = arc
            .entry_by_url_index(index as u32)
            .map(|entry| namespaces::entry_path(arc, &entry))
            .unwrap_or_else(|_| format!("directory entry {index}"));
        report.add_error(
            Check::Redirect,
            format!("{problem} from entry {path}\n"),
            JsonExtra::Redirect { entry_path: path },
        );
    }
}

/// True when the URL begins with a `scheme:` prefix (RFC 3986 ALPHA *( ALPHA
/// / DIGIT / "+" / "-" / "." ) ":"). Used to short-circuit the internal-URL
/// check so we don't flag `geo:`, `tel:`, `data:`, `mailto:`, etc. as
/// dangling in-archive references.
fn has_scheme(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    for (i, b) in bytes.iter().enumerate() {
        match *b {
            b':' if i > 0 => return true,
            b'/' | b'?' | b'#' => return false,
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'+' | b'-' | b'.' => continue,
            _ => return false,
        }
    }
    false
}

/// Pull `href`/`src` attribute values out of an HTML blob, in document
/// order.
///
/// The scan is tag-aware: it reads attributes only inside a `<name …>` tag
/// (honouring quoted values, which may legally contain `>`), and skips
/// comments and the raw text of `<script>` and `<style>`.
///
/// That structure is what keeps escaped markup out of the results. Wikipedia
/// articles routinely *display* markup as text — `&lt;a href="./Foo"` inside a
/// table cell — and a scanner that just searches for `href=` anywhere in the
/// blob reports every such example as a link, inventing dangling-link and
/// external-dependency findings that upstream (which parses the HTML) does
/// not report.
fn extract_link_targets(html: &str) -> Vec<(&'static str, &str)> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        if rest.starts_with("!--") {
            // The opening dashes may close it as well: `<!-->` is empty.
            let Some(end) = rest[1..].find("-->") else {
                break;
            };
            rest = &rest[1 + end + 3..];
            continue;
        }
        if !rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
            continue; // text such as `a < b`, an end tag or a doctype
        }
        let (tag, tail) = split_at_any(rest, NAME_END);
        rest = scan_attributes(tail, &mut out);
        let raw_text_end = if tag.eq_ignore_ascii_case("script") {
            "</script"
        } else if tag.eq_ignore_ascii_case("style") {
            "</style"
        } else {
            continue;
        };
        match html::find_ascii_ci(rest.as_bytes(), raw_text_end.as_bytes()) {
            Some(end) => rest = &rest[end..],
            None => break,
        }
    }
    out
}

/// Collect the `href`/`src` values of the tag whose attributes start at
/// `rest`, and return what follows the tag's closing `>`.
fn scan_attributes<'a>(mut rest: &'a str, out: &mut Vec<(&'static str, &'a str)>) -> &'a str {
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        if rest.is_empty() {
            return rest;
        }
        if let Some(tail) = rest.strip_prefix('>') {
            return tail;
        }
        // A leading `=` belongs to the (malformed) name, which also
        // guarantees progress.
        let first = rest.chars().next().map_or(0, char::len_utf8);
        let (tail_of_name, _) = split_at_any(&rest[first..], NAME_END);
        let (name, tail) = rest.split_at(first + tail_of_name.len());
        rest = tail;
        let Some(tail) = rest.trim_ascii_start().strip_prefix('=') else {
            continue;
        };
        let tail = tail.trim_ascii_start();
        let value;
        if let Some(quote) = tail.chars().next().filter(|c| matches!(c, '"' | '\'')) {
            let Some((quoted, after)) = tail[1..].split_once(quote) else {
                return ""; // unterminated: the rest of the page is the value
            };
            (value, rest) = (quoted, after);
        } else {
            (value, rest) = split_at_any(tail, VALUE_END);
        }
        for kind in ["href", "src"] {
            if name.eq_ignore_ascii_case(kind) {
                out.push((kind, value));
            }
        }
    }
}

/// What ends a tag or attribute name, and an unquoted attribute value.
const NAME_END: &[char] = &[' ', '\t', '\n', '\x0c', '\r', '/', '>', '='];
const VALUE_END: &[char] = &[' ', '\t', '\n', '\x0c', '\r', '>'];

fn split_at_any<'a>(text: &'a str, delimiters: &[char]) -> (&'a str, &'a str) {
    text.split_at(text.find(delimiters).unwrap_or(text.len()))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(a), Some(b)) = (h1, h2) {
                out.push((a * 16 + b) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolve `target`, a relative reference, against the article path `base`;
/// `None` when it leads above the archive root. Empty segments and a trailing
/// slash are significant: `dir//x`, `dir/` and `dir` are different entries,
/// and `.` or `..` at the end stands for a directory.
fn resolve_relative(base: &str, target: &str) -> Option<String> {
    let mut parts: Vec<&str> = base.split('/').collect();
    parts.pop(); // drop file
    let mut segments = target.split('/').peekable();
    while let Some(segment) = segments.next() {
        match segment {
            "." => {}
            ".." => {
                parts.pop()?;
            }
            name => {
                parts.push(name);
                continue;
            }
        }
        if segments.peek().is_none() {
            parts.push("");
        }
    }
    Some(parts.join("/"))
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn format_uuid(u: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7], u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15],
    )
}
