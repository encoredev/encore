//! Process log file names: a unit's file, and its rotated files.

use std::io;
use std::path::{Path, PathBuf};

/// The file name of the process named `unit`: `<escaped name>.log`. Rotated
/// files append `.1`, `.2`, … to it, `.1` the newest.
///
/// Bytes outside `[a-z0-9_.-]` are escaped as `%XX` (uppercase hex): uppercase
/// letters too, so names differing only in case stay apart on case-insensitive
/// file systems. A leading `.` is escaped, so no name is hidden, `.` or `..`,
/// and so is the first byte of a name Windows reserves for a device (`con`,
/// `nul`, `com1`, …). The empty name is `%.log`: a lone `%` is no escape, so
/// no other name maps to it. The mapping is injective; [`unit_name`] inverts it.
/// Names whose escaped form exceeds the file system's limit (commonly 255
/// bytes) fail to open, which counts as a write error.
pub fn file_name(unit: &str) -> String {
    if unit.is_empty() {
        return "%.log".to_owned();
    }
    let mut name = escape(unit.as_bytes());
    let stem = name.split('.').next().unwrap_or("");
    if is_windows_device(stem) {
        let first = name.as_bytes()[0];
        name.replace_range(..1, &format!("%{first:02X}"));
    }
    name.push_str(".log");
    name
}

/// `path`, a process's file, as its `n`th rotated file: `<path>.<n>`.
/// Rotations are numbered up from 1, the highest the newest.
pub fn rotated_path(path: &Path, n: u64) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    name.into()
}

/// The rotated files of `path`, a process's file, oldest first, with their
/// numbers: each [`rotated_path`] in its directory. None when the directory
/// is missing.
pub fn rotated_files(path: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(Vec::new());
    };
    let prefix = format!("{}.", name.to_string_lossy());
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(file) = entry.file_name().into_string() else {
            continue;
        };
        let Some(n) = file.strip_prefix(&prefix) else {
            continue;
        };
        // Only the canonical spelling: `.1`, not `.01`.
        if let Ok(n) = n.parse::<u64>()
            && n.to_string() == file[prefix.len()..]
        {
            files.push((n, entry.path()));
        }
    }
    files.sort_by_key(|(n, _)| *n);
    Ok(files)
}

/// The process whose file is named `file`, or `None` if `file` is not a name
/// [`file_name`] produces. Rotated names (`.log.1`) are not matched.
pub fn unit_name(file: &str) -> Option<String> {
    let stem = file.strip_suffix(".log")?;
    if stem == "%" {
        return Some(String::new());
    }
    let mut bytes = Vec::with_capacity(stem.len());
    let mut rest = stem.as_bytes();
    while let Some((&b, tail)) = rest.split_first() {
        if b == b'%' {
            let hex = tail.get(..2)?;
            let hi = hex_digit(hex[0])?;
            let lo = hex_digit(hex[1])?;
            bytes.push(hi << 4 | lo);
            rest = &tail[2..];
        } else {
            bytes.push(b);
            rest = tail;
        }
    }
    let unit = String::from_utf8(bytes).ok()?;
    // Only the canonical spelling maps back.
    (file_name(&unit) == file).then_some(unit)
}

fn escape(name: &[u8]) -> String {
    let mut out = String::with_capacity(name.len());
    for (i, &b) in name.iter().enumerate() {
        let plain = matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-') || (b == b'.' && i > 0);
        if plain {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn is_windows_device(stem: &str) -> bool {
    match stem {
        "con" | "prn" | "aux" | "nul" => true,
        _ => {
            let (prefix, digit) = stem.split_at(stem.len().min(3));
            matches!(prefix, "com" | "lpt") && matches!(digit.as_bytes(), [b'0'..=b'9'])
        }
    }
}

/// Uppercase hex only, so each byte has one spelling.
fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotated_paths() {
        let path = Path::new("/logs/a%2Fb.log");
        assert_eq!(rotated_path(path, 2), Path::new("/logs/a%2Fb.log.2"));
    }

    #[test]
    fn rotated_files_in_rotation_order() {
        let dir =
            std::env::temp_dir().join(format!("encore-log-files-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.log");
        for name in [
            "a.log", "a.log.10", "a.log.2", "a.log.1", "a.log.01", "a.log.x", "b.log.3",
        ] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        let got: Vec<u64> = rotated_files(&path)
            .unwrap()
            .iter()
            .map(|(n, _)| *n)
            .collect();
        let last = rotated_files(&path).unwrap().pop().unwrap().1;
        let gone = rotated_files(&dir.join("gone/a.log")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, [1, 2, 10]);
        assert_eq!(last, rotated_path(&path, 10));
        assert!(gone.is_empty());
    }

    #[test]
    fn file_names() {
        for (unit, file) in [
            ("api", "api.log"),
            ("svc_2-b.v1", "svc_2-b.v1.log"),
            ("frontend:web", "frontend%3Aweb.log"),
            ("Api", "%41pi.log"),
            ("a/../b", "a%2F..%2Fb.log"),
            ("..", "%2E..log"),
            (".hidden", "%2Ehidden.log"),
            ("100%", "100%25.log"),
            ("con", "%63on.log"),
            ("nul.x", "%6Eul.x.log"),
            ("com1", "%63om1.log"),
            ("com", "com.log"),
            ("console", "console.log"),
            ("é", "%C3%A9.log"),
            ("", "%.log"),
        ] {
            assert_eq!(file_name(unit), file, "{unit:?}");
            assert_eq!(unit_name(file).as_deref(), Some(unit), "{file:?}");
        }
    }

    #[test]
    fn non_canonical_file_names_do_not_map_back() {
        for file in [
            "api.log.1",
            "api",
            "%61pi.log",
            "%3aweb.log",
            "Api.log",
            "con.log",
            "a:b.log",
            "%ZZ.log",
            "%4.log",
            "%FF.log",
            ".log",
            "%%.log",
            "%.x.log",
        ] {
            assert_eq!(unit_name(file), None, "{file:?}");
        }
    }
}
