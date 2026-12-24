#![cfg(feature = "cli")]
//! Regression tests for defects found while reviewing the command-line tools.

mod cli_support;

use cli_support::{exits_with, run, stderr, stdout, succeed, Body, TempDir, Zim};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ZIMRU: &str = env!("CARGO_BIN_EXE_zimru");
const ZIMBENCH: &str = env!("CARGO_BIN_EXE_zimbench");
const ZIMSPLIT: &str = env!("CARGO_BIN_EXE_zimsplit");
const ZIMCHECK: &str = env!("CARGO_BIN_EXE_zimcheck");
const ZIMDUMP: &str = env!("CARGO_BIN_EXE_zimdump");

fn saved(dir: &TempDir, zim: Zim) -> PathBuf {
    let path = dir.path("input.zim");
    zim.save(&path);
    path
}

// ---------------------------------------------------------------- zimcheck

/// Run the internal-link check over one page holding `body`, next to the
/// entries `C/foo`, `C/dir/`, `C/caf\u{e9}`, `C/a&b`, `C/Bob's` and `C/web/page`.
fn check_links(body: impl AsRef<[u8]>) -> (i32, String) {
    let dir = TempDir::new();
    let zim = saved(
        &dir,
        Zim::modern()
            .html("C/web/page", body)
            .html("C/foo", "x")
            .html("C/dir/", "x")
            .html("C/caf\u{e9}", "x")
            .html("C/a&b", "x")
            .html("C/Bob's", "x"),
    );
    let output = run(ZIMCHECK, &["-U"], &zim);
    let report = stdout(&output) + &stderr(&output);
    (output.status.code().unwrap(), report)
}

#[test]
fn zimcheck_decodes_and_resolves_valid_links() {
    for link in [
        "../a&amp;b",
        "../caf&#233;",
        "../caf&#xE9;",
        "../caf&eacute;",
        "../caf%C3%A9",
        "../dir/",
        "../Bob's",
        "../foo?a=1&amp;b=2",
        "&#104;ttps://example.org/",
        " https://example.org/ ",
        "&#32;https://example.org/",
        " ../foo ",
        "../f\noo",
        // One old-style namespace prefix is looked through.
        "../A/foo",
        "../C/web/page",
        "..//A/foo",
        "?q=1",
        "?q=1#here",
        "#here",
    ] {
        let (code, report) = check_links(format!("<a href=\"{link}\">x</a>"));
        assert_eq!(code, 0, "{link}: {report}");
    }
}

#[test]
fn zimcheck_reports_broken_links() {
    for (link, expected) in [
        ("../a&b;c", "a&b;c"),
        ("../foo/", "foo/"),
        ("../dir", "dir"),
        ("gone&unknown;", "web/gone&unknown;"),
        ("../../foo", "../../foo is out of bounds. Article: web/page"),
        ("/foo", "/foo is an absolute path link. Article: web/page"),
        ("gone?u=http://example.org/", "web/gone"),
        ("%20https://example.org/", "web/ https://example.org/"),
        ("[https://example.org/", "web/[https://example.org/"),
        ("..//foo", "'/foo'"),
        ("..///foo", "'//foo'"),
        ("../dir//x", "'dir//x'"),
        (".", "'web/'"),
        ("./", "'web/'"),
        ("..", "(resolves to '')"),
        ("../AB/foo", "'AB/foo'"),
        ("../M/Title", "'M/Title'"),
        ("a>b", "web/a>b"),
        // Shown as the page means it, not as it is escaped.
        ("g&amp;h", "'g&h' (resolves to 'web/g&h')"),
    ] {
        let (code, report) = check_links(format!("<a href=\"{link}\">x</a>"));
        assert_eq!(code, 1, "{link}: {report}");
        assert!(report.contains(expected), "{link}: {report}");
    }
}

#[test]
fn zimcheck_finds_links_in_any_attribute_spelling() {
    for body in [
        &b"<a HREF=\"gone\">x</a>"[..],
        b"<a href = 'gone'>x</a>",
        b"<a\nclass=x\nhref=gone>x</a>",
        b"<a title=\"a > b\" href=\"gone\">x</a>",
        b"<img/src=gone>",
        b"1 < 2 and <a href=\"gone\">x</a>",
        b"<script>if (a<b) x='</scrip'</script><a href=\"gone\">x</a>",
        b"<!-- <a> --><a href=\"gone\">x</a>",
        b"<!--><a href=\"gone\">x</a><!-- -->",
        b"<!---><a href=\"gone\">x</a><!-- -->",
        // A page that is not UTF-8 is still checked.
        b"caf\xe9 <a href=\"gone\">x</a>",
    ] {
        let (code, report) = check_links(body);
        let shown = String::from_utf8_lossy(body);
        assert_eq!(code, 1, "{shown}: {report}");
        assert!(report.contains("web/gone"), "{shown}: {report}");
    }
}

#[test]
fn zimcheck_ignores_text_that_only_looks_like_a_link() {
    for body in [
        "<script>s = '<a href=\"gone\">'</script>",
        "<STYLE>a[href=\"gone\"] {}</STYLE>",
        "<!-- <a href=\"gone\"> -->",
        "&lt;a href=\"gone\"&gt;",
        "<a data-href=\"gone\" title='href=\"gone\"'>x</a>",
        "<a href=\"unterminated",
        "<a href",
        "<",
    ] {
        let (code, report) = check_links(body);
        assert_eq!(code, 0, "{body}: {report}");
    }
}

#[test]
fn zimcheck_finds_external_dependencies_padded_with_space() {
    let dir = TempDir::new();
    let page = "<img src=\" https://example.org/a.png \">";
    let zim = saved(&dir, Zim::modern().html("C/page", page));
    let report = exits_with(1, run(ZIMCHECK, &["-X"], &zim));
    assert!(
        report.contains("https://example.org/a.png is an external"),
        "{report}"
    );
}

#[test]
fn zimdump_redirect_index_is_archive_wide_outside_the_listed_namespace() {
    let dir = TempDir::new();
    let zim = saved(
        &dir,
        Zim::modern()
            .html("C/a", "x")
            .html("C/b", "x")
            .redirect("C/c", "M/Title")
            .blob("M/Title", "text/plain", "title"),
    );
    let list = succeed(run(ZIMDUMP, &["list", "--details"], &zim));
    assert!(list.contains("* redirect index: 3\n"), "{list}");
}

/// Wikipedia has image names over the usual limit of 255 bytes.
#[cfg(unix)]
#[test]
fn zimdump_shortens_file_names_the_filesystem_refuses() {
    let dir = TempDir::new();
    // The cut falls inside a two-byte character for one of these.
    let names = [
        "n".repeat(300),
        "\u{e9}".repeat(200),
        format!("x{}", "\u{e9}".repeat(200)),
    ];
    let mut zim = Zim::modern()
        .html(&format!("C/{}", "k".repeat(255)), "fits")
        .html("C/file", "x")
        .html(&format!("C/file/{}", "e".repeat(260)), "exception")
        .html(&format!("C/{}/a", "d".repeat(256)), "in a")
        .html(&format!("C/{}/b", "d".repeat(256)), "in b");
    for (i, name) in names.iter().enumerate() {
        zim = zim
            .html(&format!("C/{name}"), format!("page {i}"))
            .blob(
                &format!("C/images/{name}"),
                "image/png",
                format!("image {i}"),
            )
            .redirect(&format!("C/to-page-{i}"), &format!("C/{name}"))
            .redirect(&format!("C/to-image-{i}"), &format!("C/images/{name}"));
    }
    let zim = saved(&dir, zim);
    let root = dir.path("out");
    let target = format!("--dir={}", root.display());
    succeed(run(ZIMDUMP, &["dump", &target], &zim));
    let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
    assert_eq!(read(&"k".repeat(255)), "fits");
    for i in 0..names.len() {
        assert_eq!(read(&format!("to-image-{i}")), format!("image {i}"));
        let stub = read(&format!("to-page-{i}"));
        let (_, url) = stub.split_once("0;url=").unwrap();
        let url = url.split_once('"').unwrap().0;
        assert_eq!(read(&percent_decode(url)), format!("page {i}"));
    }
    let only_entry = |path: PathBuf| {
        let entries: Vec<_> = fs::read_dir(path).unwrap().map(|e| e.unwrap()).collect();
        assert_eq!(entries.len(), 1);
        entries[0].path()
    };
    let exception = only_entry(root.join("_exceptions"));
    assert_eq!(fs::read_to_string(exception).unwrap(), "exception");
    // The directory is cut the same way for everything in it.
    let long = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.file_name().unwrap().to_str().unwrap().starts_with("ddd"))
        .unwrap();
    assert_eq!(fs::read_to_string(long.join("a")).unwrap(), "in a");
    assert_eq!(fs::read_to_string(long.join("b")).unwrap(), "in b");
}

#[cfg(target_os = "linux")]
#[test]
fn zimdump_exports_even_if_messages_cannot_be_written() {
    let dir = TempDir::new();
    let zim = Zim::modern().html("C/a", "one").html("C/a/b", "two");
    let zim = saved(&dir, zim.add("C/c", "text/plain", Body::Damaged));
    let root = dir.path("out");
    let output = Command::new(ZIMDUMP)
        .arg("dump")
        .arg(format!("--dir={}", root.display()))
        .arg(&zim)
        .stderr(fs::File::create("/dev/full").unwrap())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2)); // for the damaged entry
    assert_eq!(fs::read(root.join("_exceptions/a%2fb")).unwrap(), b"two");
    assert!(root.join("dump_errors.log").exists());
}

#[cfg(unix)]
fn percent_decode(url: &str) -> String {
    let mut out = Vec::new();
    let mut bytes = url.bytes();
    while let Some(byte) = bytes.next() {
        out.push(if byte == b'%' {
            let hex = [bytes.next().unwrap(), bytes.next().unwrap()];
            u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap()
        } else {
            byte
        });
    }
    String::from_utf8(out).unwrap()
}

/// Sizes are remembered per cluster, but not without bound: here each of a few
/// entries is in a cluster that claims to hold tens of thousands of others.
#[test]
fn zimdump_lists_sizes_despite_huge_offset_tables() {
    const BLOBS: u32 = 40_000;
    let dir = TempDir::new();
    let mut zim = Zim::modern();
    for size in 1..=5u32 {
        let table = 4 * (BLOBS + 1);
        let mut payload = table.to_le_bytes().to_vec();
        for _ in 0..BLOBS {
            payload.extend((table + size).to_le_bytes());
        }
        payload.extend(vec![b'x'; size as usize]);
        let mut cluster = vec![5];
        cluster.extend(zstd::stream::encode_all(&payload[..], 3).unwrap());
        zim = zim.add(&format!("C/{size}"), "text/plain", Body::Cluster(cluster));
    }
    let zim = saved(&dir, zim.add("C/6", "text/plain", Body::Damaged));
    let list = succeed(run(ZIMDUMP, &["list", "--details"], &zim));
    let sizes: Vec<_> = list
        .lines()
        .filter_map(|line| line.strip_prefix("* item size:"))
        .map(str::trim)
        .collect();
    assert_eq!(sizes, ["1", "2", "3", "4", "5"], "{list}");
    assert!(list.contains("path: 6\n"), "{list}");
}

/// Every violation of the metadata rules zim-tools 3.8.0 applies.
#[test]
fn zimcheck_validates_metadata_values() {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    let check = |change: &[(&str, &'static str, &[u8])]| {
        let mut values: Vec<(&str, &'static str, &[u8])> = vec![
            ("Name", "text/plain", b"name"),
            ("Title", "text/plain", b"title"),
            ("Language", "text/plain", b"eng,fra"),
            ("Creator", "text/plain", b"creator"),
            ("Publisher", "text/plain", b"publisher"),
            ("Date", "text/plain", b"2026-12-23"),
            ("Description", "text/plain", b"description"),
            ("Illustration_48x48@1", "image/png", PNG),
        ];
        for new in change {
            values.retain(|old| old.0 != new.0);
            values.push(*new);
        }
        let mut zim = Zim::modern().html("C/page", "x");
        for (key, mime, value) in values {
            zim = zim.blob(&format!("M/{key}"), mime, value);
        }
        let dir = TempDir::new();
        let output = run(ZIMCHECK, &["-M"], &saved(&dir, zim));
        let failed = output.status.code() == Some(1);
        let report = stdout(&output);
        let errors: Vec<String> = report
            .lines()
            .filter_map(|line| line.strip_prefix("[ERROR] Metadata: "))
            .map(str::to_owned)
            .collect();
        assert_eq!(failed, !errors.is_empty(), "{report}");
        errors
    };
    let text = "text/plain";
    let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    for good in [
        ("Title", text, "x".repeat(30).as_bytes()),
        // Limits count what a reader sees as one character.
        ("Title", text, family.repeat(30).as_bytes()),
        ("Title", text, &[0xff; 30]),
        ("Description", text, "x".repeat(80).as_bytes()),
        ("LongDescription", text, "x".repeat(4000).as_bytes()),
        ("LongDescription", text, b""),
        ("Counter", text, b"text/html=1;image/png=2"),
        ("X-Anything", "text/html", b""),
    ] {
        let shown = String::from_utf8_lossy(good.2);
        assert_eq!(check(&[good]), [""; 0], "{}={shown}", good.0);
    }
    for (bad, expected) in [
        (
            ("Title", text, "x".repeat(31).as_bytes()),
            &["Title must contain at most 30 characters"][..],
        ),
        (
            ("Title", text, &[0xff; 31]),
            &["Title must contain at most 30 characters"],
        ),
        (
            ("Description", text, "x".repeat(81).as_bytes()),
            &["Description must contain at most 80 characters"],
        ),
        (
            ("LongDescription", text, "x".repeat(4001).as_bytes()),
            &["LongDescription must contain at most 4000 characters"],
        ),
        (
            ("LongDescription", text, b"short"),
            &["LongDescription shouldn't be shorter than Description"],
        ),
        (
            ("Name", text, b""),
            &["Name must contain at least 1 characters"],
        ),
        (
            ("Name", "text/html", b"name"),
            &["Name has wrong MIME type: text/html"],
        ),
        (
            ("Language", text, b"en"),
            &[
                "Language must contain at least 3 characters",
                r"Language doesn't match regex: ^\w{3}(,\w{3})*$",
            ],
        ),
        (
            ("Date", text, b"2026-1-2"),
            &[
                "Date must contain at least 10 characters",
                r"Date doesn't match regex: ^\d\d\d\d-\d\d-\d\d$",
            ],
        ),
        (
            ("Illustration_48x48@1", "text/plain", b"GIF"),
            &[
                r"Illustration_48x48@1 doesn't match regex: ^\x89PNG\x0d\x0a\x1a\x0a",
                "Illustration_48x48@1 has wrong MIME type: text/plain",
            ],
        ),
    ] {
        assert_eq!(check(&[bad]), expected, "{}", bad.0);
    }
}

#[test]
fn zimcheck_reports_metadata_it_cannot_read() {
    let dir = TempDir::new();
    let zim = saved(
        &dir,
        Zim::modern()
            .html("C/page", "x")
            .redirect("M/Name", "M/Name")
            .add("M/Title", "text/plain", Body::Damaged),
    );
    let report = exits_with(1, run(ZIMCHECK, &["-M"], &zim));
    for key in ["Name", "Title"] {
        let line = format!("Metadata: {key} cannot be read: ");
        assert!(report.contains(&line), "{key}: {report}");
    }
}

#[test]
fn zimcheck_warns_about_empty_links_without_failing() {
    let dir = TempDir::new();
    let page = "<a href=\"\"></a><img src=\" \"><a href=\"#top\"></a>";
    let zim = saved(&dir, Zim::modern().html("C/page", page));
    let report = succeed(run(ZIMCHECK, &["-U"], &zim));
    assert!(
        report.contains("[WARNING] Empty link: Found 2 empty links in article: page\n"),
        "{report}"
    );
    let json = succeed(run(ZIMCHECK, &["-UJ"], &zim));
    for expected in ["\"check\" : \"url_empty\"", "\"count\" : \"2\""] {
        assert!(json.contains(expected), "{expected}: {json}");
    }
    let report = succeed(run(ZIMCHECK, &["-X"], &zim));
    assert!(!report.contains("Empty link"), "{report}");
}

#[test]
fn zimcheck_quick_keeps_one_finding_of_each_kind_per_entry() {
    let dir = TempDir::new();
    let page = "<a href=\"b\"></a><a href=\"a\"></a><a href=\"./a\"></a>\
                <img src=\"//x.org/1\"><img src=\"ftp://x.org/2\"><img src=\"data:,x\">";
    let zim = saved(&dir, Zim::modern().html("C/p", page).html("C/q", page));
    let full = exits_with(1, run(ZIMCHECK, &["-UX"], &zim));
    assert_eq!(full.matches("Dangling link(s)").count(), 4, "{full}");
    assert_eq!(full.matches("external dependence").count(), 4, "{full}");
    let quick = exits_with(1, run(ZIMCHECK, &["-UXQ"], &zim));
    assert_eq!(quick.matches("Dangling link(s)").count(), 2, "{quick}");
    assert_eq!(quick.matches("external dependence").count(), 2, "{quick}");
    assert!(quick.contains("'./a' (resolves to 'a')"), "{quick}");
    // On its own the flag does not narrow the set of checks.
    let all = exits_with(1, run(ZIMCHECK, &["--quick"], &zim));
    assert!(all.contains("Searching for main page"), "{all}");
}

#[test]
fn zimcheck_pairs_duplicates_with_the_first_copy() {
    let dir = TempDir::new();
    let mut zim = Zim::modern();
    for (path, body) in [("a", "long"), ("b", "xy"), ("c", "long"), ("d", "xy")] {
        zim = zim.html(&format!("C/{path}"), body);
    }
    let zim = saved(&dir, zim.html("C/e", "long"));
    let report = succeed(run(ZIMCHECK, &["-R"], &zim));
    let pairs: Vec<_> = report
        .lines()
        .filter_map(|line| line.strip_prefix("[WARNING] Redundant Data: "))
        .collect();
    assert_eq!(pairs, ["b and d", "a and c", "a and e"]);
}

/// Upstream goes by the position in the file, which need not follow the paths.
#[cfg(feature = "writer")]
#[test]
fn zimcheck_takes_the_copy_stored_first_for_the_original() {
    use zimru::writer::{Creator, Item};
    let dir = TempDir::new();
    let zim = dir.path("input.zim");
    let mut creator = Creator::new();
    creator.set_cluster_size_target(1);
    for path in ["m", "z", "a"] {
        creator.add_item(Item::html(path, path, "same"));
    }
    creator.write_to(&zim).unwrap();
    let archive = zimru::Archive::open(&zim).unwrap();
    let cluster = |path| archive.get_item(path).unwrap().cluster_index();
    assert!(cluster("m") < cluster("z") && cluster("z") < cluster("a"));
    let report = succeed(run(ZIMCHECK, &["-R"], &zim));
    let pairs: Vec<_> = report
        .lines()
        .filter(|l| l.contains("Redundant Data: "))
        .collect();
    let line = |copy| format!("[WARNING] Redundant Data: m and {copy}");
    assert_eq!(pairs, [line("z"), line("a")]);
}

#[test]
fn zimcheck_names_the_stored_checksum_when_it_is_wrong() {
    let dir = TempDir::new();
    let zim = saved(&dir, Zim::modern().html("C/page", "x"));
    let mut bytes = fs::read(&zim).unwrap();
    let start = bytes.len() - 16;
    bytes[start..].fill(0xab);
    fs::write(&zim, bytes).unwrap();
    let report = exits_with(1, run(ZIMCHECK, &["-C"], &zim));
    let line = format!("ZIM Archive Checksum in archive: {}\n", "ab".repeat(16));
    assert!(report.contains(&line), "{report}");
    let report = exits_with(1, run(ZIMCHECK, &["-I"], &zim));
    assert!(report.contains("invalid: checksum mismatch\n"), "{report}");
}

/// Both are found at the same time, on different threads.
#[test]
fn zimcheck_reports_what_is_damaged_rather_than_the_wrong_checksum() {
    let dir = TempDir::new();
    let zim = Zim::modern().html("C/a", "x");
    let zim = saved(&dir, zim.add("C/b", "text/plain", Body::Damaged));
    let mut bytes = fs::read(&zim).unwrap();
    let start = bytes.len() - 16;
    bytes[start..].fill(0xab);
    fs::write(&zim, bytes).unwrap();
    for threads in ["--threads=1", "--threads=4"] {
        let report = exits_with(1, run(ZIMCHECK, &["-I", threads], &zim));
        assert!(report.contains("cluster decompression failed"), "{report}");
        assert!(!report.contains("checksum mismatch"), "{report}");
    }
}

#[test]
fn zimdump_reports_missing_entries_and_details_like_upstream() {
    let dir = TempDir::new();
    let zim = saved(&dir, Zim::modern().html("C/page", "x"));
    for args in [
        &["show", "--url=gone"][..],
        &["show", "--idx=9"],
        &["list", "--url=gone"],
        &["list", "--idx=9"],
    ] {
        let output = run(ZIMDUMP, args, &zim);
        assert_eq!(stderr(&output), "Entry not found\n", "{args:?}");
        exits_with(255, output);
    }
    let one = succeed(run(ZIMDUMP, &["list", "--url=A/page"], &zim));
    assert!(one.starts_with("path: page\n* title: "), "{one}");
    let info = succeed(run(ZIMDUMP, &["info"], &zim));
    assert!(info.contains("favicon: -\n"), "{info}");
}

/// An HTML stub in place of an image or a style sheet would break the page
/// that uses it.
#[cfg(unix)]
#[test]
fn dump_links_redirects_to_the_end_of_the_chain() {
    let dir = TempDir::new();
    let zim = saved(
        &dir,
        Zim::modern()
            .html("C/d/e/page", "page")
            .blob("C/logo.png", "image/png", "pixels")
            .redirect("C/d/f/alias", "C/d/hop")
            .redirect("C/d/hop", "C/d/e/page")
            .redirect("C/d/icon.png", "C/logo.png")
            .redirect("C/loop", "C/loop")
            .blob("M/Name", "text/plain", "name")
            .redirect("C/Name", "M/Name")
            .add("C/lost", "", Body::RedirectIndex(9999)),
    );
    let root = dir.path("out");
    // The broken redirect is reported, and costs nothing else.
    let report = exits_with(2, dump(&zim, &root, &[]));
    assert!(report.contains("lost: "), "{report}");
    assert!(root.join("dump_errors.log").exists());
    let stub = |url: &str| {
        format!(
            "<!DOCTYPE html><html><head><meta http-equiv=\"Content-Type\" content=\"text/html; \
             charset=utf-8\" /><meta http-equiv=\"refresh\" content=\"0;url={url}\" /></head>\
             <body></body></html>"
        )
    };
    for (path, url) in [
        ("d/f/alias", "../e/page"),
        ("d/hop", "e/page"),
        ("loop", "loop"),
        // Not exported, so there is nothing to link to.
        ("Name", "Name"),
    ] {
        let text = fs::read_to_string(root.join(path)).unwrap();
        assert_eq!(text, stub(url), "{path}");
    }
    let icon = root.join("d/icon.png");
    assert_eq!(fs::read_link(&icon).unwrap(), Path::new("../logo.png"));
    assert_eq!(fs::read_to_string(icon).unwrap(), "pixels");
}

#[test]
fn zimcheck_json_lists_every_failure() {
    let dir = TempDir::new();
    let zim = saved(
        &dir,
        Zim::modern()
            .html("C/page", "<a href=\"../up\">x</a>")
            .redirect("C/loop", "C/loop"),
    );
    let report = exits_with(1, run(ZIMCHECK, &["-A", "--json"], &zim));
    for expected in [
        "Missing mandatory metadata: Title",
        "Favicon is missing",
        "Main Page Index stored in Archive Header: 4294967295",
        "\"main_page_index\" : \"4294967295\"",
        "Redirect loop exists from entry loop\\n",
        "\"entry_path\" : \"loop\"",
        "../up is out of bounds. Article: page",
    ] {
        assert!(report.contains(expected), "{expected}: {report}");
    }
}

#[test]
fn zimcheck_reports_redirect_loops_and_only_those() {
    let dir = TempDir::new();
    // A valid chain longer than any fixed hop limit, and a loop with a tail.
    let mut zim = Zim::modern()
        .html("C/end", "x")
        .redirect("C/chain-000", "C/end")
        .redirect("C/loop-a", "C/loop-b")
        .redirect("C/loop-b", "C/loop-a")
        .redirect("C/tail", "C/loop-a")
        .add("C/wild", "", Body::RedirectIndex(9999));
    for i in 1..200 {
        zim = zim.redirect(&format!("C/chain-{i:03}"), &format!("C/chain-{:03}", i - 1));
    }
    let report = exits_with(1, run(ZIMCHECK, &["-L"], &saved(&dir, zim)));
    for path in ["loop-a", "loop-b", "tail"] {
        let line = format!("Redirect loop exists from entry {path}\n");
        assert_eq!(report.matches(&line).count(), 1, "{path}: {report}");
    }
    assert!(
        report.contains("Redirect to missing entry 9999 from entry wild\n"),
        "{report}"
    );
    assert!(!report.contains("chain"), "{report}");
}

#[test]
fn long_redirect_chains_are_followed() {
    let dir = TempDir::new();
    let mut zim = Zim::modern()
        .main("C/hop-000")
        .blob("C/logo.png", "image/png", "pixels")
        .redirect("C/hop-100", "C/logo.png");
    for i in 0..100 {
        zim = zim.redirect(&format!("C/hop-{i:03}"), &format!("C/hop-{:03}", i + 1));
    }
    let zim = saved(&dir, zim);
    succeed(run(ZIMCHECK, &["-P"], &zim));
    let info = succeed(run(ZIMDUMP, &["info"], &zim));
    assert!(info.contains("main page: logo.png\n"), "{info}");
    #[cfg(unix)]
    {
        let root = dir.path("out");
        succeed(dump(&zim, &root, &[]));
        let link = fs::read_link(root.join("hop-000")).unwrap();
        assert_eq!(link, Path::new("logo.png"));
    }
}

#[test]
fn zimdump_namespace_options_agree_on_modern_archives() {
    let dir = TempDir::new();
    let zim = saved(
        &dir,
        Zim::modern()
            .html("C/Language", "article")
            .blob("M/Language", "text/plain", "eng"),
    );
    for args in [&["list"][..], &["list", "--ns=A"], &["list", "--ns=C"]] {
        assert_eq!(succeed(run(ZIMDUMP, args, &zim)), "Language\n", "{args:?}");
    }
    let info = succeed(run(ZIMDUMP, &["info", "--ns=A"], &zim));
    assert!(info.contains("count-entries: 1\n"), "{info}");
    for (args, body) in [
        (&["show", "--ns=A", "--idx=0"][..], "article"),
        (&["show", "--url=Language"], "article"),
        (&["show", "--url=A/Language"], "article"),
        (&["show", "--url=M/Language"], "eng"),
        (&["show", "--idx=1"], "eng"),
    ] {
        assert_eq!(succeed(run(ZIMDUMP, args, &zim)), body, "{args:?}");
    }
}

#[test]
fn zimcheck_redirect_check_accepts_deleted_entries_of_old_archives() {
    let dir = TempDir::new();
    let zim = Zim::legacy()
        .html("A/Home", "x")
        .redirect("A/Alias", "A/Home")
        .add("A/Deleted", "", Body::Deleted);
    succeed(run(ZIMCHECK, &["-L"], &saved(&dir, zim)));
}

#[test]
fn zimcheck_expands_combined_flags_and_documents_ignored_ones() {
    let dir = TempDir::new();
    let zim = saved(&dir, Zim::modern().html("C/page", "x"));
    let report = succeed(run(ZIMCHECK, &["-LUD"], &zim));
    assert!(report.contains("redirect"), "{report}");
    exits_with(2, run(ZIMCHECK, &["-CZ"], &zim));
    let help = Command::new(ZIMCHECK).arg("--help").output().unwrap();
    let help = stdout(&help) + &stderr(&help);
    assert_eq!(help.matches("no effect").count(), 2, "{help}");
}

// ----------------------------------------------------------------- zimdump

fn dump(zim: &Path, root: &Path, extra: &[&str]) -> Output {
    let dir_arg = format!("--dir={}", root.display());
    let mut args = vec!["dump", &dir_arg];
    args.extend(extra);
    run(ZIMDUMP, &args, zim)
}

#[test]
fn dump_separates_a_page_from_its_trailing_slash_twin() {
    let dir = TempDir::new();
    let zim = saved(
        &dir,
        Zim::modern()
            .html("C/foo", "file")
            .html("C/foo/", "slash")
            .html("C/foo/sub", "sub")
            .html("C/lone/", "lone")
            .redirect("C/alias", "C/foo/")
            .redirect("C/twin", "C/foo/")
            .redirect("C/twin/", "C/foo"),
    );
    let root = dir.path("out");
    succeed(dump(&zim, &root, &[]));
    let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
    assert_eq!(read("foo"), "file");
    assert_eq!(read("_exceptions/foo%2f"), "slash");
    assert_eq!(read("_exceptions/foo%2fsub"), "sub");
    assert_eq!(read("lone"), "lone");
    // Redirects follow the page that moved.
    assert!(read("alias").contains("_exceptions/foo%252f"));
    #[cfg(unix)]
    {
        let root = dir.path("links");
        succeed(dump(&zim, &root, &["--redirect"]));
        let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
        assert_eq!(read("alias"), "slash");
        assert_eq!(read("twin"), "slash");
        assert_eq!(read("_exceptions/twin%2f"), "file");
    }
}

#[test]
fn dump_survives_an_unreadable_cluster() {
    let dir = TempDir::new();
    let zim = saved(
        &dir,
        Zim::modern()
            .html("C/a", "first")
            .add("C/bad", "text/html", Body::Damaged)
            .html("C/z", "last")
            .redirect("C/alias", "C/z"),
    );
    let root = dir.path("out");
    exits_with(2, dump(&zim, &root, &[]));
    assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "first");
    assert_eq!(fs::read_to_string(root.join("z")).unwrap(), "last");
    assert!(root.join("alias").exists());
    assert!(!root.join("bad").exists());
    let log = fs::read_to_string(root.join("dump_errors.log")).unwrap();
    assert!(log.starts_with("bad: "), "{log}");
    assert_eq!(log.lines().count(), 1, "{log}");
}

// ------------------------------------------------- zimru, zimbench, zimsplit

#[test]
fn zimru_get_tries_the_namespace_then_the_plain_path() {
    let dir = TempDir::new();
    let zim = saved(
        &dir,
        Zim::modern()
            .html("C/A/Home", "content")
            .html("C/M/Title", "shadow")
            .blob("M/Title", "text/plain", "title")
            .blob("M/Name", "text/plain", "name"),
    );
    for (path, body) in [
        ("A/Home", "content"),
        ("M/Title", "title"),
        ("C/M/Title", "shadow"),
        ("M/Name", "name"),
    ] {
        let mut command = Command::new(ZIMRU);
        let output = command.arg("get").arg(&zim).arg(path).output().unwrap();
        assert_eq!(succeed(output), body, "{path}");
    }
}

#[test]
fn zimru_limit_zero_lists_nothing() {
    let dir = TempDir::new();
    let zim = saved(&dir, Zim::modern().html("C/a", "x").html("C/b", "x"));
    for (limit, lines) in [("0", 0), ("1", 1), ("9", 2)] {
        let output = Command::new(ZIMRU)
            .arg("list")
            .arg(&zim)
            .args(["--limit", limit])
            .output()
            .unwrap();
        assert_eq!(succeed(output).lines().count(), lines, "--limit {limit}");
    }
}

/// A reader that goes away early, as in `zimru list … | head -1`.
#[cfg(unix)]
#[test]
fn closed_output_pipe_ends_listing_tools_quietly() {
    use std::process::Stdio;
    let dir = TempDir::new();
    let mut zim = Zim::modern();
    for i in 0..5000 {
        zim = zim.redirect(&format!("C/redirect-{i:05}"), "C/a");
    }
    for i in 0..2000 {
        zim = zim.html(&format!("C/page-{i:05}"), "x");
    }
    let zim = saved(&dir, zim.html("C/a", "x"));
    for (binary, args) in [
        (ZIMRU, &["list", "FILE", "--all"][..]),
        (ZIMBENCH, &["-n", "2000", "FILE"]),
    ] {
        let args = args.iter().map(|&arg| match arg {
            "FILE" => zim.as_os_str(),
            other => other.as_ref(),
        });
        let mut child = Command::new(binary)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{binary}: {}", stderr(&output));
        assert_eq!(stderr(&output), "", "{binary}");
    }

    // The verdict still counts when nobody reads it.
    let mut bytes = fs::read(&zim).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&zim, bytes).unwrap();
    let mut child = Command::new(ZIMRU)
        .arg("check")
        .arg(&zim)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    assert_eq!(child.wait().unwrap().code(), Some(2));
}

#[test]
fn malformed_arguments_are_usage_errors() {
    let dir = TempDir::new();
    let zim = saved(&dir, Zim::modern().html("C/a", "x"));
    for (binary, args) in [
        (ZIMBENCH, &["-n", "many"][..]),
        (ZIMBENCH, &["-r", "-1"]),
        (ZIMBENCH, &["-n"]),
        (ZIMBENCH, &["surplus"]),
        (ZIMSPLIT, &["surplus"]),
    ] {
        exits_with(2, run(binary, args, &zim));
    }
    let output = Command::new(ZIMSPLIT).arg(&zim).arg("--prefix").output();
    exits_with(2, output.unwrap());
    // An absurd count is not a reason to allocate.
    succeed(run(
        ZIMBENCH,
        &["-n", "18446744073709551615", "-r", "1"],
        &zim,
    ));
}

#[cfg(unix)]
#[test]
fn non_utf8_arguments_are_usage_errors() {
    use std::os::unix::ffi::OsStrExt;
    for binary in [
        ZIMRU,
        ZIMBENCH,
        ZIMSPLIT,
        ZIMCHECK,
        ZIMDUMP,
        #[cfg(feature = "writer")]
        env!("CARGO_BIN_EXE_zimrecreate"),
        #[cfg(feature = "writer")]
        env!("CARGO_BIN_EXE_zimwriterfs"),
    ] {
        let argument = std::ffi::OsStr::from_bytes(b"bad\xff.zim");
        let output = Command::new(binary).arg(argument).output().unwrap();
        let text = exits_with(2, output);
        assert!(text.contains("not valid UTF-8"), "{binary}: {text}");
    }
}

// ------------------------------------------------ zimrecreate, zimwriterfs

#[cfg(feature = "writer")]
mod writer {
    use super::*;
    use zimru::Archive;

    const ZIMRECREATE: &str = env!("CARGO_BIN_EXE_zimrecreate");
    const ZIMWRITERFS: &str = env!("CARGO_BIN_EXE_zimwriterfs");

    /// An HTML directory with the files every build needs.
    fn site(dir: &TempDir) -> PathBuf {
        let root = dir.path("site");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("index.html"), "<title>Home</title>").unwrap();
        fs::write(root.join("icon.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        root
    }

    fn write_site(root: &Path, zim: &Path, extra: &[&str]) -> Output {
        Command::new(ZIMWRITERFS)
            .args(["--illustration=icon.png", "--language=eng", "--name=n"])
            .args(["--title=t", "--description=d", "--creator=c"])
            .args(["--publisher=p", "--welcome=index.html"])
            .args(extra)
            .args([root, zim])
            .output()
            .unwrap()
    }

    fn recreate(source: &Path, output: &Path, extra: &[&str]) -> Output {
        Command::new(ZIMRECREATE)
            .args([source, output])
            .args(extra)
            .output()
            .unwrap()
    }

    #[test]
    fn unknown_extensions_are_sniffed() {
        let dir = TempDir::new();
        let root = site(&dir);
        let page = "<!DOCTYPE html><html><head><title>St. Louis</title></head></html>";
        fs::write(root.join("St. Louis"), page).unwrap();
        // Above the size where files are streamed instead of read whole.
        let large = format!("{page}{}", " ".repeat(5 << 20));
        fs::write(root.join("Mt. Large"), large).unwrap();
        fs::write(root.join("blob.unknown"), [0, 1, 2, 3]).unwrap();
        // The start of a tar file whose first member is a web page.
        let mut tar = b"page.html".to_vec();
        tar.resize(512, 0);
        tar.extend_from_slice(page.as_bytes());
        fs::write(root.join("docs.tar"), tar).unwrap();
        fs::write(root.join("log.vue"), "<template><header>hi</header>").unwrap();
        fs::write(root.join("film.vtt"), "WEBVTT\n").unwrap();
        fs::write(root.join("app.wasm"), b"\0asm\x01\0\0\0").unwrap();
        let zim = dir.path("out.zim");
        succeed(write_site(&root, &zim, &["--without-indexes"]));
        let archive = Archive::open(&zim).unwrap();
        for (path, mime) in [
            ("St. Louis", "text/html"),
            ("Mt. Large", "text/html"),
            ("blob.unknown", "application/octet-stream"),
            ("docs.tar", "application/octet-stream"),
            ("log.vue", "text/plain"),
            ("film.vtt", "text/vtt"),
            ("app.wasm", "application/wasm"),
        ] {
            assert_eq!(archive.get_item(path).unwrap().mimetype(), mime, "{path}");
        }
        for path in ["St. Louis", "Mt. Large"] {
            let title = archive.get_entry_by_path(path).unwrap().title().to_owned();
            assert_eq!(title, "St. Louis", "{path}");
        }
    }

    #[test]
    fn html_titles_are_plain_text() {
        let dir = TempDir::new();
        let root = site(&dir);
        for (index, (markup, _)) in TITLES.iter().enumerate() {
            fs::write(root.join(format!("{index}.html")), markup).unwrap();
        }
        let zim = dir.path("out.zim");
        succeed(write_site(&root, &zim, &["--without-indexes"]));
        let archive = Archive::open(&zim).unwrap();
        for (index, (markup, title)) in TITLES.iter().enumerate() {
            let path = format!("{index}.html");
            let entry = archive.get_entry_by_path(&path).unwrap();
            let expected = if title.is_empty() { &path } else { *title };
            assert_eq!(entry.title(), expected, "{markup}");
        }
    }

    /// `(markup, title)`; an empty title falls back to the path.
    const TITLES: &[(&str, &str)] = &[
        ("<title>Tom &amp; Jerry</title>", "Tom & Jerry"),
        (
            "<title>caf&#233; &#x2013; &laquo;&eacute;&raquo;</title>",
            "caf\u{e9} \u{2013} \u{ab}\u{e9}\u{bb}",
        ),
        ("<TITLE lang=\"en\">Attributes</TITLE>", "Attributes"),
        ("<title>a\n &nbsp; b&#10;c</title>", "a b c"),
        ("<title>bell\u{7}s</title>", "bells"),
        (
            "<title>&bogus; AT&T &#0; &#xD800; &</title>",
            "&bogus; AT&T &#0; &#xD800; &",
        ),
        ("<titlebar>no</titlebar><title>yes</title>", "yes"),
        ("<title> &#32; </title>", ""),
        ("<title></title>", ""),
        ("<p>none</p>", ""),
    ];

    #[test]
    fn rejected_input_is_named() {
        let dir = TempDir::new();
        let root = site(&dir);
        if fs::write(root.join("bell\u{7}.html"), "x").is_err() {
            return; // not a possible file name here
        }
        let output = write_site(&root, &dir.path("out.zim"), &["--without-indexes"]);
        assert!(!output.status.success());
        assert!(stderr(&output).contains("bell"), "{}", stderr(&output));
    }

    #[cfg(target_os = "linux")] // other systems refuse to create the file
    #[test]
    fn non_utf8_file_names_are_an_error() {
        use std::os::unix::ffi::OsStrExt;
        let dir = TempDir::new();
        let root = site(&dir);
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9.html");
        fs::write(root.join(name), "x").unwrap();
        let zim = dir.path("out.zim");
        let output = write_site(&root, &zim, &["--without-indexes"]);
        assert!(!output.status.success());
        let message = stderr(&output);
        assert!(message.contains("not valid UTF-8"), "{message}");
        assert!(message.contains("caf"), "{message}");
        assert!(!zim.exists());
    }

    #[test]
    fn welcome_page_is_normalized_and_must_exist() {
        let dir = TempDir::new();
        let root = site(&dir);
        let zim = dir.path("out.zim");
        let missing = write_site(&root, &zim, &["--welcome=nope.html"]);
        assert!(!missing.status.success());
        assert!(stderr(&missing).contains("--welcome nope.html"));
        assert!(!zim.exists());
        succeed(write_site(
            &root,
            &zim,
            &["--welcome=./index.html", "--without-indexes"],
        ));
        assert_eq!(
            Archive::open(&zim).unwrap().main_path().unwrap(),
            "index.html"
        );
        // A redirects file may define the page.
        let redirects = dir.path("redirects.tsv");
        fs::write(&redirects, "start\tStart\tindex.html\n").unwrap();
        let zim = dir.path("redirected.zim");
        let flag = format!("--redirects={}", redirects.display());
        succeed(write_site(
            &root,
            &zim,
            &["--welcome=start", &flag, "--without-indexes"],
        ));
        assert_eq!(
            Archive::open(&zim).unwrap().main_path().unwrap(),
            "index.html"
        );
    }

    #[test]
    fn compression_levels_outside_the_documented_range_are_rejected() {
        let dir = TempDir::new();
        let root = site(&dir);
        let source = saved(&dir, Zim::modern().html("C/a", "x"));
        let zim = dir.path("out.zim");
        for level in ["23", "-1"] {
            let flag = format!("--compression-level={level}");
            exits_with(2, write_site(&root, &zim, &[&flag]));
            exits_with(2, recreate(&source, &zim, &[&flag]));
        }
        for codec in ["--compression=xz", "--compression=zstd"] {
            // Either order: the range depends on the codec.
            let level = "--compression-level=10";
            let output = recreate(&source, &zim, &[level, codec, "--without-indexes"]);
            let expected = if codec.ends_with("xz") { 2 } else { 0 };
            exits_with(expected, output);
        }
        assert!(zim.exists());
    }

    #[test]
    fn recreate_keeps_metadata_that_redirects() {
        let dir = TempDir::new();
        let source = saved(
            &dir,
            Zim::modern()
                .html("C/a", "x")
                .blob("C/icon.png", "image/png", "pixels")
                .redirect("M/Illustration_48x48@1", "C/icon.png")
                .blob("M/Title", "text/plain", "title")
                .redirect("M/Name", "M/Title"),
        );
        let zim = dir.path("out.zim");
        succeed(recreate(&source, &zim, &["--without-indexes"]));
        let archive = Archive::open(&zim).unwrap();
        assert_eq!(archive.get_metadata("Name").unwrap(), b"title");
        let icon = archive
            .entry_by_ns_path(b'M', "Illustration_48x48@1")
            .unwrap()
            .get_item(true)
            .unwrap();
        assert_eq!(icon.mimetype(), "image/png");
        assert_eq!(icon.bytes().unwrap(), b"pixels");
    }

    /// Other writers store titles that span lines. Those are cleaned, all
    /// others are copied as they are, and paths are never altered.
    #[test]
    fn recreate_cleans_titles_with_control_characters() {
        let dir = TempDir::new();
        let source = saved(
            &dir,
            Zim::modern()
                .html("C/lines", "x")
                .titled("\n  Two\r\n\tlines \u{1}of\u{85}te\u{9f}xt\u{7f}\n")
                .html("C/nothing", "x")
                .titled("\n\u{1}\u{80}")
                .html("C/plain", "x")
                .titled("  kept \u{a0} as  is ")
                .html("C/untitled", "x")
                .redirect("C/redirect", "C/lines")
                .titled("To\ttwo\nlines"),
        );
        let zim = dir.path("out.zim");
        succeed(recreate(&source, &zim, &["--without-indexes"]));
        let archive = Archive::open(&zim).unwrap();
        for (path, title) in [
            ("lines", "Two lines of text"),
            ("nothing", "nothing"),
            ("plain", "  kept \u{a0} as  is "),
            ("untitled", "untitled"),
            ("redirect", "To two lines"),
        ] {
            let entry = archive.get_entry_by_path(path).unwrap();
            assert_eq!(entry.title(), title, "{path}");
        }

        let source = saved(&dir, Zim::modern().html("C/a\nb", "x").titled("fine"));
        let refused = dir.path("refused.zim");
        let message = exits_with(1, recreate(&source, &refused, &["--without-indexes"]));
        assert!(message.contains(r#""C/a\nb""#), "{message}");
        assert!(!refused.exists());
    }

    /// Both writers index the same thing: HTML entries and the redirects
    /// that lead to them. The stand-in helper records what it is fed.
    #[cfg(unix)]
    #[test]
    fn only_front_articles_and_their_redirects_are_indexed() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = TempDir::new();
        let helper = dir.path("xapianbuilder");
        fs::write(
            &helper,
            "#!/bin/sh\nmode=$1\nwhile [ $# -gt 1 ]; do\n\
             case $1 in --output) out=$2 ;; esac\nshift\ndone\n\
             tee \"$FEED_LOG.$mode\" > \"$out\"\n",
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        let fed = |binary: &str, name: &str, args: &[&std::ffi::OsStr]| {
            let log = dir.path(name);
            let output = Command::new(binary)
                .args(args)
                .arg("--xapianbuilder-path")
                .arg(&helper)
                .env("FEED_LOG", &log)
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", stderr(&output));
            let paths = |mode: &str| {
                let feed = fs::read_to_string(format!("{}.{mode}", log.display())).unwrap();
                let mut paths: Vec<String> = feed
                    .lines()
                    .map(|line| {
                        let rest = line.split_once("\"path\":\"").unwrap().1;
                        rest.split_once('"').unwrap().0.to_owned()
                    })
                    .collect();
                paths.sort();
                paths
            };
            (paths("title"), paths("fulltext"))
        };

        let root = site(&dir);
        fs::write(root.join("sniffed"), "<!DOCTYPE html><html></html>").unwrap();
        fs::write(root.join("style.css"), "css").unwrap();
        fs::write(root.join("video.bin"), vec![0; 5 << 20]).unwrap();
        symlink("sniffed", root.join("page-link")).unwrap();
        symlink("style.css", root.join("asset-link")).unwrap();
        let redirects = dir.path("redirects.tsv");
        fs::write(
            &redirects,
            "chain\tChain\tpage-link\nasset-chain\tAsset\tasset-link\n",
        )
        .unwrap();
        let zim = dir.path("out.zim");
        let flags = [
            "--illustration=icon.png",
            "--language=eng",
            "--name=n",
            "--title=t",
            "--description=d",
            "--creator=c",
            "--publisher=p",
            "--welcome=index.html",
            "--redirects",
        ];
        let mut args: Vec<&std::ffi::OsStr> = flags.iter().map(|f| f.as_ref()).collect();
        args.extend([redirects.as_os_str(), root.as_os_str(), zim.as_os_str()]);
        let written = fed(ZIMWRITERFS, "written", &args);
        assert_eq!(written.0, ["chain", "index.html", "page-link", "sniffed"]);
        assert_eq!(written.1, ["index.html", "sniffed"]);

        let copy = dir.path("copy.zim");
        let args = [zim.as_os_str(), copy.as_os_str()];
        assert_eq!(fed(ZIMRECREATE, "recreated", &args), written);
    }

    /// 100 files of 3 MiB used to be read as one batch, whatever the limit.
    #[cfg(target_os = "linux")]
    #[test]
    fn max_memory_bounds_the_read_batch() {
        let dir = TempDir::new();
        let root = site(&dir);
        for i in 0..100 {
            let file = fs::File::create(root.join(format!("{i}.png"))).unwrap();
            file.set_len(3 << 20).unwrap();
        }
        // Less address space than the input takes, in KiB.
        let script = "ulimit -v 280000 && exec \"$0\" \"$@\"";
        let output = Command::new("sh")
            .args(["-c", script, ZIMWRITERFS])
            .args(["--illustration=icon.png", "--language=eng", "--name=n"])
            .args(["--title=t", "--description=d", "--creator=c"])
            .args(["--publisher=p", "--welcome=index.html"])
            .args(["--without-indexes", "--threads=1", "--max-memory=8"])
            .args([&root, &dir.path("out.zim")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
    }
}
