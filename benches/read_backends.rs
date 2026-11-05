//! Read-path microbenchmarks across the archive byte-source backends.
//!
//! Measures the operations whose cost depends on how the archive's bytes
//! are reached (memory map vs. positional reads):
//!
//!   * `dirent_scan`     — walk every dirent in path order (pointer table
//!     + dirent parse per entry).
//!   * `lookup_paths`    — binary-search lookup of up to 2 000 distinct
//!     content paths.
//!   * `clusters_uncached` — read and decode every cluster without the
//!     cluster cache (raw cluster bytes + decompression).
//!   * `md5_check`       — full-archive checksum verification.
//!
//! Set `ZIMRU_BENCH_ZIM` to an archive path; the bench prints a skip
//! message and exits cleanly otherwise. The page cache is warm for all
//! runs, so the numbers isolate the reader's own overhead rather than
//! disk latency.

use std::path::PathBuf;

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion};
use zimru::{Archive, Backend};

fn bench_zim_path() -> Option<PathBuf> {
    std::env::var("ZIMRU_BENCH_ZIM")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.exists())
}

fn backends(path: &PathBuf) -> Vec<(&'static str, Archive)> {
    vec![
        ("mmap", Archive::open(path).expect("open mmap")),
        (
            "pread",
            Archive::open_with_backend(path, Backend::Pread).expect("open pread"),
        ),
    ]
}

fn sample_paths(arc: &Archive, cap: usize) -> Vec<String> {
    arc.iter_by_path()
        .filter_map(Result::ok)
        .filter(|e| !e.is_redirect() && e.namespace() == b'C')
        .map(|e| e.path().to_string())
        .take(cap)
        .collect()
}

fn bench_read_backends(c: &mut Criterion) {
    let Some(zim) = bench_zim_path() else {
        eprintln!("skip read_backends bench: set ZIMRU_BENCH_ZIM=/path/to/file.zim");
        return;
    };
    eprintln!("benching against {}", zim.display());
    let archives = backends(&zim);
    let paths = sample_paths(&archives[0].1, 2000);

    let mut group = c.benchmark_group("read_backends");
    for (name, arc) in &archives {
        group.bench_with_input(BenchmarkId::new("dirent_scan", name), arc, |b, arc| {
            b.iter(|| {
                let mut n = 0usize;
                for e in arc.iter_by_path() {
                    n += e.expect("entry").path().len();
                }
                black_box(n)
            })
        });
        group.bench_with_input(BenchmarkId::new("lookup_paths", name), arc, |b, arc| {
            b.iter(|| {
                for p in &paths {
                    black_box(arc.get_entry_by_path(p).expect("lookup"));
                }
            })
        });
        group.bench_with_input(
            BenchmarkId::new("clusters_uncached", name),
            arc,
            |b, arc| {
                b.iter(|| {
                    let mut n = 0usize;
                    for i in 0..arc.cluster_count() {
                        n += arc.cluster_uncached(i).expect("cluster").payload().len();
                    }
                    black_box(n)
                })
            },
        );
        group.bench_with_input(BenchmarkId::new("md5_check", name), arc, |b, arc| {
            b.iter(|| black_box(arc.check().expect("check")))
        });
    }
    group.finish();
}

criterion_group!(benches, bench_read_backends);
criterion_main!(benches);
