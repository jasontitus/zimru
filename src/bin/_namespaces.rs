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

/// Resolve a user-supplied path to an entry. The plain path wins; without
/// an explicit namespace, `<namespace>/<path>` (`M/Title`, `-/style.css`) is
/// the fallback. Trying the plain path first keeps a content path that
/// begins with a one-character directory (`C/A/Home`, as `zimrecreate`
/// writes for legacy sources) reachable under its own name.
pub fn lookup(archive: &Archive, requested: Option<u8>, path: &str) -> Result<Entry, Error> {
    let namespace = effective_namespace(archive, requested.unwrap_or(NS_ARTICLES_LEGACY));
    let plain = archive.entry_by_ns_path(namespace, path);
    if plain.is_err() && requested.is_none() {
        if let [ns, b'/', _, ..] = *path.as_bytes() {
            if ns.is_ascii_alphanumeric() || ns == b'-' {
                if let Ok(hit) = archive.entry_by_ns_path(ns, &path[2..]) {
                    return Ok(hit);
                }
            }
        }
    }
    plain
}
