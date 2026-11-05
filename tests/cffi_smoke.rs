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
    // Cargo emits the test build's cdylib beside the test executable.
    // Prefer it over a potentially stale top-level `cargo build` artifact.
    let exe = std::env::current_exe().expect("current_exe");
    let deps = exe.parent().expect("test exe has no parent");
    if deps.join(dylib_name()).is_file() {
        deps.to_path_buf()
    } else {
        deps.parent()
            .expect("test exe not under target/<profile>/deps")
            .to_path_buf()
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

/// Compile `src` with `compiler` (extra args injected in front), link
/// against `libzimru` from `lib_dir`, run the resulting binary on the
/// ZIM at `zim_path`, and assert exit 0. Tagged label for log output.
fn build_and_run(label: &str, compiler: &str, extra: &[&str], src: &Path, zim_path: &Path) {
    build_and_run_args(label, compiler, extra, src, &[zim_path.to_path_buf()]);
}

/// [`build_and_run`] with an arbitrary argument list for the program.
fn build_and_run_args(label: &str, compiler: &str, extra: &[&str], src: &Path, args: &[PathBuf]) {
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
        .args(args)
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

/// Split-archive, descriptor and positional-read entry points, driven
/// from C: `tests/cffi_parts_smoke.c`.
#[cfg(unix)]
#[test]
fn c_consumer_can_open_split_archives_and_fds() {
    let cc = cc().expect("C ABI smoke requires a C compiler on PATH");
    let zim = unique_tmp("cffi-parts", ".zim");
    let mut c = Creator::new();
    c.set_compression(Compression::Zstd);
    c.set_main_path("home");
    c.add_item(Item::html("home", "Home", "<p>ZIMRU-OK</p>"));
    let mut raw = b"ZIMRU-RAW ".to_vec();
    raw.extend((0..20_000u32).map(|i| (i % 251) as u8));
    c.add_item(Item::new("raw", "Raw", "application/octet-stream", raw).with_compress(false));
    c.add_metadata("Title", "cffi parts smoke");
    c.write_to(&zim).expect("write test zim");

    let bytes = std::fs::read(&zim).unwrap();
    let stem = unique_tmp("cffi-parts-split", ".zim");
    let mut parts = Vec::new();
    let cuts = [
        1,
        bytes.len() / 3,
        bytes.len() / 2,
        bytes.len() - 1,
        bytes.len(),
    ];
    let mut prev = 0;
    for (i, &cut) in cuts.iter().enumerate() {
        let mut p = stem.clone().into_os_string();
        p.push(format!("a{}", char::from(b'a' + i as u8)));
        let p = PathBuf::from(p);
        std::fs::write(&p, &bytes[prev..cut]).unwrap();
        parts.push(p);
        prev = cut;
    }
    let mut args = vec![zim.clone()];
    args.extend(parts.iter().cloned());
    let src = manifest_dir().join("tests").join("cffi_parts_smoke.c");
    build_and_run_args("cffi_parts_smoke_c", cc, &["-std=c11"], &src, &args);
    let _ = std::fs::remove_file(&zim);
    for p in parts {
        let _ = std::fs::remove_file(p);
    }
}
