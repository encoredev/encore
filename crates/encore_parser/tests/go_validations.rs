//! Confirms the language-agnostic validation step (`crate::validate`) fires for
//! Go-sourced resources: metric naming rules and cross-resource uniqueness
//! (including the per-topic scoping of subscription names). These shell out to
//! the `encore_goparser` oracle, so they need Go on `PATH`.

use encore_parser::ir::ErrorCode;
use encore_parser::{FileInput, parse_app};

/// The error codes of all diagnostics emitted for `src`, sorted for stable
/// comparison.
fn diagnostic_codes(src: &str) -> Vec<ErrorCode> {
    let (_metadata, diagnostics) = parse_app(vec![FileInput::go("app.go", src)]);
    let mut codes: Vec<ErrorCode> = diagnostics.iter().map(|d| d.code).collect();
    codes.sort_by_key(|c| c.as_str());
    codes
}

#[test]
fn accepts_a_valid_metric_name() {
    let src = r#"package app

import "sdk.encore.dev/v2/metrics"

var Requests = metrics.NewCounter[uint64]("http.server/Requests-total", metrics.CounterConfig{Scope: metrics.Global})
"#;
    assert!(
        diagnostic_codes(src).is_empty(),
        "{:?}",
        diagnostic_codes(src)
    );
}

#[test]
fn reports_invalid_metric_name() {
    let src = r#"package app

import "sdk.encore.dev/v2/metrics"

var Bad = metrics.NewCounter[uint64]("5xx_responses", metrics.CounterConfig{Scope: metrics.Global})
"#;
    assert_eq!(diagnostic_codes(src), [ErrorCode::InvalidResourceName]);
}

#[test]
fn reports_invalid_topic_name() {
    // A topic's name is lowercase: the capital is invalid.
    let src = r#"package app

import "sdk.encore.dev/v2/pubsub"

type E struct{}

var T = pubsub.NewTopic[E]("Bad_Name", pubsub.TopicConfig{})
"#;
    assert_eq!(diagnostic_codes(src), [ErrorCode::InvalidResourceName]);
}

#[test]
fn accepts_kebab_topic_name() {
    let src = r#"package app

import "sdk.encore.dev/v2/pubsub"

type E struct{}

var T = pubsub.NewTopic[E]("my-orders-topic", pubsub.TopicConfig{})
"#;
    assert!(
        diagnostic_codes(src).is_empty(),
        "{:?}",
        diagnostic_codes(src)
    );
}

#[test]
fn reports_invalid_database_name() {
    // A database's name is lowercase, and its `encore-` prefix is reserved as
    // `encore_` is.
    let src = r#"package app

import "sdk.encore.dev/v2/storage/postgres"

var DB = postgres.NewDatabase("Orders-db", postgres.DatabaseConfig{})
var System = postgres.NewDatabase("encore-orders", postgres.DatabaseConfig{})
"#;
    assert_eq!(
        diagnostic_codes(src),
        [
            ErrorCode::InvalidResourceName,
            ErrorCode::InvalidResourceName
        ]
    );
}

#[test]
fn reports_invalid_bucket_name() {
    let src = r#"package app

import "sdk.encore.dev/v2/storage/objects"

var B = objects.NewBucket("My_Bucket", objects.BucketConfig{})
"#;
    assert_eq!(diagnostic_codes(src), [ErrorCode::InvalidResourceName]);
}

#[test]
fn reports_duplicate_topic() {
    let src = r#"package app

import "sdk.encore.dev/v2/pubsub"

type E struct{}

var A = pubsub.NewTopic[E]("orders", pubsub.TopicConfig{})
var B = pubsub.NewTopic[E]("orders", pubsub.TopicConfig{})
"#;
    assert_eq!(diagnostic_codes(src), [ErrorCode::DuplicateResource]);
}

#[test]
fn allows_same_subscription_name_on_different_topics() {
    let src = r#"package app

import "sdk.encore.dev/v2/pubsub"

type E struct{}

var T1 = pubsub.NewTopic[E]("topic-one", pubsub.TopicConfig{})
var T2 = pubsub.NewTopic[E]("topic-two", pubsub.TopicConfig{})

var S1 = pubsub.NewSubscription(T1, "worker", pubsub.SubscriptionConfig{Handler: h})
var S2 = pubsub.NewSubscription(T2, "worker", pubsub.SubscriptionConfig{Handler: h})

func h() {}
"#;
    assert!(
        diagnostic_codes(src).is_empty(),
        "{:?}",
        diagnostic_codes(src)
    );
}

#[test]
fn reports_duplicate_subscription_on_same_topic() {
    let src = r#"package app

import "sdk.encore.dev/v2/pubsub"

type E struct{}

var T1 = pubsub.NewTopic[E]("topic-one", pubsub.TopicConfig{})

var S1 = pubsub.NewSubscription(T1, "worker", pubsub.SubscriptionConfig{Handler: h})
var S2 = pubsub.NewSubscription(T1, "worker", pubsub.SubscriptionConfig{Handler: h})

func h() {}
"#;
    assert_eq!(diagnostic_codes(src), [ErrorCode::DuplicateResource]);
}

#[test]
fn an_unreadable_option_skips_the_topic() {
    // An `ExactlyOnce` Encore cannot read is a hard error: the topic is dropped
    // rather than recorded with the default guarantee.
    let src = r#"package app

import "sdk.encore.dev/v2/pubsub"

type E struct{}

var on = true

var T = pubsub.NewTopic[E]("orders", pubsub.TopicConfig{
	ExactlyOnce: on,
})
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::go("app.go", src)]);
    let codes: Vec<ErrorCode> = diagnostics.iter().map(|d| d.code).collect();
    assert_eq!(codes, [ErrorCode::InvalidFieldValue]);
    assert!(
        metadata.resources.is_empty(),
        "the topic must be skipped: {metadata:#?}"
    );
}

#[test]
fn max_concurrency_is_at_least_1() {
    let codes = |n: &str| {
        diagnostic_codes(&format!(
            r#"package app

import "sdk.encore.dev/v2/pubsub"

type E struct{{}}

var T = pubsub.NewTopic[E]("orders", pubsub.TopicConfig{{}})

var S = pubsub.NewSubscription(T, "worker", pubsub.SubscriptionConfig{{
	Handler:        h,
	MaxConcurrency: {n},
}})

func h() {{}}
"#
        ))
    };
    for ok in ["1", "2147483647"] {
        assert_eq!(codes(ok), [], "{ok}");
    }
    for bad in ["0", "-1", "2147483648", "N"] {
        assert_eq!(codes(bad), [ErrorCode::InvalidFieldValue], "{bad}");
    }
}

#[test]
fn max_attempts_is_between_1_and_100() {
    let codes = |option: &str| {
        diagnostic_codes(&format!(
            r#"package app

import "sdk.encore.dev/v2/pubsub"

type E struct{{}}

var T = pubsub.NewTopic[E]("orders", pubsub.TopicConfig{{}})

var S = pubsub.NewSubscription(T, "worker", pubsub.SubscriptionConfig{{
	Handler: h,
	{option},
}})

func h() {{}}
"#
        ))
    };
    for ok in ["MaxAttempts: 1", "MaxAttempts: 100"] {
        assert_eq!(codes(ok), [], "{ok}");
    }
    for bad in [
        "MaxAttempts: 0",
        "MaxAttempts: -1",
        "MaxAttempts: 101",
        "MaxAttempts: Attempts",
        // What it replaced.
        "MaxRetries: 5",
        "MaxRetries: pubsub.InfiniteRetries",
    ] {
        assert_eq!(codes(bad), [ErrorCode::InvalidFieldValue], "{bad}");
    }
}

#[test]
fn reports_cron_with_both_every_and_schedule() {
    let src = r#"package app

import "sdk.encore.dev/v2/cron"

var J = cron.NewJob("cleanup", cron.JobConfig{
	Every:    10 * cron.Minute,
	Schedule: "0 * * * *",
	Path:     "/cleanup",
})
"#;
    assert_eq!(diagnostic_codes(src), [ErrorCode::InvalidCronSchedule]);
}

/// The diagnostics of a cron job declared in the service `jobs` with
/// `config`, the fields of its `cron.JobConfig`.
fn cron_diagnostics(config: &str) -> Vec<(ErrorCode, String)> {
    let src = format!(
        r#"package jobs

import "sdk.encore.dev/v2/cron"

var J = cron.NewJob("cleanup", cron.JobConfig{{
	Path: "/cleanup",
	{config}
}})
"#
    );
    let (_md, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "jobs/encore.service.json",
            r#"{ "name": "jobs", "lang": "go" }"#,
        ),
        FileInput::go("jobs/jobs.go", &src),
    ]);
    diagnostics
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect()
}

#[test]
fn accepts_cron_schedules_that_divide_the_day() {
    for config in [
        "Every: 10 * cron.Minute,",
        "Every: 6 * cron.Hour,",
        "Every: 24 * cron.Hour,",
        r#"Schedule: "0 9-17 * * MON-FRI","#,
        r#"Schedule: "*/15 * * * *","#,
    ] {
        assert_eq!(cron_diagnostics(config), [], "{config}");
    }
}

#[test]
fn reports_invalid_cron_schedules() {
    for (config, want) in [
        (
            "Every: 7 * cron.Hour,",
            "does not evenly divide 24 hours; try 8h",
        ),
        ("Every: 0,", "does not evenly divide 24 hours"),
        ("Every: 90,", "multiple of 60 seconds"),
        ("Every: 25 * cron.Hour,", "at most 24 hours"),
        (
            r#"Schedule: "0 25 * * *","#,
            "the hour field: 25 is outside 0–23",
        ),
        (r#"Schedule: "* * * *","#, "exactly 5 fields"),
        (r#"Schedule: "*/0 * * * *","#, "steps by 0"),
    ] {
        let got = cron_diagnostics(config);
        assert!(
            matches!(got.as_slice(), [(ErrorCode::InvalidCronSchedule, msg)] if msg.contains(want)),
            "{config}: {got:?}"
        );
    }
}

#[test]
fn allows_duplicate_secret_names() {
    // Secrets are scoped to the declaring service, so the same name in two
    // services is two distinct secrets, not a conflict.
    let src = r#"package users

import "sdk.encore.dev/v2/secrets"

var APIKey = secrets.New[string]("APIKey")
"#;
    let other = r#"package billing

import "sdk.encore.dev/v2/secrets"

var APIKey = secrets.New[string]("APIKey")
"#;
    let (_md, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go" }"#,
        ),
        FileInput::go("users/a.go", src),
        FileInput::encore_service(
            "billing/encore.service.json",
            r#"{ "name": "billing", "lang": "go" }"#,
        ),
        FileInput::go("billing/b.go", other),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn rejects_a_secret_name_that_is_not_an_identifier() {
    // The name is half of how a value is addressed (`users.API-Key` would not
    // split), so every frontend holds it to the same rule.
    let src = r#"package users

import "sdk.encore.dev/v2/secrets"

var APIKey = secrets.New[string]("API-Key")
"#;
    let (_md, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go" }"#,
        ),
        FileInput::go("users/a.go", src),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::InvalidResourceName);
    assert!(
        diagnostics[0].message.contains("must be an identifier"),
        "{diagnostics:#?}"
    );
}

#[test]
fn rejects_a_duplicate_secret_within_one_service() {
    let a = r#"package users

import "sdk.encore.dev/v2/secrets"

var APIKey = secrets.New[string]("APIKey")
"#;
    let b = r#"package users

import "sdk.encore.dev/v2/secrets"

var AlsoAPIKey = secrets.New[string]("APIKey")
"#;
    let (_md, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go" }"#,
        ),
        FileInput::go("users/a.go", a),
        FileInput::go("users/b.go", b),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0]
            .message
            .contains("already defined in service"),
        "{diagnostics:#?}"
    );
}

#[test]
fn rejects_a_duplicate_shared_secret() {
    let a = r#"package a

import "sdk.encore.dev/v2/secrets"

var Signing = secrets.New[string]("SigningKey", secrets.Config{Scope: secrets.Shared})
"#;
    let b = r#"package b

import "sdk.encore.dev/v2/secrets"

var AlsoSigning = secrets.New[string]("SigningKey", secrets.Config{Scope: secrets.Shared})
"#;
    let (_md, diagnostics) =
        parse_app(vec![FileInput::go("a/a.go", a), FileInput::go("b/b.go", b)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].message, "secret \"SigningKey\" is already defined as a shared secret",
        "Go shares a declaration by importing it: there is no `named` to suggest"
    );
}

/// A secret name has one scope across the app: a name taken by a shared or
/// global secret cannot also be a service's own secret, in any service.
#[test]
fn rejects_a_service_secret_with_a_shared_or_global_name() {
    for (option, scope) in [("Shared", "shared"), ("Global", "global")] {
        let app_wide = format!(
            r#"package keys

import "sdk.encore.dev/v2/secrets"

var Key = secrets.New[string]("APIKey", secrets.Config{{Scope: secrets.{option}}})
"#
        );
        let own = r#"package users

import "sdk.encore.dev/v2/secrets"

var APIKey = secrets.New[string]("APIKey")
"#;
        let (_md, diagnostics) = parse_app(vec![
            FileInput::go("keys/keys.go", &app_wide),
            FileInput::encore_service(
                "users/encore.service.json",
                r#"{ "name": "users", "lang": "go" }"#,
            ),
            FileInput::go("users/a.go", own),
        ]);
        assert_eq!(diagnostics.len(), 1, "{scope}: {diagnostics:#?}");
        assert_eq!(diagnostics[0].code, ErrorCode::DuplicateResource);
        assert!(
            diagnostics[0].message.starts_with(&format!(
                "secret \"APIKey\" in service \"users\" conflicts with a {scope} secret of the same name"
            )),
            "{}",
            diagnostics[0].message
        );
        let notes: Vec<&str> = diagnostics[0]
            .related
            .iter()
            .map(|r| r.message.as_str())
            .collect();
        assert_eq!(notes, [format!("the {scope} secret is defined here")]);
    }
}
