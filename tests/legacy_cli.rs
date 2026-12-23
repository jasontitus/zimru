#![cfg(feature = "cli")]
//! One archive in the legacy namespace scheme (`A` articles, `I` images,
//! `-` layout), run through every tool. Paths are namespace-qualified there:
//! links are written as `../I/pic.png`.

mod cli_support;

use cli_support::{exits_with, run, succeed, TempDir, Zim};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const ZIMRU: &str = env!("CARGO_BIN_EXE_zimru");
const ZIMBENCH: &str = env!("CARGO_BIN_EXE_zimbench");
const ZIMSPLIT: &str = env!("CARGO_BIN_EXE_zimsplit");
const ZIMCHECK: &str = env!("CARGO_BIN_EXE_zimcheck");
const ZIMDUMP: &str = env!("CARGO_BIN_EXE_zimdump");

const HOME: &str = "<link href=\"../-/s.css\"><img src=\"../I/pic.png\">\
                    <a href=\"About\">a</a><a href=\"../A/Alias\">b</a>";
const PATHS: [&str; 7] = [
    "-/s.css",
    "A/About",
    "A/Alias",
    "A/Home",
    "I/pic.png",
    "M/Title",
    "Z/fulltextIndex",
];

fn archive() -> Zim {
    Zim::legacy()
        .main("A/Home")
        .html("A/Home", HOME)
        .html("A/About", "about")
        .redirect("A/Alias", "A/Home")
        .blob("I/pic.png", "image/png", "pixels")
        .blob("-/s.css", "text/css", "css")
        .blob("M/Title", "text/plain", "A title")
        .blob("Z/fulltextIndex", "application/octet-stream", "old index")
}

fn saved(dir: &TempDir, zim: Zim) -> PathBuf {
    let path = dir.path("legacy.zim");
    zim.save(&path);
    path
}

#[test]
fn zimcheck_resolves_links_across_namespaces() {
    let dir = TempDir::new();
    let zim = saved(&dir, archive());
    succeed(run(ZIMCHECK, &["-U", "-0", "-L", "-I"], &zim));
}

#[test]
fn zimcheck_inspects_every_content_namespace() {
    let dir = TempDir::new();
    let broken = archive()
        .html("A/Broken", "<a href=\"../I/gone.png\">x</a>")
        .html("B/Page", "<a href=\"Missing\">x</a>")
        .blob("I/empty.png", "image/png", "")
        .redirect("A/loop", "A/loop");
    let zim = saved(&dir, broken);
    let report = exits_with(1, run(ZIMCHECK, &["-U", "-0", "-L"], &zim));
    for expected in [
        "I/gone.png",
        "article 'A/Broken'",
        "B/Missing",
        "article 'B/Page'",
        "I/empty.png",
        "Redirect loop exists from entry A/loop\n",
    ] {
        assert!(report.contains(expected), "{expected}: {report}");
    }
}

#[test]
fn zimdump_lists_and_counts_every_namespace() {
    let dir = TempDir::new();
    let zim = saved(&dir, archive());
    let list = succeed(run(ZIMDUMP, &["list"], &zim));
    assert_eq!(list.lines().collect::<Vec<_>>(), PATHS);
    let articles = succeed(run(ZIMDUMP, &["list", "--ns=A"], &zim));
    assert_eq!(articles, "A/About\nA/Alias\nA/Home\n");
    let info = succeed(run(ZIMDUMP, &["info"], &zim));
    assert!(info.contains("count-entries: 7\n"), "{info}");
    assert!(info.contains("main page: A/Home\n"), "{info}");
}

#[test]
fn zimdump_addresses_entries_by_url_and_by_listed_index() {
    let dir = TempDir::new();
    let zim = saved(&dir, archive());
    for (selector, body) in [
        ("--url=Home", HOME),
        ("--url=A/Home", HOME),
        ("--url=I/pic.png", "pixels"),
        ("--url=-/s.css", "css"),
        ("--idx=3", HOME),
        ("--idx=4", "pixels"),
    ] {
        let shown = succeed(run(ZIMDUMP, &["show", selector], &zim));
        assert_eq!(shown, body, "{selector}");
    }
    let details = succeed(run(ZIMDUMP, &["list", "--url=Alias"], &zim));
    assert!(details.contains("* idx:            2\n"), "{details}");
    assert!(details.contains("* redirect index: 3\n"), "{details}");
    // `--ns` narrows a listing without renumbering it.
    let icons = succeed(run(ZIMDUMP, &["list", "--details", "--ns=I"], &zim));
    assert!(icons.contains("* idx:            4\n"), "{icons}");
    let shown = succeed(run(ZIMDUMP, &["show", "--ns=I", "--idx=4"], &zim));
    assert_eq!(shown, "pixels");
    exits_with(255, run(ZIMDUMP, &["show", "--ns=I", "--idx=0"], &zim));
}

/// Links and `--url` may leave the namespace out; a listed path wins over
/// an article whose name starts like one.
#[test]
fn paths_without_a_namespace_are_found_like_upstream() {
    let dir = TempDir::new();
    let links = "<a href=\"../s.css\"><a href=\"../pic.png\"><a href=\"../About\">";
    let good = archive()
        .html("A/Links", links)
        .html("A/I/pic.png", "article");
    let zim = saved(&dir, good);
    succeed(run(ZIMCHECK, &["-U"], &zim));
    for (selector, body) in [
        ("--url=pic.png", "pixels"),
        ("--url=I/pic.png", "pixels"),
        ("--url=A/I/pic.png", "article"),
        ("--url=M/Title", "A title"),
    ] {
        let shown = succeed(run(ZIMDUMP, &["show", selector], &zim));
        assert_eq!(shown, body, "{selector}");
    }
    exits_with(255, run(ZIMDUMP, &["show", "--url=Title"], &zim));
    let broken = archive().html("A/Links", "<a href=\"../Title\">x</a>");
    exits_with(1, run(ZIMCHECK, &["-U"], &saved(&dir, broken)));
}

#[test]
fn support_files_may_be_empty_and_icons_live_in_two_namespaces() {
    let dir = TempDir::new();
    let zim = saved(&dir, archive().blob("-/empty.js", "text/plain", ""));
    succeed(run(ZIMCHECK, &["-0"], &zim));
    let info = succeed(run(ZIMDUMP, &["info"], &zim));
    assert!(info.contains("favicon: -\n"), "{info}");
    exits_with(1, run(ZIMCHECK, &["-F"], &zim));
    let zim = saved(&dir, archive().redirect("-/favicon", "I/pic.png"));
    succeed(run(ZIMCHECK, &["-F"], &zim));
    let info = succeed(run(ZIMDUMP, &["info"], &zim));
    assert!(info.contains("favicon: I/pic.png\n"), "{info}");
}

#[test]
fn zimdump_export_keeps_the_directory_layout_links_rely_on() {
    let dir = TempDir::new();
    // The same path in two namespaces must not share a file.
    let zim = saved(&dir, archive().blob("I/Home", "image/png", "other"));
    let root = dir.path("out");
    let dump = |args: &[&str]| {
        let dir_arg = format!("--dir={}", root.display());
        let mut all = vec!["dump", &dir_arg];
        all.extend(args);
        run(ZIMDUMP, &all, &zim)
    };
    succeed(dump(&[]));
    for (path, body) in [
        ("A/Home", HOME),
        ("I/Home", "other"),
        ("I/pic.png", "pixels"),
        ("-/s.css", "css"),
        ("M/Title", "A title"),
    ] {
        assert_eq!(fs::read_to_string(root.join(path)).unwrap(), body, "{path}");
    }
    let alias = fs::read_to_string(root.join("A/Alias")).unwrap();
    assert!(alias.contains("url=Home\""), "{alias}");
    #[cfg(unix)]
    {
        succeed(dump(&["--redirect"]));
        assert_eq!(fs::read_to_string(root.join("A/Alias")).unwrap(), HOME);
    }
}

#[test]
fn zimru_get_accepts_every_namespace_and_the_article_default() {
    let dir = TempDir::new();
    let zim = saved(&dir, archive());
    for (path, body) in [
        ("Home", HOME),
        ("A/Alias", HOME),
        ("I/pic.png", "pixels"),
        ("-/s.css", "css"),
        ("M/Title", "A title"),
    ] {
        let got = Command::new(ZIMRU)
            .arg("get")
            .arg(&zim)
            .arg(path)
            .output()
            .unwrap();
        assert_eq!(succeed(got), body, "{path}");
    }
}

#[test]
fn zimbench_samples_content_only() {
    let dir = TempDir::new();
    let zim = saved(&dir, archive());
    let report = succeed(run(ZIMBENCH, &["-n", "100", "-r", "5"], &zim));
    assert!(report.contains("4 urls collected\n"), "{report}");
    assert!(report.contains("check url I/pic.png\t"), "{report}");
    assert!(!report.contains("fulltextIndex"), "{report}");
}

#[test]
fn zimsplit_parts_join_to_the_original() {
    let dir = TempDir::new();
    let zim = saved(&dir, archive().blob("I/big.png", "image/png", [7; 1500]));
    let prefix = dir.path("part");
    let args = ["--size", "1600", "--prefix", prefix.to_str().unwrap()];
    succeed(run(ZIMSPLIT, &args, &zim));
    let mut parts: Vec<_> = fs::read_dir(prefix.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path != &zim)
        .collect();
    parts.sort();
    assert!(parts.len() > 1);
    let joined: Vec<u8> = parts.iter().flat_map(|p| fs::read(p).unwrap()).collect();
    assert_eq!(joined, fs::read(&zim).unwrap());
}

#[cfg(feature = "writer")]
#[test]
fn zimrecreate_output_keeps_links_and_content() {
    let dir = TempDir::new();
    let zim = saved(&dir, archive());
    let modern = dir.path("modern.zim");
    let output = Command::new(env!("CARGO_BIN_EXE_zimrecreate"))
        .arg(&zim)
        .arg(&modern)
        .arg("--without-indexes")
        .output()
        .unwrap();
    succeed(output);
    let list = succeed(run(ZIMDUMP, &["list"], &modern));
    assert_eq!(list.lines().collect::<Vec<_>>(), PATHS[..5]);
    succeed(run(ZIMCHECK, &["-U", "-L", "-I"], &modern));
    // The digest covers qualified legacy paths, so it survives the move.
    let digest = |file| {
        succeed(
            Command::new(ZIMRU)
                .arg("readall")
                .arg(file)
                .args(["--quiet", "--content-md5"])
                .output()
                .unwrap(),
        )
    };
    assert_eq!(digest(&zim), digest(&modern));
}
