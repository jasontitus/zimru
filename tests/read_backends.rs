//! Backend and split-archive equivalence tests.
//!
//! Every fixture is read through each way of opening an archive — memory
//! map, positional reads, already-open file handles, and split part sets
//! cut at awkward offsets — and everything observable through the public
//! reader API must be identical. Also covers split-part discovery by
//! path, part-aware direct access, rejection of bad part sets, handles
//! whose original descriptor is closed after handoff, files truncated
//! while open, and randomly corrupted split archives (which must produce
//! errors, never panics).
//!
//! Fixtures: a hand-built spec-compliant archive (no writer needed, so
//! the reader-only build runs these tests too), archives produced by the
//! writer when the `writer` feature is on, and the real archives under
//! `zim-cache/` when present (see `tests/real_files.rs`).

use std::fs::File;
use std::path::PathBuf;

use md5::{Digest, Md5};
use zimru::{Archive, Backend, Error};

// ---------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p =
            std::env::temp_dir().join(format!("zimru-backends-{tag}-{}-{ns}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn suffix(i: usize) -> String {
    format!(
        "{}{}",
        char::from(b'a' + (i / 26) as u8),
        char::from(b'a' + (i % 26) as u8)
    )
}

/// Write `bytes` split at `cuts` as `<stem>.zimaa`, `<stem>.zimab`, …
fn write_parts(dir: &TempDir, stem: &str, bytes: &[u8], cuts: &[u64]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut prev = 0usize;
    for (i, &c) in cuts
        .iter()
        .chain(std::iter::once(&(bytes.len() as u64)))
        .enumerate()
    {
        let p = dir.path(&format!("{stem}.zim{}", suffix(i)));
        std::fs::write(&p, &bytes[prev..c as usize]).unwrap();
        paths.push(p);
        prev = c as usize;
    }
    paths
}

fn open_files(paths: &[PathBuf]) -> Vec<File> {
    paths.iter().map(|p| File::open(p).unwrap()).collect()
}

/// Positional read from a part handle, as a caller of the direct-access
/// API would do it.
fn read_at(f: &File, off: u64, buf: &mut [u8]) {
    #[cfg(unix)]
    std::os::unix::fs::FileExt::read_exact_at(f, buf, off).unwrap();
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < buf.len() {
            let n =
                std::os::windows::fs::FileExt::seek_read(f, &mut buf[done..], off + done as u64)
                    .unwrap();
            assert!(n > 0, "unexpected end of part");
            done += n;
        }
    }
}

fn le_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn le_u64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// Everything observable about an archive through the public reader
/// API, rendered as comparable lines (item data as length + MD5).
fn snapshot(a: &Archive) -> Vec<String> {
    snapshot_limited(a, usize::MAX)
}

/// [`snapshot`] visiting at most `limit` clusters, entries and titles —
/// a corrupted header can claim billions of them.
fn snapshot_limited(a: &Archive, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let h = a.header();
    out.push(format!("header {h:?}"));
    out.push(format!("file_len {}", a.file_len()));
    out.push(format!(
        "mimes {:?}",
        a.mime_list().iter().collect::<Vec<_>>()
    ));
    out.push(format!("checksum {:?}", a.checksum().ok()));
    out.push(format!("check {:?}", a.check().ok()));
    out.push(format!("main {:?}", a.main_path().ok()));
    out.push(format!(
        "checks {:?} {:?} {:?} {:?} {:?}",
        a.check_dirent_ptrs().ok(),
        a.check_dirent_order().ok(),
        a.check_title_index().ok(),
        a.check_cluster_ptrs().ok(),
        a.check_mimetypes().ok()
    ));
    for k in a.get_metadata_keys() {
        out.push(format!("meta {k} {:?}", a.get_metadata(&k).ok()));
    }
    out.push(format!("counts {:?}", a.article_and_media_counts().ok()));
    for c in (0..a.cluster_count()).take(limit) {
        out.push(format!(
            "cluster {c} {:?} {:?}",
            a.cluster_byte_range(c).ok(),
            a.validate_cluster(c).map_err(|e| e.to_string())
        ));
    }
    for (i, e) in a.iter_by_path().enumerate().take(limit) {
        let e = match e {
            Ok(e) => e,
            Err(err) => {
                out.push(format!("entry {i} error {err}"));
                continue;
            }
        };
        let back = a
            .entry_by_ns_path(e.namespace(), e.path())
            .map(|b| b.index());
        let mut line = format!(
            "entry {i} {} {:?} {:?} redirect={} back={:?}",
            char::from(e.namespace()),
            e.path(),
            e.title(),
            e.is_redirect(),
            back.ok()
        );
        if let Ok(item) = e.get_item(true) {
            line.push_str(&format!(
                " item={} mime={} c={} b={}",
                item.index(),
                item.mimetype(),
                item.cluster_index(),
                item.blob_index(),
            ));
            match item.get_data() {
                // A digest keeps snapshots of large archives small while
                // still comparing every byte.
                Ok(d) => line.push_str(&format!(
                    " len={} md5={}",
                    d.size(),
                    hex::encode(Md5::digest(d.data()))
                )),
                Err(err) => line.push_str(&format!(" data-error={err}")),
            }
        }
        out.push(line);
    }
    match a.title_listing() {
        Ok(l) => {
            out.push(format!("titles {:?}", &l[..]));
            for e in a.iter_by_title().take(limit) {
                let e = e.map(|e| (e.index(), e.title().to_string()));
                if let Ok((idx, title)) = &e {
                    let found = a.get_entry_by_title(title).map(|f| f.index()).ok();
                    out.push(format!("title {idx} {title:?} -> {found:?}"));
                }
            }
        }
        Err(e) => out.push(format!("titles error {e}")),
    }
    out
}

/// Logical `(offset, size)` of every directly accessible item of a
/// single-file archive, by URL index.
fn direct_map(a: &Archive) -> Vec<Option<(u64, u64)>> {
    a.iter_by_path()
        .map(|e| {
            let item = e.ok()?.get_item(false).ok()?;
            let d = a
                .blob_direct_access(item.cluster_index(), item.blob_index())
                .ok()?;
            d.is_direct.then_some((d.file_offset, d.size))
        })
        .collect()
}

/// Part-aware direct access on a split archive agrees with the unsplit
/// archive (`want`, from [`direct_map`]); a blob is reported as not
/// direct only if its bytes really straddle a part boundary.
fn check_direct_consistency(label: &str, want: &[Option<(u64, u64)>], a: &Archive) {
    let mut ends = Vec::new();
    let mut total = 0;
    for i in 0..a.part_count() {
        total += a.part_size(i).unwrap();
        ends.push(total);
    }
    for (i, e) in a.iter_by_path().enumerate() {
        let Ok(item) = e.unwrap().get_item(false) else {
            continue;
        };
        let p = a
            .blob_direct_access_part(item.cluster_index(), item.blob_index())
            .unwrap();
        match want[i] {
            Some((o, s)) if p.is_direct => {
                assert_eq!((p.logical_offset, p.size), (o, s), "{label}: entry {i}");
                let start = if p.part_index == 0 {
                    0
                } else {
                    ends[p.part_index as usize - 1]
                };
                assert_eq!(start + p.part_offset, o, "{label}: entry {i}");
            }
            Some((o, s)) => assert!(
                ends.iter().any(|&b| o < b && b < o + s),
                "{label}: entry {i} at {o}+{s} reported not direct without spanning parts"
            ),
            None => assert!(!p.is_direct, "{label}: entry {i}"),
        }
    }
}

fn assert_same(label: &str, want: &[String], got: &[String]) {
    assert_eq!(want.len(), got.len(), "{label}: snapshot length differs");
    for (w, g) in want.iter().zip(got) {
        assert_eq!(w, g, "{label}: snapshots differ");
    }
}

/// Every blob that `blob_direct_access_part` reports as direct must be
/// readable from a duplicate handle of the reported part at the
/// reported offset.
fn check_direct_parts(label: &str, a: &Archive) {
    for e in a.iter_by_path().flatten() {
        let Ok(item) = e.get_item(false) else {
            continue;
        };
        let loc = a
            .blob_direct_access_part(item.cluster_index(), item.blob_index())
            .unwrap();
        if !loc.is_direct {
            continue;
        }
        let f = a.try_clone_part(loc.part_index as usize).unwrap();
        let mut buf = vec![0u8; loc.size as usize];
        read_at(&f, loc.part_offset, &mut buf);
        assert_eq!(
            buf,
            item.get_data().unwrap().data(),
            "{label}: direct bytes of {}",
            e.path()
        );
    }
}

// ---------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------

/// Deterministic filler bytes.
fn filler(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            b"abcdefghij <p>klmnop</p>\n"[(x % 25) as usize]
        })
        .collect()
}

/// A spec-compliant archive built byte by byte (no writer): a zstd and
/// an uncompressed cluster, articles, redirects, metadata, a main page,
/// header title table and MD5 checksum.
fn synthetic_zim() -> Vec<u8> {
    enum D {
        Art(u8, &'static str, u16, u32, u32),
        Red(u8, &'static str, u32),
    }
    // Sorted by (namespace, url).
    let dirents = [
        D::Art(b'C', "a.html", 0, 0, 0),
        D::Art(b'C', "b.png", 1, 1, 0),
        D::Art(b'C', "c.html", 0, 0, 1),
        D::Red(b'C', "r", 0),
        D::Art(b'C', "z.bin", 1, 1, 1),
        D::Art(b'M', "Title", 2, 1, 2),
        D::Red(b'W', "mainPage", 0),
    ];
    let mimes = ["text/html", "image/png", "text/plain"];
    let blobs0 = [filler(1, 3000), filler(2, 1500)];
    let blobs1 = [filler(3, 2500), Vec::new(), b"Synthetic".to_vec()];

    fn table(blobs: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cur = (blobs.len() as u32 + 1) * 4;
        for b in blobs {
            out.extend_from_slice(&cur.to_le_bytes());
            cur += b.len() as u32;
        }
        out.extend_from_slice(&cur.to_le_bytes());
        for b in blobs {
            out.extend_from_slice(b);
        }
        out
    }
    let mut c0 = vec![0x05];
    c0.extend(zstd::stream::encode_all(&table(&blobs0)[..], 3).unwrap());
    let mut c1 = vec![0x01];
    c1.extend(table(&blobs1));

    let mut mime_bytes = Vec::new();
    for m in mimes {
        mime_bytes.extend_from_slice(m.as_bytes());
        mime_bytes.push(0);
    }
    mime_bytes.push(0);
    let n = dirents.len() as u64;
    let url_ptr_pos = 80 + mime_bytes.len() as u64;
    let title_ptr_pos = url_ptr_pos + 8 * n;
    let cluster_ptr_pos = title_ptr_pos + 4 * n;
    let dirent_pos = cluster_ptr_pos + 16;

    let mut dirent_bytes = Vec::new();
    let mut offsets = Vec::new();
    for d in &dirents {
        offsets.push(dirent_pos + dirent_bytes.len() as u64);
        match d {
            D::Art(ns, url, mime, c, b) => {
                dirent_bytes.extend_from_slice(&mime.to_le_bytes());
                dirent_bytes.extend_from_slice(&[0, *ns]);
                dirent_bytes.extend_from_slice(&0u32.to_le_bytes());
                dirent_bytes.extend_from_slice(&c.to_le_bytes());
                dirent_bytes.extend_from_slice(&b.to_le_bytes());
                dirent_bytes.extend_from_slice(url.as_bytes());
                dirent_bytes.extend_from_slice(&[0, 0]);
            }
            D::Red(ns, url, target) => {
                dirent_bytes.extend_from_slice(&0xFFFFu16.to_le_bytes());
                dirent_bytes.extend_from_slice(&[0, *ns]);
                dirent_bytes.extend_from_slice(&0u32.to_le_bytes());
                dirent_bytes.extend_from_slice(&target.to_le_bytes());
                dirent_bytes.extend_from_slice(url.as_bytes());
                dirent_bytes.extend_from_slice(&[0, 0]);
            }
        }
    }
    let c0_pos = dirent_pos + dirent_bytes.len() as u64;
    let c1_pos = c0_pos + c0.len() as u64;
    let checksum_pos = c1_pos + c1.len() as u64;

    let mut out = Vec::new();
    out.extend_from_slice(&0x44D495Au32.to_le_bytes());
    out.extend_from_slice(&6u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&[0x5A; 16]);
    out.extend_from_slice(&(n as u32).to_le_bytes());
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&url_ptr_pos.to_le_bytes());
    out.extend_from_slice(&title_ptr_pos.to_le_bytes());
    out.extend_from_slice(&cluster_ptr_pos.to_le_bytes());
    out.extend_from_slice(&80u64.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // main page: C/a.html
    out.extend_from_slice(&u32::MAX.to_le_bytes());
    out.extend_from_slice(&checksum_pos.to_le_bytes());
    out.extend_from_slice(&mime_bytes);
    for o in &offsets {
        out.extend_from_slice(&o.to_le_bytes());
    }
    // Titles equal URLs, so title order is URL order.
    for i in 0..n as u32 {
        out.extend_from_slice(&i.to_le_bytes());
    }
    out.extend_from_slice(&c0_pos.to_le_bytes());
    out.extend_from_slice(&c1_pos.to_le_bytes());
    out.extend_from_slice(&dirent_bytes);
    out.extend_from_slice(&c0);
    out.extend_from_slice(&c1);
    assert_eq!(out.len() as u64, checksum_pos);
    let digest: [u8; 16] = Md5::digest(&out).into();
    out.extend_from_slice(&digest);
    out
}

#[cfg(feature = "writer")]
fn writer_zim(compression: zimru::Compression, big: bool) -> Vec<u8> {
    use zimru::writer::{Creator, Item};
    let dir = TempDir::new("writer");
    let out = dir.path("w.zim");
    let mut c = Creator::new();
    c.set_compression(compression);
    c.set_cluster_size_target(8 * 1024);
    c.set_main_path("page/0");
    c.add_metadata("Title", "backend fixture");
    c.add_metadata("Language", "eng");
    for i in 0..120u64 {
        let body = filler(i, 200 + (i as usize * 37) % 3000);
        c.add_item(Item::html(
            format!("page/{i}"),
            format!("Page number {i}"),
            body,
        ));
    }
    for i in 0..20u64 {
        c.add_redirection(
            format!("alias/{i}"),
            format!("Alias {i}"),
            format!("page/{}", i * 3),
        );
    }
    c.add_item(Item::new(
        "empty",
        "Empty",
        "application/octet-stream",
        Vec::new(),
    ));
    if big {
        c.add_item(Item::new(
            "big.bin",
            "Big",
            "application/octet-stream",
            filler(99, 300_000),
        ));
    }
    c.write_to(&out).unwrap();
    std::fs::read(&out).unwrap()
}

/// All fixtures available in this build: `(label, bytes)`.
fn fixtures() -> Vec<(String, Vec<u8>)> {
    let synthetic = ("synthetic".to_string(), synthetic_zim());
    #[cfg(feature = "writer")]
    {
        use zimru::Compression;
        vec![
            synthetic,
            ("writer-zstd".into(), writer_zim(Compression::Zstd, false)),
            ("writer-none".into(), writer_zim(Compression::None, true)),
            ("writer-xz".into(), writer_zim(Compression::Xz, false)),
        ]
    }
    #[cfg(not(feature = "writer"))]
    vec![synthetic]
}

/// Real archives from `zim-cache/`, when present.
fn real_fixtures() -> Vec<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("zim-cache");
    [
        "wikipedia_en_ray-charles_mini.zim",
        "wikipedia_en_ray-charles_nopic.zim",
        "wikipedia_zh_chemistry_mini.zim",
    ]
    .iter()
    .map(|n| dir.join(n))
    .filter(|p| {
        let present = p.exists();
        if !present {
            assert!(
                std::env::var_os("ZIMRU_REQUIRE_FIXTURES").is_none(),
                "fixture {} missing but ZIMRU_REQUIRE_FIXTURES is set",
                p.display()
            );
            eprintln!("skip: {} not present", p.display());
        }
        present
    })
    .collect()
}

/// Split offsets at awkward places: inside the header, the MIME list, the
/// URL pointer table, a dirent (fixed fields and URL), on and inside a
/// cluster, on and inside the checksum, and one byte from each end.
fn awkward_cuts(bytes: &[u8]) -> Vec<(String, u64)> {
    let len = bytes.len() as u64;
    let entry_count = le_u32(bytes, 24) as usize;
    let cluster_count = le_u32(bytes, 28) as usize;
    let url_ptr_pos = le_u64(bytes, 32) as usize;
    let cluster_ptr_pos = le_u64(bytes, 48) as usize;
    let checksum_pos = le_u64(bytes, 72);
    let dirent = le_u64(bytes, url_ptr_pos + 8 * (entry_count / 2));
    let mut clusters: Vec<u64> = (0..cluster_count)
        .map(|i| le_u64(bytes, cluster_ptr_pos + 8 * i))
        .collect();
    clusters.sort_unstable();
    let cluster = clusters[clusters.len() / 2];
    let mut cuts = vec![
        ("one-byte-first".into(), 1),
        ("header".into(), 40),
        ("mime-list".into(), 85),
        ("url-table".into(), url_ptr_pos as u64 + 3),
        ("dirent-fixed".into(), dirent + 5),
        ("dirent-url".into(), dirent + 17),
        ("cluster-start".into(), cluster),
        ("cluster-info".into(), cluster + 1),
        ("cluster-table".into(), cluster + 3),
        ("cluster-body".into(), cluster + 200),
        ("checksum-start".into(), checksum_pos),
        ("checksum-inside".into(), checksum_pos + 7),
        ("one-byte-last".into(), len - 1),
    ];
    cuts.retain(|(_, c)| *c > 0 && *c < len);
    cuts
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

#[test]
fn pread_matches_mmap_on_every_fixture() {
    let dir = TempDir::new("equiv");
    let mut paths: Vec<(String, PathBuf)> = fixtures()
        .into_iter()
        .map(|(label, bytes)| {
            let p = dir.path(&format!("{label}.zim"));
            std::fs::write(&p, bytes).unwrap();
            (label, p)
        })
        .collect();
    paths.extend(
        real_fixtures()
            .into_iter()
            .map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), p)),
    );
    for (label, p) in &paths {
        let mmap = Archive::open(p).unwrap();
        assert_eq!(mmap.backend(), Backend::Mmap);
        assert_eq!(mmap.part_count(), 1);
        assert!(!mmap.is_multipart());
        let want = snapshot(&mmap);
        if mmap.has_checksum() {
            assert_eq!(mmap.check().ok(), Some(true), "{label}");
        }

        let pread = Archive::open_with_backend(p, Backend::Pread).unwrap();
        assert_eq!(pread.backend(), Backend::Pread);
        assert_same(&format!("{label} pread"), &want, &snapshot(&pread));

        for backend in [Backend::Mmap, Backend::Pread] {
            let a = Archive::from_file(File::open(p).unwrap(), backend).unwrap();
            assert_same(
                &format!("{label} from_file {backend:?}"),
                &want,
                &snapshot(&a),
            );
            check_direct_parts(label, &a);
            // Single-file direct access agrees with the part-aware form.
            for e in a.iter_by_path().flatten() {
                let Ok(item) = e.get_item(false) else {
                    continue;
                };
                let d = a
                    .blob_direct_access(item.cluster_index(), item.blob_index())
                    .unwrap();
                let p = a
                    .blob_direct_access_part(item.cluster_index(), item.blob_index())
                    .unwrap();
                assert_eq!(d.is_direct, p.is_direct);
                if d.is_direct {
                    assert_eq!((p.part_index, p.part_offset), (0, d.file_offset));
                    assert_eq!((p.logical_offset, p.size), (d.file_offset, d.size));
                }
                // Warm-up works on both backends.
                item.warmup().unwrap();
            }
        }
    }
}

#[test]
fn split_archives_read_like_the_original() {
    let dir = TempDir::new("split");
    let mut inputs = fixtures();
    for p in real_fixtures().into_iter().take(1) {
        inputs.push((
            p.file_name().unwrap().to_string_lossy().into_owned(),
            std::fs::read(&p).unwrap(),
        ));
    }
    for (label, bytes) in &inputs {
        let whole = dir.path(&format!("{label}.zim"));
        std::fs::write(&whole, bytes).unwrap();
        let whole = Archive::open(&whole).unwrap();
        let want = snapshot(&whole);
        let want_direct = direct_map(&whole);

        let cuts = awkward_cuts(bytes);
        let mut layouts: Vec<(String, Vec<u64>)> = cuts
            .iter()
            .map(|(name, c)| (name.clone(), vec![*c]))
            .collect();
        let mut all: Vec<u64> = cuts.iter().map(|(_, c)| *c).collect();
        all.sort_unstable();
        all.dedup();
        layouts.push(("all-awkward".into(), all));
        // Many parts (real fixtures are large; keep the part count sane).
        let step = (bytes.len() as u64 / 100).max(997);
        layouts.push((
            "many".into(),
            (1..)
                .map(|k| k * step)
                .take_while(|&c| c < bytes.len() as u64)
                .collect(),
        ));

        for (name, cuts) in &layouts {
            let stem = format!("{label}-{name}");
            let parts = write_parts(&dir, &stem, bytes, cuts);
            for backend in [Backend::Mmap, Backend::Pread] {
                let tag = format!("{label} {name} {backend:?}");
                let a = Archive::from_parts(open_files(&parts), backend).unwrap();
                assert_eq!(a.part_count(), parts.len(), "{tag}");
                assert_eq!(a.is_multipart(), parts.len() > 1, "{tag}");
                assert_eq!(a.file_len(), bytes.len() as u64, "{tag}");
                for (i, p) in parts.iter().enumerate() {
                    assert_eq!(a.part_size(i), Some(std::fs::metadata(p).unwrap().len()));
                }
                assert_eq!(a.part_size(parts.len()), None);
                assert_eq!(a.check().ok(), Some(true), "{tag}");
                assert_same(&tag, &want, &snapshot(&a));
                check_direct_parts(&tag, &a);
                check_direct_consistency(&tag, &want_direct, &a);
            }
            for p in parts {
                std::fs::remove_file(p).unwrap();
            }
        }
    }
}

#[test]
fn split_parts_are_discovered_by_path() {
    let dir = TempDir::new("discover");
    let bytes = synthetic_zim();
    let want = snapshot(
        &Archive::open_with_backend(
            {
                let p = dir.path("orig.zim");
                std::fs::write(&p, &bytes).unwrap();
                p
            },
            Backend::Pread,
        )
        .unwrap(),
    );

    // 40 parts: crosses the `az` -> `ba` suffix rollover.
    let step = bytes.len() as u64 / 40 + 1;
    let cuts: Vec<u64> = (1..40)
        .map(|k| k * step)
        .filter(|&c| c < bytes.len() as u64)
        .collect();
    let parts = write_parts(&dir, "split", &bytes, &cuts);
    assert!(parts.len() > 26);
    assert!(parts[26].to_string_lossy().ends_with(".zimba"));

    let missing = dir.path("split.zim");
    assert_eq!(Archive::resolve_parts(&missing), parts);
    assert_eq!(Archive::resolve_parts(&parts[0]), parts);
    for backend in [Backend::Mmap, Backend::Pread] {
        for p in [&missing, &parts[0]] {
            let a = Archive::open_with_backend(p, backend).unwrap();
            assert_eq!(a.part_count(), parts.len());
            assert_same(&format!("discover {p:?} {backend:?}"), &want, &snapshot(&a));
        }
    }
    // `Archive::open` (mmap default) discovers parts too.
    assert_eq!(Archive::open(&missing).unwrap().part_count(), parts.len());

    // Any other existing file is opened on its own, even `.zimab` or a
    // `.zim` that has a split set next to it.
    assert_eq!(Archive::resolve_parts(&parts[1]), vec![parts[1].clone()]);
    std::fs::write(&missing, &bytes).unwrap();
    assert_eq!(Archive::resolve_parts(&missing), vec![missing.clone()]);
    assert_eq!(Archive::open(&missing).unwrap().part_count(), 1);
    std::fs::remove_file(&missing).unwrap();

    // Discovery stops at the first missing suffix; the shortened set is
    // then a truncated archive, which reads fail on cleanly.
    std::fs::remove_file(&parts[3]).unwrap();
    assert_eq!(Archive::resolve_parts(&missing), parts[..3].to_vec());
    for backend in [Backend::Mmap, Backend::Pread] {
        if let Ok(a) = Archive::open_with_backend(&missing, backend) {
            assert_eq!(a.part_count(), 3);
            assert_ne!(a.check().ok(), Some(true));
            let _ = snapshot(&a);
        }
    }

    // Nothing there at all: the usual not-found error.
    let nothing = dir.path("nothing.zim");
    assert_eq!(Archive::resolve_parts(&nothing), vec![nothing.clone()]);
    match Archive::open(&nothing) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn zero_length_and_bad_part_sets_are_rejected() {
    let dir = TempDir::new("reject");
    let bytes = synthetic_zim();
    let parts = write_parts(&dir, "z", &bytes, &[100, 2000]);
    let empty = dir.path("empty");
    std::fs::write(&empty, b"").unwrap();
    for backend in [Backend::Mmap, Backend::Pread] {
        for at in 0..=parts.len() {
            let mut files = open_files(&parts);
            files.insert(at, File::open(&empty).unwrap());
            match Archive::from_parts(files, backend) {
                Err(Error::Io(e)) => {
                    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
                    assert!(e.to_string().contains("empty"), "{e}");
                }
                other => panic!("zero-length part accepted: {other:?}"),
            }
        }
        match Archive::from_parts(Vec::new(), backend) {
            Err(Error::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput),
            other => panic!("empty part list accepted: {other:?}"),
        }
        // A lone empty file is simply not an archive.
        assert!(matches!(
            Archive::from_file(File::open(&empty).unwrap(), backend),
            Err(Error::Truncated(0))
        ));
        // Parts in the wrong order: header is fine only if part 0 is
        // first; either way nothing panics and the checksum fails.
        let mut files = open_files(&parts);
        files.swap(1, 2);
        if let Ok(a) = Archive::from_parts(files, backend) {
            assert_ne!(a.check().ok(), Some(true));
            let _ = snapshot(&a);
        }
    }
}

#[test]
fn truncated_parts_fail_cleanly() {
    let dir = TempDir::new("trunc");
    for (label, bytes) in fixtures() {
        let len = bytes.len() as u64;
        let cuts = [len / 3, 2 * len / 3];
        for drop_tail in [1u64, 16, 17, 200, len / 3 - 1] {
            let mut parts = write_parts(&dir, &label, &bytes, &cuts);
            // Truncate the last part.
            let last = parts.pop().unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(&last).unwrap();
            f.set_len(len - cuts[1] - drop_tail).unwrap();
            drop(f);
            parts.push(last);
            for backend in [Backend::Mmap, Backend::Pread] {
                let a = Archive::from_parts(open_files(&parts), backend).unwrap();
                assert_eq!(a.file_len(), len - drop_tail);
                assert_ne!(a.check().ok(), Some(true), "{label} -{drop_tail}");
                let _ = snapshot(&a);
            }
        }
        // Truncate a middle part: everything after it shifts.
        let parts = write_parts(&dir, &label, &bytes, &cuts);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&parts[1])
            .unwrap();
        f.set_len(cuts[1] - cuts[0] - 5).unwrap();
        drop(f);
        for backend in [Backend::Mmap, Backend::Pread] {
            let a = Archive::from_parts(open_files(&parts), backend).unwrap();
            assert_ne!(a.check().ok(), Some(true));
            let _ = snapshot(&a);
        }
    }
}

/// With positional reads, a file that shrinks underneath an open archive
/// yields errors (a mapping would fault with SIGBUS instead).
#[test]
fn pread_survives_file_shrinking_while_open() {
    let dir = TempDir::new("shrink");
    for (label, bytes) in fixtures() {
        let p = dir.path(&format!("{label}.zim"));
        std::fs::write(&p, &bytes).unwrap();
        let a = Archive::open_with_backend(&p, Backend::Pread).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_len(bytes.len() as u64 / 2).unwrap();
        drop(f);
        assert!(a.check().is_err(), "{label}");
        let snap = snapshot(&a);
        assert!(
            snap.iter()
                .any(|l| l.contains("error") || l.contains("None")),
            "{label}: expected read errors after truncation"
        );
        // Restore the file: reads work again (no stale state).
        std::fs::write(&p, &bytes).unwrap();
        assert_eq!(a.check().ok(), Some(true));
    }
}

/// The archive keeps its own descriptor: closing the caller's original
/// descriptor after handing over a duplicate (and letting the number be
/// reused by unrelated files) does not affect reads.
#[cfg(unix)]
#[test]
fn closing_the_original_descriptor_after_handoff_is_harmless() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let dir = TempDir::new("fd");
    let bytes = synthetic_zim();
    let parts = write_parts(&dir, "fd", &bytes, &[500, 1500]);
    let want = {
        let whole = dir.path("whole.zim");
        std::fs::write(&whole, &bytes).unwrap();
        snapshot(&Archive::open(&whole).unwrap())
    };
    let decoy = dir.path("decoy");
    std::fs::write(&decoy, vec![0xEEu8; bytes.len()]).unwrap();
    for backend in [Backend::Mmap, Backend::Pread] {
        let originals: Vec<OwnedFd> = parts
            .iter()
            .map(|p| OwnedFd::from(File::open(p).unwrap()))
            .collect();
        let numbers: Vec<i32> = originals.iter().map(|o| o.as_raw_fd()).collect();
        let handed: Vec<File> = originals
            .iter()
            .map(|o| File::from(o.try_clone().unwrap()))
            .collect();
        let a = Archive::from_parts(handed, backend).unwrap();
        drop(originals);
        // Reuse the freed descriptor numbers for unrelated files.
        let decoys: Vec<File> = (0..numbers.len())
            .map(|_| File::open(&decoy).unwrap())
            .collect();
        assert_same(&format!("fd {backend:?}"), &want, &snapshot(&a));
        drop(decoys);

        // Raw descriptors handed over via `from_raw_fd`.
        let raw: Vec<File> = parts
            .iter()
            .map(|p| {
                let fd = std::os::fd::IntoRawFd::into_raw_fd(File::open(p).unwrap());
                // SAFETY: `fd` was just released by `into_raw_fd` and is
                // owned by nobody else.
                unsafe { File::from_raw_fd(fd) }
            })
            .collect();
        let a = Archive::from_parts(raw, backend).unwrap();
        assert_same(&format!("raw fd {backend:?}"), &want, &snapshot(&a));
        // A cloned part handle outlives the archive.
        let clone = a.try_clone_part(2).unwrap();
        drop(a);
        assert_eq!(clone.metadata().unwrap().len(), bytes.len() as u64 - 1500);
    }
}

#[cfg(feature = "writer")]
#[test]
fn direct_access_reports_part_and_offset() {
    let dir = TempDir::new("direct");
    let bytes = writer_zim(zimru::Compression::None, true);
    let whole = dir.path("whole.zim");
    std::fs::write(&whole, &bytes).unwrap();
    let a = Archive::open(&whole).unwrap();
    let item = a.get_item("big.bin").unwrap();
    let payload = item.get_data().unwrap().to_vec();
    let (c, b) = (item.cluster_index(), item.blob_index());
    let d = a.blob_direct_access(c, b).unwrap();
    assert!(d.is_direct);
    let (o, s) = (d.file_offset, d.size);
    assert_eq!(s, payload.len() as u64);

    let empty = a.get_item("empty").unwrap();
    let e = a
        .blob_direct_access_part(empty.cluster_index(), empty.blob_index())
        .unwrap();
    assert!(e.is_direct);
    assert_eq!(e.size, 0);

    // (cut, expected part / part offset, or None for "spans two parts")
    let cases: [(u64, Option<(u32, u64)>); 6] = [
        (o - 10, Some((1, 10))),
        (o, Some((1, 0))),
        (o + 1, None),
        (o + s / 2, None),
        (o + s - 1, None),
        (o + s, Some((0, o))),
    ];
    for (cut, expect) in cases {
        let parts = write_parts(&dir, &format!("d{cut}"), &bytes, &[cut]);
        for backend in [Backend::Mmap, Backend::Pread] {
            let a = Archive::from_parts(open_files(&parts), backend).unwrap();
            // The single-file form never claims direct access for a split
            // archive: its offset would not name a position in any file.
            assert!(!a.blob_direct_access(c, b).unwrap().is_direct);
            let p = a.blob_direct_access_part(c, b).unwrap();
            match expect {
                None => assert_eq!(p, zimru::PartDirectAccess::default(), "cut {cut}"),
                Some((part, off)) => {
                    assert!(p.is_direct);
                    assert_eq!((p.part_index, p.part_offset), (part, off), "cut {cut}");
                    assert_eq!((p.logical_offset, p.size), (o, s));
                    let f = a.try_clone_part(part as usize).unwrap();
                    let mut buf = vec![0u8; s as usize];
                    read_at(&f, off, &mut buf);
                    assert_eq!(buf, payload);
                }
            }
            // Reads through the archive are unaffected by the split.
            assert_eq!(
                a.get_item("big.bin").unwrap().get_data().unwrap().data(),
                &payload[..]
            );
            a.get_item("big.bin").unwrap().warmup().unwrap();
        }
    }
}

/// Randomly corrupted archives, split at random offsets, must only ever
/// produce errors — never panics or out-of-bounds reads — on both
/// backends.
#[test]
fn corrupted_split_archives_never_panic() {
    let dir = TempDir::new("fuzz");
    let mut x: u64 = 0xD1B5_4A32_D192_ED03;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let inputs = fixtures();
    let rounds = if cfg!(debug_assertions) { 40 } else { 120 };
    for round in 0..rounds {
        let (_, base) = &inputs[round % inputs.len()];
        let mut bytes = base.clone();
        let len = bytes.len() as u64;
        // Corrupt a few bytes, biased towards the header and tables.
        for _ in 0..(1 + next() % 6) {
            let at = if next() % 2 == 0 {
                next() % 200.min(len)
            } else {
                next() % len
            } as usize;
            bytes[at] = match next() % 4 {
                0 => 0,
                1 => 0xFF,
                _ => next() as u8,
            };
        }
        let mut cuts: Vec<u64> = (0..next() % 5).map(|_| 1 + next() % (len - 1)).collect();
        cuts.sort_unstable();
        cuts.dedup();
        let parts = write_parts(&dir, &format!("f{round}"), &bytes, &cuts);
        for backend in [Backend::Mmap, Backend::Pread] {
            if let Ok(a) = Archive::from_parts(open_files(&parts), backend) {
                a.set_cluster_cache_max_bytes(1 << 20);
                let _ = snapshot_limited(&a, 500);
                for _ in 0..20 {
                    let c = next() as u32 % (a.cluster_count().max(1) + 2);
                    let b = next() as u32 % 8;
                    let _ = a.blob_direct_access(c, b);
                    let _ = a.blob_direct_access_part(c, b);
                    let _ = a.validate_cluster_references(c, &[b]);
                    let _ = a.cluster_uncached(c);
                    let _ = a.entry_by_url_index(next() as u32 % (a.entry_count() + 2));
                    let _ = a.get_entry_by_path("page/1");
                    let _ = a.title_prefix_range(b'C', "P");
                }
            }
        }
        for p in parts {
            std::fs::remove_file(p).unwrap();
        }
    }
}

/// Splitting a real archive at every cluster boundary (the way split
/// archives are distributed) reads identically.
#[test]
fn real_archives_split_at_cluster_boundaries() {
    let dir = TempDir::new("real");
    for p in real_fixtures() {
        let bytes = std::fs::read(&p).unwrap();
        let a = Archive::open(&p).unwrap();
        let want = snapshot(&a);
        let mut cuts: Vec<u64> = (0..a.cluster_count())
            .map(|i| a.cluster_offset(i).unwrap())
            .collect();
        cuts.sort_unstable();
        cuts.dedup();
        // Keep the number of open files modest.
        let stride = (cuts.len() / 60).max(1);
        let cuts: Vec<u64> = cuts
            .into_iter()
            .step_by(stride)
            .filter(|&c| c > 0)
            .collect();
        let parts = write_parts(&dir, "real", &bytes, &cuts);
        for backend in [Backend::Mmap, Backend::Pread] {
            let s = Archive::open_with_backend(dir.path("real.zim"), backend).unwrap();
            assert_eq!(s.part_count(), parts.len());
            assert_eq!(s.check().ok(), Some(true));
            assert_same(
                &format!("{} {backend:?}", p.display()),
                &want,
                &snapshot(&s),
            );
        }
        for part in parts {
            std::fs::remove_file(part).unwrap();
        }
    }
}

/// Archives stay shareable across threads whatever the backend.
const _: fn() = || {
    fn is_send_sync<T: Send + Sync>() {}
    is_send_sync::<Archive>();
};
