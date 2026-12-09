//! GCS URL parsing (port of `parse.go`).
//!
//! The path is matched **after** percent-decoding, mirroring Go's `url.URL.Path`
//! (which is decoded). Object names may contain `/`, so the object capture is
//! greedy — never use structured path extractors for the bucket/object.

use std::sync::OnceLock;

use regex::Regex;

/// A parsed GCS url.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcsParams {
    pub bucket: String,
    pub object: String,
    pub is_public: bool,
}

struct Patterns {
    object: Regex,
    object2: Regex,
    bucket: Regex,
    storage: Regex,
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        // "/storage/v1/b/my-bucket/o/file" (file) or ".../o" (bucket)
        object: Regex::new(r"/storage/v1/b/([^/]+)/o(?:/(.+))?").unwrap(),
        // "//b/my-bucket/o/file" or "/b/my-bucket/o"
        object2: Regex::new(r"/b/([^/]+)/o(?:/(.+))?").unwrap(),
        // "/storage/v1/b/my-bucket" or "/storage/v1/b"
        bucket: Regex::new(r"/storage/v1/b(?:/([^/]+))?").unwrap(),
        // "/my-bucket/file" (public download)
        storage: Regex::new(r"/([^/]+)/(.+)").unwrap(),
    })
}

/// Parses a (already percent-decoded) GCS request path. Returns `None` if it
/// matches none of the known shapes.
pub fn parse_gcs_url(path: &str) -> Option<GcsParams> {
    let p = patterns();
    if let Some(g) = parse_with(&p.object, path) {
        return Some(g);
    }
    if let Some(g) = parse_with(&p.bucket, path) {
        return Some(g);
    }
    if let Some(g) = parse_with(&p.object2, path) {
        return Some(g);
    }
    if let Some(mut g) = parse_with(&p.storage, path) {
        g.is_public = true;
        return Some(g);
    }
    None
}

fn parse_with(re: &Regex, path: &str) -> Option<GcsParams> {
    // Go uses FindStringSubmatch, which finds the leftmost match anywhere in
    // the string (the patterns are not anchored).
    let caps = re.captures(path)?;
    let mut g = GcsParams::default();
    if let Some(m) = caps.get(1) {
        g.bucket = m.as_str().to_string();
    }
    if let Some(m) = caps.get(2) {
        g.object = m.as_str().to_string();
    }
    Some(g)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(path: &str) -> GcsParams {
        parse_gcs_url(path).unwrap_or_else(|| panic!("no match for {path}"))
    }

    #[test]
    fn parses_object_path() {
        let g = parse("/storage/v1/b/mybucket/o/file.txt");
        assert_eq!(g.bucket, "mybucket");
        assert_eq!(g.object, "file.txt");
        assert!(!g.is_public);
    }

    #[test]
    fn parses_object_with_slashes() {
        let g = parse("/storage/v1/b/mybucket/o/dir/sub/file.txt");
        assert_eq!(g.bucket, "mybucket");
        assert_eq!(g.object, "dir/sub/file.txt");
    }

    #[test]
    fn parses_list_and_bucket_paths() {
        let g = parse("/storage/v1/b/mybucket/o");
        assert_eq!(g.bucket, "mybucket");
        assert_eq!(g.object, "");

        let g = parse("/storage/v1/b/mybucket");
        assert_eq!(g.bucket, "mybucket");
        assert_eq!(g.object, "");

        let g = parse("/storage/v1/b");
        assert_eq!(g.bucket, "");
        assert_eq!(g.object, "");
    }

    #[test]
    fn parses_public_path() {
        let g = parse("/mybucket/path/to/file.txt");
        assert_eq!(g.bucket, "mybucket");
        assert_eq!(g.object, "path/to/file.txt");
        assert!(g.is_public);
    }

    #[test]
    fn matches_embedded_upload_prefix() {
        // The client posts uploads to /upload/storage/v1/...; the unanchored
        // regex still finds the embedded storage path.
        let g = parse("/upload/storage/v1/b/mybucket/o");
        assert_eq!(g.bucket, "mybucket");
        assert_eq!(g.object, "");
    }
}
