//! Points `ENCORE_DEVDASH_TARBALL_PATH` at the dashboard frontend to embed:
//! the tarball named by `ENCORE_DEVDASH_TARBALL` (the webapp's
//! `apps/devdash` build, made with its `package` script), or an empty file
//! when it isn't set, so the CLI still builds without the frontend.
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=ENCORE_DEVDASH_TARBALL");

    let path = match std::env::var_os("ENCORE_DEVDASH_TARBALL") {
        Some(tarball) => {
            let tarball = PathBuf::from(tarball);
            // Build scripts run in the crate directory, so a relative path
            // resolves against it, not where cargo was invoked.
            let tarball = tarball.canonicalize().unwrap_or_else(|err| {
                panic!(
                    "ENCORE_DEVDASH_TARBALL={}: {err} (relative to {})",
                    tarball.display(),
                    env!("CARGO_MANIFEST_DIR")
                )
            });
            println!("cargo:rerun-if-changed={}", tarball.display());
            if let Err(err) = check(&tarball) {
                panic!("ENCORE_DEVDASH_TARBALL={}: {err}", tarball.display());
            }
            tarball
        }
        None => {
            let empty =
                PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("no-devdash.tar.gz");
            std::fs::write(&empty, []).unwrap();
            empty
        }
    };
    println!(
        "cargo:rustc-env=ENCORE_DEVDASH_TARBALL_PATH={}",
        path.display()
    );
}

/// The most a dashboard build may unpack to, about 4x today's 16 MB: the
/// daemon holds it all in memory, and unpacks only what this check passed.
const MAX_UNPACKED: u64 = 64 << 20;

/// Fails on a tarball the daemon couldn't serve: not a gzipped tar, no
/// `index.html`, or unpacking to more than [`MAX_UNPACKED`]. Better a failed
/// build than a dashboard that answers 500 or exhausts the daemon.
fn check(tarball: &Path) -> std::io::Result<()> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(File::open(tarball)?));
    let mut has_index = false;
    let mut unpacked = 0;
    // Reading every entry also checks the data after the headers.
    for entry in archive.entries()? {
        let mut entry = entry?;
        // As the daemon reads them: relative to the build's root, `./` or not.
        has_index |= {
            let path = entry.path_bytes();
            path.strip_prefix(b"./").unwrap_or(&path) == b"index.html"
        };
        // Reads at most one byte past the limit, however much is declared.
        let rest = MAX_UNPACKED + 1 - unpacked;
        unpacked += std::io::copy(&mut (&mut entry).take(rest), &mut std::io::sink())?;
        if unpacked > MAX_UNPACKED {
            return Err(std::io::Error::other(format!(
                "unpacks to more than {} MiB",
                MAX_UNPACKED >> 20
            )));
        }
    }
    if !has_index {
        return Err(std::io::Error::other(
            "not a dev dashboard build: no index.html",
        ));
    }
    Ok(())
}
