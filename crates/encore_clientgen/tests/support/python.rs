//! Checking generated Python with the host's `python3`: writing the files
//! out, and compiling them, which a snapshot cannot do.

// Each test crate uses its own part.
#![allow(dead_code)]

use std::path::Path;
use std::process::Command;

use encore_clientgen::GeneratedFile;

/// Writes `files` under `dir`, at the paths they name.
pub fn write(dir: &Path, files: &[GeneratedFile]) {
    for f in files {
        let path = dir.join(&f.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &f.contents).unwrap();
    }
}

/// Compiles `files` with `python3 -m compileall`, failing on a syntax error.
/// Skipped, with a note, where there is no `python3`.
pub fn compile(files: &[GeneratedFile]) {
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("skipping the compile check: no python3 on PATH");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), files);
    let out = Command::new("python3")
        .args(["-m", "compileall", "-q"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "generated Python does not compile:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
