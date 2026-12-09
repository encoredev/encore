//! How [`FileStore`](super::FileStore) names an object's file: the object's
//! key, one path segment per directory, each segment escaped.
//!
//! A key is not a path. Cloud Storage takes any name of 1–1024 bytes but `.`
//! and `..`, so `../x`, `/x`, `a//b`, `Photo.png` beside `photo.png` and
//! `a\b` are all objects of their own. Written to disk as they are, the first
//! two would leave the bucket, the third would lose its empty segment, the
//! fourth would be one file on a filesystem that ignores case (macOS's and
//! Windows' by default), and the last would be two segments on Windows.
//!
//! So each segment is escaped, as Go escapes module paths for the same reason
//! (`golang.org/x/mod/module`, "Escaped Paths"):
//!
//! - An uppercase ASCII letter is `!` and the letter in lowercase.
//! - Any other byte that is not a lowercase letter, a digit or punctuation
//!   every filesystem takes is `%` and the byte in hex. That covers `%` and `!`
//!   themselves, control characters, the characters Windows refuses
//!   (`<>:"\|?*`), and every byte of a non-ASCII character: a filesystem that
//!   ignores case ignores it in every script, and macOS also takes a character
//!   composed and decomposed to be one name.
//! - A segment that would still mean something it shouldn't has one more
//!   character escaped: the empty segment is `%`, `.` and `..` have their
//!   dots escaped, a trailing dot or space (which Windows drops) is escaped,
//!   and so is the first letter of a name Windows keeps for a device (`con`,
//!   `nul`, `com1`, ...). So is the dot of a segment that would read as one of
//!   the store's own files: a metadata file, a directory of versions, a folder
//!   placeholder, the bucket's settings or the layout marker.
//!
//! Every escaped segment is therefore a plain file name, and no two keys share
//! one. Keys of lowercase letters, digits and the usual punctuation, which are
//! most of them, are stored under their own names.

use std::path::{Component, Path, PathBuf};

use super::error::{Error, Result};

/// The suffix of the file an object's metadata is kept in, beside its bytes.
pub(crate) const META_EXTENSION: &str = ".emumeta";

/// The file a folder placeholder object is stored as.
///
/// Cloud Storage represents an empty folder as a zero-byte object whose name
/// ends in "/", but a file name cannot end in a path separator. The object
/// "a/" is therefore held as the file "a/.emufolder", which `walk` reports
/// back under the object's real name.
pub(crate) const FOLDER_MARKER: &str = ".emufolder";

/// The file in a bucket's directory that says its files are named as this
/// module names them. A bucket without one was written before keys were
/// escaped, and is moved over to escaped names before it is used.
pub(crate) const LAYOUT_MARKER: &str = ".emulayout";

/// The suffix of the directory an object's noncurrent versions are kept in,
/// beside its bytes: each as a file named by its generation, with its
/// metadata beside it (`<key>.emugens/<generation>` and
/// `<key>.emugens/<generation>.emumeta`).
pub(crate) const VERSIONS_EXTENSION: &str = ".emugens";

/// The file in a bucket's directory that holds its settings.
pub(crate) const BUCKET_SETTINGS: &str = ".emubucket";

/// The longest file name an escaped segment may be: what filesystems take
/// (255), less room for the longest suffix the store adds to one.
const MAX_SEGMENT: usize = 255 - META_EXTENSION.len();
const _: () = assert!(VERSIONS_EXTENSION.len() <= META_EXTENSION.len());

/// The longest object name Cloud Storage takes, in bytes.
const MAX_NAME: usize = 1024;

/// Refuses an object name Cloud Storage refuses: empty, longer than 1024
/// bytes, holding a carriage return or line feed, `.` or `..`, or under
/// `.well-known/acme-challenge/`.
pub fn check_object_name(name: &str) -> Result<()> {
    let invalid = |why: &str| {
        Err(Error::bad_request(format!(
            "invalid object name {name:?}: {why}"
        )))
    };
    if name.is_empty() {
        return invalid("it is empty");
    }
    if name.len() > MAX_NAME {
        return invalid("it is longer than 1024 bytes");
    }
    if name.contains(['\r', '\n']) {
        return invalid("it contains a carriage return or line feed");
    }
    if name == "." || name == ".." {
        return invalid("it is \".\" or \"..\"");
    }
    if name.starts_with(".well-known/acme-challenge/") {
        return invalid("it is under \".well-known/acme-challenge/\"");
    }
    Ok(())
}

/// Refuses a bucket name that is not one directory's name. Cloud Storage's
/// bucket names are lowercase letters, digits, `-`, `_` and `.`, starting and
/// ending with a letter or digit, so they need no escaping; what is checked is
/// only that a name cannot reach outside the store.
pub(crate) fn check_bucket_name(bucket: &str) -> Result<()> {
    let plain = bucket
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'));
    let starts = bucket
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric());
    if !plain || !starts {
        return Err(Error::bad_request(format!(
            "invalid bucket name {bucket:?}"
        )));
    }
    Ok(())
}

/// The path, relative to its bucket's directory, of the file holding the
/// object `key`. A key ending in "/" is a folder placeholder, held as
/// [`FOLDER_MARKER`] in the folder's directory. The empty key is the bucket's
/// directory itself.
pub(crate) fn object_path(key: &str) -> Result<PathBuf> {
    let mut path = PathBuf::new();
    if key.is_empty() {
        return Ok(path);
    }
    let (segments, placeholder) = match key.strip_suffix('/') {
        Some(folder) => (folder, true),
        None => (key, false),
    };
    for segment in segments.split('/') {
        let escaped = escape(segment);
        if escaped.len() > MAX_SEGMENT {
            return Err(Error::bad_request(format!(
                "the local object store cannot hold {key:?}: one of its path segments is \
                 {} bytes once escaped, and a file name takes at most {MAX_SEGMENT}",
                escaped.len()
            )));
        }
        path.push(escaped);
    }
    if placeholder {
        path.push(FOLDER_MARKER);
    }
    // Escaping makes every segment a plain file name. Checked all the same,
    // so that a mistake in it is an error rather than a file elsewhere.
    if !is_plain(&path) {
        return Err(Error::Other(format!(
            "refusing to store {key:?} at {}: it is not a plain relative path",
            path.display()
        )));
    }
    Ok(path)
}

/// The key of the object held at `path`, relative to its bucket's directory:
/// [`object_path`] undone. `None` for a file that holds no object or only a
/// noncurrent version of one (metadata, a version, the bucket's settings, the
/// layout marker, a placeholder directly in the bucket's directory).
pub(crate) fn key_of(path: &Path) -> Option<String> {
    let segments: Vec<&str> = path
        .components()
        .map(|c| c.as_os_str().to_str())
        .collect::<Option<_>>()?;
    let (last, folders) = segments.split_last()?;
    if last.ends_with(META_EXTENSION)
        || *last == LAYOUT_MARKER
        || *last == BUCKET_SETTINGS
        || folders.iter().any(|f| f.ends_with(VERSIONS_EXTENSION))
    {
        return None;
    }
    let mut key: Vec<String> = folders.iter().map(|s| unescape(s)).collect();
    if *last == FOLDER_MARKER {
        if folders.is_empty() {
            return None;
        }
        key.push(String::new());
    } else {
        key.push(unescape(last));
    }
    Some(key.join("/"))
}

/// The directory the noncurrent versions of the object whose bytes are at
/// `path` are kept in.
pub(crate) fn versions_dir(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(VERSIONS_EXTENSION);
    PathBuf::from(s)
}

/// The key and generation of the noncurrent version held at `path`, relative
/// to its bucket's directory. `None` for a file that is not one (its
/// metadata, say).
pub(crate) fn version_of(path: &Path) -> Option<(String, i64)> {
    let name = path.file_name()?.to_str()?;
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let generation = name.parse().ok()?;
    let dir = path.parent()?.to_str()?;
    let object = dir.strip_suffix(VERSIONS_EXTENSION)?;
    Some((key_of(Path::new(object))?, generation))
}

/// The key of the object a file of the layout before escaping held: its path
/// as it is, with a folder's placeholder read as the folder. `None` as for
/// [`key_of`].
pub(crate) fn legacy_key_of(path: &Path) -> Option<String> {
    let segments: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let (last, folders) = segments.split_last()?;
    if last.ends_with(META_EXTENSION) {
        return None;
    }
    if last == FOLDER_MARKER {
        return (!folders.is_empty()).then(|| format!("{}/", folders.join("/")));
    }
    Some(segments.join("/"))
}

/// Whether every component of `path` is a plain name: not a root, a prefix
/// (`C:`), `.` or `..`.
pub(crate) fn is_plain(path: &Path) -> bool {
    path.components().next().is_some()
        && path.components().all(|c| matches!(c, Component::Normal(_)))
}

/// One segment of a key, escaped. See the module docs.
fn escape(segment: &str) -> String {
    if segment.is_empty() {
        return "%".to_string();
    }
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        match b {
            b'a'..=b'z' | b'0'..=b'9' => out.push(b as char),
            b'A'..=b'Z' => {
                out.push('!');
                out.push(b.to_ascii_lowercase() as char);
            }
            b' ' | b'#' | b'$' | b'&' | b'\'' | b'(' | b')' | b'+' | b',' | b'-' | b'.' | b';'
            | b'=' | b'@' | b'[' | b']' | b'^' | b'_' | b'`' | b'{' | b'}' | b'~' => {
                out.push(b as char)
            }
            b => push_hex(&mut out, b),
        }
    }
    // A segment of dots alone is a relative path, whatever its length on
    // some systems: every dot is escaped.
    if out.bytes().all(|b| b == b'.') {
        return "%2E".repeat(out.len());
    }
    // Windows drops a trailing dot or space from a file name.
    if out.ends_with(['.', ' ']) {
        let last = out.pop().map(|c| c as u8).unwrap_or(b'.');
        push_hex(&mut out, last);
    }
    // A name Windows keeps for a device, with or without an extension.
    let stem = out.split('.').next().unwrap_or_default();
    if is_device_name(stem) {
        let first = out.remove(0) as u8;
        let mut escaped = String::new();
        push_hex(&mut escaped, first);
        out.insert_str(0, &escaped);
    }
    // One of the store's own files: the dot that makes it one is escaped.
    for reserved in [FOLDER_MARKER, LAYOUT_MARKER, BUCKET_SETTINGS] {
        if out == reserved {
            out.replace_range(..1, "%2E");
        }
    }
    for suffix in [META_EXTENSION, VERSIONS_EXTENSION] {
        if let Some(stem) = out.strip_suffix(suffix) {
            out = format!("{stem}%2E{}", &suffix[1..]);
        }
    }
    out
}

/// A segment's file name, unescaped. Anything that is not an escape is taken
/// as it is, so a name escaping did not make reads as itself.
fn unescape(name: &str) -> String {
    if name == "%" {
        return String::new();
    }
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = match bytes.get(i + 1..i + 3) {
            Some(&[hi, lo]) if bytes[i] == b'%' => hex(hi).zip(hex(lo)),
            _ => None,
        };
        if let Some((hi, lo)) = escaped {
            out.push(hi << 4 | lo);
            i += 3;
            continue;
        }
        match bytes[i] {
            b'!' if bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase) => {
                out.push(bytes[i + 1].to_ascii_uppercase());
                i += 2;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn push_hex(out: &mut String, b: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push('%');
    out.push(HEX[usize::from(b >> 4)] as char);
    out.push(HEX[usize::from(b & 0xF)] as char);
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Whether `stem` (lowercase, as escaping leaves it) is a name Windows keeps
/// for a device.
fn is_device_name(stem: &str) -> bool {
    match stem {
        "con" | "prn" | "aux" | "nul" => true,
        _ => {
            let (prefix, digit) = stem.split_at(stem.len().min(3));
            matches!(prefix, "com" | "lpt")
                && digit.len() == 1
                && digit != "0"
                && digit.bytes().all(|b| b.is_ascii_digit())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(key: &str) -> String {
        let path = object_path(key).unwrap();
        assert!(is_plain(&path), "{key:?} -> {}", path.display());
        key_of(&path).unwrap()
    }

    #[test]
    fn every_key_is_a_plain_path_and_comes_back_as_itself() {
        for key in [
            "a.txt",
            "docs/guide.md",
            "docs/",
            "/etc/passwd",
            "../../outside",
            "a/../b",
            "./a",
            "a//b",
            "/",
            "//",
            "a\\b",
            "C:\\x",
            "c:x",
            "Photo.png",
            "100% done!.txt",
            "ünïcödé/日本.txt",
            "e\u{301}",
            "con",
            "aux.txt",
            "com1",
            "trailing.",
            "trailing ",
            "...",
            ".hidden",
            ".emufolder",
            "a/.emufolder",
            "x.emumeta",
            ".emulayout",
            "x.emugens",
            "x.emugens/1",
            ".emubucket",
            "tab\there",
        ] {
            assert_eq!(round_trip(key), key);
        }
    }

    #[test]
    fn keys_a_filesystem_would_merge_stay_apart() {
        let distinct = |a: &str, b: &str| {
            let (a, b) = (object_path(a).unwrap(), object_path(b).unwrap());
            let fold = |p: &Path| p.to_string_lossy().to_lowercase();
            assert_ne!(fold(&a), fold(&b), "{} and {}", a.display(), b.display());
        };
        distinct("Photo.png", "photo.png");
        distinct("Docs/a", "docs/a");
        distinct("É", "é");
        // Composed and decomposed: one name to macOS.
        distinct("\u{e9}", "e\u{301}");
        distinct("a", "a.");
        distinct("nul", "%6Eul");
    }

    #[test]
    fn plain_keys_keep_their_names() {
        assert_eq!(
            object_path("docs/guide-v2.md").unwrap(),
            Path::new("docs/guide-v2.md")
        );
        assert_eq!(object_path("a/").unwrap(), Path::new("a/.emufolder"));
        assert_eq!(object_path("Photo.png").unwrap(), Path::new("!photo.png"));
        assert_eq!(object_path("../x").unwrap(), Path::new("%2E%2E/x"));
        assert_eq!(object_path("/x").unwrap(), Path::new("%/x"));
    }

    #[test]
    fn the_stores_own_files_hold_no_object() {
        for file in [
            "x.emumeta",
            ".emulayout",
            ".emufolder",
            ".emubucket",
            "a/x.emumeta",
            "x.emugens/1",
            "x.emugens/1.emumeta",
        ] {
            assert_eq!(key_of(Path::new(file)), None, "{file}");
        }
        assert_eq!(key_of(Path::new("a/.emufolder")).as_deref(), Some("a/"));
    }

    #[test]
    fn a_version_is_read_back_as_its_key_and_generation() {
        for key in ["a.txt", "Docs/Photo.png", "a/", "x.emugens"] {
            let versions = versions_dir(&object_path(key).unwrap());
            assert_eq!(
                version_of(&versions.join("42")),
                Some((key.to_string(), 42)),
                "{key}"
            );
            assert_eq!(version_of(&versions.join("42.emumeta")), None);
        }
        assert_eq!(version_of(Path::new("a.txt")), None);
        assert_eq!(version_of(Path::new("dir/42")), None);
    }

    #[test]
    fn a_segment_too_long_for_a_file_name_is_refused() {
        assert!(object_path(&"a".repeat(MAX_SEGMENT)).is_ok());
        assert!(object_path(&"a".repeat(MAX_SEGMENT + 1)).is_err());
        // Escaping makes it longer.
        assert!(object_path(&"A".repeat(MAX_SEGMENT / 2 + 1)).is_err());
    }

    #[test]
    fn names_cloud_storage_refuses_are_refused() {
        for name in ["a", "/", "../x", "a/../b", "./", ".hidden"] {
            assert!(check_object_name(name).is_ok(), "{name:?}");
        }
        let long = "a".repeat(MAX_NAME + 1);
        for name in [
            "",
            ".",
            "..",
            "a\nb",
            "a\rb",
            ".well-known/acme-challenge/x",
            &long,
        ] {
            assert!(check_object_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn a_bucket_name_is_one_directory() {
        for bucket in ["b", "my-bucket", "a.b_c", "0x"] {
            assert!(check_bucket_name(bucket).is_ok(), "{bucket}");
        }
        for bucket in [
            "", ".", "..", ".hidden", "a/b", "a\\b", "Upper", "/abs", "C:",
        ] {
            assert!(check_bucket_name(bucket).is_err(), "{bucket:?}");
        }
    }

    #[test]
    fn a_legacy_file_is_read_as_its_path() {
        assert_eq!(
            legacy_key_of(Path::new("Docs/Photo.png")).as_deref(),
            Some("Docs/Photo.png")
        );
        assert_eq!(
            legacy_key_of(Path::new("a/.emufolder")).as_deref(),
            Some("a/")
        );
        assert_eq!(legacy_key_of(Path::new(".emufolder")), None);
        assert_eq!(legacy_key_of(Path::new("a.txt.emumeta")), None);
    }
}
