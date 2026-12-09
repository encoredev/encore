use std::{fs::File, io::Read, path::Path};

pub(crate) const MAX_FILE: u64 = 1 << 20;

pub(crate) fn read_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|_| "file: cannot open".to_owned())?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "file: cannot read".to_owned())?;
    if bytes.len() as u64 > MAX_FILE {
        return Err("file: exceeds 1 MiB".into());
    }
    Ok(bytes)
}
