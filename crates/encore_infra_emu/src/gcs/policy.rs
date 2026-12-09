//! What a bucket's settings allow of a write or a delete: the storage classes
//! an object may have, the retention it may carry, and when retention keeps a
//! generation from being deleted or overwritten.

use chrono::{DateTime, Duration, Utc};

use super::GcsEmu;
use super::error::{Error, Result};
use super::lock::lock_name;
use super::store::rfc3339;
use super::types::{BucketSettings, Object, ObjectRetention};

/// The storage classes an object may be written with, warmest first.
const CLASSES: [&str; 4] = ["STANDARD", "NEARLINE", "COLDLINE", "ARCHIVE"];

/// How cold `class` is: its place in [`CLASSES`].
pub(crate) fn coldness(class: &str) -> Option<usize> {
    CLASSES.iter().position(|c| *c == class)
}

/// Refuses a class an object can't be written with.
pub(crate) fn check_class(class: &str) -> Result<()> {
    match coldness(class) {
        Some(_) => Ok(()),
        None => Err(Error::bad_request(format!(
            "invalid storage class {class:?}: expected one of {}",
            CLASSES.join(", ")
        ))),
    }
}

/// Readies `meta`, a generation about to be written to a bucket with
/// `settings`: it gets the bucket's class when it names none (the standard
/// one in an Autoclass bucket, whatever it names), and a class or a retention
/// the bucket can't hold is refused.
pub(crate) fn prepare_write(
    settings: &BucketSettings,
    meta: &mut Object,
    now: DateTime<Utc>,
) -> Result<()> {
    if settings.autoclass_enabled() {
        // Autoclass starts every object in the standard class.
        meta.storage_class = "STANDARD".to_string();
    } else if meta.storage_class.is_empty() {
        meta.storage_class = settings.default_class().to_string();
    } else {
        check_class(&meta.storage_class)?;
    }
    if let Some(retention) = &mut meta.retention {
        check_retention(settings, retention, now)?;
    }
    Ok(())
}

/// Refuses an object retention the bucket can't hold, or one that is not a
/// mode and a time to come; normalizes its time.
pub(crate) fn check_retention(
    settings: &BucketSettings,
    retention: &mut ObjectRetention,
    now: DateTime<Utc>,
) -> Result<()> {
    if !settings.object_retention_enabled() {
        return Err(Error::bad_request(
            "Object retention is not enabled for this bucket: it can't set a retention on an object",
        ));
    }
    if retention.mode.is_empty() {
        retention.mode = "Unlocked".to_string();
    }
    if !matches!(retention.mode.as_str(), "Unlocked" | "Locked") {
        return Err(Error::bad_request(format!(
            "invalid retention mode {:?}: expected Unlocked or Locked",
            retention.mode
        )));
    }
    let until = parse_time(&retention.retain_until_time).ok_or_else(|| {
        Error::bad_request(format!(
            "invalid retainUntilTime {:?}: expected an RFC 3339 time",
            retention.retain_until_time
        ))
    })?;
    if until <= now {
        return Err(Error::bad_request("retainUntilTime must be in the future"));
    }
    retention.retain_until_time = rfc3339(until);
    Ok(())
}

/// Checks a patch of an object's retention, from `old` to `new` (`None`:
/// removed). It may be extended; it may be shortened or removed only when it
/// is unlocked, and with `overrideUnlockedRetention`.
pub(crate) fn check_retention_change(
    settings: &BucketSettings,
    old: Option<&ObjectRetention>,
    new: Option<&mut ObjectRetention>,
    override_unlocked: bool,
    now: DateTime<Utc>,
) -> Result<()> {
    let new = match new {
        Some(new) => {
            check_retention(settings, new, now)?;
            Some(&*new)
        }
        None => None,
    };
    let Some(old) = old else { return Ok(()) };
    let locked = old.mode == "Locked";
    let reduced = match new {
        None => true,
        Some(new) => {
            let sooner = match (
                parse_time(&old.retain_until_time),
                parse_time(&new.retain_until_time),
            ) {
                (Some(old), Some(new)) => new < old,
                _ => false,
            };
            sooner || (locked && new.mode != "Locked")
        }
    };
    if !reduced {
        Ok(())
    } else if locked {
        Err(Error::bad_request(
            "a Locked object retention can only be extended",
        ))
    } else if !override_unlocked {
        Err(Error::bad_request(
            "shortening or removing an object's retention takes overrideUnlockedRetention=true",
        ))
    } else {
        Ok(())
    }
}

/// Refuses deleting or overwriting the generation `obj` of `bucket` while
/// the bucket's retention policy or its own retention keeps it.
pub(crate) fn check_removable(
    settings: &BucketSettings,
    bucket: &str,
    obj: &Object,
    now: DateTime<Utc>,
) -> Result<()> {
    match retained_until(settings, obj) {
        Some(until) if until > now => Err(Error::Retained(format!(
            "Object '{bucket}/{}' is subject to a retention policy or object retention and cannot be deleted or overwritten until {}",
            obj.name,
            rfc3339(until)
        ))),
        _ => Ok(()),
    }
}

/// Until when retention keeps the generation `obj`: the later of when the
/// bucket's retention policy lets it go and its own retain-until time.
pub fn retained_until(settings: &BucketSettings, obj: &Object) -> Option<DateTime<Utc>> {
    let by_policy = match settings.retention_period() {
        0 => None,
        period => policy_expiration(obj, period),
    };
    let by_object = obj
        .retention
        .as_ref()
        .and_then(|r| parse_time(&r.retain_until_time));
    by_policy.max(by_object)
}

/// When a retention policy of `period` seconds lets the generation `obj` go.
fn policy_expiration(obj: &Object, period: i64) -> Option<DateTime<Utc>> {
    written_at(obj)?.checked_add_signed(Duration::seconds(period))
}

/// Fills `obj`'s `retentionExpirationTime`, from the bucket's retention
/// policy.
pub(crate) fn describe(settings: &BucketSettings, obj: &mut Object) {
    obj.retention_expiration_time = match settings.retention_period() {
        0 => String::new(),
        period => policy_expiration(obj, period)
            .map(rfc3339)
            .unwrap_or_default(),
    };
}

impl GcsEmu {
    /// Runs `f` with `bucket`'s settings, holding the bucket's lock, so a
    /// change to its retention policy can't come between a check `f` makes
    /// and what it does. Taken inside an object's lock, never around one.
    pub(crate) async fn with_settings<T, F, Fut>(&self, bucket: &str, f: F) -> Result<T>
    where
        F: FnOnce(BucketSettings) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        self.locks
            .run(&lock_name(bucket, ""), || async move {
                let settings = self
                    .store
                    .bucket_settings(bucket)
                    .await?
                    .unwrap_or_default();
                f(settings).await
            })
            .await
    }

    /// Fills the `retentionExpirationTime` of `objs`, of `bucket`, as GCS
    /// does on every object resource it returns.
    pub(crate) async fn describe_objects<'a>(
        &self,
        bucket: &str,
        objs: impl IntoIterator<Item = &'a mut Object>,
    ) -> Result<()> {
        let settings = self
            .store
            .bucket_settings(bucket)
            .await?
            .unwrap_or_default();
        for obj in objs {
            describe(&settings, obj);
        }
        Ok(())
    }
}

/// When the generation `obj` was written.
pub(crate) fn written_at(obj: &Object) -> Option<DateTime<Utc>> {
    parse_time(&obj.time_created).or_else(|| parse_time(&obj.updated))
}

pub(crate) fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gcs::types::{ObjectRetentionConfig, RetentionPolicy};

    fn at(s: &str) -> DateTime<Utc> {
        parse_time(s).unwrap()
    }

    fn object(created: &str) -> Object {
        Object {
            name: "a".into(),
            time_created: created.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_retention_policy_keeps_a_generation_for_its_period() {
        let settings = BucketSettings {
            retention_policy: Some(RetentionPolicy {
                retention_period: 86400,
                ..Default::default()
            }),
            ..Default::default()
        };
        let obj = object("2026-01-01T00:00:00Z");
        let err = check_removable(&settings, "b", &obj, at("2026-01-01T12:00:00Z")).unwrap_err();
        assert_eq!(err.status(), http::StatusCode::FORBIDDEN);
        assert_eq!(err.reason(), "retentionPolicyNotMet");
        assert!(check_removable(&settings, "b", &obj, at("2026-01-02T00:00:01Z")).is_ok());
        // Without a policy, nothing keeps it.
        assert!(
            check_removable(
                &BucketSettings::default(),
                "b",
                &obj,
                at("2026-01-01T00:00:01Z")
            )
            .is_ok()
        );
    }

    #[test]
    fn an_object_retention_keeps_it_until_its_time() {
        let settings = BucketSettings {
            object_retention: Some(ObjectRetentionConfig::enabled()),
            ..Default::default()
        };
        let mut obj = object("2026-01-01T00:00:00Z");
        obj.retention = Some(ObjectRetention {
            mode: "Unlocked".into(),
            retain_until_time: "2026-02-01T00:00:00Z".into(),
        });
        assert!(check_removable(&settings, "b", &obj, at("2026-01-31T00:00:00Z")).is_err());
        assert!(check_removable(&settings, "b", &obj, at("2026-02-01T00:00:01Z")).is_ok());
    }

    #[test]
    fn a_write_gets_the_bucket_s_class_and_only_a_retention_it_allows() {
        let now = at("2026-01-01T00:00:00Z");
        let mut settings = BucketSettings {
            storage_class: "NEARLINE".into(),
            ..Default::default()
        };
        let mut meta = Object::default();
        prepare_write(&settings, &mut meta, now).unwrap();
        assert_eq!(meta.storage_class, "NEARLINE");

        let mut meta = Object {
            storage_class: "WARM".into(),
            ..Default::default()
        };
        assert_eq!(
            prepare_write(&settings, &mut meta, now)
                .unwrap_err()
                .status(),
            http::StatusCode::BAD_REQUEST
        );

        let retained = || Object {
            retention: Some(ObjectRetention {
                mode: "Unlocked".into(),
                retain_until_time: "2027-01-01T00:00:00Z".into(),
            }),
            ..Default::default()
        };
        let mut meta = retained();
        assert_eq!(
            prepare_write(&settings, &mut meta, now)
                .unwrap_err()
                .status(),
            http::StatusCode::BAD_REQUEST
        );
        settings.object_retention = Some(ObjectRetentionConfig::enabled());
        let mut meta = retained();
        prepare_write(&settings, &mut meta, now).unwrap();

        // Autoclass starts everything in the standard class.
        settings.autoclass = Some(crate::gcs::types::Autoclass {
            enabled: true,
            ..Default::default()
        });
        let mut meta = Object {
            storage_class: "COLDLINE".into(),
            ..Default::default()
        };
        prepare_write(&settings, &mut meta, now).unwrap();
        assert_eq!(meta.storage_class, "STANDARD");
    }

    #[test]
    fn a_retention_is_extended_freely_and_shortened_only_when_unlocked_and_overridden() {
        let now = at("2026-01-01T00:00:00Z");
        let settings = BucketSettings {
            object_retention: Some(ObjectRetentionConfig::enabled()),
            ..Default::default()
        };
        let retention = |mode: &str, until: &str| ObjectRetention {
            mode: mode.into(),
            retain_until_time: until.into(),
        };
        let old = retention("Unlocked", "2026-06-01T00:00:00Z");
        let mut later = retention("Unlocked", "2026-07-01T00:00:00Z");
        check_retention_change(&settings, Some(&old), Some(&mut later), false, now).unwrap();
        let mut sooner = retention("Unlocked", "2026-05-01T00:00:00Z");
        assert!(
            check_retention_change(&settings, Some(&old), Some(&mut sooner), false, now).is_err()
        );
        check_retention_change(&settings, Some(&old), Some(&mut sooner), true, now).unwrap();
        assert!(check_retention_change(&settings, Some(&old), None, false, now).is_err());
        check_retention_change(&settings, Some(&old), None, true, now).unwrap();

        let locked = retention("Locked", "2026-06-01T00:00:00Z");
        assert!(check_retention_change(&settings, Some(&locked), None, true, now).is_err());
    }
}
