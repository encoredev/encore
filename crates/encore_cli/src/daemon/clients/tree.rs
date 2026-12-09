//! Keep generated files relative to open directory handles, including during cleanup.
use super::{OWNED_GITIGNORE, SyncReport};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use cap_tempfile::TempFile;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

fn open_dir(parent: &Dir, name: &OsStr, create: bool) -> io::Result<Dir> {
    match parent.open_dir_nofollow(name) {
        Err(err) if create && err.kind() == io::ErrorKind::NotFound => {
            match parent.create_dir(name) {
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                result => result?,
            }
            parent.open_dir_nofollow(name)
        }
        result => result,
    }
}

fn descend(dir: &Dir, path: &Path, create: bool) -> io::Result<Dir> {
    let mut dir = dir.try_clone()?;
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::other("invalid generated path"));
        };
        dir = open_dir(&dir, name, create)?;
    }
    Ok(dir)
}

fn read_file(dir: &Dir, name: &OsStr) -> io::Result<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let mut bytes = Vec::new();
    dir.open_with(name, &options)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

// Only the selected consumer is opened with ambient authority. In particular,
// Rust's src/ and the ownership marker are both accessed without following links.
fn open_owned(root: &Path, base: &Path, create: bool) -> io::Result<(Dir, Dir)> {
    let root_dir = Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
    let relative = base.strip_prefix(root).map_err(io::Error::other)?;
    let parent = descend(&root_dir, relative.parent().unwrap(), create)?;
    let name = relative.file_name().unwrap();
    if create {
        match parent.create_dir(name) {
            Ok(()) => {
                let child = parent.open_dir_nofollow(name)?;
                return Ok((parent, child));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let dir = parent.open_dir_nofollow(name)?;
    let marker = OsStr::new(".gitignore");
    if !dir.symlink_metadata(marker).is_ok_and(|m| m.is_file())
        || read_file(&dir, marker)? != OWNED_GITIGNORE.as_bytes()
    {
        return Err(io::Error::other("missing Encore ownership marker"));
    }
    Ok((parent, dir))
}

// List children before their directories, so obsolete directories can be pruned
// after their contents. Reject links and special files before changing the tree.
fn inventory(dir: &Dir, path: &Path, entries: &mut Vec<(PathBuf, bool)>) -> io::Result<()> {
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        let child = path.join(&name);
        if kind.is_dir() {
            inventory(&dir.open_dir_nofollow(&name)?, &child, entries)?;
        } else if !kind.is_file() {
            return Err(io::Error::other(format!(
                "unexpected file type at {}",
                child.display()
            )));
        }
        entries.push((child, kind.is_dir()));
    }
    Ok(())
}

pub(super) fn remove(root: &Path, base: &Path) -> io::Result<bool> {
    let (parent, dir) = match open_owned(root, base, false) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut existing = Vec::new();
    inventory(&dir, Path::new(""), &mut existing)?;
    prune(&dir, existing, &BTreeMap::new())?;
    drop(dir);
    parent.remove_dir(base.file_name().expect("generated directory name"))?;
    Ok(true)
}

pub(super) fn sync(
    root: &Path,
    base: &Path,
    desired: &BTreeMap<PathBuf, String>,
    report: &mut SyncReport,
) -> io::Result<()> {
    let (_, dir) = open_owned(root, base, true)?;
    let mut existing = Vec::new();
    inventory(&dir, Path::new(""), &mut existing)?;
    for (path, contents) in desired {
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("missing generated filename"))?;
        let parent = descend(&dir, path.parent().expect("path has filename"), true)?;
        match read_file(&parent, name) {
            Ok(bytes) if bytes == contents.as_bytes() => continue,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut tmp = TempFile::new(&parent)?;
        #[cfg(unix)]
        {
            use cap_std::fs::{Permissions, PermissionsExt};
            tmp.as_file()
                .set_permissions(Permissions::from_mode(0o600))?;
        }
        tmp.write_all(contents.as_bytes())?;
        tmp.replace(name)?;
        report.written += 1;
    }
    report.removed += prune(&dir, existing, desired)?;
    Ok(())
}

fn prune(
    dir: &Dir,
    existing: Vec<(PathBuf, bool)>,
    desired: &BTreeMap<PathBuf, String>,
) -> io::Result<usize> {
    let mut removed = 0;
    for (path, is_dir) in existing {
        if desired.contains_key(&path) {
            continue;
        }
        let parent = descend(dir, path.parent().unwrap(), false)?;
        let name = path.file_name().unwrap();
        if is_dir {
            match parent.remove_dir(name) {
                Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                result => result?,
            }
        } else {
            parent.remove_file(name)?;
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn refuses_linked_output_before_sync_or_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let base = root.join("encore_gen");
        let external = root.join("other");
        fs::create_dir(&external).unwrap();
        fs::write(external.join("keep"), "original").unwrap();
        let desired = BTreeMap::from([
            (PathBuf::from(".gitignore"), OWNED_GITIGNORE.to_owned()),
            (
                PathBuf::from("clients/nested/client"),
                "generated".to_owned(),
            ),
        ]);
        sync(root, &base, &desired, &mut SyncReport::default()).unwrap();
        fs::remove_dir_all(base.join("clients/nested")).unwrap();
        symlink(&external, base.join("clients/nested")).unwrap();
        assert!(sync(root, &base, &desired, &mut SyncReport::default()).is_err());
        assert!(remove(root, &base).is_err());
        assert_eq!(
            fs::read_to_string(external.join("keep")).unwrap(),
            "original"
        );
        assert!(!external.join("client").exists());
    }
}
