//! Positioned access to a single extended cluster with a sparse multi-GiB blob.
use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;

use zimru::{Archive, ArchiveLimits, ClusterReadLimits};

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "zimru-archive-{}-{stamp}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_archive(mut f: File, blob_size: u64) -> u64 {
    let mut header = [0u8; 80];
    header[..4].copy_from_slice(&0x044d495au32.to_le_bytes());
    header[4..6].copy_from_slice(&6u16.to_le_bytes());
    header[6..8].copy_from_slice(&1u16.to_le_bytes());
    header[24..28].copy_from_slice(&1u32.to_le_bytes());
    header[28..32].copy_from_slice(&1u32.to_le_bytes());
    for (i, ptr) in [112u64, 120, 124, 80].into_iter().enumerate() {
        header[32 + i * 8..40 + i * 8].copy_from_slice(&ptr.to_le_bytes());
    }
    header[64..72].fill(0xff);
    f.write_all(&header).unwrap();
    f.write_all(b"application/octet-stream\0\0").unwrap();
    f.seek(SeekFrom::Start(112)).unwrap();
    f.write_all(&4092u64.to_le_bytes()).unwrap(); // dirent spans pages
    f.write_all(&0u32.to_le_bytes()).unwrap();
    f.write_all(&16384u64.to_le_bytes()).unwrap();
    f.seek(SeekFrom::Start(4092)).unwrap();
    let mut dirent = [0u8; 16];
    dirent[3] = b'C';
    f.write_all(&dirent).unwrap();
    f.write_all(b"index\0").unwrap();
    f.write_all(&vec![b't'; 9000]).unwrap();
    f.write_all(&[0]).unwrap();
    f.seek(SeekFrom::Start(16384)).unwrap();
    f.write_all(&[0x11]).unwrap(); // uncompressed extended offsets
    f.write_all(&16u64.to_le_bytes()).unwrap();
    f.write_all(&(16 + blob_size).to_le_bytes()).unwrap();
    let end = 16384 + 1 + 16 + blob_size;
    f.seek(SeekFrom::Start(end - 4)).unwrap();
    f.write_all(b"tail").unwrap();
    end
}

#[test]
#[cfg(unix)] // sparse file semantics
fn large_blob_tail_reads_use_the_original_handle_and_skip_the_cluster_cache() {
    let tmp = TempDir::new();
    let path = tmp.0.join("sparse.zim");
    let size = (1 << 32) + 81;
    let end = write_archive(File::create(&path).unwrap(), size);
    let archive = Archive::from_file(File::open(&path).unwrap()).unwrap();
    fs::rename(&path, tmp.0.join("old.zim")).unwrap();
    fs::write(&path, b"independent file").unwrap();
    let item = archive.get_item("index").unwrap();
    assert_eq!(item.title().len(), 9000);
    assert_eq!(archive.file_len(), end);
    assert_eq!(item.size().unwrap(), size);
    archive.validate_cluster_references(0, &[0]).unwrap();

    let mut buf = [0; 8];
    assert_eq!(item.read_at(size - 4, &mut buf).unwrap(), 4);
    assert_eq!(&buf[..4], b"tail");
    assert_eq!(item.read_at(size, &mut buf).unwrap(), 0);
    assert_eq!(archive.read_at(end - 4, &mut buf).unwrap(), 4);
    assert_eq!(&buf[..4], b"tail");
    assert_eq!(archive.read_at(u64::MAX, &mut buf).unwrap(), 0);
    assert_eq!(archive.cluster_cache_stats().entries, 0);
}

#[test]
fn caller_limits_apply_to_counts_metadata_and_cluster_materialization() {
    let tmp = TempDir::new();
    let path = tmp.0.join("limits.zim");
    write_archive(File::create(&path).unwrap(), 1024);
    let open = |limits| Archive::from_file_with_limits(File::open(&path).unwrap(), limits);
    let cluster = ClusterReadLimits {
        max_stored_bytes: 64,
        max_decoded_bytes: 2048,
        xz_memory_bytes: 128 << 20,
        zstd_window_log: 26,
    };
    let policy = ArchiveLimits {
        max_entries: 1,
        max_clusters: 1,
        cluster: Some(cluster),
        ..ArchiveLimits::default()
    };
    assert!(open(ArchiveLimits {
        max_entries: 0,
        ..policy
    })
    .is_err());
    assert!(open(ArchiveLimits {
        max_clusters: 0,
        ..policy
    })
    .is_err());
    assert!(open(ArchiveLimits {
        max_metadata_record_bytes: 79,
        ..policy
    })
    .is_err());
    let small_metadata = open(ArchiveLimits {
        max_metadata_record_bytes: 80,
        ..policy
    })
    .unwrap();
    assert!(small_metadata
        .get_item("index")
        .unwrap_err()
        .to_string()
        .contains("metadata record exceeds"));
    let archive = open(policy).unwrap();
    let item = archive.get_item("index").unwrap();
    let mut tail = [0; 4];
    assert_eq!(item.read_at(1020, &mut tail).unwrap(), 4);
    assert_eq!(&tail, b"tail");
    assert!(item.get_data().is_err());
    assert!(matches!(
        item.bytes(),
        Err(zimru::Error::Decompression(ref msg)) if msg == "stored cluster exceeds byte limit"
    ));
    let decoded_only = open(ArchiveLimits {
        cluster: Some(ClusterReadLimits {
            max_stored_bytes: 2048,
            max_decoded_bytes: 512,
            ..cluster
        }),
        ..policy
    })
    .unwrap();
    assert!(matches!(
        decoded_only.get_bytes("index"),
        Err(zimru::Error::Truncated(_))
    ));
    assert!(archive.cluster(0).is_err());
    assert!(archive
        .cluster_with_limits(
            0,
            ClusterReadLimits {
                max_stored_bytes: 2048,
                ..cluster
            }
        )
        .is_err());
    assert_eq!(archive.cluster_cache_stats().entries, 0);
    let unrestricted = open(ArchiveLimits::default()).unwrap();
    assert_eq!(
        unrestricted.cluster(0).unwrap().blob(0).unwrap().len(),
        1024
    );
    assert!(unrestricted.cluster_with_limits(0, cluster).is_err());
}

#[cfg(feature = "legacy-mmap")]
#[test]
fn legacy_map_and_positioned_reader_agree() {
    use std::io::Read;
    let tmp = TempDir::new();
    let path = tmp.0.join("mapped.zim");
    let end = write_archive(File::create(&path).unwrap(), 120);
    let mut map = memmap2::MmapMut::map_anon(end as usize).unwrap();
    File::open(&path).unwrap().read_exact(&mut map).unwrap();
    let mapped = Archive::from_mmap(map.make_read_only().unwrap()).unwrap();
    let file = Archive::open(path).unwrap();
    assert_eq!(
        mapped.get_bytes("index").unwrap(),
        file.get_bytes("index").unwrap()
    );
    assert_eq!(
        mapped.get_item("index").unwrap().title(),
        file.get_item("index").unwrap().title()
    );
}

#[test]
fn header_title_table_can_alias_an_uncompressed_listing_blob() {
    let tmp = TempDir::new();
    let path = tmp.0.join("embedded-titles.zim");
    let mut buf = [0u8; 512];
    buf[..4].copy_from_slice(&0x044d495au32.to_le_bytes());
    buf[4..6].copy_from_slice(&6u16.to_le_bytes());
    buf[6..8].copy_from_slice(&1u16.to_le_bytes());
    buf[24..28].copy_from_slice(&2u32.to_le_bytes());
    buf[28..32].copy_from_slice(&1u32.to_le_bytes());
    let cluster = 256usize;
    let title = cluster + 1 + 16; // blob one, after four content bytes
    for (i, ptr) in [112u64, title as u64, 128, 80].into_iter().enumerate() {
        buf[32 + i * 8..40 + i * 8].copy_from_slice(&ptr.to_le_bytes());
    }
    buf[64..72].fill(0xff);
    buf[80..92].copy_from_slice(b"text/plain\0\0");
    buf[112..120].copy_from_slice(&136u64.to_le_bytes());
    buf[120..128].copy_from_slice(&168u64.to_le_bytes());
    buf[128..136].copy_from_slice(&(cluster as u64).to_le_bytes());
    buf[139] = b'C';
    buf[152..158].copy_from_slice(b"home\0\0");
    buf[171] = b'X';
    buf[180..184].copy_from_slice(&1u32.to_le_bytes());
    let name = b"listing/titleOrdered/v0\0\0";
    buf[184..184 + name.len()].copy_from_slice(name);
    buf[cluster] = 1;
    for (i, offset) in [12u32, 16, 24].into_iter().enumerate() {
        buf[cluster + 1 + i * 4..cluster + 5 + i * 4].copy_from_slice(&offset.to_le_bytes());
    }
    buf[cluster + 13..cluster + 17].copy_from_slice(b"home");
    buf[title + 4..title + 8].copy_from_slice(&1u32.to_le_bytes());
    fs::write(&path, &buf[..title + 8]).unwrap();
    let archive = Archive::open(path).unwrap();
    assert_eq!(
        archive.cluster_byte_range(0).unwrap(),
        cluster as u64..(title + 8) as u64
    );
    assert_eq!(&*archive.title_listing().unwrap(), &[0, 1]);
    assert!(archive.check_title_index().unwrap());
    archive.validate_cluster_references(0, &[0, 1]).unwrap();
    assert_eq!(archive.cluster_cache_stats().entries, 0);
}

#[test]
fn retired_markers_do_not_hide_live_items_in_title_fallbacks_or_counts() {
    let tmp = TempDir::new();
    let mut buf = [0u8; 381];
    buf[..4].copy_from_slice(&0x044d495au32.to_le_bytes());
    buf[4..6].copy_from_slice(&6u16.to_le_bytes());
    buf[6..8].copy_from_slice(&1u16.to_le_bytes());
    buf[24..28].copy_from_slice(&4u32.to_le_bytes());
    buf[28..32].copy_from_slice(&1u32.to_le_bytes());
    for (i, ptr) in [112u64, u64::MAX, 144, 80].into_iter().enumerate() {
        buf[32 + i * 8..40 + i * 8].copy_from_slice(&ptr.to_le_bytes());
    }
    buf[64..72].fill(0xff);
    let mimes = b"text/html\0image/png\0\0";
    buf[80..80 + mimes.len()].copy_from_slice(mimes);
    for (i, dirent) in [160u64, 192, 224, 256].into_iter().enumerate() {
        buf[112 + i * 8..120 + i * 8].copy_from_slice(&dirent.to_le_bytes());
    }
    buf[144..152].copy_from_slice(&352u64.to_le_bytes());
    buf[160..162].copy_from_slice(&0xfffdu16.to_le_bytes()); // retired deleted record
    buf[163] = b'C';
    buf[168..182].copy_from_slice(b"a-retired\0Old\0");
    buf[195] = b'C';
    buf[208..218].copy_from_slice(b"home\0Page\0");
    buf[224..226].copy_from_slice(&1u16.to_le_bytes());
    buf[227] = b'C';
    buf[236..240].copy_from_slice(&1u32.to_le_bytes());
    buf[240..254].copy_from_slice(b"media\0Picture\0");
    buf[259] = b'X';
    buf[268..272].copy_from_slice(&2u32.to_le_bytes());
    let listing = b"listing/titleOrdered/v1\0\0";
    buf[272..272 + listing.len()].copy_from_slice(listing);
    buf[352] = 1; // one uncompressed cluster containing three blobs
    for (i, offset) in [16u32, 20, 24, 28].into_iter().enumerate() {
        buf[353 + i * 4..357 + i * 4].copy_from_slice(&offset.to_le_bytes());
    }
    buf[369..377].copy_from_slice(b"pageimg!");
    buf[377..381].copy_from_slice(&1u32.to_le_bytes()); // only the article is listed
    let modern = tmp.0.join("modern.zim");
    fs::write(&modern, buf).unwrap();
    let archive = Archive::open(modern).unwrap();
    assert_eq!(archive.title_count().unwrap(), 1);
    assert_eq!(
        archive.get_entry_by_title("Picture").unwrap().path(),
        "media"
    );
    assert_eq!(archive.article_and_media_counts().unwrap(), (1, 1));
    assert!(matches!(
        archive.entry_by_url_index(0),
        Err(zimru::Error::Io(error)) if error.kind() == std::io::ErrorKind::Unsupported
    ));

    buf[6..8].fill(0); // switch to legacy namespace and full header title table
    for namespace in [163, 195, 227] {
        buf[namespace] = b'A';
    }
    buf[40..48].copy_from_slice(&304u64.to_le_bytes());
    for index in 0..4u32 {
        let offset = 304 + 4 * index as usize;
        buf[offset..offset + 4].copy_from_slice(&index.to_le_bytes());
    }
    let legacy = tmp.0.join("legacy.zim");
    fs::write(&legacy, buf).unwrap();
    let archive = Archive::open(legacy).unwrap();
    assert_eq!(archive.title_count().unwrap(), 4);
    assert_eq!(archive.article_and_media_counts().unwrap(), (1, 1));
}

#[test]
fn iterator_setup_errors_are_yielded_once_with_an_exact_size_hint() {
    let tmp = TempDir::new();
    let path = tmp.0.join("long-url.zim");
    write_archive(File::create(&path).unwrap(), 4);
    // Reuse the long title as part of a long URL, leaving an empty title.
    let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(4092 + 16 + 5)).unwrap();
    file.write_all(b"-").unwrap();
    drop(file);
    let limits = ArchiveLimits {
        max_metadata_record_bytes: 80,
        ..Default::default()
    };
    let archive = Archive::from_file_with_limits(File::open(path).unwrap(), limits).unwrap();
    let mut titles = archive.iter_by_title();
    assert_eq!(titles.size_hint(), (1, Some(1)));
    assert_eq!(titles.len(), 1);
    assert!(titles.next().unwrap().is_err());
    assert_eq!(titles.size_hint(), (0, Some(0)));
    assert!(titles.next().is_none());
    assert!(titles.next().is_none());

    let mut prefix = archive.by_prefix(b'C', "not present");
    assert!(prefix.next().unwrap().is_err());
    assert!(prefix.next().is_none());
    assert!(prefix.next().is_none());
}

#[test]
fn simultaneous_readers_share_the_same_cached_payload() {
    use std::sync::{Arc, Barrier};
    let tmp = TempDir::new();
    let path = tmp.0.join("shared-cluster.zim");
    write_archive(File::create(&path).unwrap(), 2 << 20);
    let archive = Archive::open(path).unwrap();
    let gate = Barrier::new(12);
    let clusters = std::thread::scope(|scope| {
        let workers = (0..12)
            .map(|_| {
                scope.spawn(|| {
                    gate.wait();
                    archive.cluster(0).unwrap()
                })
            })
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(clusters.iter().all(|c| Arc::ptr_eq(&clusters[0], c)));
    let stats = archive.cluster_cache_stats();
    assert_eq!(stats.entries, 1);
    assert_eq!(stats.hits + stats.misses, 12);
}

#[test]
fn caller_supplied_source_serves_metadata_and_content_without_a_path() {
    use std::io;
    use std::sync::Arc;
    #[derive(Debug)]
    struct Bytes(Vec<u8>);
    impl zimru::archive::PositionedInput for Bytes {
        fn read_exact_at(&self, offset: u64, destination: &mut [u8]) -> io::Result<()> {
            let start = usize::try_from(offset).map_err(io::Error::other)?;
            let input = self
                .0
                .get(start..)
                .and_then(|s| s.get(..destination.len()))
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            destination.copy_from_slice(input);
            Ok(())
        }
    }
    let tmp = TempDir::new();
    let path = tmp.0.join("virtual.zim");
    let size = write_archive(File::create(&path).unwrap(), 32);
    let bytes = Arc::new(Bytes(fs::read(&path).unwrap()));
    fs::remove_file(path).unwrap();
    let archive = Archive::from_positioned(bytes.clone(), size, ArchiveLimits::default()).unwrap();
    let mut tail = [0; 4];
    assert_eq!(
        archive
            .get_item("index")
            .unwrap()
            .read_at(28, &mut tail)
            .unwrap(),
        4
    );
    assert_eq!(&tail, b"tail");
    assert!(Archive::from_positioned(bytes, 4, ArchiveLimits::default()).is_err());
}

#[test]
fn title_prefix_reads_only_probed_header_rows() {
    use std::ops::Range;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[derive(Debug)]
    struct Counted {
        bytes: Vec<u8>,
        title_table: Range<usize>,
        title_bytes: AtomicUsize,
    }
    impl zimru::archive::PositionedInput for Counted {
        fn read_exact_at(&self, at: u64, out: &mut [u8]) -> std::io::Result<()> {
            let pos = usize::try_from(at).unwrap();
            let end = pos + out.len();
            let inspected = end
                .min(self.title_table.end)
                .saturating_sub(pos.max(self.title_table.start));
            self.title_bytes.fetch_add(inspected, Ordering::Relaxed);
            out.copy_from_slice(
                self.bytes
                    .get(pos..end)
                    .ok_or(std::io::ErrorKind::UnexpectedEof)?,
            );
            Ok(())
        }
    }
    const COUNT: usize = 65_536;
    let paths = 4096;
    let titles = paths + COUNT * 8;
    let dirents = titles + COUNT * 4;
    let mut bytes = vec![0; dirents];
    bytes[..4].copy_from_slice(b"ZIM\x04");
    bytes[4..6].copy_from_slice(&5u16.to_le_bytes());
    bytes[24..28].copy_from_slice(&(COUNT as u32).to_le_bytes());
    for (index, pos) in [(32, paths), (40, titles), (56, 80)] {
        bytes[index..index + 8].copy_from_slice(&(pos as u64).to_le_bytes());
    }
    bytes[80..91].copy_from_slice(b"text/html\0\0");
    for i in 0..COUNT {
        let pos = bytes.len() as u64;
        bytes[paths + 8 * i..paths + 8 * i + 8].copy_from_slice(&pos.to_le_bytes());
        bytes[titles + 4 * i..titles + 4 * i + 4].copy_from_slice(&(i as u32).to_le_bytes());
        let mut item = [0; 16];
        item[3] = b'A';
        bytes.extend_from_slice(&item);
        bytes.extend_from_slice(format!("{i:05}\0\0").as_bytes());
    }
    let size = bytes.len() as u64;
    let source = Arc::new(Counted {
        bytes,
        title_table: titles..dirents,
        title_bytes: AtomicUsize::new(0),
    });
    let arc = Archive::from_positioned(source.clone(), size, ArchiveLimits::default()).unwrap();
    assert_eq!(arc.title_count().unwrap(), COUNT as u32);
    assert_eq!(arc.title_prefix_range(b'A', "5432").unwrap(), 54320..54330);
    assert_eq!(arc.entry_by_title_index(54321).unwrap().title(), "54321");
    assert!(source.title_bytes.load(Ordering::Relaxed) < COUNT * 4 / 2);
    assert_eq!(arc.title_listing().unwrap().len(), COUNT);
}
