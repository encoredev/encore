//! Only public Markdown goes on disk. A fixed number of slots bounds cache
//! growth. The stored page key makes collisions a miss, never a wrong hit.
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use sha2::{Digest, Sha256};

const TTL: Duration = Duration::from_secs(300);
pub(super) const MAX_BYTES: usize = 1024 * 1024;

fn slot(root: &Path, key: &str) -> PathBuf {
    let n = Sha256::digest(key.as_bytes())[0] % 64;
    root.join(format!("{n:02x}"))
}

fn read(root: &Path, key: &str) -> Option<String> {
    let file = std::fs::File::open(slot(root, key)).ok()?;
    let age = file.metadata().ok()?.modified().ok()?.elapsed().ok()?;
    if age >= TTL {
        return None;
    }
    let mut entry = String::new();
    file.take((MAX_BYTES + key.len() + 2) as u64)
        .read_to_string(&mut entry)
        .ok()?;
    let (page, body) = entry.split_once('\n')?;
    (page == key && !body.is_empty() && body.len() <= MAX_BYTES).then(|| body.to_owned())
}

fn write(root: &Path, key: &str, body: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(root)?;
    let mut temp = tempfile::NamedTempFile::new_in(root)?;
    writeln!(temp, "{key}")?;
    temp.write_all(body.as_bytes())?;
    temp.persist(slot(root, key))?;
    Ok(())
}

pub(super) async fn public_page(page: &str) -> Result<String, String> {
    let dir = encore_lib::paths::cache_dir().map(|dir| dir.join("docs/v2"));
    if let Some(root) = dir.clone() {
        let key = page.to_owned();
        if let Ok(Some(markdown)) = tokio::task::spawn_blocking(move || read(&root, &key)).await {
            return Ok(markdown);
        }
    }
    let url = reqwest::Url::parse(&format!("https://encore.dev/docs/{page}.md"))
        .map_err(|e| e.to_string())?;
    let markdown = super::fetch(url, page).await?;
    if let Some(root) = dir {
        let key = page.to_owned();
        let body = markdown.clone();
        let _ = tokio::task::spawn_blocking(move || write(&root, &key, &body)).await;
    }
    Ok(markdown)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checks_key_expiration_and_size() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let key = "py/primitives/pubsub";
        let path = slot(dir, key);
        assert!(read(dir, key).is_none());
        write(dir, key, "# Test").unwrap();
        assert_eq!(read(dir, key).as_deref(), Some("# Test"));
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - TTL)
            .unwrap();
        assert!(read(dir, key).is_none());
        std::fs::write(&path, "other\nwrong page").unwrap();
        assert!(read(dir, key).is_none());
        write(dir, key, &"x".repeat(MAX_BYTES + 1)).unwrap();
        assert!(read(dir, key).is_none());
    }
}
