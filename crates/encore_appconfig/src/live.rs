//! The file a running process watches for new config values, named by the
//! runtime config's `ConfigSource.file`.
//!
//! ```json
//! {"revision": "7", "configs": [{"name": "checkout", "service": "orders", "value": {…}}]}
//! ```
//!
//! The writer replaces it whole, by writing a sibling and renaming it over, so
//! a reader never sees half of one. A config the file does not list keeps the
//! value it has; `service` is absent for a shared or global config.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveFile {
    /// Changes whenever any value does. Opaque: compared, never ordered.
    pub revision: String,
    pub configs: Vec<LiveConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveConfig {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub value: Value,
}

/// Writes `file` to `path`, atomically: readers see the old file or the new
/// one, never part of either. On Unix only its owner can read it, since the
/// values may be secret.
pub fn write(path: &Path, file: &LiveFile) -> io::Result<()> {
    let bytes = serde_json::to_vec(file).map_err(io::Error::other)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    // Made afresh, so the mode it is made with is the one it has: a sibling
    // left by an earlier write that failed may have another.
    match std::fs::remove_file(&tmp) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(&tmp)?;
    io::Write::write_all(&mut out, &bytes)?;
    drop(out);
    std::fs::rename(&tmp, path)
}

/// Reads the file at `path`.
pub fn read(path: &Path) -> io::Result<LiveFile> {
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_written_file_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/configs.json");
        let file = LiveFile {
            revision: "3".into(),
            configs: vec![
                LiveConfig {
                    name: "checkout".into(),
                    service: Some("orders".into()),
                    value: json!({"max_items": 5}),
                },
                LiveConfig {
                    name: "flags".into(),
                    service: None,
                    value: json!({}),
                },
            ],
        };
        write(&path, &file).unwrap();
        assert_eq!(read(&path).unwrap(), file);
        // Nothing is left beside it.
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn only_its_owner_can_read_it() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("configs.json");
        let file = LiveFile {
            revision: "1".into(),
            configs: Vec::new(),
        };
        // Replacing one that was readable by others, too.
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write(&path, &file).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(read(&path).unwrap(), file);
    }
}
