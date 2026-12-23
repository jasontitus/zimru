#![cfg(all(feature = "cffi", feature = "writer"))]
//! Drives `tests/cffi_smoke.{c,cpp}` end-to-end. For each language:
//!
//! 1. Build a tiny ZIM via `zimru::writer::Creator` (one HTML article
//!    "home" containing the marker "ZIMRU-OK").
//! 2. Compile the source against `include/zimru.h` and link against
//!    the just-built `libzimru.so` / `libzimru.dylib`.
//! 3. Run the resulting binary with the ZIM path as argv[1].
//! 4. Assert exit 0.
//!
//! Requires C and C++ compilers and the current profile's C ABI library.

use std::path::{Path, PathBuf};
use std::process::Command;

use zimru::writer::{Creator, Item};
use zimru::Compression;

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn target_dir() -> PathBuf {
    // Cargo places the fresh top-level cdylib in `target/<profile>/`, while older
    // Cargo builds or intermediate artifacts may leave a stale file in `deps/`.
    // Pick the directory whose dylib has the newest mtime.
    let profile = Path::new(env!("CARGO_BIN_EXE_zimru"))
        .parent()
        .expect("CLI executable has no parent");
    let deps = profile.join("deps");
    let mtime = |dir: &Path| {
        std::fs::metadata(dir.join(dylib_name()))
            .and_then(|m| m.modified())
            .ok()
    };
    match (mtime(profile), mtime(&deps)) {
        (Some(p), Some(d)) if d > p => deps,
        (Some(_), _) => profile.to_path_buf(),
        (None, Some(_)) => deps,
        (None, None) => profile.to_path_buf(),
    }
}

fn first_compiler(candidates: &[&'static str]) -> Option<&'static str> {
    candidates
        .iter()
        .copied()
        .find(|c| Command::new(c).arg("--version").output().is_ok())
}

fn cc() -> Option<&'static str> {
    first_compiler(&["cc", "gcc", "clang"])
}

fn cxx() -> Option<&'static str> {
    first_compiler(&["c++", "g++", "clang++"])
}

fn build_test_zim(out: &Path) {
    let mut c = Creator::new();
    c.set_compression(Compression::Zstd);
    c.set_main_path("home");
    c.add_item(Item::html(
        "home",
        "Home Page",
        "<!doctype html><html><body>ZIMRU-OK marker for the C smoke test.</body></html>",
    ));
    c.add_metadata("Title", "cffi smoke test");
    c.add_metadata("Language", "eng");
    let direct_bytes: Vec<u8> = (0u8..=250).cycle().take(80_000).collect();
    c.add_item(
        Item::in_namespace(
            b'X',
            "read-test",
            "",
            "application/octet-stream",
            direct_bytes,
        )
        .with_compress(false),
    );
    c.write_to(out).expect("write test zim");
}

fn dylib_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "libzimru.dylib"
    } else if cfg!(target_os = "windows") {
        "zimru.dll"
    } else {
        "libzimru.so"
    }
}

fn unique_tmp(prefix: &str, suffix: &str) -> PathBuf {
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{prefix}-{}-{ns}{suffix}", std::process::id(),))
}

/// Macros share one namespace with every header a C caller includes. A new
/// public constant needs an entry in `cbindgen.toml`.
#[test]
fn header_macros_are_prefixed() {
    let header = std::fs::read_to_string(manifest_dir().join("include/zimru.h")).unwrap();
    let macros: Vec<&str> = header
        .lines()
        .filter_map(|line| line.strip_prefix("#define ")?.split_whitespace().next())
        .collect();
    assert!(macros.contains(&"ZIMRU_MAGIC"), "{macros:?}");
    let bare: Vec<_> = macros.iter().filter(|m| !m.starts_with("ZIMRU_")).collect();
    assert!(bare.is_empty(), "unprefixed macros: {bare:?}");
}

/// Compile `src` with `compiler` (extra args injected in front), link
/// against `libzimru` from `lib_dir`, run the resulting binary on the
/// ZIM at `zim_path`, and assert exit 0. Tagged label for log output.
fn build_and_run(label: &str, compiler: &str, extra: &[&str], src: &Path, zim_path: &Path) {
    let lib_dir = target_dir();
    let header_dir = manifest_dir().join("include");
    assert!(
        header_dir.join("zimru.h").exists(),
        "include/zimru.h missing — did `cargo build --features cffi` run?"
    );
    let dylib_path = lib_dir.join(dylib_name());
    assert!(
        dylib_path.is_file(),
        "{} missing — run `cargo build --features cffi` with the same profile",
        dylib_path.display()
    );

    let bin = unique_tmp(&format!("zimru_{label}"), "");
    let rpath_arg = format!("-Wl,-rpath,{}", lib_dir.display());
    let mut cmd = Command::new(compiler);
    for arg in extra {
        cmd.arg(arg);
    }
    cmd.arg("-I")
        .arg(&header_dir)
        .arg("-L")
        .arg(&lib_dir)
        .arg(&rpath_arg)
        .arg(src)
        .arg("-lzimru")
        .arg("-o")
        .arg(&bin);
    let status = cmd.status().expect("invoke compiler");
    assert!(status.success(), "{label}: compile failed");

    let out = Command::new(&bin)
        .arg(zim_path)
        .env("LD_LIBRARY_PATH", &lib_dir)
        .env("DYLD_LIBRARY_PATH", &lib_dir)
        .output()
        .expect("run smoke binary");
    eprintln!(
        "--- {label} stderr ---\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!(
        "--- {label} stdout ---\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.status.success(),
        "{label} exited non-zero: {:?}",
        out.status
    );

    let _ = std::fs::remove_file(&bin);
}

#[test]
fn c_consumer_can_read_a_zim_via_the_c_abi() {
    let cc = cc().expect("C ABI smoke requires a C compiler on PATH");
    let zim = unique_tmp("cffi-smoke-c", ".zim");
    build_test_zim(&zim);
    let src = manifest_dir().join("tests").join("cffi_smoke.c");
    build_and_run(
        "cffi_smoke_c",
        cc,
        &["-std=c11", "-D_GNU_SOURCE"],
        &src,
        &zim,
    );
    let _ = std::fs::remove_file(&zim);
}

#[test]
fn cpp_consumer_can_read_a_zim_via_the_c_abi() {
    let cxx = cxx().expect("C ABI smoke requires a C++ compiler on PATH");
    let zim = unique_tmp("cffi-smoke-cpp", ".zim");
    build_test_zim(&zim);
    let src = manifest_dir().join("tests").join("cffi_smoke.cpp");
    build_and_run("cffi_smoke_cpp", cxx, &["-std=c++17"], &src, &zim);
    let _ = std::fs::remove_file(&zim);
}
