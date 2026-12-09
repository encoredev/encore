//! The dashboard frontend embedded in the binary: the gzipped tarball of the
//! webapp's `apps/devdash` build that `build.rs` points at, unpacked into
//! memory the first time it is served.

use std::collections::HashMap;
use std::io::Read;

use axum::body::Bytes;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::sync::OnceCell;

/// Empty when the binary was built without `ENCORE_DEVDASH_TARBALL`.
static TARBALL: &[u8] = include_bytes!(env!("ENCORE_DEVDASH_TARBALL_PATH"));

/// The frontend's files by path (`index.html`, `assets/index-<hash>.js`, ...).
type Files = HashMap<String, Bytes>;

/// Whether this binary was built with a dashboard frontend.
pub fn is_embedded() -> bool {
    !TARBALL.is_empty()
}

/// The embedded frontend's files, unpacked on first use.
///
/// Unpacking decompresses the whole tarball, so it runs on a blocking thread
/// rather than holding up one of the runtime's workers; requests arriving
/// meanwhile wait for it.
async fn files() -> Result<&'static Files, &'static str> {
    static FILES: OnceCell<Result<Files, String>> = OnceCell::const_new();
    FILES
        .get_or_init(|| async {
            match tokio::task::spawn_blocking(|| unpack(TARBALL)).await {
                Ok(Ok(files)) => Ok(files),
                Ok(Err(err)) => Err(format!("unpack embedded dev dashboard: {err}")),
                Err(err) => Err(format!("unpack embedded dev dashboard: {err}")),
            }
        })
        .await
        .as_ref()
        .map_err(String::as_str)
}

fn unpack(tarball: &[u8]) -> std::io::Result<Files> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tarball));
    let mut files = HashMap::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        // Entries are relative to the build's root, as `./index.html`.
        let path = String::from_utf8_lossy(&entry.path_bytes())
            .trim_start_matches("./")
            .to_string();
        let mut data = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut data)?;
        files.insert(path, Bytes::from(data));
    }
    Ok(files)
}

/// Serves the embedded frontend.
pub async fn serve(req: Request) -> Response {
    match files().await {
        Ok(files) => respond(files, &req),
        Err(err) => {
            tracing::error!("{err}");
            (StatusCode::INTERNAL_SERVER_ERROR, err).into_response()
        }
    }
}

/// A file by its path, and `index.html` for any other path, which is a page
/// of the single-page app.
fn respond(files: &Files, req: &Request) -> Response {
    // Anything else is a call to an API the daemon doesn't serve, which a
    // Connect client reads from a 404 as `unimplemented`.
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return StatusCode::NOT_FOUND.into_response();
    }

    let path = req.uri().path().trim_start_matches('/');
    let (path, data) = match files.get_key_value(path) {
        Some((path, data)) => (path.as_str(), data),
        // A missing asset is missing, not a page.
        None if path.starts_with("assets/") => return StatusCode::NOT_FOUND.into_response(),
        None => match files.get_key_value("index.html") {
            Some((path, data)) => (path.as_str(), data),
            None => return StatusCode::NOT_FOUND.into_response(),
        },
    };

    let content_type = mime_guess::from_path(path).first_or_octet_stream();
    let cache_control = if is_content_hashed(path) {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    (
        [
            (header::CONTENT_TYPE, content_type.as_ref()),
            (header::CACHE_CONTROL, cache_control),
        ],
        data.clone(),
    )
        .into_response()
}

/// Whether `path` names a file whose name changes with its contents, so it can
/// be cached for good: one Vite wrote into `assets/`, named
/// `<name>-<8-character hash>.<ext>` (e.g. `index-6txoq32-.css`). Files Vite
/// copies from `public/` keep their own names, in `assets/` too.
fn is_content_hashed(path: &str) -> bool {
    let Some(name) = path
        .strip_prefix("assets/")
        .filter(|name| !name.contains('/'))
    else {
        return false;
    };
    let stem = name
        .rsplit_once('.')
        .map_or(name, |(stem, _)| stem)
        .as_bytes();
    stem.len() > 9
        && stem[stem.len() - 9] == b'-'
        && stem[stem.len() - 8..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use tower::ServiceExt;

    use super::*;

    /// A tarball laid out like the `package` script's: entries under `./`.
    fn tarball(files: &[(&str, &str)]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for (path, contents) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, format!("./{path}"), contents.as_bytes())
                .unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    /// The router as `frontend()` mounts the embedded frontend, serving these
    /// files.
    fn router(files: &[(&str, &str)]) -> axum::Router {
        let files = Arc::new(unpack(&tarball(files)).unwrap());
        axum::Router::new().fallback(move |req: Request| {
            let files = files.clone();
            async move { respond(&files, &req) }
        })
    }

    async fn request(router: &axum::Router, method: Method, path: &str) -> Response {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        router.clone().oneshot(req).await.unwrap()
    }

    async fn body(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn header(resp: &Response, name: header::HeaderName) -> &str {
        resp.headers()[name].to_str().unwrap()
    }

    fn dashboard() -> axum::Router {
        router(&[
            ("index.html", "<html>dashboard</html>"),
            ("assets/index-Ab12Cd34.js", "console.log(1)"),
            // A hash can end in `-`.
            ("assets/index-6txoq32-.css", "body {}"),
            // Copied from public/, so named as it was there.
            ("assets/config.js", "window.config = {}"),
            ("assets/img/logo.svg", "<svg/>"),
        ])
    }

    #[tokio::test]
    async fn serves_a_file_by_path() {
        let resp = request(&dashboard(), Method::GET, "/assets/index-Ab12Cd34.js").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(header(&resp, header::CONTENT_TYPE), "text/javascript");
        assert_eq!(body(resp).await, "console.log(1)");
    }

    #[tokio::test]
    async fn serves_index_html_for_pages() {
        for path in ["/", "/my-app/requests"] {
            let resp = request(&dashboard(), Method::GET, path).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(header(&resp, header::CONTENT_TYPE), "text/html", "{path}");
            assert_eq!(body(resp).await, "<html>dashboard</html>", "{path}");
        }
    }

    #[tokio::test]
    async fn missing_asset_is_not_found() {
        let resp = request(&dashboard(), Method::GET, "/assets/index-gone.js").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn caches_only_content_hashed_assets_for_good() {
        let cases = [
            (
                "/assets/index-Ab12Cd34.js",
                "public, max-age=31536000, immutable",
            ),
            (
                "/assets/index-6txoq32-.css",
                "public, max-age=31536000, immutable",
            ),
            ("/assets/config.js", "no-cache"),
            ("/assets/img/logo.svg", "no-cache"),
            ("/", "no-cache"),
        ];
        for (path, want) in cases {
            let resp = request(&dashboard(), Method::GET, path).await;
            assert_eq!(header(&resp, header::CACHE_CONTROL), want, "{path}");
        }
    }

    #[tokio::test]
    async fn other_methods_are_not_found() {
        let resp = request(
            &dashboard(),
            Method::POST,
            "/encore.devdash.v1.DashService/ListApps",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}
