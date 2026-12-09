//! A bucket's lifecycle rules, applied: the sweep that deletes what is due
//! and moves what is due to a colder class, as Cloud Storage does about once
//! a day. Locally a sweep runs when the emulator starts and then on a timer
//! (see [`Options::lifecycle_sweep`](super::Options::lifecycle_sweep)).

use chrono::{DateTime, Utc};

use super::GcsEmu;
use super::error::{Error, Result};
use super::lock::lock_name;
use super::meta::BaseUrl;
use super::policy;
use super::store::rfc3339;
use super::types::{BucketSettings, LifecycleRule, Object};

const DAY_SECONDS: i64 = 24 * 60 * 60;

/// What a sweep did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SweepReport {
    /// Generations deleted, or live objects made noncurrent in a bucket that
    /// keeps versions.
    pub deleted: usize,
    /// Generations moved to a colder class.
    pub moved: usize,
}

impl std::ops::AddAssign for SweepReport {
    fn add_assign(&mut self, other: Self) {
        self.deleted += other.deleted;
        self.moved += other.moved;
    }
}

/// Refuses lifecycle rules Cloud Storage refuses: an action that is neither
/// `Delete` nor `SetStorageClass` to a class, a rule without a condition, and
/// `SetStorageClass` in an Autoclass bucket.
pub(crate) fn check_rules(settings: &BucketSettings) -> Result<()> {
    for rule in settings.rules() {
        match rule.action.kind.as_str() {
            "Delete" => {}
            "SetStorageClass" => {
                if settings.autoclass_enabled() {
                    return Err(Error::bad_request(
                        "a bucket with Autoclass enabled can't have SetStorageClass lifecycle rules",
                    ));
                }
                policy::check_class(&rule.action.storage_class)?;
            }
            other => {
                return Err(Error::bad_request(format!(
                    "invalid lifecycle action {other:?}: expected Delete or SetStorageClass"
                )));
            }
        }
        let c = &rule.condition;
        // A negative threshold would match every generation and delete or move
        // them all at the next sweep.
        if [c.age, c.days_since_noncurrent_time, c.num_newer_versions]
            .iter()
            .any(|n| n.is_some_and(|n| n < 0))
        {
            return Err(Error::bad_request(
                "lifecycle numeric conditions must not be negative",
            ));
        }
        let conditions = [
            c.age.is_some(),
            c.is_live.is_some(),
            c.days_since_noncurrent_time.is_some(),
            c.num_newer_versions.is_some(),
            !c.matches_prefix.is_empty(),
            !c.matches_storage_class.is_empty(),
        ];
        if !conditions.contains(&true) {
            return Err(Error::bad_request("a lifecycle rule needs a condition"));
        }
    }
    Ok(())
}

/// What a sweep does to one generation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    Delete,
    SetStorageClass(String),
}

/// One generation of an object, as a sweep sees it.
struct Version {
    meta: Object,
    live: bool,
    /// How many of the object's generations are newer.
    newer: i64,
}

/// Whole days from `from` to `now`.
fn days_since(from: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Option<i64> {
    Some((now - from?).num_seconds().max(0) / DAY_SECONDS)
}

/// Whether `rule`'s conditions all hold for `version` of `name`.
fn matches(rule: &LifecycleRule, name: &str, version: &Version, now: DateTime<Utc>) -> bool {
    let c = &rule.condition;
    if c.is_live.is_some_and(|live| live != version.live) {
        return false;
    }
    if let Some(age) = c.age
        && !days_since(policy::written_at(&version.meta), now).is_some_and(|days| days >= age)
    {
        return false;
    }
    if let Some(days) = c.days_since_noncurrent_time {
        let noncurrent = (!version.live)
            .then(|| policy::parse_time(&version.meta.time_deleted))
            .flatten();
        if !days_since(noncurrent, now).is_some_and(|since| since >= days) {
            return false;
        }
    }
    if c.num_newer_versions.is_some_and(|n| version.newer < n) {
        return false;
    }
    if !c.matches_prefix.is_empty() && !c.matches_prefix.iter().any(|p| name.starts_with(p)) {
        return false;
    }
    c.matches_storage_class.is_empty()
        || c.matches_storage_class
            .contains(&version.meta.storage_class)
}

/// What the rules do to `version`, if anything. A deletion wins over a
/// transition, and the coldest transition over the others. A transition only
/// goes colder, and none happens in an Autoclass bucket; a deletion waits
/// for retention.
fn decide(
    settings: &BucketSettings,
    bucket: &str,
    name: &str,
    version: &Version,
    now: DateTime<Utc>,
) -> Option<Action> {
    let matching: Vec<&LifecycleRule> = settings
        .rules()
        .iter()
        .filter(|rule| matches(rule, name, version, now))
        .collect();
    if matching.iter().any(|r| r.action.kind == "Delete") {
        let removable = policy::check_removable(settings, bucket, &version.meta, now).is_ok();
        return removable.then_some(Action::Delete);
    }
    if settings.autoclass_enabled() {
        return None;
    }
    let current = policy::coldness(&version.meta.storage_class).unwrap_or(0);
    matching
        .iter()
        .filter(|r| r.action.kind == "SetStorageClass")
        .filter_map(|r| {
            let class = &r.action.storage_class;
            policy::coldness(class)
                .filter(|c| *c > current)
                .map(|c| (c, class))
        })
        .max_by_key(|(coldness, _)| *coldness)
        .map(|(_, class)| Action::SetStorageClass(class.clone()))
}

impl GcsEmu {
    /// Applies the lifecycle rules of every bucket that has any, as of `now`.
    pub async fn sweep_lifecycle(&self, now: DateTime<Utc>) -> Result<SweepReport> {
        let mut report = SweepReport::default();
        for bucket in self.store.list_buckets().await? {
            // One bucket that can't be swept leaves the others to be.
            match self.sweep_bucket(&bucket, now).await {
                Ok(swept) => report += swept,
                Err(e) => {
                    tracing::warn!(%bucket, error = %e, "could not apply the bucket's lifecycle rules")
                }
            }
        }
        Ok(report)
    }

    /// Applies `bucket`'s lifecycle rules, as of `now`: deletes the
    /// generations that are due (a live one in a bucket that keeps versions
    /// becomes noncurrent) and moves those due to a colder class.
    pub async fn sweep_bucket(&self, bucket: &str, now: DateTime<Utc>) -> Result<SweepReport> {
        let mut report = SweepReport::default();
        let Some(settings) = self.store.bucket_settings(bucket).await? else {
            return Ok(report);
        };
        if settings.rules().is_empty() {
            return Ok(report);
        }
        let entries = match self.store.walk(bucket, true).await {
            Ok(entries) => entries,
            Err(Error::NotExist) => return Ok(report),
            Err(e) => return Err(e),
        };

        // A name's generations come together, oldest first and the live one
        // last.
        let mut start = 0;
        while start < entries.len() {
            let name = &entries[start].name;
            let end = start
                + entries[start..]
                    .iter()
                    .take_while(|e| &e.name == name)
                    .count();
            let mut versions = Vec::new();
            for (i, entry) in entries[start..end].iter().rev().enumerate() {
                let Some(meta) = self
                    .store
                    .read_meta(&BaseUrl::none(), bucket, entry)
                    .await?
                else {
                    continue;
                };
                versions.push(Version {
                    meta,
                    live: entry.generation.is_none(),
                    newer: i as i64,
                });
            }
            for version in &versions {
                let Some(action) = decide(&settings, bucket, name, version, now) else {
                    continue;
                };
                let deletes = action == Action::Delete;
                if self.apply(bucket, name, version, action, now).await? {
                    match deletes {
                        true => report.deleted += 1,
                        false => report.moved += 1,
                    }
                }
            }
            start = end;
        }
        Ok(report)
    }

    /// Takes `action` on `version` of `bucket/name`, if it is still as the
    /// sweep saw it; returns whether it was.
    async fn apply(
        &self,
        bucket: &str,
        name: &str,
        version: &Version,
        action: Action,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let generation = version.meta.generation;
        let live = version.live;
        self.locks
            .run(&lock_name(bucket, name), || async {
                let current = self
                    .store
                    .get_meta(&BaseUrl::none(), bucket, name, None)
                    .await?;
                let is_live = current.as_ref().is_some_and(|c| c.generation == generation);
                if is_live != live {
                    return Ok(false);
                }
                let Some(mut meta) = self
                    .store
                    .get_meta(&BaseUrl::none(), bucket, name, Some(generation))
                    .await?
                else {
                    return Ok(false);
                };
                match action {
                    // Retention set since the sweep read the object, on it or
                    // on the bucket, keeps it.
                    Action::Delete => {
                        self.with_settings(bucket, |settings| async move {
                            if policy::check_removable(&settings, bucket, &meta, now).is_err() {
                                return Ok(false);
                            }
                            let target = if live { None } else { Some(generation) };
                            match self.store.delete(bucket, name, target).await {
                                Ok(()) => Ok(true),
                                Err(Error::NotExist) => Ok(false),
                                Err(e) => Err(e),
                            }
                        })
                        .await
                    }
                    Action::SetStorageClass(class) => {
                        meta.storage_class = class;
                        meta.time_storage_class_updated = rfc3339(now);
                        // A changed class is a metadata change: a conditional
                        // request made against the old metadata must fail.
                        let metageneration = meta.metageneration + 1;
                        self.store
                            .update_meta(bucket, name, Some(generation), &mut meta, metageneration)
                            .await?;
                        Ok(true)
                    }
                }
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gcs::types::RetentionPolicy;
    use crate::gcs::{Options, Server};

    /// Retention set after the sweep read an object, and before it acts on
    /// it, keeps the object.
    #[tokio::test]
    async fn retention_set_after_the_sweep_read_keeps_the_object() {
        let server = Server::start(Options::default()).await.unwrap();
        let ep = server.endpoint();
        server.emu().init_bucket("b").await.unwrap();
        let resp = reqwest::Client::new()
            .post(format!("{ep}/upload/storage/v1/b/b/o"))
            .query(&[("uploadType", "media"), ("name", "a")])
            .body("x")
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());

        let store = server.emu().store().clone();
        let meta = store
            .get_meta(&BaseUrl::none(), "b", "a", None)
            .await
            .unwrap()
            .unwrap();
        let seen = Version {
            meta,
            live: true,
            newer: 0,
        };
        store
            .set_bucket_settings(
                "b",
                BucketSettings {
                    retention_policy: Some(RetentionPolicy {
                        retention_period: 3600,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let applied = server
            .emu()
            .apply("b", "a", &seen, Action::Delete, Utc::now())
            .await
            .unwrap();
        assert!(!applied);
        assert!(
            store
                .get_meta(&BaseUrl::none(), "b", "a", None)
                .await
                .unwrap()
                .is_some()
        );
        server.shutdown().await;
    }

    /// A retention policy added to the bucket while the sweep is about to
    /// delete keeps the object: the sweep reads the bucket's settings under
    /// the bucket's lock, which the policy's change holds.
    #[tokio::test]
    async fn a_bucket_policy_changing_as_the_sweep_deletes_keeps_the_object() {
        use crate::gcs::lock::lock_name;

        let server = Server::start(Options::default()).await.unwrap();
        let ep = server.endpoint();
        server.emu().init_bucket("b").await.unwrap();
        let resp = reqwest::Client::new()
            .post(format!("{ep}/upload/storage/v1/b/b/o"))
            .query(&[("uploadType", "media"), ("name", "a")])
            .body("x")
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        let emu = server.emu().clone();
        let store = emu.store().clone();
        let meta = store
            .get_meta(&BaseUrl::none(), "b", "a", None)
            .await
            .unwrap()
            .unwrap();
        let seen = Version {
            meta,
            live: true,
            newer: 0,
        };

        // A policy change that holds the bucket's lock a while before it
        // writes the policy.
        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let changer = tokio::spawn({
            let emu = emu.clone();
            async move {
                emu.locks
                    .run(&lock_name("b", ""), || async {
                        held_tx.send(()).unwrap();
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        emu.store()
                            .set_bucket_settings(
                                "b",
                                BucketSettings {
                                    retention_policy: Some(RetentionPolicy {
                                        retention_period: 3600,
                                        ..Default::default()
                                    }),
                                    ..Default::default()
                                },
                            )
                            .await
                    })
                    .await
            }
        });
        held_rx.await.unwrap();
        let applied = emu
            .apply("b", "a", &seen, Action::Delete, Utc::now())
            .await
            .unwrap();
        changer.await.unwrap().unwrap();
        assert!(!applied);
        assert!(
            store
                .get_meta(&BaseUrl::none(), "b", "a", None)
                .await
                .unwrap()
                .is_some()
        );
        server.shutdown().await;
    }
}
