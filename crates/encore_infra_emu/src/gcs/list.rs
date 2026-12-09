//! Bucket listing with prefix/delimiter/pagination (port of `walk.go` +
//! `handleGcsListBucket`).

use std::collections::HashMap;

use http::StatusCode;

use super::GcsEmu;
use super::error::Error;
use super::meta::BaseUrl;
use super::pagetoken::{decode_page_token, encode_page_token, encode_version_page_token};
use super::store::WalkEntry;
use super::types::Objects;
use super::wire::EmuResponse;

/// Handles `GET /storage/v1/b/{bucket}/o` (port of `handleGcsListBucket`);
/// with `versions=true`, the noncurrent versions are listed too.
pub(crate) async fn handle_list(
    emu: &GcsEmu,
    base: &BaseUrl,
    bucket: &str,
    params: &HashMap<String, String>,
) -> EmuResponse {
    let delimiter = params.get("delimiter").cloned().unwrap_or_default();
    let prefix = params.get("prefix").cloned().unwrap_or_default();
    let page_token = params.get("pageToken").cloned().unwrap_or_default();
    let versions = params.get("versions").is_some_and(|v| v == "true");

    let cursor = if page_token.is_empty() {
        None
    } else {
        match decode_page_token(&page_token) {
            Ok((name, generation)) => Some((name, generation.unwrap_or(LIVE))),
            Err(_) => {
                return EmuResponse::gapi_error(
                    StatusCode::BAD_REQUEST,
                    format!("invalid pageToken parameter (failed to decode) {page_token}"),
                );
            }
        }
    };

    let mut max_results: usize = 1000;
    if let Some(s) = params.get("maxResults").filter(|s| !s.is_empty()) {
        match s.parse::<i64>() {
            Ok(n) if n >= 1 => max_results = n as usize,
            _ => {
                return EmuResponse::gapi_error(
                    StatusCode::BAD_REQUEST,
                    format!("invalid maxResults parameter: {s}"),
                );
            }
        }
    }

    let listing = Listing {
        delimiter: &delimiter,
        cursor: cursor
            .as_ref()
            .map(|(name, generation)| (name.as_str(), *generation)),
        prefix: &prefix,
        max_results,
        versions,
    };
    make_bucket_list_results(emu, base, bucket, listing).await
}

/// Where a live generation sorts among an object's generations: last.
const LIVE: i64 = i64::MAX;

/// What a listing asks for.
struct Listing<'a> {
    delimiter: &'a str,
    /// The generation of a name the previous page ended with.
    cursor: Option<(&'a str, i64)>,
    prefix: &'a str,
    max_results: usize,
    versions: bool,
}

/// Where `entry` sorts in a listing.
fn position(entry: &WalkEntry) -> (&str, i64) {
    (entry.name.as_str(), entry.generation.unwrap_or(LIVE))
}

async fn make_bucket_list_results(
    emu: &GcsEmu,
    base: &BaseUrl,
    bucket: &str,
    listing: Listing<'_>,
) -> EmuResponse {
    let Listing {
        delimiter,
        cursor,
        prefix,
        max_results,
        versions,
    } = listing;
    // Our walk returns files only, lexically sorted — so the directory-pruning
    // branch in Go is unnecessary; results are identical.
    let entries = match emu.store.walk(bucket, versions).await {
        Ok(e) => e,
        Err(Error::NotExist) => {
            return EmuResponse::gapi_error(StatusCode::NOT_FOUND, format!("{bucket} not found"));
        }
        Err(e) => {
            return EmuResponse::gapi_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to iterate: {e}"),
            );
        }
    };

    let mut found = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();
    let mut more_results = false;
    // The last entry the page took in, as an object or into a prefix: where
    // the next page goes on from.
    let mut last: Option<(&str, i64)> = None;

    for entry in &entries {
        let filename = entry.name.as_str();

        // If we're beyond the prefix, we're completely done.
        if greater_than_prefix(filename, prefix) {
            break;
        }
        // Skip files <= cursor, or that don't match the prefix.
        if cursor.is_some_and(|cursor| position(entry) <= cursor) {
            continue;
        }
        if !filename.starts_with(prefix) {
            continue;
        }

        // The prefix the entry is rolled up into, if any. The entries under
        // one prefix sort together, so one under the last prefix taken is
        // part of it, and takes no more room on the page.
        let rolled_up = (!delimiter.is_empty())
            .then(|| filename[prefix.len()..].find(delimiter))
            .flatten()
            .map(|pos| &filename[..prefix.len() + pos + delimiter.len()]);
        if let Some(rolled_up) = rolled_up
            && prefixes.last().is_some_and(|p| p == rolled_up)
        {
            last = Some(position(entry));
            continue;
        }

        // A page ends only where an object or a prefix starts, so that the
        // next goes on after all of the last prefix's entries.
        if found.len() + prefixes.len() >= max_results {
            more_results = true;
            break;
        }
        last = Some(position(entry));
        match rolled_up {
            Some(rolled_up) => prefixes.push(rolled_up.to_string()),
            None => found.push(entry),
        }
    }

    // Resolve the found items.
    let mut items = Vec::new();
    for entry in found {
        match emu.store.read_meta(base, bucket, entry).await {
            Ok(Some(obj)) => items.push(obj),
            // Deleted since the walk.
            Ok(None) => {}
            Err(e) => {
                return EmuResponse::gapi_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed to read metadata of {bucket}/{}: {e}", entry.name),
                );
            }
        }
    }

    if let Err(e) = emu.describe_objects(bucket, items.iter_mut()).await {
        return EmuResponse::gapi_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to read the settings of bucket {bucket}: {e}"),
        );
    }

    let mut next_page_token = String::new();
    if let Some((name, generation)) = last.filter(|_| more_results) {
        next_page_token = if versions {
            encode_version_page_token(name, generation)
        } else {
            encode_page_token(name)
        };
    }

    EmuResponse::json(&Objects {
        kind: "storage#objects".to_string(),
        next_page_token,
        prefixes,
        items,
    })
}

/// True if `item` is strictly greater than anything that begins with `prefix`
/// (byte comparison, matching Go's string comparison).
fn greater_than_prefix(item: &str, prefix: &str) -> bool {
    let (ib, pb) = (item.as_bytes(), prefix.as_bytes());
    if ib.len() < pb.len() {
        ib > pb
    } else {
        &ib[..pb.len()] > pb
    }
}
