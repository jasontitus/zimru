//! One answer, shared by the binaries, to "which entries are user content,
//! and what are they called?" for both ZIM namespace schemes.
//!
//! Modern archives keep all content in `C`, and a path is complete without
//! its namespace. Legacy archives spread content over `A`, `I`, `-` and
//! others; there the namespace is part of the URL that links are written
//! against (`A/Home` refers to `../I/logo.png`), so paths stay qualified.

// Every binary includes this file and uses the subset it needs.
#![allow(dead_code)]

use zimru::{Archive, Entry, Error, NS_ARTICLES_LEGACY, NS_CONTENT_NEW, NS_INDEX, NS_METADATA};

/// Old Xapian fulltext index of legacy archives: derived data, not content.
const NS_XAPIAN_LEGACY: u8 = b'Z';

pub fn is_legacy(archive: &Archive) -> bool {
    !archive.header().uses_new_namespaces()
}

/// Whether `namespace` holds user content, as opposed to metadata and
/// indexes that tools regenerate.
pub fn is_content(archive: &Archive, namespace: u8) -> bool {
    if is_legacy(archive) {
        !matches!(namespace, NS_METADATA | NS_INDEX | NS_XAPIAN_LEGACY)
    } else {
        namespace == NS_CONTENT_NEW
    }
}

/// The path of an entry as links, listings and exports spell it.
pub fn qualified_path(archive: &Archive, namespace: u8, path: &str) -> String {
    if is_legacy(archive) {
        format!("{}/{path}", char::from(namespace))
    } else {
        path.to_owned()
    }
}

/// [`qualified_path`] of `entry`.
pub fn entry_path(archive: &Archive, entry: &Entry) -> String {
    qualified_path(archive, entry.namespace(), entry.path())
}

/// Map the documented default namespace `A` to `C` on modern archives, so
/// one command line works on both generations.
pub fn effective_namespace(archive: &Archive, requested: u8) -> u8 {
    if requested == NS_ARTICLES_LEGACY && !is_legacy(archive) {
        NS_CONTENT_NEW
    } else {
        requested
    }
}

/// Find content by a link target or a listed path, by the rules zim-tools
/// 3.8.0 shows: the path itself wins. Failing that, one leading `X/` or `/X/`
/// is taken for a namespace prefix, on modern archives whatever the letter,
/// and a legacy archive accepts a path that lacks its prefix.
pub fn find_content(archive: &Archive, path: &str) -> Result<Entry, Error> {
    let exact = archive.get_entry_by_path(path);
    if exact.is_ok() {
        return exact;
    }
    if let Some((namespace, rest)) = split_prefix(path.strip_prefix('/').unwrap_or(path)) {
        let namespace = if is_legacy(archive) {
            namespace
        } else {
            NS_CONTENT_NEW
        };
        if let Ok(entry) = archive.entry_by_ns_path(namespace, rest) {
            return Ok(entry);
        }
    }
    if is_legacy(archive) {
        for namespace in [NS_ARTICLES_LEGACY, b'I', b'J', b'-'] {
            if let Ok(entry) = archive.entry_by_ns_path(namespace, path) {
                return Ok(entry);
            }
        }
    }
    exact
}

/// Split `A/Home` into its namespace and path.
fn split_prefix(path: &str) -> Option<(u8, &str)> {
    match *path.as_bytes() {
        [namespace, b'/', _, ..] if namespace != b'/' => Some((namespace, &path[2..])),
        _ => None,
    }
}

/// The page icon: the 48x48 illustration, or what older archives have in
/// its place.
pub fn favicon(archive: &Archive) -> Option<Entry> {
    [
        (NS_METADATA, "Illustration_48x48@1"),
        (b'-', "favicon"),
        (b'-', "favicon.png"),
        (b'I', "favicon"),
        (b'I', "favicon.png"),
    ]
    .into_iter()
    .find_map(|(namespace, path)| archive.entry_by_ns_path(namespace, path).ok())
}

/// Resolve a user-supplied path to an entry: in `requested` if given, else
/// content of that very path, then `<namespace>/<path>` outside the content
/// (`M/Title`, `W/mainPage`), then whatever [`find_content`] makes of it.
/// Exact content comes first, which keeps a path that begins with a
/// one-character directory (`C/A/Home`, as `zimrecreate` writes for legacy
/// sources) reachable under its own name.
pub fn lookup(archive: &Archive, requested: Option<u8>, path: &str) -> Result<Entry, Error> {
    if let Some(namespace) = requested {
        return archive.entry_by_ns_path(effective_namespace(archive, namespace), path);
    }
    if let Ok(entry) = archive.get_entry_by_path(path) {
        return Ok(entry);
    }
    if let Some((namespace, rest)) = split_prefix(path) {
        if let Ok(entry) = archive.entry_by_ns_path(namespace, rest) {
            return Ok(entry);
        }
    }
    find_content(archive, path)
}
