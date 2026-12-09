use std::{fs, io::Read, path::Path};

use sha2::{Digest, Sha256};

/// Write a bare hex digest alongside the finished artifact, matching v1 releases.
pub(crate) fn write(artifact: &Path) -> std::io::Result<()> {
    let mut file = fs::File::open(artifact)?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    let mut sidecar = artifact.as_os_str().to_os_string();
    sidecar.push(".sha256");
    fs::write(sidecar, format!("{:x}", hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_known_digest_and_replaces_old_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let artifact = dir.path().join("package.tar.gz");
        let sidecar = dir.path().join("package.tar.gz.sha256");
        fs::write(&artifact, "abc").unwrap();
        write(&artifact).unwrap();
        assert_eq!(
            fs::read_to_string(&sidecar).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        fs::write(&artifact, "").unwrap();
        write(&artifact).unwrap();
        assert_eq!(
            fs::read_to_string(&sidecar).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
