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
//! | -0   | empty     | ✓ (any item with size 0 in a content namespace) |
//! | -M   | metadata  | ✓ (presence of mandatory metadata keys) |
//! | -F   | favicon   | ✓ (M/Illustration_48x48@1) |
//! | -P   | main page | ✓ (header has main, follows redirect, item resolves) |
//! | -R   | redundant | ✓ (md5 every blob; report duplicates) |
//! | -L   | redirect  | ✓ (loops detected and reported) |
//! | -U   | url_internal | ⚠ best effort (parses href/src targets in HTML and reports broken ones) |
//! | -X   | url_external | ✓ (counts only, no network IO; matches upstream behavior of not actually fetching) |
//!
//! Output:
//!   default = upstream-style `[INFO]` / `[WARNING]` / `[ERROR]` lines plus a
//!            final `[INFO] Overall Test Status: Pass|Fail`.
//!   -J     = JSON (matches upstream's top-level shape: zimcheck_version,
//!            checks, file_name, file_uuid, status, logs).

use std::collections::{HashMap, HashSet};
use std::process::ExitCode;
use std::time::Instant;

use rayon::prelude::*;
use zimru::{Archive, DirectoryRecord, Dirent, Error};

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
                    .all(|flag| b"ACI0MFPRUXLDBJHhV".contains(&flag))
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
        "Zimcheck checks the quality of a ZIM file.\n\nUsage:\n  zimcheck [options] [ZIMFILE]\n\nOptions:\n -A --all             run all tests. Default if no flags are given.\n -0 --empty           Empty content\n -C --checksum        Internal CheckSum Test\n -I --integrity       Low-level correctness/integrity checks\n -M --metadata        MetaData Entries\n -F --favicon         Favicon\n -P --main            Main page\n -R --redundant       Redundant data check\n -U --url_internal    URL check - Internal URLs\n -X --url_external    URL check - External URLs\n -D --details         accepted for compatibility, no effect (details are always shown)\n -B --progress        accepted for compatibility, no effect\n -J --json            Output in JSON format\n -H --help            Displays Help\n -V --version         Displays software version\n -L --redirect_loop   Checks for the existence of redirect loops\n -W --threads=N       count of threads to utilize (default: all logical CPUs)\n"
    );
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Bucket {
    Info,
    Warning,
    Error,
}

struct LogLine {
    bucket: Bucket,
    /// `true` => print with the `[BUCKET]` prefix; `false` => indented body
    /// line that follows a header in the same bucket.
    is_header: bool,
    text: String,
}

/// Structured payload attached to each log entry, so the JSON output can
/// reproduce the per-check field shapes upstream emits.
enum JsonExtra {
    Plain,
    /// `-M` findings carry the message twice: once as `message`, once as
    /// `error` (upstream 3.8.0 emits both keys).
    Metadata,
    Empty {
        path: String,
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
    /// Every log line in emission order. zim-tools 3.8.0 interleaves
    /// findings with the phase headers that produced them (a dangling-link
    /// error prints inside the "Verifying Articles' content..." phase, not
    /// in a trailing block), so a single ordered stream is what reproduces
    /// the report — bucketing by severity the way 3.6.0 did would reorder it.
    lines: Vec<LogLine>,
    /// Number of `[ERROR]` header lines emitted; drives Pass/Fail.
    error_count: usize,
    /// Structured entries used by the JSON renderer (in detection order).
    entries: Vec<JsonLog>,
    elapsed_secs: u64,
}

impl Report {
    fn add_preamble_warn<S: Into<String>>(&mut self, s: S) {
        self.preamble_warns.push(s.into());
    }
    fn add_info<S: Into<String>>(&mut self, s: S) {
        self.lines.push(LogLine {
            bucket: Bucket::Info,
            is_header: true,
            text: s.into(),
        });
    }
    fn add_info_body<S: Into<String>>(&mut self, s: S) {
        self.lines.push(LogLine {
            bucket: Bucket::Info,
            is_header: false,
            text: s.into(),
        });
    }
    fn add_warn<S: Into<String>>(&mut self, s: S) {
        self.lines.push(LogLine {
            bucket: Bucket::Warning,
            is_header: true,
            text: s.into(),
        });
    }
    /// Record a failure in both reports: `text` is the `[ERROR]` line,
    /// `message` and `extra` the JSON log entry.
    fn add_error<S: Into<String>>(
        &mut self,
        check: Check,
        text: S,
        message: String,
        extra: JsonExtra,
    ) {
        self.error_count += 1;
        self.lines.push(LogLine {
            bucket: Bucket::Error,
            is_header: true,
            text: text.into(),
        });
        self.entries.push(JsonLog {
            check,
            level: "ERROR",
            message,
            extra,
        });
    }
    /// [`Report::add_error`] for failures with nothing to add to the message.
    fn add_plain_error<S: Into<String>>(&mut self, check: Check, message: S) {
        let message = message.into();
        self.add_error(check, message.clone(), message, JsonExtra::Plain);
    }
    fn add_error_body<S: Into<String>>(&mut self, _c: Check, s: S) {
        self.lines.push(LogLine {
            bucket: Bucket::Error,
            is_header: false,
            text: s.into(),
        });
    }
    /// A bare newline. Upstream terminates each dangling-link block with one.
    fn add_blank(&mut self) {
        self.lines.push(LogLine {
            bucket: Bucket::Info,
            is_header: false,
            text: String::new(),
        });
    }
    fn has_errors(&self) -> bool {
        self.error_count > 0
    }

    fn print_text(&self) {
        println!("[INFO] Checking zim file {}", self.file_name);
        println!("[INFO] Zimcheck version is {VERSION}");
        for w in &self.preamble_warns {
            println!("[WARNING] {w}");
        }
        for l in &self.lines {
            match (l.bucket, l.is_header) {
                (Bucket::Info, true) => println!("[INFO] {}", l.text),
                (Bucket::Info, false) => println!("{}", l.text),
                (Bucket::Warning, true) => println!("[WARNING] {}", l.text),
                (Bucket::Warning, false) => println!("{}", l.text),
                (Bucket::Error, true) => println!("[ERROR] {}", l.text),
                (Bucket::Error, false) => println!("{}", l.text),
            }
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
        report.add_info("Verifying ZIM-archive structure integrity...".to_string());
        if let Err(e) = check_integrity(arc) {
            report.add_plain_error(
                Check::Integrity,
                format!("ZIM file's low level structure is invalid: {e}"),
            );
        }
        // libzim runs checksum as part of integrity, skipping a separate step.
        if o.checks.contains(&Check::Checksum) {
            report.add_info(
                "Avoiding redundant checksum test (already performed by the integrity check)."
                    .to_string(),
            );
        }
    } else if o.checks.contains(&Check::Checksum) {
        report.add_info("Verifying Internal Checksum...".to_string());
        match arc.check() {
            Ok(true) => {}
            Ok(false) => report.add_plain_error(Check::Checksum, "Wrong Checksum"),
            Err(e) => report.add_plain_error(Check::Checksum, format!("checksum error: {e}")),
        }
    }

    if o.checks.contains(&Check::Metadata) {
        report.add_info("Checking metadata...".to_string());
        check_metadata(arc, &mut report);
    }
    if o.checks.contains(&Check::Favicon) {
        report.add_info("Searching for Favicon...".to_string());
        check_favicon(arc, &mut report);
    }
    if o.checks.contains(&Check::MainPage) {
        report.add_info("Searching for main page...".to_string());
        check_main_page(arc, &mut report);
    }
    // -------- combined per-blob scan --------
    // empty / redundant / internal-url / external-url all need to read every
    // content blob; doing them in a single per-cluster parallel pass
    // (rather than four sequential iterations) is the biggest win on -A.
    let need_empty = o.checks.contains(&Check::Empty) || o.checks.contains(&Check::UrlEmpty);
    let need_redundant = o.checks.contains(&Check::Redundant);
    let need_url_int = o.checks.contains(&Check::UrlInternal);
    let need_url_ext = o.checks.contains(&Check::UrlExternal);
    let need_any_content = need_empty || need_redundant || need_url_int || need_url_ext;

    // Upstream prints the content-phase header whenever ANY of the four
    // per-blob checks is selected (including `-R` alone), then emits that
    // phase's findings inline before moving to the next header.
    if need_any_content {
        report.add_info("Verifying Articles' content...".to_string());
        let findings = scan_content(arc, need_empty, need_redundant, need_url_int, need_url_ext);
        emit_per_entry_findings(
            &findings,
            &mut report,
            need_empty,
            need_url_int,
            need_url_ext,
        );
        if need_redundant {
            report.add_info("Searching for redundant articles...".to_string());
            report.add_info_body("  Verifying Similar Articles for redundancies...".to_string());
            emit_redundant(&findings, &mut report);
        }
    }
    if o.checks.contains(&Check::Redirect) {
        report.add_info("Checking for redirect loops...".to_string());
        check_redirect_loops(arc, &mut report);
    }

    let elapsed = started.elapsed();
    report.elapsed_secs = elapsed.as_secs();
    report.pass = !report.has_errors();
    report
}

fn check_integrity(arc: &Archive) -> Result<(), Error> {
    let h = arc.header();
    let n = h.entry_count;
    for (valid, name) in [
        (arc.check_dirent_ptrs()?, "directory pointers"),
        (arc.check_dirent_order()?, "directory order"),
        (arc.check_title_index()?, "title indices"),
        (arc.check_cluster_ptrs()?, "cluster pointers"),
        (arc.check_mimetypes()?, "mimetype references"),
    ] {
        if !valid {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid {name}"),
            )));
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
                    return Err(Error::BadClusterIndex(article.cluster, h.cluster_count));
                }
                if arc.mime_list().get(article.mimetype).is_none() {
                    return Err(Error::BadMimeIndex(article.mimetype));
                }
                references
                    .entry(article.cluster)
                    .or_default()
                    .push(article.blob);
            }
            Dirent::Redirect(redirect) => {
                if redirect.redirect_index >= n {
                    return Err(Error::BadUrlIndex(redirect.redirect_index, n));
                }
                redirects[i as usize] = Some(redirect.redirect_index);
            }
        }
    }
    if walk_redirects(&redirects).contains(&Walk::Loops) {
        return Err(Error::RedirectLoop);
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
        return Err(e);
    }
    // MD5 trailer
    if h.has_checksum() && !arc.check()? {
        return Err(Error::ChecksumMismatch {
            expected: "stored".into(),
            computed: "computed".into(),
        });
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
    "Title",
    "Description",
    "Language",
    "Creator",
    "Publisher",
    "Date",
    "Name",
];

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

fn check_metadata(arc: &Archive, report: &mut Report) {
    let keys: HashSet<String> = arc.get_metadata_keys().into_iter().collect();
    for k in REQUIRED_METADATA {
        if !keys.contains(*k) {
            let msg = format!("Missing mandatory metadata: {k}");
            report.add_error(Check::Metadata, msg.clone(), msg, JsonExtra::Metadata);
        }
    }
    if let Ok(counter) = arc.metadata_str("Counter") {
        if !counter_matches(&counter) {
            let msg = format!("Counter doesn't match regex: {COUNTER_REGEX_SRC}");
            report.add_error(
                Check::Metadata,
                format!("Metadata: {msg}"),
                msg,
                JsonExtra::Metadata,
            );
        }
    }
}

fn check_favicon(arc: &Archive, report: &mut Report) {
    if arc.entry_by_ns_path(b'M', "Illustration_48x48@1").is_err() {
        // legacy favicon paths
        if arc.entry_by_ns_path(b'-', "favicon").is_err() {
            report.add_plain_error(Check::Favicon, "Favicon not found.");
        }
    }
}

fn check_main_page(arc: &Archive, report: &mut Report) {
    if !arc.has_main_entry() {
        report.add_plain_error(Check::MainPage, "Main page not found.");
        return;
    }
    let main = match arc.main_entry() {
        Ok(m) => m,
        Err(e) => {
            report.add_plain_error(Check::MainPage, format!("Main page entry unreadable: {e}"));
            return;
        }
    };
    if let Err(e) = main.get_item(true) {
        report.add_plain_error(
            Check::MainPage,
            format!("Main page resolves to no item: {e}"),
        );
    }
}

/// A single article's findings from the combined content scan.
#[derive(Default)]
struct PerEntryFinding {
    url_index: u32,
    path: String,
    is_empty: bool,
    read_error: Option<String>,
    md5: Option<[u8; 16]>,
    /// `(raw link exactly as written in the HTML, normalized target)` for
    /// every in-archive link whose target is missing.
    dangling: Vec<(String, String)>,
    /// `(link, reason)` for links that are invalid inside a ZIM whether or
    /// not the target resolves.
    invalid: Vec<(String, &'static str)>,
    /// Absolute `http(s)` `src=` URLs (external dependencies).
    external: Vec<String>,
}

/// One pass over every content article that runs all of empty / redundant
/// / internal-URL / external-URL checks together, parallelizing by cluster.
///
/// Each worker decompresses one cluster (without going through the archive's
/// shared cache), then iterates its blobs. Per-cluster results are returned
/// to the caller, which sorts them into URL-pointer order so the emitted
/// report is deterministic and matches upstream's article ordering.
fn scan_content(
    arc: &Archive,
    do_empty: bool,
    do_redundant: bool,
    do_internal: bool,
    do_external: bool,
) -> Vec<PerEntryFinding> {
    // (cluster_index, blob_index, dirent metadata, url-pointer index)
    struct BlobRef {
        url_index: u32,
        path: String,
        is_html: bool,
        blob: u32,
    }
    let mime_list = arc.mime_list();
    let mut by_cluster: HashMap<u32, Vec<BlobRef>> = HashMap::new();
    let mut failures = Vec::new();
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
        if e.is_redirect() || !namespaces::is_content(arc, e.namespace()) {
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
        let is_html = mime.starts_with("text/html");
        by_cluster.entry(a.cluster).or_default().push(BlobRef {
            url_index: e.index(),
            path: namespaces::entry_path(arc, &e),
            is_html,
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

    // Parallel work across clusters. Each cluster's findings come back as a
    // Vec<PerEntryFinding> in url-pointer order.
    let findings: Vec<PerEntryFinding> = cluster_keys
        .par_iter()
        .map(|&cidx| {
            let blobs = by_cluster.get(&cidx).expect("cluster present");
            let cluster = match arc.cluster_uncached(cidx) {
                Ok(c) => c,
                Err(error) => {
                    return blobs
                        .iter()
                        .map(|b| PerEntryFinding {
                            url_index: b.url_index,
                            path: b.path.clone(),
                            read_error: Some(format!("cluster {cidx}: {error}")),
                            ..Default::default()
                        })
                        .collect();
                }
            };
            let mut out = Vec::with_capacity(blobs.len());
            for b in blobs {
                let mut f = PerEntryFinding {
                    url_index: b.url_index,
                    path: b.path.clone(),
                    ..Default::default()
                };
                let bytes = match cluster.blob(b.blob) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        f.read_error = Some(format!("cluster {cidx}, blob {}: {error}", b.blob));
                        out.push(f);
                        continue;
                    }
                };
                if do_empty && bytes.is_empty() {
                    f.is_empty = true;
                }
                if do_redundant && !bytes.is_empty() {
                    let mut h = md5::Context::new();
                    h.consume(bytes);
                    f.md5 = Some(h.finalize().0);
                }
                if (do_internal || do_external) && b.is_html {
                    // Links are ASCII-delimited, so a page in another encoding
                    // is still worth scanning.
                    let text = String::from_utf8_lossy(bytes);
                    for (kind, link) in extract_link_targets(&text) {
                        let link = link.trim_ascii();
                        if !looks_like_url(link) {
                            continue;
                        }
                        // A browser strips the space around a URL, too.
                        let decoded = html::decode_entities(link);
                        let target = decoded.trim_ascii();
                        if do_external
                            && kind == "src"
                            && (target.starts_with("http://") || target.starts_with("https://"))
                            && !b.path.starts_with('_')
                        {
                            f.external.push(link.to_string());
                        }
                        if do_internal {
                            classify_internal_link(arc, &b.path, link, target, &mut f);
                        }
                    }
                }
                out.push(f);
            }
            out
        })
        .reduce(Vec::new, |mut acc, mut v| {
            acc.append(&mut v);
            acc
        });

    // Aggregate in url-pointer order so the report is deterministic.
    let mut findings = findings;
    findings.append(&mut failures);
    findings.sort_by_key(|f| f.url_index);
    findings
}

/// Classify one `href`/`src` value from article `base` as an invalid link,
/// a dangling in-archive link, or fine. `base` is a qualified path, `link`
/// the value as written, and `target` what it decodes to.
fn classify_internal_link(
    arc: &Archive,
    base: &str,
    link: &str,
    target: &str,
    f: &mut PerEntryFinding,
) {
    // Protocol-relative (`//host/x`) and scheme'd (`mailto:`, `data:`, …)
    // links leave the archive; a bare `#frag` stays on the current page.
    if target.starts_with("//") || target.starts_with('#') || has_scheme(target) {
        return;
    }
    // A mistyped external URL such as `[https://…` is not an archive path.
    // `://` in a query says nothing about the target.
    let path = target.split(['?', '#']).next().unwrap_or(target);
    if path.contains("://") {
        return;
    }
    if target.starts_with('/') {
        // Reported regardless of whether the target resolves.
        f.invalid.push((link.to_string(), "an absolute path link"));
        return;
    }
    let normalized = normalize_link_target(target);
    let stripped = normalized.strip_prefix("./").unwrap_or(normalized);
    if stripped.is_empty() {
        return;
    }
    let Some(resolved) = resolve_relative(base, &percent_decode(stripped)) else {
        f.invalid.push((link.to_string(), "out of bounds"));
        return;
    };
    // Resolves `resolved` as `C/<path>`, or by its namespace prefix on
    // legacy archives.
    if arc.get_entry_by_path(&resolved).is_err() {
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

/// Emit the per-article findings of the content phase (empty / internal URL /
/// external URL) in URL-pointer order, interleaved the way 3.8.0 prints them.
fn emit_per_entry_findings(
    findings: &[PerEntryFinding],
    report: &mut Report,
    do_empty: bool,
    do_internal: bool,
    do_external: bool,
) {
    for f in findings {
        if let Some(error) = &f.read_error {
            let check = [
                Check::Integrity,
                Check::Empty,
                Check::UrlEmpty,
                Check::Redundant,
                Check::UrlInternal,
                Check::UrlExternal,
            ]
            .into_iter()
            .find(|check| report.checks.contains(check))
            .expect("content check selected");
            report.add_plain_error(check, format!("Cannot read article {}: {error}", f.path));
            continue;
        }
        if do_empty && f.is_empty {
            let msg = format!("Entry {} is empty", f.path);
            report.add_error(
                Check::Empty,
                format!("Empty Article: {msg}"),
                msg,
                JsonExtra::Empty {
                    path: f.path.clone(),
                },
            );
        }
        if do_internal {
            for (link, reason) in &f.invalid {
                let msg = format!("{link} is {reason}. Article: {}", f.path);
                report.add_error(
                    Check::UrlInternal,
                    format!("Internal URL: {msg}"),
                    msg,
                    JsonExtra::UrlInternalInvalid {
                        article: f.path.clone(),
                        link: link.clone(),
                    },
                );
            }
            // Group by normalized target — upstream prints one block per
            // distinct resolved path, listing every raw link that produced
            // it in document order, with the blocks in ascending target
            // order.
            let mut order: Vec<&str> = Vec::new();
            let mut groups: HashMap<&str, Vec<&str>> = HashMap::new();
            for (raw, resolved) in &f.dangling {
                let e = groups.entry(resolved.as_str()).or_default();
                if e.is_empty() {
                    order.push(resolved.as_str());
                }
                e.push(raw.as_str());
            }
            order.sort_unstable();
            for resolved in order {
                let raws = &groups[resolved];
                let mut body = String::new();
                for raw in raws {
                    body.push_str(&format!("  - '{raw}' (resolves to '{resolved}')\n"));
                }
                let msg = format!("Dangling link(s) in article '{}':\n{body}", f.path);
                report.add_error(
                    Check::UrlInternal,
                    format!("Internal URL: Dangling link(s) in article '{}':", f.path),
                    msg,
                    JsonExtra::UrlInternal {
                        article: f.path.clone(),
                        links: raws.iter().map(|s| s.to_string()).collect(),
                        normalized_link: resolved.to_string(),
                    },
                );
                for raw in raws {
                    report.add_error_body(
                        Check::UrlInternal,
                        format!("  - '{raw}' (resolves to '{resolved}')"),
                    );
                }
                report.add_blank();
            }
        }
        if do_external {
            for url in &f.external {
                let msg = format!("{url} is an external dependence in article {}", f.path);
                report.add_error(
                    Check::UrlExternal,
                    format!("External URL: {msg}"),
                    msg,
                    JsonExtra::UrlExternal {
                        article: f.path.clone(),
                        url: url.clone(),
                    },
                );
            }
        }
    }
}

/// Emit `[WARNING] Redundant Data: a and b` for every pair of articles that
/// share a payload MD5.
fn emit_redundant(findings: &[PerEntryFinding], report: &mut Report) {
    let mut groups: Vec<(Vec<String>, [u8; 16])> = Vec::new();
    let mut by_hash: HashMap<[u8; 16], usize> = HashMap::new();
    for f in findings {
        let Some(d) = f.md5 else { continue };
        if let Some(&idx) = by_hash.get(&d) {
            groups[idx].0.push(f.path.clone());
        } else {
            by_hash.insert(d, groups.len());
            groups.push((vec![f.path.clone()], d));
        }
    }
    for (paths, _) in &groups {
        if paths.len() < 2 {
            continue;
        }
        for w in paths.windows(2) {
            report.add_warn(format!("Redundant Data: {} and {}", w[0], w[1]));
            report.entries.push(JsonLog {
                check: Check::Redundant,
                level: "WARNING",
                message: format!("{} and {}", w[0], w[1]),
                extra: JsonExtra::Redundant {
                    path1: w[0].clone(),
                    path2: w[1].clone(),
                },
            });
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
                    report.add_plain_error(
                        Check::Redirect,
                        format!("Cannot read directory entry {index}: {error}"),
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
            format!("Redirect to missing entry {target} at")
        } else if state == Walk::Loops {
            "Redirect loop at".to_string()
        } else {
            continue;
        };
        let path = arc
            .entry_by_url_index(index as u32)
            .map(|entry| namespaces::entry_path(arc, &entry))
            .unwrap_or_else(|_| format!("directory entry {index}"));
        let msg = format!("{problem}: {path}");
        report.add_error(
            Check::Redirect,
            msg.clone(),
            msg,
            JsonExtra::Redirect { entry_path: path },
        );
    }
}

/// True if the candidate string looks like a sane URL/path.
///
/// Now that extraction is tag-aware this only has to reject values that
/// cannot be a link at all — tag delimiters and control whitespace that no
/// sane URL contains, plus absurd lengths. Quotes are fine: `./Bob's` is an
/// ordinary article link.
///
/// It deliberately does *not* restrict the first character. A whitelist of
/// leading bytes threw away every percent-encoded link — `href="%D0%90…"` is
/// how MediaWiki writes non-Latin article titles, so on any non-Latin-script
/// archive that silently skipped most of the article graph, and `-U` under-
/// reported dangling links compared to upstream.
fn looks_like_url(s: &str) -> bool {
    if s.is_empty() || s.len() > 2048 {
        return false;
    }
    !s.bytes()
        .any(|b| matches!(b, b'<' | b'>' | b'\n' | b'\r' | b'\t'))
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

/// Resolve `target` against the article path `base`; `None` when it leads
/// above the archive root. A trailing slash is significant: `dir/` and `dir`
/// are different entries.
fn resolve_relative(base: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return Some(target.trim_start_matches('/').to_string());
    }
    let mut parts: Vec<&str> = base.split('/').collect();
    parts.pop(); // drop file
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    let mut resolved = parts.join("/");
    if target.ends_with('/') && !resolved.is_empty() {
        resolved.push('/');
    }
    Some(resolved)
}

fn format_uuid(u: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7], u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15],
    )
}
