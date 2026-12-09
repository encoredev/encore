//! Deterministic construction of an image layer from staged and written files.
//!
//! Reproducibility is the whole point: the same input files must always produce
//! the same layer bytes and therefore the same content digest, so a registry
//! push can skip a layer the target already has and layer caching works. To that
//! end every source of nondeterminism is pinned — entries are emitted in sorted
//! order, timestamps are zeroed, ownership is `0:0`, file modes collapse to
//! `0644`/`0755` (executable bit only), and the gzip header carries no mtime.
//!
//! A layer is streamed, not held: the tar is written through a digest of
//! itself (the `diff_id`), gzip, and a digest of the compressed bytes (the
//! blob's), straight into a file. A layer as large as a service's installed
//! dependencies takes a few buffers of memory to build. gzip is fed in blocks
//! of a fixed size ([`Blocks`]): what some compressors (zlib-ng, which the
//! `encore` binary links) make of their input depends on how it is split up,
//! and how reads of a file split it is the OS's to decide.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use flate2::{Compression, GzBuilder};
use sha2::{Digest, Sha256};

use crate::spec::{FileContents, LayerInput};

/// A built image layer: the gzipped tar blob, in a file, plus the digests an
/// OCI manifest/config references.
#[derive(Debug, Clone)]
pub struct Layer {
    /// sha256 of the **uncompressed** tar — the OCI config `rootfs.diff_ids`
    /// entry. Formatted `sha256:<hex>`.
    pub diff_id: String,
    /// sha256 of the **gzipped** tar — the OCI manifest layer `digest`.
    /// Formatted `sha256:<hex>`.
    pub digest: String,
    /// Size in bytes of the gzipped tar (the manifest layer `size`).
    pub size: u64,
    /// The gzipped tar: a file named by the digest's hex, in the directory
    /// [`build_layer`] was given.
    pub path: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum LayerError {
    #[error("reading {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("writing tar layer: {0}")]
    Tar(std::io::Error),
    #[error("writing the layer to {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// A filesystem node destined for the layer, keyed in the caller by its
/// container-relative path.
enum Node<'a> {
    /// A regular file at the given source path, with its executable bit.
    File { src: PathBuf, exec: bool },
    /// A regular file with the given contents, with its executable bit.
    Bytes { data: &'a [u8], exec: bool },
    /// A symlink to the given (verbatim) target.
    Symlink(PathBuf),
}

/// Builds a single image layer from `input` into `dir`, returning where the
/// gzipped blob is and the digests the OCI manifest/config need. The blob is
/// named by its digest's hex, as an OCI layout's `blobs/sha256` names it, so
/// `dir` can be that directory; one already there with the name is replaced.
pub fn build_layer(input: &LayerInput, dir: &Path) -> Result<Layer, LayerError> {
    // 1. Walk the requested entries into a sorted map of container path → node.
    let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
    for entry in &input.entries {
        let abs = input.src_root.join(entry);
        collect(&abs, entry, input, &mut nodes)?;
    }
    // Files from elsewhere go in last, so one replaces a staged entry at its
    // path.
    for file in &input.files {
        let node = match &file.contents {
            FileContents::Bytes(data) => Node::Bytes {
                data,
                exec: file.executable,
            },
            FileContents::Path(src) => Node::File {
                src: src.clone(),
                exec: file.executable,
            },
        };
        nodes.insert(container_path(&input.dest_prefix, &file.path), node);
    }

    // 2. Stream a deterministic tar (sorted entries, zeroed metadata, explicit
    //    parent directories) through the diff_id's digest and gzip, whose
    //    fixed header keeps the compressed bytes reproducible, and through the
    //    blob's digest into a file.
    let written = |source| LayerError::Write {
        path: dir.to_path_buf(),
        source,
    };
    let file = tempfile::NamedTempFile::new_in(dir).map_err(written)?;
    let out = Digesting::new(BufWriter::with_capacity(1 << 20, file));
    let tar = write_tar(&nodes, Digesting::new(Blocks::new(gzip(out))))?;

    // 3. diff_id is the digest of the uncompressed tar, and the blob's digest
    //    and size those of the gzipped one.
    let (diff_id, blocks) = tar.finish();
    let gz = blocks.finish().map_err(LayerError::Tar)?;
    let (digest, size, out) = gz.finish().map_err(LayerError::Tar)?.finish_counted();
    let file = out.into_inner().map_err(|e| written(e.into_error()))?;

    let path = dir.join(digest.strip_prefix("sha256:").unwrap_or(&digest));
    file.persist(&path).map_err(|e| written(e.error))?;
    Ok(Layer {
        diff_id,
        digest,
        size,
        path,
    })
}

/// A gzip encoder writing to `out`, with a fixed header (zeroed mtime) so the
/// compressed bytes — and thus the layer digest — are reproducible.
fn gzip<W: Write>(out: W) -> flate2::write::GzEncoder<W> {
    GzBuilder::new().mtime(0).write(out, Compression::default())
}

/// How many bytes gzip is handed at a time.
const BLOCK_SIZE: usize = 256 << 10;

/// A writer passing what it is given on to `inner` in writes of exactly
/// [`BLOCK_SIZE`] bytes, the last aside, however it was given: so what `inner`
/// sees depends on the bytes alone.
struct Blocks<W> {
    inner: W,
    buf: Vec<u8>,
}

impl<W: Write> Blocks<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(BLOCK_SIZE),
        }
    }

    /// Writes what is left over and returns `inner`.
    fn finish(mut self) -> std::io::Result<W> {
        if !self.buf.is_empty() {
            self.inner.write_all(&self.buf)?;
        }
        Ok(self.inner)
    }
}

impl<W: Write> Write for Blocks<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = buf.len().min(BLOCK_SIZE - self.buf.len());
        self.buf.extend_from_slice(&buf[..n]);
        if self.buf.len() == BLOCK_SIZE {
            self.inner.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(n)
    }

    /// Writes nothing on: a write of a partial block would be one more way
    /// to split the input.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A writer passing everything on to `inner` while digesting it (SHA-256) and
/// counting it.
struct Digesting<W> {
    inner: W,
    hasher: Sha256,
    len: u64,
}

impl<W> Digesting<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            len: 0,
        }
    }

    /// The digest of what was written, `sha256:<hex>`, and the inner writer.
    fn finish(self) -> (String, W) {
        let (digest, _, inner) = self.finish_counted();
        (digest, inner)
    }

    /// The digest of what was written, how many bytes it was, and the inner
    /// writer.
    fn finish_counted(self) -> (String, u64, W) {
        let digest = format!("sha256:{}", hex::encode(self.hasher.finalize()));
        (digest, self.len, self.inner)
    }
}

impl<W: Write> Write for Digesting<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Recursively records `abs` (whose path relative to the staging root is `rel`)
/// under its container path into `nodes`, descending directories in sorted
/// order.
fn collect(
    abs: &Path,
    rel: &str,
    input: &LayerInput,
    nodes: &mut BTreeMap<String, Node>,
) -> Result<(), LayerError> {
    let meta = std::fs::symlink_metadata(abs).map_err(|source| LayerError::Read {
        path: abs.to_path_buf(),
        source,
    })?;
    let file_type = meta.file_type();

    if file_type.is_symlink() {
        let target = std::fs::read_link(abs).map_err(|source| LayerError::Read {
            path: abs.to_path_buf(),
            source,
        })?;
        nodes.insert(
            container_path(&input.dest_prefix, rel),
            Node::Symlink(target),
        );
    } else if file_type.is_dir() {
        let mut names: Vec<_> = std::fs::read_dir(abs)
            .map_err(|source| LayerError::Read {
                path: abs.to_path_buf(),
                source,
            })?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<Result<_, _>>()
            .map_err(|source| LayerError::Read {
                path: abs.to_path_buf(),
                source,
            })?;
        names.sort();
        for name in names {
            let child_abs = abs.join(&name);
            let child_rel = join_rel(rel, &name.to_string_lossy());
            collect(&child_abs, &child_rel, input, nodes)?;
        }
    } else {
        nodes.insert(
            container_path(&input.dest_prefix, rel),
            Node::File {
                src: abs.to_path_buf(),
                exec: input.executable_paths.iter().any(|path| path == rel) || is_exec(&meta),
            },
        );
    }
    Ok(())
}

/// Writes `nodes` as a deterministic tar to `out`: every ancestor directory
/// first (sorted, mode `0755`), then the files/symlinks (sorted), all with
/// zeroed timestamps and `0:0` ownership. Returns `out`, the archive finished.
fn write_tar<W: Write>(nodes: &BTreeMap<String, Node>, out: W) -> Result<W, LayerError> {
    // Every ancestor directory of every node, so the layer carries its own dirs.
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    for path in nodes.keys() {
        let mut cur = path.as_str();
        while let Some(i) = cur.rfind('/') {
            cur = &cur[..i];
            if cur.is_empty() {
                break;
            }
            dirs.insert(cur.to_string());
        }
    }

    let mut builder = tar::Builder::new(out);
    // A parent sorts before its children (it is a proper prefix), so emitting
    // the sorted dir set yields parents before children.
    for dir in &dirs {
        let mut h = header(tar::EntryType::Directory, 0o755, 0);
        builder
            .append_data(&mut h, format!("{dir}/"), std::io::empty())
            .map_err(LayerError::Tar)?;
    }

    for (path, node) in nodes {
        match node {
            Node::File { src, exec } => {
                let read = |source| LayerError::Read {
                    path: src.clone(),
                    source,
                };
                let file = std::fs::File::open(src).map_err(read)?;
                // The size the header states is the file's as opened; a file
                // that grows or shrinks while it is read fails the layer rather
                // than making a tar whose entries no longer line up, or one
                // with only part of the file.
                let size = file.metadata().map_err(read)?.len();
                let mut h = header(tar::EntryType::Regular, mode(*exec), size);
                append_exact(&mut builder, &mut h, path, file, size).map_err(read)?;
            }
            Node::Bytes { data, exec } => {
                let mut h = header(tar::EntryType::Regular, mode(*exec), data.len() as u64);
                builder
                    .append_data(&mut h, path, *data)
                    .map_err(LayerError::Tar)?;
            }
            Node::Symlink(target) => {
                let mut h = header(tar::EntryType::Symlink, 0o777, 0);
                h.set_link_name(target).map_err(LayerError::Tar)?;
                builder
                    .append_data(&mut h, path, std::io::empty())
                    .map_err(LayerError::Tar)?;
            }
        }
    }

    builder.into_inner().map_err(LayerError::Tar)
}

/// Appends `data` to `builder` as the entry `path`, whose `header` says it is
/// `size` bytes, failing if `data` has fewer or more.
///
/// The builder reads its data to the end (tar 0.4), which [`Exact`] fails on
/// past `size`; the end is checked again here all the same, so a builder that
/// stopped at the header's size could not make a layer with part of a file.
fn append_exact<W: Write, R: Read>(
    builder: &mut tar::Builder<W>,
    header: &mut tar::Header,
    path: &str,
    data: R,
    size: u64,
) -> std::io::Result<()> {
    let mut exact = Exact::new(data, size);
    builder.append_data(header, path, &mut exact)?;
    match exact.read(&mut [0; 1])? {
        0 => Ok(()),
        _ => Err(std::io::Error::other(
            "the file changed while it was being read",
        )),
    }
}

/// A GNU tar header of `kind`, `mode` and `size`, with zeroed timestamps and
/// `0:0` ownership.
fn header(kind: tar::EntryType, mode: u32, size: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(kind);
    h.set_mode(mode);
    h.set_uid(0);
    h.set_gid(0);
    h.set_mtime(0);
    h.set_size(size);
    h
}

/// A regular file's mode: executable or not.
fn mode(exec: bool) -> u32 {
    if exec { 0o755 } else { 0o644 }
}

/// A reader yielding exactly `size` bytes of `inner`, failing if it has fewer
/// or more: the tar builder copies whatever it is given, whatever the header
/// it wrote says.
struct Exact<R> {
    inner: R,
    remaining: u64,
}

impl<R> Exact<R> {
    fn new(inner: R, size: u64) -> Self {
        Self {
            inner,
            remaining: size,
        }
    }
}

impl<R: Read> Read for Exact<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let changed = || std::io::Error::other("the file changed while it was being read");
        if self.remaining == 0 {
            // At the stated end: the file must be too.
            return match self.inner.read(&mut [0; 1])? {
                0 => Ok(0),
                _ => Err(changed()),
            };
        }
        let want = buf
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(changed());
        }
        self.remaining -= n as u64;
        Ok(n)
    }
}

/// The container-relative tar path for a staged entry: `dest_prefix` joined with
/// `rel`, both stripped of leading/trailing slashes (tar paths are relative).
fn container_path(dest_prefix: &str, rel: &str) -> String {
    let prefix = dest_prefix.trim_matches('/');
    let rel = rel.trim_matches('/');
    match (prefix.is_empty(), rel.is_empty()) {
        (true, _) => rel.to_string(),
        (false, true) => prefix.to_string(),
        (false, false) => format!("{prefix}/{rel}"),
    }
}

/// Joins a child name onto a staging-relative path.
fn join_rel(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_string()
    } else {
        format!("{rel}/{name}")
    }
}

/// Whether a staged file carries any executable bit (preserved as `0755`).
fn is_exec(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{LayerFile, LayerKind};

    fn input(dir: &Path, entries: &[&str]) -> LayerInput {
        LayerInput {
            kind: LayerKind::Compiled,
            src_root: dir.to_path_buf(),
            entries: entries.iter().map(|s| s.to_string()).collect(),
            executable_paths: Vec::new(),
            dest_prefix: "/app".to_string(),
            files: Vec::new(),
        }
    }

    /// Builds `input` into a directory of its own, returning the layer and
    /// its blob's bytes.
    fn build(input: &LayerInput) -> (Layer, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let layer = build_layer(input, dir.path()).unwrap();
        let data = std::fs::read(&layer.path).unwrap();
        (layer, data)
    }

    /// Every entry in a layer's blob, by path: its type, mode, and contents.
    fn read_back(data: &[u8]) -> BTreeMap<String, (tar::EntryType, u32, Vec<u8>)> {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(data));
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let path = entry.path().unwrap().to_string_lossy().into_owned();
                let header = (entry.header().entry_type(), entry.header().mode().unwrap());
                let mut data = Vec::new();
                entry.read_to_end(&mut data).unwrap();
                (path, (header.0, header.1, data))
            })
            .collect()
    }

    fn bytes(path: &str, data: &[u8], executable: bool) -> LayerFile {
        LayerFile {
            path: path.to_string(),
            contents: FileContents::Bytes(data.to_vec()),
            executable,
        }
    }

    #[test]
    fn written_files_carry_their_contents_and_modes() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("supervisor-linux-amd64");
        std::fs::write(&binary, b"ELF").unwrap();

        let (_, data) = build(&LayerInput::files(
            LayerKind::Runtime,
            "/encore",
            vec![
                bytes("container.pb", b"\x08\x01", false),
                LayerFile {
                    // Renamed on the way in, and executable whatever its mode.
                    path: "bin/supervisor".into(),
                    contents: FileContents::Path(binary),
                    executable: true,
                },
            ],
        ));

        let entries = read_back(&data);
        assert_eq!(
            entries.keys().collect::<Vec<_>>(),
            [
                "encore/",
                "encore/bin/",
                "encore/bin/supervisor",
                "encore/container.pb"
            ]
        );
        let regular = tar::EntryType::Regular;
        assert_eq!(
            entries["encore/container.pb"],
            (regular, 0o644, b"\x08\x01".to_vec())
        );
        assert_eq!(
            entries["encore/bin/supervisor"],
            (regular, 0o755, b"ELF".to_vec())
        );
    }

    #[test]
    fn a_written_file_replaces_a_staged_one_at_its_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), b"staged").unwrap();

        let mut inp = input(dir.path(), &["config.json"]);
        inp.files = vec![bytes("config.json", b"written", false)];
        let entries = read_back(&build(&inp).1);
        assert_eq!(entries["app/config.json"].2, b"written");
    }

    #[test]
    fn written_files_are_reproducible_whatever_their_order() {
        let files = vec![bytes("a", b"1", false), bytes("b/c", b"2", true)];
        let mut reversed = files.clone();
        reversed.reverse();

        let a = build(&LayerInput::files(LayerKind::Config, "/encore", files)).1;
        let b = build(&LayerInput::files(LayerKind::Config, "/encore", reversed)).1;
        assert_eq!(a, b);
    }

    #[test]
    fn explicit_executable_paths_work_without_filesystem_mode_bits() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        for path in ["bin/service", "bin/start.sh", "bin/config.json"] {
            std::fs::write(dir.path().join(path), b"contents").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(
                    dir.path().join(path),
                    std::fs::Permissions::from_mode(0o644),
                )
                .unwrap();
            }
        }
        let mut inp = input(dir.path(), &["bin"]);
        inp.executable_paths = vec!["bin/service".into(), "bin/start.sh".into()];
        let (_, data) = build(&inp);
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(data.as_slice()));
        let modes: BTreeMap<_, _> = archive
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.path().unwrap().to_string_lossy().into_owned(),
                    entry.header().mode().unwrap(),
                )
            })
            .collect();
        assert_eq!(modes["app/bin/service"], 0o755);
        assert_eq!(modes["app/bin/start.sh"], 0o755);
        assert_eq!(modes["app/bin/config.json"], 0o644);
        assert_eq!(data, build(&inp).1);
    }

    #[test]
    fn layer_is_reproducible_and_digests_stable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/foo")).unwrap();
        std::fs::write(
            dir.path().join("node_modules/foo/index.js"),
            b"module.exports=1;",
        )
        .unwrap();
        std::fs::write(dir.path().join("node_modules/bar.js"), b"x").unwrap();

        let inp = input(dir.path(), &["node_modules"]);
        let (a, a_data) = build(&inp);
        let (b, b_data) = build(&inp);

        assert_eq!(a_data, b_data, "gzipped layer bytes must be reproducible");
        assert_eq!(a.digest, b.digest);
        assert_eq!(a.diff_id, b.diff_id);
        assert_ne!(
            a.digest, a.diff_id,
            "compressed vs uncompressed digests differ"
        );
        assert!(a.digest.starts_with("sha256:"));
        assert!(a.diff_id.starts_with("sha256:"));
        assert_eq!(a.size, a_data.len() as u64);
    }

    #[test]
    fn entries_are_rooted_sorted_with_dirs_and_modes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("users"), b"ELF").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                dir.path().join("users"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }

        let (_, data) = build(&input(dir.path(), &["users"]));

        // Read the layer back and inspect entries.
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(data.as_slice()));
        let mut entries: Vec<(String, tar::EntryType, u32)> = Vec::new();
        for e in archive.entries().unwrap() {
            let e = e.unwrap();
            let path = e.path().unwrap().to_string_lossy().into_owned();
            entries.push((path, e.header().entry_type(), e.header().mode().unwrap()));
        }

        // The `/app` directory entry comes first, then the file at `app/users`.
        assert!(
            entries
                .iter()
                .any(|(p, t, _)| p == "app/" && *t == tar::EntryType::Directory),
            "missing app/ directory entry: {entries:?}"
        );
        let (_, ty, mode) = entries
            .iter()
            .find(|(p, _, _)| p == "app/users")
            .expect("app/users present");
        assert_eq!(*ty, tar::EntryType::Regular);
        #[cfg(unix)]
        assert_eq!(mode & 0o777, 0o755, "executable bit preserved");
    }

    #[test]
    fn dest_prefix_placement() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("deps")).unwrap();
        std::fs::write(dir.path().join("deps/lib.js"), b"1").unwrap();

        let inp = LayerInput {
            kind: LayerKind::Dependencies,
            src_root: dir.path().to_path_buf(),
            entries: vec!["deps".to_string()],
            executable_paths: Vec::new(),
            dest_prefix: "/app/node_modules".to_string(),
            files: Vec::new(),
        };
        let (_, data) = build(&inp);
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(data.as_slice()));
        let paths: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(
            paths.contains(&"app/node_modules/deps/lib.js".to_string()),
            "entry placed under dest_prefix: {paths:?}"
        );
    }

    /// A layer's bytes are those of its tar gzipped in blocks, whatever sizes
    /// the tar reaches gzip in: so reads of its files, however the OS splits
    /// them, don't change its digest. Run it with zlib-ng in the build too (the
    /// gateway's), whose output depends on how its input is split.
    #[test]
    fn a_layer_is_its_tar_gzipped_in_blocks() {
        let dir = tempfile::tempdir().unwrap();
        // Several blocks, compressible in parts and not in others.
        let mut noise = Vec::with_capacity(3 << 20);
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        while noise.len() < 3 << 20 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            noise.extend_from_slice(&x.to_le_bytes());
        }
        std::fs::write(dir.path().join("noise.bin"), &noise).unwrap();
        std::fs::write(dir.path().join("text.txt"), "encore ".repeat(200_000)).unwrap();
        std::fs::write(dir.path().join("small"), b"x").unwrap();
        let inp = input(dir.path(), &["noise.bin", "small", "text.txt"]);

        let (layer, data) = build(&inp);

        let mut nodes = BTreeMap::new();
        for entry in &inp.entries {
            collect(&inp.src_root.join(entry), entry, &inp, &mut nodes).unwrap();
        }
        let tar = write_tar(&nodes, Vec::new()).unwrap();
        assert_eq!(
            layer.diff_id,
            format!("sha256:{}", hex::encode(Sha256::digest(&tar)))
        );
        // Handed over whole, and in sizes no reader would pick.
        for sizes in [vec![tar.len()], vec![1, 511, 4093, 65_537, 300_000]] {
            let mut blocks = Blocks::new(gzip(Vec::new()));
            let mut rest = tar.as_slice();
            for size in sizes.iter().cycle() {
                if rest.is_empty() {
                    break;
                }
                let (head, tail) = rest.split_at((*size).min(rest.len()));
                blocks.write_all(head).unwrap();
                rest = tail;
            }
            let gzipped = blocks.finish().unwrap().finish().unwrap();
            assert_eq!(data, gzipped, "handed over in sizes {sizes:?}");
        }
    }

    /// The blob is named for its digest, where an OCI layout looks for it.
    #[test]
    fn the_blob_is_named_by_its_digest() {
        let dir = tempfile::tempdir().unwrap();
        let layer = build_layer(
            &LayerInput::files(LayerKind::Config, "/encore", vec![bytes("a", b"1", false)]),
            dir.path(),
        )
        .unwrap();
        assert_eq!(
            layer.path,
            dir.path()
                .join(layer.digest.strip_prefix("sha256:").unwrap())
        );
        let data = std::fs::read(&layer.path).unwrap();
        assert_eq!(
            layer.digest,
            format!("sha256:{}", hex::encode(Sha256::digest(&data)))
        );
        // Nothing else is left behind.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// A file whose size changes between the header and its contents fails
    /// the layer instead of making entries that no longer line up.
    #[test]
    fn a_file_that_changes_while_read_fails() {
        let mut buf = [0; 4];
        let mut longer = Exact::new(&b"abcdef"[..], 4);
        assert_eq!(longer.read(&mut buf).unwrap(), 4);
        assert!(longer.read(&mut buf).is_err());

        let mut shorter = Exact::new(&b"ab"[..], 4);
        assert_eq!(shorter.read(&mut buf).unwrap(), 2);
        assert!(shorter.read(&mut buf).is_err());

        let mut exact = Exact::new(&b"abcd"[..], 4);
        let mut all = Vec::new();
        exact.read_to_end(&mut all).unwrap();
        assert_eq!(all, b"abcd");
    }

    /// Through the tar builder, as a layer's files go: a file with more than
    /// its header says isn't cut short, and one with less isn't padded.
    #[test]
    fn a_file_that_changes_while_read_fails_its_entry() {
        let append = |data: &[u8]| {
            let mut builder = tar::Builder::new(Vec::new());
            let mut h = header(tar::EntryType::Regular, 0o644, 4);
            append_exact(&mut builder, &mut h, "app/f", data, 4)
        };
        assert!(append(b"abcdef").is_err(), "grown");
        assert!(append(b"ab").is_err(), "shrunk");
        append(b"abcd").unwrap();
    }
}
