//! A release's direct zstd patches. Only the publisher chooses the eight
//! previous releases. Never fetch an intermediate version or an older manifest.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, Write};
use std::path::Path;

use encore_lib::components::{
    Delta, Entry, Format, Installed, Kind, LAST_USED_FILE, METADATA_FILE, Platform, Store,
};
use semver::Version;
use sha2::{Digest, Sha256};

// Bounds the reference, zstd window and staged tar individually.
const LIMIT: u64 = 256 << 20;

fn stable(tag: &str) -> Option<Version> {
    let v = Version::parse(tag.strip_prefix('v')?).ok()?;
    (v.major == 2 && v.pre.is_empty() && v.build.is_empty()).then_some(v)
}

pub(super) fn select<'a>(
    store: &Store,
    entry: &'a Entry,
    platform: Platform,
) -> Option<(&'a Delta, Installed)> {
    let artifact = entry.artifacts.get(&platform)?;
    if entry.kind != Kind::Release
        || artifact.deltas.is_empty()
        || artifact.format != Format::TarGz
        || artifact.strip.is_some()
        || artifact.url.is_some()
    {
        return None;
    }
    let target = stable(&entry.version)?;
    let system = Store::system();
    let mut base = entry.clone();
    artifact
        .deltas
        .iter()
        .take(8)
        .filter_map(|delta| {
            // Validate the tag before using it as a directory or URL segment.
            if stable(&delta.from)? >= target
                || delta.size == 0
                || u128::from(delta.size) * 5 >= u128::from(artifact.size) * 4
                || !(1..=LIMIT).contains(&delta.tar_size)
            {
                return None;
            }
            base.version.clone_from(&delta.from);
            let installed = [Some(store), system.as_ref()]
                .into_iter()
                .flatten()
                .filter_map(|s| s.installed(&base, platform))
                .find(|i| {
                    i.metadata.name == entry.name.as_str()
                        && i.metadata.version == delta.from
                        && i.metadata.platform == platform.to_string()
                        && i.metadata.sha256.eq_ignore_ascii_case(&delta.from_sha256)
                })?;
            Some((delta, installed))
        })
        .min_by_key(|(delta, _)| delta.size)
}

// Match upload-components: concatenate regular files in byte order of
// slash-separated relative paths. No tar metadata or Unix modes are needed
// from the installation (which may be on Windows).
fn reference(base: &Path) -> io::Result<Vec<u8>> {
    let mut files = Vec::new();
    let mut size = 0;
    for item in ignore::WalkBuilder::new(base)
        .standard_filters(false)
        .build()
    {
        let item = item.map_err(io::Error::other)?;
        let kind = item
            .file_type()
            .ok_or_else(|| io::Error::other("missing file type"))?;
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() {
            return Err(io::Error::other("unsupported file in delta base"));
        }
        let path = item.path().strip_prefix(base).map_err(io::Error::other)?;
        if path == Path::new(METADATA_FILE) || path == Path::new(LAST_USED_FILE) {
            continue;
        }
        let len = item.metadata().map_err(io::Error::other)?.len();
        if len > LIMIT - size {
            return Err(io::Error::other("delta base too large"));
        }
        size += len;
        files.push((
            path.to_string_lossy().replace('\\', "/"),
            item.into_path(),
            len,
        ));
    }
    files.sort_unstable();
    let mut data = Vec::with_capacity(size as usize);
    for (_, path, len) in files {
        if File::open(path)?.take(len + 1).read_to_end(&mut data)? as u64 != len {
            return Err(io::Error::other("delta base changed"));
        }
    }
    Ok(data)
}

pub(super) fn apply(base: &Path, patch: &Path, delta: &Delta, staging: &Path) -> io::Result<File> {
    let prefix = reference(base)?;
    let mut decoder = zstd::Decoder::with_ref_prefix(BufReader::new(File::open(patch)?), &prefix)?;
    // The frame can request a large window before we read any output.
    decoder.window_log_max(LIMIT.ilog2())?;
    let mut tar = tempfile::tempfile_in(staging)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    let mut remaining = delta.tar_size;
    loop {
        let n = decoder.read(&mut buf)?;
        if n == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(n as u64)
            .ok_or_else(|| io::Error::other("delta output too large"))?;
        hash.update(&buf[..n]);
        tar.write_all(&buf[..n])?;
    }
    if remaining != 0 || !hex::encode(hash.finalize()).eq_ignore_ascii_case(&delta.tar_sha256) {
        return Err(io::Error::other(
            "reconstructed tar does not match manifest",
        ));
    }
    tar.rewind()?;
    Ok(tar)
}
