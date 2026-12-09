//! Checks the core makes before any request, so every provider and SDK
//! refuses the same arguments the same way.

use std::collections::BTreeMap;

use super::{
    BucketImpl, DeleteOptions, Error, StorageClass, UpdateAttrs, UpdateAttrsOptions, UploadOptions,
    UploadPreconditions,
};

/// GCS's limit on an object's custom metadata, keys and values together.
pub(super) const DEFAULT_METADATA_LIMIT: usize = 8 * 1024;

/// S3's limit on an object's custom metadata, which R2 is given too.
#[cfg_attr(not(feature = "aws"), allow(dead_code))]
pub(super) const S3_METADATA_LIMIT: usize = 2 * 1024;

pub(super) fn upload(bucket: &dyn BucketImpl, options: &UploadOptions) -> Result<(), Error> {
    header_value("content type", options.content_type.as_deref())?;
    header_value("cache control", options.cache_control.as_deref())?;
    header_value(
        "content disposition",
        options.content_disposition.as_deref(),
    )?;
    metadata(&options.metadata, bucket.metadata_limit())?;
    storage_class(bucket, options.storage_class)?;
    if let Some(pre) = &options.preconditions {
        preconditions(pre)?;
    }
    Ok(())
}

pub(super) fn update_attrs(
    bucket: &dyn BucketImpl,
    attrs: &UpdateAttrs,
    _options: &UpdateAttrsOptions,
) -> Result<(), Error> {
    header_value("content type", attrs.content_type.as_deref())?;
    header_value("cache control", attrs.cache_control.as_deref())?;
    header_value("content disposition", attrs.content_disposition.as_deref())?;
    if let Some(metadata_map) = &attrs.metadata {
        metadata(metadata_map, bucket.metadata_limit())?;
    }
    Ok(())
}

pub(super) fn delete(options: &DeleteOptions) -> Result<(), Error> {
    if options.if_match.is_some() && options.version.is_some() {
        return Err(Error::invalid(
            "delete accepts either a version or an if-match precondition, not both",
        ));
    }
    Ok(())
}

/// Content type, cache control and disposition travel as HTTP headers (on S3,
/// and in a GCS upload's multipart body), so they can't hold control
/// characters such as line breaks.
fn header_value(what: &str, value: Option<&str>) -> Result<(), Error> {
    if value.is_some_and(|v| v.bytes().any(|b| b.is_ascii_control())) {
        return Err(Error::invalid(format!(
            "{what} can't contain control characters"
        )));
    }
    Ok(())
}

fn preconditions(pre: &UploadPreconditions) -> Result<(), Error> {
    if pre.not_exists == Some(true) && pre.if_match.is_some() {
        return Err(Error::invalid(
            "not-exists and if-match preconditions cannot both be set",
        ));
    }
    Ok(())
}

fn storage_class(bucket: &dyn BucketImpl, class: Option<StorageClass>) -> Result<(), Error> {
    match class {
        None => Ok(()),
        Some(StorageClass::Auto) => Err(Error::invalid(
            "'auto' is a bucket-level storage class and cannot be set on individual objects",
        )),
        Some(_) if bucket.default_storage_class() == Some(StorageClass::Auto) => {
            Err(Error::invalid(format!(
                "bucket {} manages object storage classes automatically (auto) and does not allow per-object storage classes",
                bucket.name()
            )))
        }
        Some(_) => Ok(()),
    }
}

/// Checks custom metadata against the rules every provider accepts: keys
/// S3 won't change the case of, values S3 returns as given, and a total
/// within the provider's `limit`.
pub(super) fn metadata(metadata: &BTreeMap<String, String>, limit: usize) -> Result<(), Error> {
    let mut size = 0;
    for (key, value) in metadata {
        let mut chars = key.bytes();
        let valid_key = chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && chars
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-');
        if !valid_key {
            return Err(Error::invalid(format!(
                "metadata key {key:?} must match [a-z0-9][a-z0-9_-]*"
            )));
        }
        if !value.bytes().all(|c| (0x20..=0x7e).contains(&c)) {
            return Err(Error::invalid(format!(
                "metadata value for {key:?} must contain only printable ASCII characters"
            )));
        }
        size += key.len() + value.len();
    }
    if size > limit {
        return Err(Error::invalid(format!(
            "metadata is {} bytes, exceeding this bucket provider's limit of {} bytes",
            size, limit
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn metadata_keys_values_and_size() {
        assert!(metadata(&map(&[("owner", "42"), ("a-b_c9", "x y")]), 2048).is_ok());
        for key in ["Owner", "_x", "-x", "", "a.b", "a/b"] {
            assert!(
                matches!(
                    metadata(&map(&[(key, "v")]), 2048),
                    Err(Error::InvalidArgument(_))
                ),
                "{key:?}"
            );
        }
        assert!(metadata(&map(&[("k", "tab\there")]), 2048).is_err());
        assert!(metadata(&map(&[("k", "ünïcode")]), 2048).is_err());

        let big = "x".repeat(2047);
        assert!(metadata(&map(&[("k", &big)]), 2048).is_ok());
        assert!(metadata(&map(&[("kk", &big)]), 2048).is_err());
    }

    #[test]
    fn header_values_refuse_control_characters() {
        assert!(header_value("content type", Some("text/plain; charset=utf-8")).is_ok());
        assert!(header_value("content type", None).is_ok());
        for bad in ["text/plain\r\nX-Injected: 1", "a\nb", "a\tb", "a\u{7f}b"] {
            assert!(
                matches!(
                    header_value("content type", Some(bad)),
                    Err(Error::InvalidArgument(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn preconditions_conflict() {
        let both = UploadPreconditions {
            not_exists: Some(true),
            if_match: Some(super::super::Revision {
                etag: "e".into(),
                version: None,
            }),
        };
        assert!(preconditions(&both).is_err());
        assert!(preconditions(&UploadPreconditions::default()).is_ok());
    }

    #[test]
    fn delete_takes_version_or_if_match() {
        let both = DeleteOptions {
            version: Some("1".into()),
            if_match: Some(super::super::Revision {
                etag: "e".into(),
                version: None,
            }),
        };
        assert!(delete(&both).is_err());
        assert!(delete(&DeleteOptions::default()).is_ok());
    }
}
