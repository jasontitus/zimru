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
        "..//foo",
        "../Bob's",
        "../foo?a=1&amp;b=2",
        "&#104;ttps://example.org/",
        " https://example.org/ ",
        "&#32;https://example.org/",
        "%20https://example.org/",
        "[https://example.org/",
        " ../foo ",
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
        "Favicon not found.",
        "Main page not found.",
        "Redirect loop at: loop",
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
        let line = format!("Redirect loop at: {path}\n");
        assert_eq!(report.matches(&line).count(), 1, "{path}: {report}");
    }
    assert!(
        report.contains("Redirect to missing entry 9999 at: wild\n"),
        "{report}"
    );
    assert!(!report.contains("chain"), "{report}");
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
