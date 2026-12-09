//! The object storage tools: the objects in the app's local buckets, as the
//! API's `Objects` service has them.

use std::path::Path;

use base64::Engine as _;
use encore_daemon_api as v3;
use prost::bytes::Bytes;
use serde_json::{Map, Value, json};

use super::{Tools, flag, number, said, text};
use crate::daemon::api::workspace_at;

/// How much of an object `objects_read` shows when it is not told.
const READ_DEFAULT: u64 = 256 * 1024;
/// The most it shows, whatever it is told.
const READ_MAX: u64 = 4 * 1024 * 1024;
/// How many items a listing shows when it is not told.
const LIST_DEFAULT: u64 = 100;

impl Tools {
    /// The endpoint's checkout, as the API names it.
    pub(super) fn workspace_ref(&self) -> Result<buffa::MessageField<v3::WorkspaceRef>, String> {
        Ok(workspace_at(Path::new(&self.app_root()?)))
    }

    pub(super) async fn objects_buckets(&self) -> Result<String, String> {
        let listed = self
            .api
            .objects_list_buckets(v3::ListBucketsRequest {
                workspace: self.workspace_ref()?,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        if listed.buckets.is_empty() {
            return Ok("no buckets declared in this app\n".to_string());
        }
        let mut out = String::new();
        for bucket in &listed.buckets {
            out.push_str(&format!(
                "{}  {} object{} · {}{}{}",
                bucket.name,
                bucket.object_count,
                if bucket.object_count == 1 { "" } else { "s" },
                size(bucket.total_size),
                if bucket.public { " · public" } else { "" },
                if bucket.versioned {
                    " · versioned"
                } else {
                    ""
                },
            ));
            if !matches!(bucket.storage_class.as_str(), "" | "standard") {
                out.push_str(&format!(" · {}", bucket.storage_class));
            }
            if let Some(days) = bucket.retention_days {
                out.push_str(&format!(" · retained {days} days"));
            }
            if bucket.object_retention {
                out.push_str(" · object retention");
            }
            out.push('\n');
            for rule in &bucket.lifecycle {
                out.push_str(&format!("  rule: {}\n", rule_text(rule)));
            }
        }
        if listed.buckets.iter().any(|b| !b.lifecycle.is_empty()) {
            out.push_str("(lifecycle rules apply locally when the app's object storage starts, and then hourly)\n");
        }
        Ok(out)
    }

    pub(super) async fn objects_list(&self, args: &Map<String, Value>) -> Result<String, String> {
        let bucket = text(args, "bucket").ok_or("`bucket` is required")?;
        let listed = self
            .api
            .objects_list(v3::ListObjectsRequest {
                workspace: self.workspace_ref()?,
                bucket: bucket.clone(),
                prefix: text(args, "prefix").unwrap_or_default(),
                recursive: flag(args, "recursive").unwrap_or(false),
                page_size: number(args, "limit").unwrap_or(LIST_DEFAULT) as u32,
                page_token: text(args, "page_token").unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let mut out = String::new();
        for prefix in &listed.prefixes {
            out.push_str(&format!("{prefix}  (folder)\n"));
        }
        for object in &listed.objects {
            out.push_str(&object_line(object));
        }
        if out.is_empty() {
            out.push_str(&format!("no objects found in {bucket}\n"));
        }
        if !listed.next_page_token.is_empty() {
            out.push_str(&format!(
                "… more: pass page_token {:?}\n",
                listed.next_page_token
            ));
        }
        Ok(out)
    }

    pub(super) async fn objects_search(&self, args: &Map<String, Value>) -> Result<String, String> {
        let bucket = text(args, "bucket").ok_or("`bucket` is required")?;
        let query = text(args, "query").ok_or("`query` is required")?;
        let mode = match flag(args, "glob").unwrap_or(false) {
            true => v3::SearchMode::SEARCH_MODE_GLOB,
            false => v3::SearchMode::SEARCH_MODE_PREFIX,
        };
        let found = self
            .api
            .objects_search(v3::SearchObjectsRequest {
                workspace: self.workspace_ref()?,
                bucket: bucket.clone(),
                prefix: text(args, "prefix").unwrap_or_default(),
                query,
                mode: mode.into(),
                recursive: flag(args, "recursive").unwrap_or(false),
                page_size: number(args, "limit").unwrap_or(LIST_DEFAULT) as u32,
                page_token: text(args, "page_token").unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        if found.objects.is_empty() {
            return Ok("no matching objects found\n".to_string());
        }
        let mut out: String = found.objects.iter().map(object_line).collect();
        if !found.next_page_token.is_empty() {
            out.push_str(&format!(
                "… more: pass page_token {:?}\n",
                found.next_page_token
            ));
        }
        Ok(out)
    }

    pub(super) async fn objects_read(&self, args: &Map<String, Value>) -> Result<String, String> {
        let bucket = text(args, "bucket").ok_or("`bucket` is required")?;
        let key = text(args, "key").ok_or("`key` is required")?;
        let max = number(args, "max_bytes")
            .unwrap_or(READ_DEFAULT)
            .min(READ_MAX);
        let (attrs, contents) = self
            .api
            .objects_read(&self.workspace_ref()?, &bucket, &key, max)
            .await
            .map_err(said)?;
        let mut out = format!(
            "{} · {} · {}\nupdated {} · etag {}\n",
            attrs.key,
            size(attrs.size),
            match attrs.content_type.as_str() {
                "" => "no content type",
                content_type => content_type,
            },
            attrs.updated,
            attrs.etag,
        );
        out.push_str(&attrs_text(&attrs));
        if !attrs.public_url.is_empty() {
            out.push_str(&format!("public at {}\n", attrs.public_url));
        }
        let Some(contents) = contents else {
            out.push_str(&format!(
                "\n(too large to display: exceeds max_bytes of {max}; maximum allowed is {READ_MAX})\n"
            ));
            return Ok(out);
        };
        match as_text(&contents) {
            Some(text) => {
                out.push('\n');
                out.push_str(text);
                if !text.ends_with('\n') {
                    out.push('\n');
                }
            }
            None => out.push_str(&format!(
                "\nbase64:\n{}\n",
                base64::engine::general_purpose::STANDARD.encode(&contents)
            )),
        }
        Ok(out)
    }

    pub(super) async fn objects_write(&self, args: &Map<String, Value>) -> Result<String, String> {
        let bucket = text(args, "bucket").ok_or("`bucket` is required")?;
        let key = text(args, "key").ok_or("`key` is required")?;
        let (contents, default_type) = match (args.get("text"), text(args, "base64")) {
            (Some(Value::String(text)), None) => (Bytes::from(text.clone()), "text/plain"),
            (None, Some(encoded)) => (
                base64::engine::general_purpose::STANDARD
                    .decode(encoded.trim())
                    .map(Bytes::from)
                    .map_err(|err| format!("invalid `base64` value: {err}"))?,
                "application/octet-stream",
            ),
            _ => {
                return Err(
                    "provide contents using either `text` or `base64`, not both or neither"
                        .to_string(),
                );
            }
        };
        let content_type = text(args, "content_type").unwrap_or_else(|| default_type.to_string());
        let written = self
            .api
            .objects_write(
                &self.workspace_ref()?,
                &bucket,
                &key,
                contents,
                &content_type,
            )
            .await
            .map_err(said)?;
        Ok(format!(
            "wrote {}/{} · {} · {}\n",
            bucket,
            written.key,
            size(written.size),
            written.content_type
        ))
    }

    pub(super) async fn objects_delete(&self, args: &Map<String, Value>) -> Result<String, String> {
        let bucket = text(args, "bucket").ok_or("`bucket` is required")?;
        let keys: Vec<String> = match args.get("keys") {
            Some(Value::Array(keys)) => keys
                .iter()
                .filter_map(|key| key.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        let prefix = text(args, "prefix");
        if keys.is_empty() == prefix.is_none() {
            return Err(
                "specify either `keys` or `prefix` to delete, not both or neither".to_string(),
            );
        }
        let deleted = self
            .api
            .objects_delete(v3::DeleteObjectsRequest {
                workspace: self.workspace_ref()?,
                bucket,
                recursive: prefix.is_some(),
                prefix: prefix.unwrap_or_default(),
                keys,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        Ok(format!(
            "deleted {} object{}\n",
            deleted.deleted,
            if deleted.deleted == 1 { "" } else { "s" }
        ))
    }
}

/// One object, as a listing shows it.
fn object_line(object: &v3::ObjectAttrs) -> String {
    let mut line = format!(
        "{}  {}  {}  {}",
        object.key,
        size(object.size),
        match object.content_type.as_str() {
            "" => "-",
            content_type => content_type,
        },
        object.updated
    );
    if !object.public_url.is_empty() {
        line.push_str(&format!("  {}", object.public_url));
    }
    line.push('\n');
    line
}

/// A lifecycle rule as one line: "tmp/: delete after 1 day".
fn rule_text(rule: &v3::BucketLifecycleRule) -> String {
    let days = |n: u32| format!("{n} day{}", if n == 1 { "" } else { "s" });
    let mut actions = Vec::new();
    if let Some(n) = rule.move_to_infrequent_after_days {
        actions.push(format!("infrequent after {}", days(n)));
    }
    if let Some(n) = rule.move_to_cold_after_days {
        actions.push(format!("cold after {}", days(n)));
    }
    if let Some(n) = rule.delete_after_days {
        actions.push(format!("delete after {}", days(n)));
    }
    if let Some(n) = rule.delete_noncurrent_after_days {
        actions.push(format!("delete noncurrent versions after {}", days(n)));
    }
    if let Some(n) = rule.keep_noncurrent_versions {
        actions.push(format!(
            "keep the newest {n} noncurrent version{}",
            if n == 1 { "" } else { "s" }
        ));
    }
    match &rule.prefix {
        Some(prefix) => format!("{prefix}: {}", actions.join(", ")),
        None => format!("all objects: {}", actions.join(", ")),
    }
}

/// An object's attributes beyond its key, size, type and etag, one line
/// each; nothing for those it has none of.
fn attrs_text(attrs: &v3::ObjectAttrs) -> String {
    let mut out = String::new();
    if !matches!(attrs.storage_class.as_str(), "" | "standard") {
        out.push_str(&format!("class {}\n", attrs.storage_class));
    }
    if !attrs.cache_control.is_empty() {
        out.push_str(&format!("cache-control {}\n", attrs.cache_control));
    }
    if !attrs.content_disposition.is_empty() {
        out.push_str(&format!(
            "content-disposition {}\n",
            attrs.content_disposition
        ));
    }
    if !attrs.retain_until.is_empty() {
        out.push_str(&format!("retained until {}\n", attrs.retain_until));
    }
    let mut metadata: Vec<_> = attrs.metadata.iter().collect();
    metadata.sort();
    for (key, value) in metadata {
        out.push_str(&format!("metadata {key}: {value}\n"));
    }
    out
}

/// A byte count as people read one: "512 B", "3.4 KiB".
fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// `contents` as text, when they are: UTF-8 with no control characters but
/// line breaks and tabs. Valid UTF-8 may still be bytes that are not text.
fn as_text(contents: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(contents).ok()?;
    let binary = text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'));
    (!binary).then_some(text)
}

/// The object storage tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    let read_only = json!({ "readOnlyHint": true, "openWorldHint": false });
    let bucket = json!({ "type": "string", "description": "The bucket's Encore name." });
    let paging = |what: &str| {
        json!({
            "limit": { "type": "integer", "description": format!("How many {what} to show. Defaults to 100, at most 1000.") },
            "page_token": { "type": "string", "description": "Pagination token from the previous response." }
        })
    };
    let mut list_properties = json!({
        "bucket": bucket,
        "prefix": { "type": "string", "description": "Only include keys starting with this prefix. Folder prefixes end with \"/\"." },
        "recursive": { "type": "boolean", "description": "List all keys under the prefix recursively instead of only immediate objects and subfolders." }
    });
    let mut search_properties = json!({
        "bucket": bucket,
        "query": { "type": "string", "description": "Search pattern relative to `prefix`: a case-sensitive key prefix, or a Cloud Storage matchGlob pattern (such as \"**.png\") when `glob` is true." },
        "glob": { "type": "boolean", "description": "Treat `query` as a glob pattern instead of a key prefix." },
        "prefix": { "type": "string", "description": "Folder prefix to search within. Omit to search the entire bucket." },
        "recursive": { "type": "boolean", "description": "Search subfolders as well (prefix search only; globs control their own depth)." }
    });
    for properties in [&mut list_properties, &mut search_properties] {
        if let (Value::Object(properties), Value::Object(paging)) = (properties, paging("objects"))
        {
            properties.extend(paging);
        }
    }
    vec![
        json!({
            "name": "objects_buckets",
            "description": "List the app's object storage buckets, including local object count, \
                total size, public/versioned flags, storage class, retention, and lifecycle rules.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": read_only,
        }),
        json!({
            "name": "objects_list",
            "description": "List objects and subfolders in a local bucket, or all keys under a \
                prefix. Includes size, content type, last updated time, and public URL (when the \
                bucket is public and the app is running).",
            "inputSchema": { "type": "object", "properties": list_properties, "required": ["bucket"] },
            "annotations": read_only,
        }),
        json!({
            "name": "objects_search",
            "description": "Search objects in a local bucket by case-sensitive key prefix \
                (optionally recursive) or by glob pattern.",
            "inputSchema": { "type": "object", "properties": search_properties, "required": ["bucket", "query"] },
            "annotations": read_only,
        }),
        json!({
            "name": "objects_read",
            "description": "Read an object's metadata (storage class, cache control, content \
                disposition, custom metadata, retention) and contents from a local bucket. Binary \
                content is returned as base64.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket": bucket,
                    "key": { "type": "string", "description": "The object's key." },
                    "max_bytes": { "type": "integer", "description": "Maximum content size to include in bytes. Defaults to 256 KiB, max 4 MiB." }
                },
                "required": ["bucket", "key"]
            },
            "annotations": read_only,
        }),
        json!({
            "name": "objects_write",
            "description": "Write an object to a local bucket, overwriting any existing object at \
                the same key. Provide `text` for text or `base64` for binary content.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket": bucket,
                    "key": { "type": "string", "description": "The object's key." },
                    "text": { "type": "string", "description": "The contents, as text." },
                    "base64": { "type": "string", "description": "The contents, base64-encoded." },
                    "content_type": { "type": "string", "description": "Defaults to text/plain for `text`, application/octet-stream for `base64`." }
                },
                "required": ["bucket", "key"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "objects_delete",
            "description": "Delete objects from a local bucket by keys (up to 1000) or by prefix. \
                A folder key ending in \"/\" is deleted only when empty.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bucket": bucket,
                    "keys": { "type": "array", "items": { "type": "string" }, "description": "The keys to delete." },
                    "prefix": { "type": "string", "description": "Delete every object whose key starts with this." }
                },
                "required": ["bucket"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false },
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_reads_as_its_prefix_and_actions() {
        let rule = v3::BucketLifecycleRule {
            prefix: Some("logs/".into()),
            move_to_infrequent_after_days: Some(30),
            delete_after_days: Some(1),
            ..Default::default()
        };
        assert_eq!(
            rule_text(&rule),
            "logs/: infrequent after 30 days, delete after 1 day"
        );
        let rule = v3::BucketLifecycleRule {
            keep_noncurrent_versions: Some(5),
            ..Default::default()
        };
        assert_eq!(
            rule_text(&rule),
            "all objects: keep the newest 5 noncurrent versions"
        );
    }

    #[test]
    fn attributes_show_only_what_an_object_has() {
        assert_eq!(attrs_text(&v3::ObjectAttrs::default()), "");
        let attrs = v3::ObjectAttrs {
            storage_class: "cold".into(),
            cache_control: "no-store".into(),
            retain_until: "2030-01-01T00:00:00+00:00".into(),
            metadata: [("owner".to_string(), "42".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            attrs_text(&attrs),
            "class cold\ncache-control no-store\nretained until 2030-01-01T00:00:00+00:00\nmetadata owner: 42\n"
        );
    }

    #[test]
    fn bytes_are_text_only_when_they_read_as_text() {
        assert_eq!(as_text(b"# hello\r\n\tworld"), Some("# hello\r\n\tworld"));
        assert_eq!(as_text("ü".as_bytes()), Some("ü"));
        assert_eq!(as_text(&[0, 1, 2, 3, 4, 5]), None);
        assert_eq!(as_text(&[0xff, 0xfe]), None);
    }
}
