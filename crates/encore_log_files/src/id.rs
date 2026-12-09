//! File identity: which file a path or handle is, across renames.

use std::fs::File;
use std::io;
use std::path::Path;

/// A file's identity and length.
pub(crate) struct Stat {
    pub(crate) id: FileId,
    pub(crate) len: u64,
}

/// The file `path` names.
pub(crate) fn stat(path: &Path) -> io::Result<Stat> {
    #[cfg(unix)]
    return Ok(Stat::of(&std::fs::metadata(path)?));
    #[cfg(windows)]
    return stat_file(&File::open(path)?);
}

/// The file `file` is.
pub(crate) fn stat_file(file: &File) -> io::Result<Stat> {
    #[cfg(unix)]
    return Ok(Stat::of(&file.metadata()?));
    #[cfg(windows)]
    return windows::stat_file(file);
}

/// Device and inode.
#[cfg(unix)]
pub(crate) type FileId = (u64, u64);

#[cfg(unix)]
impl Stat {
    fn of(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Stat {
            id: (meta.dev(), meta.ino()),
            len: meta.len(),
        }
    }
}

/// Volume serial number and file index. Not the creation time: NTFS
/// tunneling gives a file created under a just-renamed name the old file's.
#[cfg(windows)]
pub(crate) type FileId = (u32, u64);

#[cfg(windows)]
mod windows {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    use super::Stat;

    pub(super) fn stat_file(file: &File) -> io::Result<Stat> {
        // SAFETY: plain data, filled in by the call.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `file` is an open handle for the duration of the call.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let join = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
        Ok(Stat {
            id: (
                info.dwVolumeSerialNumber,
                join(info.nFileIndexHigh, info.nFileIndexLow),
            ),
            len: join(info.nFileSizeHigh, info.nFileSizeLow),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotated_path;

    #[test]
    fn a_file_created_under_a_renamed_name_is_another_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        std::fs::write(&path, b"one").unwrap();
        let first = File::open(&path).unwrap();
        let id = stat_file(&first).unwrap().id;
        assert_eq!(stat(&path).unwrap().id, id);

        std::fs::rename(&path, rotated_path(&path, 1)).unwrap();
        std::fs::write(&path, b"two!").unwrap();
        let now = stat(&path).unwrap();
        assert_ne!(now.id, id);
        assert_eq!(now.len, 4);
        assert_eq!(stat(&rotated_path(&path, 1)).unwrap().id, id);
        assert_eq!(stat_file(&first).unwrap().id, id);
    }
}
