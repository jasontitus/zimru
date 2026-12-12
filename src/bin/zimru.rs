#![forbid(unsafe_code)]
//! `zimru` CLI — small inspection / extraction tool for ZIM files.
//!
//! Subcommands:
//! ```text
//! zimru info <file>                 # header + counts + main entry + checksum status
//! zimru list <file> [--limit N]     # list entries in path order
//! zimru titles <file> [--limit N]   # list entries in title order
//! zimru meta <file> [<key>]         # list metadata keys, or dump one
//! zimru get <file> <path>           # write the named entry's bytes to stdout
//! zimru check <file>                # verify the trailing MD5 checksum
//! zimru mimes <file>                # print the mime-type list
//! zimru readall <file> [--md5]      # read every blob (benchmark / integrity)
//! ```

use std::io::{self, Write};
use std::process::ExitCode;

use zimru::{Archive, Error};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let res = match args.get(1).map(String::as_str) {
        Some("info") => cmd_info(&args[2..]),
        Some("list") => cmd_list(&args[2..], false),
        Some("titles") => cmd_list(&args[2..], true),
        Some("meta") => cmd_meta(&args[2..]),
        Some("get") => cmd_get(&args[2..]),
        Some("check") => cmd_check(&args[2..]),
        Some("mimes") => cmd_mimes(&args[2..]),
        Some("readall") => cmd_readall(&args[2..]),
        Some("--help") | Some("-h") | None => {
            usage();
            return ExitCode::SUCCESS;
        }
        Some(other) => {
            eprintln!("zimru: unknown subcommand `{other}`");
            usage();
            return ExitCode::from(2);
        }
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error::Io(ref io_err)) if io_err.kind() == io::ErrorKind::InvalidInput => {
            eprintln!("zimru: {io_err}");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("zimru: {e}");
            ExitCode::FAILURE
        }
    }
}

fn usage() {
    eprintln!(
        "usage:\n  \
         zimru info <file>\n  \
         zimru list <file> [--limit N]\n  \
         zimru titles <file> [--limit N]\n  \
         zimru meta <file> [<key>]\n  \
         zimru get <file> <path>\n  \
         zimru check <file>\n  \
         zimru mimes <file>\n  \
         zimru readall <file> [--md5] [--content-md5] [--quiet]"
    );
}

fn cmd_info(args: &[String]) -> Result<(), Error> {
    let path = single_file_arg(args, "info")?;
    let arc = Archive::open(path)?;
    let h = arc.header();
    println!("file:           {path}");
    println!("version:        {}.{}", h.major_version, h.minor_version);
    println!(
        "namespaces:     {}",
        if h.uses_new_namespaces() {
            "new (C/M/W/X)"
        } else {
            "legacy (A/I/M/...)"
        }
    );
    println!("uuid:           {}", hex_lower(&h.uuid));
    println!("entry_count:    {}", h.entry_count);
    println!("cluster_count:  {}", h.cluster_count);
    println!("url_ptr_pos:    {}", h.url_ptr_pos);
    println!("title_ptr_pos:  {}", h.title_ptr_pos);
    println!("cluster_ptr_pos:{}", h.cluster_ptr_pos);
    println!("mime_list_pos:  {}", h.mime_list_pos);
    println!("checksum_pos:   {}", h.checksum_pos);
    println!("mime_types:     {}", arc.mime_list().len());
    println!("has_main_page:  {}", arc.has_main_entry());
    if arc.has_main_entry() {
        if let Ok(e) = arc.main_entry() {
            println!("main_namespace: {}", char::from(e.namespace()));
            println!("main_path:      {}", e.path());
            println!("main_title:     {}", e.title());
            println!("main_redirect:  {}", e.is_redirect());
        }
    }
    println!("has_checksum:   {}", arc.has_checksum());
    if arc.has_checksum() {
        println!("checksum:       {}", hex_lower(&arc.checksum()?));
    }
    Ok(())
}

fn cmd_list(args: &[String], by_title: bool) -> Result<(), Error> {
    let path = args.first().ok_or_else(io_arg)?;
    if path.starts_with('-') {
        return Err(bad_arg(format!("expected <file>, got option `{path}`")));
    }
    let mut limit: Option<usize> = Some(50);
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--limit" || arg.starts_with("--limit=") {
            let raw = if let Some(rest) = arg.strip_prefix("--limit=") {
                i += 1;
                rest
            } else {
                let Some(val) = args.get(i + 1) else {
                    return Err(bad_arg("`--limit` requires a non-negative integer"));
                };
                i += 2;
                val.as_str()
            };
            let parsed = raw
                .parse::<usize>()
                .map_err(|_| bad_arg(format!("invalid `--limit` value `{raw}`")))?;
            limit = Some(parsed);
        } else if arg == "--all" {
            limit = None;
            i += 1;
        } else {
            return Err(bad_arg(format!("unknown argument `{arg}`")));
        }
    }
    let arc = Archive::open(path)?;
    let iter: Box<dyn Iterator<Item = _>> = if by_title {
        Box::new(arc.iter_by_title())
    } else {
        Box::new(arc.iter_by_path())
    };
    let mut count = 0usize;
    for ent in iter {
        let e = ent?;
        let kind = if e.is_redirect() { "R" } else { "A" };
        let ns = char::from(e.namespace());
        println!(
            "{:>6}  {kind} {ns}/{}    {}",
            e.index(),
            e.path(),
            e.title()
        );
        count += 1;
        if let Some(lim) = limit {
            if count >= lim {
                break;
            }
        }
    }
    Ok(())
}

fn cmd_meta(args: &[String]) -> Result<(), Error> {
    let path = args.first().ok_or_else(io_arg)?;
    if path.starts_with('-') {
        return Err(bad_arg(format!("expected <file>, got option `{path}`")));
    }
    if let Some(extra) = args.get(2) {
        return Err(bad_arg(format!("unexpected argument `{extra}`")));
    }
    let arc = Archive::open(path)?;
    if let Some(key) = args.get(1) {
        let bytes = arc.get_metadata(key)?;
        io::stdout().write_all(&bytes)?;
    } else {
        for k in arc.get_metadata_keys() {
            println!("{k}");
        }
    }
    Ok(())
}

fn cmd_get(args: &[String]) -> Result<(), Error> {
    let path = args.first().ok_or_else(io_arg)?;
    if path.starts_with('-') {
        return Err(bad_arg(format!("expected <file>, got option `{path}`")));
    }
    let want = args.get(1).ok_or_else(io_arg)?;
    if let Some(extra) = args.get(2) {
        return Err(bad_arg(format!("unexpected argument `{extra}`")));
    }
    let arc = Archive::open(path)?;
    let entry = if let Some((ns, rest)) = ns_split(want) {
        arc.entry_by_ns_path(ns, rest)?
    } else {
        arc.get_entry_by_path(want)?
    };
    let item = entry.get_item(true)?;
    io::stdout().write_all(item.get_data()?.data())?;
    Ok(())
}

/// Split a "<letter>/<rest>" path into (namespace, rest). Used when the CLI
/// needs to address a non-content namespace explicitly (X, M, W).
fn ns_split(path: &str) -> Option<(u8, &str)> {
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b'/' && bytes[0].is_ascii_uppercase() {
        Some((bytes[0], &path[2..]))
    } else {
        None
    }
}

fn cmd_check(args: &[String]) -> Result<(), Error> {
    let path = single_file_arg(args, "check")?;
    let arc = Archive::open(path)?;
    if !arc.has_checksum() {
        println!("no checksum present");
        return Ok(());
    }
    let ok = arc.check()?;
    println!("checksum: {}", if ok { "OK" } else { "MISMATCH" });
    if !ok {
        std::process::exit(2);
    }
    Ok(())
}

fn cmd_readall(args: &[String]) -> Result<(), Error> {
    let path = args.first().ok_or_else(io_arg)?;
    if path.starts_with('-') {
        return Err(bad_arg(format!("expected <file>, got option `{path}`")));
    }
    let mut hash_md5 = false;
    let mut quiet = false;
    let mut content_md5 = false;
    for a in &args[1..] {
        match a.as_str() {
            "--md5" => hash_md5 = true,
            "--content-md5" => content_md5 = true,
            "--quiet" | "-q" => quiet = true,
            other => return Err(bad_arg(format!("unknown argument `{other}`"))),
        }
    }
    let arc = Archive::open(path)?;
    // `readall` walks every entry in URL order, but adjacent entries
    // are not always packed into the same cluster — on real wiki ZIMs
    // the cluster index can interleave across the URL space. Bumping
    // the cluster cache budget high enough to hold the whole archive
    // resident eliminates re-decompression. Memory cost is the sum of
    // decompressed cluster sizes, which a "read every entry once" tool
    // can afford to spend on the dev box; library users keep the much
    // smaller phone-friendly default.
    arc.set_cluster_cache_max_bytes(usize::MAX);
    let n = arc.entry_count();
    let start = std::time::Instant::now();
    let mut articles = 0u64;
    let mut redirects = 0u64;
    let mut total_bytes: u64 = 0;
    let mut hasher = if hash_md5 {
        Some(md5::Context::new())
    } else {
        None
    };
    let mut content = content_md5.then(md5::Context::new);
    let mut content_entries = 0u64;
    for i in 0..n {
        let entry = arc.entry_by_url_index(i)?;
        if let Some(h) = content.as_mut() {
            let modern = arc.header().uses_new_namespaces();
            // Mirrors zimrecreate's content rule: legacy Z (old Xapian
            // index) is regenerated, not user content.
            let included = if modern {
                entry.namespace() == b'C'
            } else {
                !matches!(entry.namespace(), b'M' | b'X' | b'Z')
            };
            if included {
                content_entries += 1;
                // Length framing distinguishes boundaries, empty blobs and types.
                // Legacy recreation qualifies paths before moving them into C.
                let canonical_path = |e: &zimru::Entry| {
                    if modern {
                        e.path().to_owned()
                    } else {
                        format!("{}/{}", char::from(e.namespace()), e.path())
                    }
                };
                hash_field(h, canonical_path(&entry).as_bytes());
                hash_field(h, entry.title().as_bytes());
                h.consume([u8::from(entry.is_redirect())]);
                if entry.is_redirect() {
                    hash_field(h, canonical_path(&entry.get_redirect_entry()?).as_bytes());
                } else {
                    let item = entry.get_item(false)?;
                    hash_field(h, item.mimetype().as_bytes());
                    hash_field(h, item.get_data()?.data());
                }
            }
        }
        if entry.is_redirect() {
            redirects += 1;
            continue;
        }
        articles += 1;
        let item = entry.get_item(false)?;
        let blob = item.get_data()?;
        total_bytes += blob.size() as u64;
        if let Some(h) = hasher.as_mut() {
            h.consume(blob.data());
        }
    }
    let elapsed = start.elapsed();
    if !quiet {
        println!("entries:        {n}");
        println!("articles:       {articles}");
        println!("redirects:      {redirects}");
        println!("total_bytes:    {total_bytes}");
        println!("elapsed_ms:     {}", elapsed.as_millis());
        let mb = total_bytes as f64 / (1024.0 * 1024.0);
        let secs = elapsed.as_secs_f64();
        if secs > 0.0 {
            println!("throughput_MBs: {:.2}", mb / secs);
        }
        if let Some(h) = hasher {
            let d: [u8; 16] = h.finalize().0;
            println!("blob_md5:       {}", hex_lower(&d));
        }
    }
    if let Some(h) = content {
        let digest: [u8; 16] = h.finalize().0;
        // Explicit requested digests are machine-readable even with --quiet.
        // This compares user entries, not regenerated M/X/W metadata or layout.
        println!("content_entries: {content_entries}");
        println!("content_md5: {}", hex_lower(&digest));
    }
    Ok(())
}

fn hash_field(h: &mut md5::Context, value: &[u8]) {
    h.consume((value.len() as u64).to_le_bytes());
    h.consume(value);
}

fn cmd_mimes(args: &[String]) -> Result<(), Error> {
    let path = single_file_arg(args, "mimes")?;
    let arc = Archive::open(path)?;
    for (i, m) in arc.mime_list().iter().enumerate() {
        println!("{:>4}  {m}", i);
    }
    Ok(())
}

fn single_file_arg<'a>(args: &'a [String], subcommand: &str) -> Result<&'a str, Error> {
    let path = args.first().ok_or_else(io_arg)?;
    if path.starts_with('-') {
        return Err(bad_arg(format!(
            "`{subcommand}` expected <file>, got option `{path}`"
        )));
    }
    if let Some(extra) = args.get(1) {
        return Err(bad_arg(format!(
            "`{subcommand}` unexpected argument `{extra}`"
        )));
    }
    Ok(path.as_str())
}

fn bad_arg(msg: impl Into<String>) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidInput, msg.into()))
}

fn io_arg() -> Error {
    bad_arg("missing argument")
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", b);
    }
    s
}
