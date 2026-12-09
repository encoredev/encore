//! Server-side GCS JSON API shapes (`storage#object`, `storage#bucket`, ...).
//!
//! The Go emulator reuses `google.golang.org/api/storage/v1`; we define the
//! subset of fields the emulator reads or writes. The generated Google API
//! types tag their `int64`/`uint64` fields with `,string`, so `generation`,
//! `metageneration` and `size` are serialized as JSON **strings** on the wire
//! (and omitted when zero). The [`gapi_i64`]/[`gapi_u64`] serde helpers
//! reproduce that exactly so the real `gcloud-storage` client stays
//! compatible.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// `storage#object` metadata.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Object {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub self_link: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bucket: String,

    #[serde(default, skip_serializing_if = "is_zero_i64", with = "gapi_i64")]
    pub generation: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64", with = "gapi_i64")]
    pub metageneration: i64,

    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub time_created: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated: String,
    /// When this generation stopped being the live one (overwritten or
    /// deleted in a bucket that keeps versions); empty while it is live.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub time_deleted: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub storage_class: String,

    #[serde(default, with = "gapi_u64")]
    pub size: u64,

    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub md5_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub media_link: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content_encoding: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content_disposition: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content_language: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cache_control: String,

    #[serde(default, skip_serializing_if = "is_zero_i64", with = "gapi_i64")]
    pub component_count: i64,

    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub etag: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub crc32c: String,

    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, String>,

    /// When the storage class was last set: by the write, or since by a
    /// lifecycle transition.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub time_storage_class_updated: String,

    /// The object's own retention, in a bucket with object retention enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention: Option<ObjectRetention>,

    /// When the bucket's retention policy stops keeping this object; computed,
    /// never stored.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub retention_expiration_time: String,
}

/// An object's `retention`: it cannot be deleted or overwritten before
/// `retainUntilTime`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectRetention {
    /// `Unlocked` (can be shortened with `overrideUnlockedRetention`) or
    /// `Locked` (can only be extended).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
    /// RFC 3339.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub retain_until_time: String,
}

/// `storage#bucket` metadata.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bucket {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub self_link: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub storage_class: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versioning: Option<Versioning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<Lifecycle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_policy: Option<RetentionPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_retention: Option<ObjectRetentionConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autoclass: Option<Autoclass>,
}

/// A bucket's `lifecycle`: what is done to objects as they age.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lifecycle {
    #[serde(default)]
    pub rule: Vec<LifecycleRule>,
}

/// One lifecycle rule: its action is taken on an object (a generation) that
/// meets every one of its conditions.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleRule {
    #[serde(default)]
    pub action: LifecycleAction,
    #[serde(default)]
    pub condition: LifecycleCondition,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleAction {
    /// `Delete` or `SetStorageClass`.
    #[serde(rename = "type", default)]
    pub kind: String,
    /// The class `SetStorageClass` moves an object to.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub storage_class: String,
}

/// A rule's conditions. Unset ones hold for every object.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleCondition {
    /// Days since the generation was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age: Option<i64>,
    /// Whether the generation is the live one (`true`) or a noncurrent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_live: Option<bool>,
    /// Days since the generation stopped being the live one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days_since_noncurrent_time: Option<i64>,
    /// How many generations of the object, the live one among them, are
    /// newer than this one, at least.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_newer_versions: Option<i64>,
    /// The object's name starts with one of these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches_prefix: Vec<String>,
    /// The generation's class is one of these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches_storage_class: Vec<String>,
}

/// A bucket's `retentionPolicy`: every object is kept, and cannot be deleted
/// or overwritten, until it is `retentionPeriod` seconds old.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionPolicy {
    #[serde(default, with = "gapi_i64")]
    pub retention_period: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub effective_time: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_locked: bool,
}

/// A bucket's `objectRetention`: whether its objects may carry a retention
/// of their own (`mode: "Enabled"`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectRetentionConfig {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
}

impl ObjectRetentionConfig {
    pub fn enabled() -> Self {
        ObjectRetentionConfig {
            mode: "Enabled".to_string(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.mode == "Enabled"
    }
}

/// A bucket's `autoclass`: whether the provider picks each object's class by
/// how it is read. Locally only recorded: nothing moves.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Autoclass {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub terminal_storage_class: String,
}

/// A bucket's settings, as a store keeps them: what `storage#bucket` says of
/// the bucket beyond its name.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BucketSettings {
    /// Whether an object that is overwritten or deleted is kept, as a
    /// noncurrent version; `None` until set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versioning: Option<bool>,
    /// The class an object written without one gets; `STANDARD` when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub storage_class: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<Lifecycle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_policy: Option<RetentionPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_retention: Option<ObjectRetentionConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autoclass: Option<Autoclass>,
}

impl BucketSettings {
    pub fn keeps_versions(&self) -> bool {
        self.versioning == Some(true)
    }

    /// Whether objects may carry a retention of their own.
    pub fn object_retention_enabled(&self) -> bool {
        self.object_retention
            .as_ref()
            .is_some_and(ObjectRetentionConfig::is_enabled)
    }

    pub fn autoclass_enabled(&self) -> bool {
        self.autoclass.as_ref().is_some_and(|a| a.enabled)
    }

    /// The retention policy's period, in seconds; 0 for none.
    pub fn retention_period(&self) -> i64 {
        self.retention_policy
            .as_ref()
            .map_or(0, |p| p.retention_period.max(0))
    }

    /// The lifecycle rules, in order.
    pub fn rules(&self) -> &[LifecycleRule] {
        self.lifecycle.as_ref().map_or(&[], |l| &l.rule)
    }

    /// The class an object written without one gets.
    pub fn default_class(&self) -> &str {
        match self.storage_class.as_str() {
            "" => "STANDARD",
            class => class,
        }
    }

    /// Fills `bucket`'s settings fields from these.
    pub(crate) fn describe(&self, bucket: &mut Bucket) {
        bucket.storage_class = self.default_class().to_string();
        bucket.versioning = self.versioning.map(|enabled| Versioning { enabled });
        bucket.lifecycle = self.lifecycle.clone().filter(|l| !l.rule.is_empty());
        bucket.retention_policy = self
            .retention_policy
            .clone()
            .filter(|p| p.retention_period > 0);
        bucket.object_retention = self.object_retention.clone();
        bucket.autoclass = self.autoclass.clone();
    }
}

/// A bucket's `versioning` setting: whether an object that is overwritten or
/// deleted is kept, as a noncurrent version.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Versioning {
    #[serde(default)]
    pub enabled: bool,
}

/// `storage#objects` list response.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Objects {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub next_page_token: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefixes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Object>,
}

/// `storage#rewriteResponse` (copy) response.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewriteResponse {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, with = "gapi_i64")]
    pub total_bytes_rewritten: i64,
    #[serde(default, with = "gapi_i64")]
    pub object_size: i64,
    pub done: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rewrite_token: String,
    pub resource: Object,
}

/// `storage#composeRequest` body.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeRequest {
    #[serde(default)]
    pub source_objects: Vec<SourceObject>,
    #[serde(default)]
    pub destination: Object,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceObject {
    #[serde(default)]
    pub name: String,
    /// The generation to compose from; the live one when zero.
    #[serde(default, skip_serializing_if = "is_zero_i64", with = "gapi_i64")]
    pub generation: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_preconditions: Option<ObjectPreconditions>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectPreconditions {
    #[serde(default, skip_serializing_if = "is_zero_i64", with = "gapi_i64")]
    pub if_generation_match: i64,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// Serde for `int64` fields that GCS encodes as JSON strings. Serializes as a
/// string; deserializes from either a string or a JSON number (clients send
/// strings; some inputs may use numbers).
pub(crate) mod gapi_i64 {
    use serde::de::{self, Visitor};
    use serde::{Deserializer, Serializer};
    use std::fmt;

    pub fn serialize<S: Serializer>(v: &i64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&v.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = i64;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an i64 encoded as a string or number")
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<i64, E> {
                if s.is_empty() {
                    return Ok(0);
                }
                s.parse().map_err(de::Error::custom)
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<i64, E> {
                Ok(v)
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<i64, E> {
                Ok(v as i64)
            }
        }
        d.deserialize_any(V)
    }
}

/// Serde for `uint64` fields that GCS encodes as JSON strings.
pub(crate) mod gapi_u64 {
    use serde::de::{self, Visitor};
    use serde::{Deserializer, Serializer};
    use std::fmt;

    pub fn serialize<S: Serializer>(v: &u64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&v.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = u64;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a u64 encoded as a string or number")
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<u64, E> {
                if s.is_empty() {
                    return Ok(0);
                }
                s.parse().map_err(de::Error::custom)
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<u64, E> {
                Ok(v as u64)
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<u64, E> {
                Ok(v)
            }
        }
        d.deserialize_any(V)
    }
}
