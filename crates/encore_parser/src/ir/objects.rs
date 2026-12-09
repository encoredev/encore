//! A bucket's storage class, lifecycle rules and retention as a frontend reads
//! them, and the checks every language shares. A frontend fills a
//! [`WrittenBucket`] with the values and where each is written;
//! [`WrittenBucket::check`] turns it into the [`Bucket`] and the diagnostics,
//! worded for the file's language and placed at the value they are about.
//!
//! The checks hold a rule to what every provider accepts, S3's being the
//! strictest: a move to `infrequent` no sooner than 30 days, and a move to
//! `cold` no sooner than 30 days after that.

use super::{Bucket, ErrorCode, Lang, LifecycleRule, StorageClass};

/// The most days a rule or retention may state (100 years), and the most
/// noncurrent versions a rule may keep.
pub const MAX_DAYS: i64 = 36_500;

/// The most lifecycle rules a bucket may have.
pub const MAX_LIFECYCLE_RULES: usize = 100;

/// The fewest days before a move to `infrequent`, and between it and a move to
/// `cold`: S3 refuses a transition sooner.
pub const MIN_TRANSITION_DAYS: i64 = 30;

/// An action of a lifecycle rule: one of its numeric fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleField {
    MoveToInfrequentAfterDays,
    MoveToColdAfterDays,
    DeleteAfterDays,
    DeleteNoncurrentAfterDays,
    KeepNoncurrentVersions,
}

impl LifecycleField {
    pub const ALL: [LifecycleField; 5] = [
        LifecycleField::MoveToInfrequentAfterDays,
        LifecycleField::MoveToColdAfterDays,
        LifecycleField::DeleteAfterDays,
        LifecycleField::DeleteNoncurrentAfterDays,
        LifecycleField::KeepNoncurrentVersions,
    ];

    /// The field as `lang`'s SDK spells it.
    pub fn name(self, lang: Lang) -> &'static str {
        use LifecycleField::*;
        match (self, lang) {
            (MoveToInfrequentAfterDays, Lang::TypeScript) => "moveToInfrequentAfterDays",
            (MoveToInfrequentAfterDays, Lang::Go) => "MoveToInfrequentAfterDays",
            (MoveToInfrequentAfterDays, _) => "move_to_infrequent_after_days",
            (MoveToColdAfterDays, Lang::TypeScript) => "moveToColdAfterDays",
            (MoveToColdAfterDays, Lang::Go) => "MoveToColdAfterDays",
            (MoveToColdAfterDays, _) => "move_to_cold_after_days",
            (DeleteAfterDays, Lang::TypeScript) => "deleteAfterDays",
            (DeleteAfterDays, Lang::Go) => "DeleteAfterDays",
            (DeleteAfterDays, _) => "delete_after_days",
            (DeleteNoncurrentAfterDays, Lang::TypeScript) => "deleteNoncurrentAfterDays",
            (DeleteNoncurrentAfterDays, Lang::Go) => "DeleteNoncurrentAfterDays",
            (DeleteNoncurrentAfterDays, _) => "delete_noncurrent_after_days",
            (KeepNoncurrentVersions, Lang::TypeScript) => "keepNoncurrentVersions",
            (KeepNoncurrentVersions, Lang::Go) => "KeepNoncurrentVersions",
            (KeepNoncurrentVersions, _) => "keep_noncurrent_versions",
        }
    }

    /// The field `name` spells in `lang`.
    pub fn from_name(lang: Lang, name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.name(lang) == name)
    }

    fn index(self) -> usize {
        self as usize
    }

    fn is_transition(self) -> bool {
        matches!(
            self,
            LifecycleField::MoveToInfrequentAfterDays | LifecycleField::MoveToColdAfterDays
        )
    }

    fn is_noncurrent(self) -> bool {
        matches!(
            self,
            LifecycleField::DeleteNoncurrentAfterDays | LifecycleField::KeepNoncurrentVersions
        )
    }
}

impl StorageClass {
    /// The class a string names, as TypeScript and Python write it and Go's
    /// constants hold it: `"standard"`, `"infrequent"`, `"cold"` or `"auto"`.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "standard" => StorageClass::Standard,
            "infrequent" => StorageClass::Infrequent,
            "cold" => StorageClass::Cold,
            "auto" => StorageClass::Auto,
            _ => return None,
        })
    }
}

/// One lifecycle rule as written.
#[derive(Debug, Clone)]
pub struct WrittenRule<S> {
    /// The whole rule: where a diagnostic about all of it points.
    pub span: S,
    pub prefix: Option<String>,
    /// Each action written, with its value and where the value is written. A
    /// field written twice is the reader's to report.
    pub values: Vec<(LifecycleField, i64, S)>,
}

/// A bucket's declaration as a frontend read it, before it is checked.
#[derive(Debug, Clone)]
pub struct WrittenBucket<S> {
    pub lang: Lang,
    pub name: String,
    pub versioned: bool,
    pub public: bool,
    pub storage_class: Option<(StorageClass, S)>,
    /// The rules, and where their list is written.
    pub lifecycle: Option<(Vec<WrittenRule<S>>, S)>,
    pub retention_days: Option<(i64, S)>,
    pub object_retention: bool,
    /// Its tags, as written; checked with every resource's, in
    /// [`crate::validate`].
    pub tags: super::Tags,
}

/// A diagnostic of [`WrittenBucket::check`], at what it is about.
pub type BucketDiagnostic<S> = (ErrorCode, String, S);

impl<S: Copy> WrittenBucket<S> {
    /// A bucket for `name`, with nothing but its name written.
    pub fn new(lang: Lang, name: String) -> Self {
        WrittenBucket {
            lang,
            name,
            versioned: false,
            public: false,
            storage_class: None,
            lifecycle: None,
            retention_days: None,
            object_retention: false,
            tags: super::Tags::new(),
        }
    }

    /// The bucket, and what is wrong with its rules and retention. A value
    /// that is wrong on its own (out of range) is left out of the bucket.
    pub fn check(self) -> (Bucket, Vec<BucketDiagnostic<S>>) {
        let mut checker = Checker {
            lang: self.lang,
            name: &self.name,
            versioned: self.versioned,
            auto: self
                .storage_class
                .is_some_and(|(class, _)| class == StorageClass::Auto),
            retention_days: None,
            diagnostics: Vec::new(),
        };
        if let Some((days, at)) = self.retention_days {
            if (1..=MAX_DAYS).contains(&days) {
                checker.retention_days = Some(days);
            } else {
                checker.error(
                    format!(
                        "a bucket's retention is a whole number of days from 1 to {MAX_DAYS} \
                         (got {days})"
                    ),
                    at,
                );
            }
        }
        let mut lifecycle = Vec::new();
        if let Some((rules, at)) = self.lifecycle {
            if rules.len() > MAX_LIFECYCLE_RULES {
                checker.error(
                    format!(
                        "a bucket has at most {MAX_LIFECYCLE_RULES} lifecycle rules (got {})",
                        rules.len()
                    ),
                    at,
                );
            }
            lifecycle = rules.into_iter().map(|rule| checker.rule(rule)).collect();
        }
        let bucket = Bucket {
            tags: self.tags,
            versioned: self.versioned,
            public: self.public,
            storage_class: self.storage_class.map(|(c, _)| c).unwrap_or_default(),
            lifecycle,
            retention_days: checker.retention_days.map(|d| d as u32),
            object_retention: self.object_retention,
            name: self.name.clone(),
        };
        (bucket, checker.diagnostics)
    }
}

struct Checker<'a, S> {
    lang: Lang,
    name: &'a str,
    versioned: bool,
    auto: bool,
    /// The bucket's retention, when it is valid.
    retention_days: Option<i64>,
    diagnostics: Vec<BucketDiagnostic<S>>,
}

impl<S: Copy> Checker<'_, S> {
    fn error(&mut self, message: String, at: S) {
        self.diagnostics
            .push((ErrorCode::InvalidBucketLifecycle, message, at));
    }

    fn field(&self, field: LifecycleField) -> String {
        format!("`{}`", field.name(self.lang))
    }

    /// Checks one rule, returning what of it is valid on its own.
    fn rule(&mut self, rule: WrittenRule<S>) -> LifecycleRule {
        use LifecycleField::*;

        if rule.values.is_empty() {
            let actions: Vec<String> = LifecycleField::ALL.iter().map(|f| self.field(*f)).collect();
            self.error(
                format!(
                    "a lifecycle rule needs an action: one or more of {}",
                    actions.join(", ")
                ),
                rule.span,
            );
        }
        let mut set: [Option<(i64, S)>; 5] = [None; 5];
        for (field, value, at) in rule.values {
            if !(1..=MAX_DAYS).contains(&value) {
                let what = match field {
                    KeepNoncurrentVersions => "a whole number",
                    _ => "a whole number of days",
                };
                self.error(
                    format!(
                        "{} is {what} from 1 to {MAX_DAYS} (got {value})",
                        self.field(field)
                    ),
                    at,
                );
                continue;
            }
            set[field.index()] = Some((value, at));
        }
        let get = |field: LifecycleField| set[field.index()];

        for field in LifecycleField::ALL {
            let Some((_, at)) = get(field) else {
                continue;
            };
            if field.is_noncurrent() && !self.versioned {
                let versioned = match self.lang {
                    Lang::TypeScript => "`versioned: true`",
                    Lang::Go => "`Versioned: true`",
                    Lang::Python => "`versioned=True`",
                    Lang::Rust => "`.versioned()`",
                };
                self.error(
                    format!(
                        "{} has no effect: bucket \"{}\" is not versioned, so it keeps no \
                         noncurrent versions. Declare it with {versioned}, or remove the field",
                        self.field(field),
                        self.name
                    ),
                    at,
                );
            }
            if field.is_transition() && self.auto {
                let auto = match self.lang {
                    Lang::TypeScript | Lang::Python => "`\"auto\"`",
                    Lang::Go => "`objects.StorageAuto`",
                    Lang::Rust => "`StorageClass::Auto`",
                };
                self.error(
                    format!(
                        "{} can't be used in bucket \"{}\": its storage class is {auto}, and \
                         the provider moves its objects between classes itself",
                        self.field(field),
                        self.name
                    ),
                    at,
                );
            }
        }

        let infrequent = get(MoveToInfrequentAfterDays);
        let cold = get(MoveToColdAfterDays);
        if let Some((days, at)) = infrequent
            && days < MIN_TRANSITION_DAYS
        {
            self.error(
                format!(
                    "{} is at least {MIN_TRANSITION_DAYS} (got {days}): S3 refuses a move \
                         to the infrequent class sooner",
                    self.field(MoveToInfrequentAfterDays)
                ),
                at,
            );
        }
        if let (Some((first, _)), Some((days, at))) = (infrequent, cold)
            && days < first + MIN_TRANSITION_DAYS
        {
            self.error(
                format!(
                    "{} is at least {MIN_TRANSITION_DAYS} days after {} ({first}), so at \
                         least {} (got {days}): S3 refuses to move an object on before it has \
                         been in its class for {MIN_TRANSITION_DAYS} days",
                    self.field(MoveToColdAfterDays),
                    self.field(MoveToInfrequentAfterDays),
                    first + MIN_TRANSITION_DAYS
                ),
                at,
            );
        }
        if let Some((days, at)) = get(DeleteAfterDays) {
            // The latest move, which a deletion must come after.
            let last_move = [
                cold.map(|c| (MoveToColdAfterDays, c)),
                infrequent.map(|i| (MoveToInfrequentAfterDays, i)),
            ]
            .into_iter()
            .flatten()
            .max_by_key(|(_, (moved, _))| *moved);
            if let Some((field, (moved, _))) = last_move
                && days <= moved
            {
                self.error(
                    format!(
                        "{} ({days}) must be later than the rule's {} ({moved}): the \
                             object would be deleted before it moves",
                        self.field(DeleteAfterDays),
                        self.field(field)
                    ),
                    at,
                );
            }
            if let Some(retention) = self.retention_days.filter(|r| days < *r) {
                self.error(
                    format!(
                        "{} ({days}) is shorter than the bucket's retention ({retention} \
                         days), which keeps every object that long: the rule could never \
                         delete one sooner",
                        self.field(DeleteAfterDays)
                    ),
                    at,
                );
            }
        }

        let value = |field: LifecycleField| get(field).map(|(days, _)| days as u32);
        LifecycleRule {
            prefix: rule.prefix,
            move_to_infrequent_after_days: value(MoveToInfrequentAfterDays),
            move_to_cold_after_days: value(MoveToColdAfterDays),
            delete_after_days: value(DeleteAfterDays),
            delete_noncurrent_after_days: value(DeleteNoncurrentAfterDays),
            keep_noncurrent_versions: value(KeepNoncurrentVersions),
        }
    }
}
