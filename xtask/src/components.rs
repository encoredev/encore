//! Packing release components: the parts of a release built with the CLI and
//! installed apart from it (`encore_lib::components`), each an archive per
//! platform.
//!
//! `cargo xtask dist` packs a target's runtimes, and `cargo xtask
//! pack-component` any directory (the image binaries). Each writes its
//! archives as `<output>/components/<name>/<platform>.tar.gz` and lists their
//! checksums in a fragment, `<output>/components/fragment-<label>.json`, in
//! the shape of the release manifest the CLI reads
//! (`encore_lib::components::ReleaseManifest`). A release merges the
//! fragments into that manifest (`.github/scripts/components.py release`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{BuildError, copy_dir_all, run};

/// What the CLI's installer checks an archive against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Artifact {
    pub(crate) sha256: String,
    pub(crate) size: u64,
}

/// A release manifest, or part of one: each component's archive for each
/// platform.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Fragment {
    /// The release's tag; empty in a fragment, which the merge sets.
    #[serde(default)]
    pub(crate) tag: String,
    pub(crate) components: BTreeMap<String, BTreeMap<String, Artifact>>,
}

/// The components packed for one platform, and where.
pub(crate) struct Packer {
    output: PathBuf,
    platform: String,
    fragment: Fragment,
}

impl Packer {
    pub(crate) fn new(output: &Path, platform: &str) -> Self {
        Packer {
            output: output.to_path_buf(),
            platform: platform.to_string(),
            fragment: Fragment::default(),
        }
    }

    /// Packs `dir`, which holds the component `name` as it is installed.
    pub(crate) fn pack(&mut self, name: &str, dir: &Path) -> Result<Artifact, BuildError> {
        let archive = self
            .output
            .join("components")
            .join(name)
            .join(format!("{}.tar.gz", self.platform));
        fs::create_dir_all(archive.parent().expect("an archive's path has a parent"))?;
        let artifact = pack_dir(dir, &archive)?;
        self.fragment
            .components
            .entry(name.to_string())
            .or_default()
            .insert(self.platform.clone(), artifact.clone());
        Ok(artifact)
    }

    /// Writes the fragment listing what was packed, labelled `label`.
    pub(crate) fn finish(self, label: &str) -> Result<PathBuf, BuildError> {
        let path = self
            .output
            .join("components")
            .join(format!("fragment-{label}.json"));
        fs::create_dir_all(path.parent().expect("has a parent"))?;
        fs::write(&path, serde_json::to_string_pretty(&self.fragment)?)?;
        Ok(path)
    }
}

/// Packs the files in `dir` into the gzipped tarball `archive`, the files at
/// its root, and returns its checksum and size.
pub(crate) fn pack_dir(dir: &Path, archive: &Path) -> Result<Artifact, BuildError> {
    run(Command::new("tar")
        // macOS's tar otherwise adds `._` files for extended attributes.
        .env("COPYFILE_DISABLE", "1")
        .arg("-czf")
        .arg(archive)
        .arg("-C")
        .arg(dir)
        .arg("."))?;
    let bytes = fs::read(archive)?;
    Ok(Artifact {
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        size: bytes.len() as u64,
    })
}

/// Installs `dir`, the component `name` at `version` for `platform`, into the
/// store at `store` as the CLI would have unpacked `artifact`: an
/// installation's own `components/`, which a CLI reads before its user's
/// store. What a distribution that has nothing published to download its
/// release components from (a development build) bundles them in.
pub(crate) fn bundle(
    store: &Path,
    name: &str,
    version: &str,
    platform: &str,
    dir: &Path,
    artifact: &Artifact,
) -> Result<(), BuildError> {
    let mut dest = store.to_path_buf();
    for segment in name.split('/') {
        dest.push(segment);
    }
    let dest = dest.join(version).join(platform);
    copy_dir_all(dir, &dest)?;
    let metadata = serde_json::json!({
        "name": name,
        "version": version,
        "platform": platform,
        "sha256": artifact.sha256,
        "size": artifact.size,
        "installed": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default(),
    });
    fs::write(
        dest.join(".component.json"),
        serde_json::to_string_pretty(&metadata)?,
    )?;
    Ok(())
}

/// Copies the files of `from` into `to`, leaving out the entries whose names
/// `exclude` lists, and any whose name ends with one that starts with `*`
/// (`*.sha256`).
pub(crate) fn copy_except(from: &Path, to: &Path, exclude: &[String]) -> Result<(), BuildError> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let excluded = exclude.iter().any(|e| match e.strip_prefix('*') {
            Some(suffix) => name.ends_with(suffix),
            None => *e == name,
        });
        if excluded {
            continue;
        }
        if entry.file_type()?.is_dir() {
            copy_dir_all(&entry.path(), &to.join(&name))?;
        } else {
            fs::copy(entry.path(), to.join(&name))?;
        }
    }
    Ok(())
}

/// `cargo xtask pack-component`: packs a directory as one release component.
#[derive(clap::Args)]
pub(crate) struct PackComponentArgs {
    /// The component's name ("image-bins").
    name: String,
    /// The platform it is for, as the store names it ("linux-amd64").
    #[arg(long)]
    platform: String,
    /// The directory holding it, as it is installed.
    #[arg(long)]
    dir: PathBuf,
    /// Entries of the directory to leave out ("runtimes", "*.sha256").
    #[arg(long)]
    exclude: Vec<String>,
    /// Where to write `components/`.
    #[arg(long, default_value = "dist")]
    output: PathBuf,
}

pub(crate) fn pack_component(args: &PackComponentArgs) -> Result<(), BuildError> {
    let staging = tempfile::tempdir()?;
    copy_except(&args.dir, staging.path(), &args.exclude)?;
    let mut packer = Packer::new(&args.output, &args.platform);
    let artifact = packer.pack(&args.name, staging.path())?;
    let fragment = packer.finish(&format!(
        "{}-{}",
        args.name.replace('/', "-"),
        args.platform
    ))?;
    eprintln!(
        "{} {} ({} bytes, sha256 {}), listed in {}",
        args.name,
        args.platform,
        artifact.size,
        artifact.sha256,
        fragment.display()
    );
    Ok(())
}

/// `cargo xtask stage-components`: builds the protoc plugin components and
/// installs them into a component store.
#[derive(clap::Args)]
pub(crate) struct StageComponentsArgs {
    /// The components to stage; all of `protoc-gen/go`, `protoc-gen/es` and
    /// `protoc-gen/py` by default.
    names: Vec<String>,
    /// The component store to install them into: by default
    /// `ENCORE_COMPONENTS_DIR`, else `target/components`, where the client
    /// generators' tests look for them.
    #[arg(long)]
    store: Option<PathBuf>,
}

/// The store staged components go to, and tests find them in, unless told
/// otherwise: `ENCORE_COMPONENTS_DIR`, else `target/components`.
fn default_store(repo: &Path) -> PathBuf {
    std::env::var_os("ENCORE_COMPONENTS_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.join("target").join("components"))
}

/// Runs `.github/scripts/components.py stage`, which needs Python 3.11 or
/// later (for `tomllib`): the first of `python3` and the versioned names that
/// is one.
pub(crate) fn stage_components(repo: &Path, args: &StageComponentsArgs) -> Result<(), BuildError> {
    let python = [
        "python3",
        "python3.14",
        "python3.13",
        "python3.12",
        "python3.11",
    ]
    .into_iter()
    .find(|p| {
        Command::new(p)
            .args(["-c", "import sys; sys.exit(sys.version_info < (3, 11))"])
            .status()
            .is_ok_and(|s| s.success())
    })
    .ok_or_else(|| {
        BuildError::Io(std::io::Error::other(
            "staging components needs Python 3.11 or later on PATH",
        ))
    })?;
    let store = args.store.clone().unwrap_or_else(|| default_store(repo));
    run(Command::new(python)
        .arg("-I")
        .arg(repo.join(".github/scripts/components.py"))
        .arg("stage")
        .args(&args.names)
        .arg("--store")
        .arg(store))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_component_is_packed_with_its_files_at_the_root_and_listed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("cp314t")).unwrap();
        fs::write(src.join("_encore_runtime.abi3.so"), "abi3").unwrap();
        fs::write(src.join("cp314t/_encore_runtime.so"), "ft").unwrap();
        let out = dir.path().join("out");

        let mut packer = Packer::new(&out, "darwin-arm64");
        let artifact = packer.pack("runtime/python", &src).unwrap();
        let fragment = packer.finish("darwin-arm64").unwrap();

        let archive = out.join("components/runtime/python/darwin-arm64.tar.gz");
        let bytes = fs::read(&archive).unwrap();
        assert_eq!(artifact.size, bytes.len() as u64);
        assert_eq!(artifact.sha256, format!("{:x}", Sha256::digest(&bytes)));

        let listed = Command::new("tar")
            .arg("-tzf")
            .arg(&archive)
            .output()
            .unwrap();
        let listed = String::from_utf8(listed.stdout).unwrap();
        let mut files: Vec<&str> = listed
            .lines()
            .map(|l| l.trim_start_matches("./"))
            .filter(|l| !l.is_empty() && !l.ends_with('/'))
            .collect();
        files.sort();
        assert_eq!(
            files,
            ["_encore_runtime.abi3.so", "cp314t/_encore_runtime.so"]
        );

        let fragment: Fragment =
            serde_json::from_str(&fs::read_to_string(fragment).unwrap()).unwrap();
        assert_eq!(
            fragment.components["runtime/python"]["darwin-arm64"],
            artifact
        );
    }

    #[test]
    fn a_bundled_component_is_laid_out_as_the_cli_installs_one() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("encore-runtime.node"), "node").unwrap();
        let store = dir.path().join("components");
        let artifact = Artifact {
            sha256: "ab".into(),
            size: 2,
        };
        bundle(&store, "runtime/ts", "dev", "linux-amd64", &src, &artifact).unwrap();
        let installed = store.join("runtime/ts/dev/linux-amd64");
        assert!(installed.join("encore-runtime.node").is_file());
        let metadata: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(installed.join(".component.json")).unwrap())
                .unwrap();
        assert_eq!(metadata["name"], "runtime/ts");
        assert_eq!(metadata["version"], "dev");
        assert_eq!(metadata["platform"], "linux-amd64");
        assert_eq!(metadata["sha256"], "ab");
    }

    #[test]
    fn excluded_entries_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("runtimes/js")).unwrap();
        fs::write(src.join("encore-supervisor"), "bin").unwrap();
        fs::write(src.join("encore-supervisor.sha256"), "x").unwrap();
        fs::write(src.join("runtimes/js/encore-runtime.node"), "node").unwrap();
        let to = dir.path().join("to");
        copy_except(&src, &to, &["runtimes".into(), "*.sha256".into()]).unwrap();
        let mut names: Vec<String> = fs::read_dir(&to)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["encore-supervisor"]);
    }
}
