//! `encore cargo-build`: cargo build, into a binary of its own.
//!
//! `encore run` builds a Rust service with this and runs the copy it makes,
//! as it runs the binary `go build -o` writes for a Go service, rather than
//! cargo's executable in the target directory. A rebuild coming up beside
//! the running build then never has to replace the file that build runs,
//! which Windows refuses, so the rebuild failed and the old build went on
//! serving.
//!
//! It runs `cargo build --message-format=json-render-diagnostics` with the
//! arguments it is given, so cargo's progress and diagnostics are on stderr
//! as they are for `cargo build`, finds the binary in cargo's artifact
//! messages on stdout, and copies it to `--out`. It exits as cargo did, or
//! fails if there is no binary to copy.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context;

use crate::daemon::rust::BuiltBinary;

/// What `encore cargo-build` was asked for.
#[derive(Debug, Clone)]
pub(crate) struct CargoBuildArgs {
    /// Where the binary is copied to.
    pub out: PathBuf,
    /// The `[[bin]]` to build, as `cargo build --bin`; `None` builds the
    /// package's binaries and copies the one `cargo run` would run.
    pub bin: Option<String>,
    /// The rest of the arguments to `cargo build`.
    pub args: Vec<String>,
}

/// Builds and copies the binary, returning the code to exit with: cargo's
/// when it fails. `Err` when it built, but there is no binary to copy or the
/// copy fails.
pub(crate) fn run(args: &CargoBuildArgs) -> anyhow::Result<i32> {
    let mut command = Command::new("cargo");
    command.args(["build", "--message-format=json-render-diagnostics"]);
    if let Some(bin) = &args.bin {
        command.args(["--bin", bin]);
    }
    command.args(&args.args);
    let (status, built) = encore_os::process::wait_foreground_reading(command, |stdout| {
        // Read to the end, whatever a line holds, so cargo never blocks on
        // a full pipe.
        let mut out = BufReader::new(stdout);
        let (mut built, mut line) = (Vec::new(), Vec::new());
        while out.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            built.extend(BuiltBinary::from_message(&String::from_utf8_lossy(&line)));
            line.clear();
        }
        built
    })
    .context("running cargo build")?;
    if !status.success() {
        return Ok(crate::exit_code(status));
    }
    let exe = pick(&built, args.bin.as_deref(), || {
        crate::daemon::rust::default_run(Path::new("."))
    })?;
    copy(exe, &args.out)?;
    Ok(0)
}

/// The executable of the binary `bin` among those cargo `built`, or without
/// one, of the binary `cargo run` runs: the only one, else the package's
/// `default_run`.
fn pick<'a>(
    built: &'a [BuiltBinary],
    bin: Option<&str>,
    default_run: impl FnOnce() -> Option<String>,
) -> anyhow::Result<&'a Path> {
    let named = |name: &str| {
        built
            .iter()
            .find(|b| b.name == name)
            .map(|b| b.executable.as_path())
            .with_context(|| format!("cargo did not build binary `{name}`"))
    };
    if let Some(bin) = bin {
        return named(bin);
    }
    match built {
        [] => anyhow::bail!("cargo did not build any binary"),
        [only] => Ok(&only.executable),
        many => match default_run() {
            Some(name) => named(&name),
            None => {
                let names: Vec<&str> = many.iter().map(|b| b.name.as_str()).collect();
                anyhow::bail!(
                    "package has multiple binaries ({}) and no `default-run` in \
                     Cargo.toml to select one",
                    names.join(", ")
                )
            }
        },
    }
}

/// Copies `exe` to `out`. A copy, not a link: on Windows a link would be the
/// same file, which cargo could then not replace while it runs.
fn copy(exe: &Path, out: &Path) -> anyhow::Result<()> {
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::copy(exe, out)
        .with_context(|| format!("copying {} to {}", exe.display(), out.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn built(names: &[&str]) -> Vec<BuiltBinary> {
        names
            .iter()
            .map(|name| BuiltBinary {
                name: name.to_string(),
                executable: PathBuf::from(format!("/target/debug/{name}")),
                manifest_path: PathBuf::from("/Cargo.toml"),
            })
            .collect()
    }

    #[test]
    fn a_named_bin_is_the_one_copied() {
        let built = built(&["svc", "indexer"]);
        assert_eq!(
            pick(&built, Some("indexer"), || None).unwrap(),
            Path::new("/target/debug/indexer")
        );
        let err = pick(&built, Some("mailer"), || None).unwrap_err();
        assert_eq!(err.to_string(), "cargo did not build binary `mailer`");
    }

    #[test]
    fn without_a_bin_the_one_cargo_run_runs_is_copied() {
        assert_eq!(
            pick(&built(&["svc"]), None, || None).unwrap(),
            Path::new("/target/debug/svc")
        );
        let several = built(&["svc", "indexer"]);
        assert_eq!(
            pick(&several, None, || Some("svc".to_string())).unwrap(),
            Path::new("/target/debug/svc")
        );
        let err = pick(&several, None, || None).unwrap_err();
        assert!(
            err.to_string().contains("multiple binaries (svc, indexer)"),
            "{err}"
        );
        assert!(pick(&[], None, || None).is_err());
    }

    #[test]
    fn the_binary_is_copied_where_it_is_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("svc");
        std::fs::write(&exe, "binary").unwrap();
        let out = dir.path().join("run").join("service-3");
        copy(&exe, &out).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "binary");
        // A copy, which a rebuild can replace the original under.
        std::fs::write(&exe, "rebuilt").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "binary");
    }
}
