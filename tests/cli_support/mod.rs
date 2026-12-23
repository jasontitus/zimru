//! Hand-assembled archives for the CLI tests. Built from the public ZIM
//! format description rather than with `zimru::writer`, which writes neither
//! legacy namespaces nor damaged archives.

// Each test file uses its own subset.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "zimru-cli-{}-{stamp}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub enum Body {
    Blob(Vec<u8>),
    /// The first blob of a cluster given as stored, info byte included.
    Cluster(Vec<u8>),
    /// A cluster that claims zstd compression but does not decompress.
    Damaged,
    Redirect(String),
    /// Redirect to an explicit directory index, valid or not.
    RedirectIndex(u32),
    /// Deprecated "deleted entry" marker found in old archives.
    Deleted,
}

pub struct Zim {
    legacy: bool,
    main: Option<String>,
    /// `(namespace/path, mimetype, body, title)`.
    records: Vec<(String, &'static str, Body, String)>,
}

impl Zim {
    pub fn modern() -> Self {
        Self {
            legacy: false,
            main: None,
            records: Vec::new(),
        }
    }

    pub fn legacy() -> Self {
        Self {
            legacy: true,
            ..Self::modern()
        }
    }

    pub fn main(mut self, url: &str) -> Self {
        self.main = Some(url.into());
        self
    }

    pub fn add(mut self, url: &str, mime: &'static str, body: Body) -> Self {
        self.records.push((url.into(), mime, body, String::new()));
        self
    }

    /// Give the entry added last a title of its own. The title pointer list
    /// stays in path order.
    pub fn titled(mut self, title: &str) -> Self {
        self.records.last_mut().unwrap().3 = title.into();
        self
    }

    pub fn blob(self, url: &str, mime: &'static str, body: impl AsRef<[u8]>) -> Self {
        self.add(url, mime, Body::Blob(body.as_ref().to_vec()))
    }

    pub fn html(self, url: &str, body: impl AsRef<[u8]>) -> Self {
        self.blob(url, "text/html", body)
    }

    pub fn redirect(self, url: &str, target: &str) -> Self {
        self.add(url, "", Body::Redirect(target.into()))
    }

    pub fn save(mut self, path: &Path) {
        const MIMES: [&str; 5] = [
            "text/html",
            "text/css",
            "image/png",
            "text/plain",
            "application/octet-stream",
        ];
        self.records.sort_by(|a, b| a.0.cmp(&b.0));
        let index_of = |url: &str| -> u32 {
            let index = self.records.iter().position(|(u, ..)| u == url);
            index.unwrap_or_else(|| panic!("no record {url}")) as u32
        };
        let mut dirents = Vec::new();
        let mut clusters: Vec<Vec<u8>> = Vec::new();
        for (url, mime, body, title) in &self.records {
            let (namespace, path) = url.split_once('/').unwrap();
            let mime = match body {
                Body::Redirect(_) | Body::RedirectIndex(_) => 0xffff,
                Body::Deleted => 0xfffd,
                _ => MIMES.iter().position(|m| m == mime).unwrap() as u16,
            };
            let mut dirent = mime.to_le_bytes().to_vec();
            dirent.extend([0, namespace.as_bytes()[0], 0, 0, 0, 0]);
            let mut stored = |cluster: Vec<u8>| {
                dirent.extend((clusters.len() as u32).to_le_bytes());
                dirent.extend(0u32.to_le_bytes());
                clusters.push(cluster);
            };
            match body {
                Body::Blob(data) => {
                    let mut cluster = vec![1];
                    cluster.extend(8u32.to_le_bytes());
                    cluster.extend((8 + data.len() as u32).to_le_bytes());
                    cluster.extend(data);
                    stored(cluster);
                }
                Body::Cluster(bytes) => stored(bytes.clone()),
                Body::Damaged => stored(b"\x05not a zstd frame".to_vec()),
                Body::Redirect(target) => dirent.extend(index_of(target).to_le_bytes()),
                Body::RedirectIndex(index) => dirent.extend(index.to_le_bytes()),
                Body::Deleted => {}
            }
            dirent.extend(path.as_bytes());
            dirent.push(0);
            dirent.extend(title.as_bytes()); // empty: same as the path
            dirent.push(0);
            dirents.push(dirent);
        }

        let mut mimes = MIMES.join("\0").into_bytes();
        mimes.extend([0, 0]);
        let entries = dirents.len() as u64;
        let url_pos = 80 + mimes.len() as u64;
        let title_pos = url_pos + 8 * entries;
        let cluster_pos = title_pos + 4 * entries;
        let mut cursor = cluster_pos + 8 * clusters.len() as u64;
        let mut offsets = Vec::new();
        for part in dirents.iter().chain(&clusters) {
            offsets.push(cursor);
            cursor += part.len() as u64;
        }

        let mut out = 0x044D_495Au32.to_le_bytes().to_vec();
        out.extend(if self.legacy { 5u16 } else { 6 }.to_le_bytes());
        out.extend(if self.legacy { 0u16 } else { 1 }.to_le_bytes());
        out.extend([0x5a; 16]);
        out.extend((entries as u32).to_le_bytes());
        out.extend((clusters.len() as u32).to_le_bytes());
        for position in [url_pos, title_pos, cluster_pos, 80] {
            out.extend(position.to_le_bytes());
        }
        let main = self.main.as_deref().map_or(u32::MAX, index_of);
        out.extend(main.to_le_bytes());
        out.extend(u32::MAX.to_le_bytes());
        out.extend(cursor.to_le_bytes());
        out.extend(mimes);
        let (dirent_offsets, cluster_offsets) = offsets.split_at(dirents.len());
        out.extend(dirent_offsets.iter().flat_map(|o| o.to_le_bytes()));
        out.extend((0..entries as u32).flat_map(|i| i.to_le_bytes()));
        out.extend(cluster_offsets.iter().flat_map(|o| o.to_le_bytes()));
        out.extend(dirents.concat());
        out.extend(clusters.concat());
        assert_eq!(out.len() as u64, cursor);
        let digest = md5::compute(&out).0;
        out.extend(digest);
        fs::write(path, out).unwrap();
    }
}

/// Run `binary args… file`.
pub fn run(binary: &str, args: &[&str], file: &Path) -> Output {
    Command::new(binary).args(args).arg(file).output().unwrap()
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Assert success and return stdout.
pub fn succeed(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}\n{}{}",
        output.status,
        stdout(&output),
        stderr(&output)
    );
    stdout(&output)
}

/// Assert the exit code and return stdout followed by stderr.
pub fn exits_with(code: i32, output: Output) -> String {
    let text = stdout(&output) + &stderr(&output);
    assert_eq!(output.status.code(), Some(code), "{text}");
    text
}
