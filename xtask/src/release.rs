//! Prepare local release metadata for the releaser workflow.

use std::{fs, path::Path, process::Command};

use clap::Args;
use semver::Version;
use toml_edit::DocumentMut;

use crate::{BuildError, log, run};

const MANIFEST: &str = "crates/encore_cli/Cargo.toml";
const CHANNEL: &str = "crates/encore_cli/RELEASE_CHANNEL";

#[derive(Debug, thiserror::Error)]
pub enum ReleaseError {
    #[error("commit or stash your changes before preparing a release")]
    DirtyWorkingTree,
    #[error("{branch} already exists; check it out and omit --new-branch")]
    BranchAlreadyExists { branch: String },
    #[error("check out {expected} first (current branch: {current})")]
    UnexpectedBranch { expected: String, current: String },
    #[error("--version must be a base version, such as 0.1.0 (got {0})")]
    NotBaseVersion(Version),
    #[error("a stable release has no prerelease number; omit --build-id")]
    StableBuildId,
    #[error("invalid CLI manifest: {0}")]
    InvalidManifest(#[source] toml_edit::TomlError),
    #[error("CLI manifest must contain a package version")]
    MissingPackageVersion,
    #[error("invalid CLI version: {0}")]
    InvalidVersion(#[source] semver::Error),
    #[error("requested version {requested} is lower than current CLI version {current}")]
    VersionDecreased {
        requested: Version,
        current: Version,
    },
    #[error("git {args} failed ({status}): {stderr}")]
    GitFailed {
        args: String,
        status: std::process::ExitStatus,
        stderr: String,
    },
}

#[derive(Args)]
pub struct PrepareReleaseArgs {
    /// Base version, without a channel, prerelease number, or build metadata.
    #[arg(long)]
    version: Version,
    /// Release channel. A stable release is the base version alone.
    #[arg(long, value_parser = ["alpha", "beta", "stable"])]
    channel: String,
    /// Prerelease number for the printed release command; not stored in release metadata.
    /// Not for a stable release.
    #[arg(long, value_parser = parse_build_id)]
    build_id: Option<String>,
    /// Create the release branch from local v2 (update v2 beforehand).
    #[arg(long)]
    new_branch: bool,
}

pub fn prepare_release(repo: &Path, args: &PrepareReleaseArgs) -> Result<(), BuildError> {
    let stable = args.channel == "stable";
    if stable && args.build_id.is_some() {
        return Err(ReleaseError::StableBuildId.into());
    }
    let branch = format!("release/{}.{}", args.version.major, args.version.minor);
    validate_checkout(repo, &branch, args.new_branch)?;
    let manifest = validate_version(repo, &args.version)?;

    if args.new_branch {
        create_release_branch(repo, &branch)?;
    }
    update_release_metadata(repo, args, manifest)?;
    commit_release_metadata(repo, args)?;
    let source_sha = git(repo, &["rev-parse", "HEAD"])?;

    let tag = if stable {
        format!("v{}", args.version)
    } else {
        format!(
            "v{}-{}.{}",
            args.version,
            args.channel,
            args.build_id.as_deref().unwrap_or("<number>")
        )
    };
    log(&format!("prepared {branch}"));
    if !stable && args.build_id.is_none() {
        println!("\nReplace <number> with your prerelease number in the commands below.");
    }
    println!(
        "\nReview the commit, then run:\n\n\
         git push origin {branch}\n\
         gh workflow run release-v2.yml --repo encoredev/releaser -f version='{tag}' -f source_sha='{source_sha}'"
    );
    Ok(())
}

fn parse_build_id(value: &str) -> Result<String, String> {
    if value.is_empty()
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return Err("expected a non-negative integer without leading zeros".into());
    }
    Ok(value.to_owned())
}

fn validate_checkout(repo: &Path, branch: &str, new_branch: bool) -> Result<(), BuildError> {
    if !git(repo, &["status", "--porcelain", "--untracked-files=all"])?.is_empty() {
        return Err(ReleaseError::DirtyWorkingTree.into());
    }
    let current = git(repo, &["branch", "--show-current"])?;
    if new_branch {
        if current != "v2" {
            return Err(ReleaseError::UnexpectedBranch {
                expected: "v2".into(),
                current,
            }
            .into());
        }
        if !git(repo, &["branch", "--list", branch])?.is_empty() {
            return Err(ReleaseError::BranchAlreadyExists {
                branch: branch.to_owned(),
            }
            .into());
        }
    } else if current != branch {
        return Err(ReleaseError::UnexpectedBranch {
            expected: branch.to_owned(),
            current,
        }
        .into());
    }
    Ok(())
}

fn validate_version(repo: &Path, version: &Version) -> Result<DocumentMut, BuildError> {
    if !version.pre.is_empty() || !version.build.is_empty() {
        return Err(ReleaseError::NotBaseVersion(version.clone()).into());
    }
    let manifest = fs::read_to_string(repo.join(MANIFEST))?
        .parse::<DocumentMut>()
        .map_err(ReleaseError::InvalidManifest)?;
    let current_version = manifest["package"]["version"]
        .as_str()
        .ok_or(ReleaseError::MissingPackageVersion)?
        .parse::<Version>()
        .map_err(ReleaseError::InvalidVersion)?;
    if version < &current_version {
        return Err(ReleaseError::VersionDecreased {
            requested: version.clone(),
            current: current_version,
        }
        .into());
    }
    Ok(manifest)
}

fn create_release_branch(repo: &Path, branch: &str) -> Result<(), BuildError> {
    run(Command::new("git")
        .current_dir(repo)
        .args(["switch", "-c", branch]))
}

fn update_release_metadata(
    repo: &Path,
    args: &PrepareReleaseArgs,
    mut manifest: DocumentMut,
) -> Result<(), BuildError> {
    let original = fs::read(repo.join(MANIFEST))?;
    let original_channel = fs::read(repo.join(CHANNEL))?;
    let version = args.version.to_string();
    let version_changed = manifest["package"]["version"].as_str() != Some(version.as_str());
    manifest["package"]["version"] = toml_edit::value(version);
    let original_lock = fs::read(repo.join("Cargo.lock"))?;

    // Only allow lockfile changes when bumping the CLI version. Otherwise validate
    // the existing lockfile, allowing Cargo to fetch dependencies missing locally.
    let refresh = (|| {
        fs::write(repo.join(MANIFEST), manifest.to_string())?;
        let mut metadata = Command::new("cargo");
        metadata
            .current_dir(repo)
            .args(["metadata", "--format-version=1"])
            .stdout(std::process::Stdio::null());
        if !version_changed {
            metadata.arg("--locked");
        }
        run(&mut metadata)?;
        fs::write(repo.join(CHANNEL), format!("{}\n", args.channel))?;
        Ok::<(), BuildError>(())
    })();
    if let Err(err) = refresh {
        fs::write(repo.join(MANIFEST), original)?;
        fs::write(repo.join("Cargo.lock"), original_lock)?;
        fs::write(repo.join(CHANNEL), original_channel)?;
        return Err(err);
    }
    Ok(())
}

fn commit_release_metadata(repo: &Path, args: &PrepareReleaseArgs) -> Result<(), BuildError> {
    if git(repo, &["diff", "--name-only"])?.is_empty() {
        log("release metadata already matches; no commit needed");
    } else {
        run(Command::new("git").current_dir(repo).args([
            "add",
            "--",
            MANIFEST,
            "Cargo.lock",
            CHANNEL,
        ]))?;
        run(Command::new("git").current_dir(repo).args([
            "commit",
            "-m",
            &format!("Prepare {} {} release", args.version, args.channel),
        ]))?;
    }
    Ok(())
}

fn git(repo: &Path, args: &[&str]) -> Result<String, BuildError> {
    let output = Command::new("git").current_dir(repo).args(args).output()?;
    if !output.status.success() {
        return Err(ReleaseError::GitFailed {
            args: args.join(" "),
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        }
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        fs::create_dir_all(repo.join("crates/encore_cli/src")).unwrap();
        fs::write(
            repo.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/encore_cli\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        fs::write(
            repo.join(MANIFEST),
            "[package]\nname = \"encore-cli\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(repo.join("crates/encore_cli/src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(repo.join(CHANNEL), "dev\n").unwrap();
        run(Command::new("cargo")
            .current_dir(repo)
            .args(["generate-lockfile", "--offline"]))
        .unwrap();
        git(repo, &["init", "-b", "v2"]).unwrap();
        git(repo, &["config", "user.name", "Release test"]).unwrap();
        git(repo, &["config", "user.email", "release@example.invalid"]).unwrap();
        git(repo, &["config", "commit.gpgsign", "false"]).unwrap();
        git(repo, &["add", "."]).unwrap();
        git(repo, &["commit", "-m", "Initial"]).unwrap();
        temp
    }

    fn args(new_branch: bool) -> PrepareReleaseArgs {
        PrepareReleaseArgs {
            version: Version::new(0, 2, 0),
            channel: "beta".into(),
            build_id: None,
            new_branch,
        }
    }

    #[test]
    fn prepares_branch_and_lockfile_and_repeated_release_is_noop() {
        let temp = fixture();
        let repo = temp.path();
        let v2 = git(repo, &["rev-parse", "v2"]).unwrap();
        prepare_release(repo, &args(true)).unwrap();
        assert_eq!(
            git(repo, &["branch", "--show-current"]).unwrap(),
            "release/0.2"
        );
        assert_eq!(git(repo, &["rev-parse", "v2"]).unwrap(), v2);
        assert_eq!(fs::read_to_string(repo.join(CHANNEL)).unwrap(), "beta\n");
        assert!(
            fs::read_to_string(repo.join("Cargo.lock"))
                .unwrap()
                .contains("version = \"0.2.0\"")
        );
        assert!(git(repo, &["status", "--porcelain"]).unwrap().is_empty());
        let head = git(repo, &["rev-parse", "HEAD"]).unwrap();
        prepare_release(repo, &args(false)).unwrap();
        assert_eq!(git(repo, &["rev-parse", "HEAD"]).unwrap(), head);
        git(repo, &["switch", "v2"]).unwrap();
        assert!(prepare_release(repo, &args(true)).is_err());
        assert_eq!(git(repo, &["rev-parse", "release/0.2"]).unwrap(), head);
    }

    #[test]
    fn unchanged_version_rejects_stale_lockfile_and_restores_metadata() {
        let temp = fixture();
        let repo = temp.path();
        prepare_release(repo, &args(true)).unwrap();
        let lock_path = repo.join("Cargo.lock");
        let stale_lock = fs::read_to_string(&lock_path)
            .unwrap()
            .replace("version = \"0.2.0\"", "version = \"0.1.0\"");
        fs::write(&lock_path, &stale_lock).unwrap();
        git(repo, &["add", "Cargo.lock"]).unwrap();
        git(repo, &["commit", "-m", "Stale lockfile after rebase"]).unwrap();
        let head = git(repo, &["rev-parse", "HEAD"]).unwrap();
        let manifest = fs::read(repo.join(MANIFEST)).unwrap();
        let mut request = args(false);
        request.channel = "alpha".into();

        assert!(prepare_release(repo, &request).is_err());
        assert_eq!(fs::read(repo.join(MANIFEST)).unwrap(), manifest);
        assert_eq!(fs::read_to_string(lock_path).unwrap(), stale_lock);
        assert_eq!(fs::read_to_string(repo.join(CHANNEL)).unwrap(), "beta\n");
        assert_eq!(git(repo, &["rev-parse", "HEAD"]).unwrap(), head);
        assert!(git(repo, &["status", "--porcelain"]).unwrap().is_empty());
    }

    #[test]
    fn prepares_stable_release_without_prerelease_number() {
        let temp = fixture();
        let repo = temp.path();
        let mut request = args(true);
        request.channel = "stable".into();
        request.build_id = Some("1".into());
        let head = git(repo, &["rev-parse", "HEAD"]).unwrap();
        assert!(matches!(
            prepare_release(repo, &request),
            Err(BuildError::Release(ReleaseError::StableBuildId))
        ));
        assert_eq!(git(repo, &["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(git(repo, &["branch", "--show-current"]).unwrap(), "v2");

        request.build_id = None;
        prepare_release(repo, &request).unwrap();
        assert_eq!(
            git(repo, &["branch", "--show-current"]).unwrap(),
            "release/0.2"
        );
        assert_eq!(fs::read_to_string(repo.join(CHANNEL)).unwrap(), "stable\n");
        assert!(git(repo, &["status", "--porcelain"]).unwrap().is_empty());
    }

    #[test]
    fn rejects_downgrade_without_changing_checkout() {
        let temp = fixture();
        let repo = temp.path();
        let mut request = args(true);
        request.version = Version::new(0, 0, 9);
        let head = git(repo, &["rev-parse", "HEAD"]).unwrap();
        let err = prepare_release(repo, &request).unwrap_err();
        assert!(
            matches!(err, BuildError::Release(ReleaseError::VersionDecreased { requested, current })
            if requested == Version::new(0, 0, 9) && current == Version::new(0, 1, 0))
        );
        assert_eq!(git(repo, &["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(git(repo, &["branch", "--show-current"]).unwrap(), "v2");
        assert!(
            git(repo, &["branch", "--list", "release/0.0"])
                .unwrap()
                .is_empty()
        );
        assert!(git(repo, &["status", "--porcelain"]).unwrap().is_empty());
    }

    #[test]
    fn rejects_wrong_branch_dirty_checkout_and_prerelease_version() {
        let temp = fixture();
        let repo = temp.path();
        assert!(matches!(
            prepare_release(repo, &args(false)),
            Err(BuildError::Release(ReleaseError::UnexpectedBranch { .. }))
        ));
        let mut invalid = args(true);
        invalid.version = "0.2.0-beta.1".parse().unwrap();
        assert!(matches!(
            prepare_release(repo, &invalid),
            Err(BuildError::Release(ReleaseError::NotBaseVersion(_)))
        ));
        fs::write(repo.join("untracked"), "work").unwrap();
        assert!(matches!(
            prepare_release(repo, &args(true)),
            Err(BuildError::Release(ReleaseError::DirtyWorkingTree))
        ));
        assert_eq!(git(repo, &["branch", "--show-current"]).unwrap(), "v2");
        assert_eq!(fs::read_to_string(repo.join(CHANNEL)).unwrap(), "dev\n");
    }
}
