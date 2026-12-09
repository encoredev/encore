//! Go metrics: every kind, scope and label type `sdk.encore.dev/v2/metrics`
//! declares, read into the app's metadata.

use encore_parser::ir::{
    Diagnostic, ErrorCode, LabelValue, Metric, MetricKind, MetricLabel, MetricScope, Resource,
};
use encore_parser::queries::FileRole;
use encore_parser::{AppMetadata, FileInput, parse_app};

/// A Go app: a go.mod, the `orders` service at `orders/`, and `files`.
fn app(files: &[(&str, &str)]) -> (AppMetadata, Vec<Diagnostic>) {
    let mut inputs = vec![
        FileInput::new(
            "go.mod",
            "module example.com/app\n\ngo 1.25.0\n",
            FileRole::GoMod,
        ),
        FileInput::encore_service(
            "orders/encore.service.json",
            r#"{ "name": "orders", "lang": "go" }"#,
        ),
    ];
    inputs.extend(files.iter().map(|(path, text)| FileInput::go(*path, *text)));
    parse_app(inputs)
}

fn metrics(metadata: &AppMetadata) -> Vec<(&Metric, Option<&str>)> {
    let mut out: Vec<_> = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::Metric(m) => Some((m, r.doc.as_deref())),
            _ => None,
        })
        .collect();
    out.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    out
}

fn codes(diagnostics: &[Diagnostic]) -> Vec<ErrorCode> {
    diagnostics.iter().map(|d| d.code).collect()
}

const LABELS: &str = r#"package orders

// Outcome is how an order went.
type Outcome struct {
	// The payment method.
	Method string
	HTTPStatus int // The response's status.
	Retried    bool
	plan       Plan
}

type Plan string
"#;

const METRICS: &str = r#"package orders

import "sdk.encore.dev/v2/metrics"

// Orders placed.
var placed = metrics.NewCounter[uint64]("orders_placed", metrics.CounterConfig{Unit: "{order}"})

var queued = metrics.NewUpDownCounter[int64]("orders_queued", metrics.UpDownCounterConfig{
	Description: "Orders waiting.",
	Scope:       metrics.Shared,
})

var oven = metrics.NewGauge[float64]("oven_temperature", metrics.GaugeConfig{Unit: "Cel", Scope: metrics.Global})

var latency = metrics.NewHistogramGroup[Outcome]("order_latency", metrics.HistogramConfig{
	Unit:    "s",
	Buckets: []float64{0.1, 1, 1e1},
})
"#;

#[test]
fn reads_every_kind_scope_and_option() {
    let (metadata, diagnostics) = app(&[
        ("orders/labels.go", LABELS),
        ("orders/metrics.go", METRICS),
        (
            "orders/more.go",
            r#"package orders

import "sdk.encore.dev/v2/metrics"

var a = metrics.NewCounterGroup[Outcome, float64]("a", metrics.CounterConfig{Scope: metrics.Shared})
var b = metrics.NewUpDownCounterGroup[Outcome, int64]("b", metrics.UpDownCounterConfig{Scope: metrics.Global})
var c = metrics.NewGaugeGroup[Outcome, uint64]("c")
var d = metrics.NewHistogram("d", metrics.HistogramConfig{Scope: metrics.Shared})
var e = metrics.NewHistogramGroup[Outcome]("e", metrics.HistogramConfig{Scope: metrics.Global})
var f = metrics.NewUpDownCounter[int64]("f", metrics.UpDownCounterConfig{Scope: metrics.Service})
var g = metrics.NewHistogram("g")
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let found = metrics(&metadata);
    let summary: Vec<_> = found
        .iter()
        .map(|(m, _)| {
            (
                m.name.as_str(),
                m.kind.clone(),
                m.scope,
                m.service_name.as_deref(),
                !m.labels.is_empty(),
            )
        })
        .collect();
    use MetricKind::*;
    use MetricScope::*;
    assert_eq!(
        summary,
        [
            ("a", Counter, Shared, None, true),
            ("b", UpDownCounter, Global, None, true),
            ("c", Gauge, Service, Some("orders"), true),
            ("d", Histogram { buckets: vec![] }, Shared, None, false),
            ("e", Histogram { buckets: vec![] }, Global, None, true),
            ("f", UpDownCounter, Service, Some("orders"), false),
            (
                "g",
                Histogram { buckets: vec![] },
                Service,
                Some("orders"),
                false
            ),
            (
                "order_latency",
                Histogram {
                    buckets: vec![0.1, 1.0, 10.0],
                },
                Service,
                Some("orders"),
                true,
            ),
            ("orders_placed", Counter, Service, Some("orders"), false),
            ("orders_queued", UpDownCounter, Shared, None, false),
            ("oven_temperature", Gauge, Global, None, false),
        ]
    );

    let by_name = |name: &str| found.iter().find(|(m, _)| m.name == name).unwrap();
    let (placed, doc) = by_name("orders_placed");
    assert_eq!(placed.unit.as_deref(), Some("{order}"));
    assert_eq!(*doc, Some("Orders placed."));
    let (queued, _) = by_name("orders_queued");
    assert_eq!(queued.description.as_deref(), Some("Orders waiting."));
    let (latency, _) = by_name("order_latency");
    assert_eq!(latency.unit.as_deref(), Some("s"));
    let label = |key: &str, description: Option<&str>, value| MetricLabel {
        key: key.to_string(),
        description: description.map(str::to_string),
        value: Some(value),
    };
    assert_eq!(
        latency.labels,
        [
            label("method", Some("The payment method."), LabelValue::String),
            label(
                "http_status",
                Some("The response's status."),
                LabelValue::Int
            ),
            label("retried", None, LabelValue::Bool),
            label("plan", None, LabelValue::String),
        ]
    );
}

#[test]
fn reads_a_label_type_of_another_package() {
    let (metadata, diagnostics) = app(&[
        (
            "labels/labels.go",
            "package labels\n\ntype Region struct {\n\t// Where.\n\tName string\n}\n",
        ),
        (
            "orders/metrics.go",
            r#"package orders

import (
	"sdk.encore.dev/v2/metrics"

	l "example.com/app/labels"
)

var pool = metrics.NewGaugeGroup[l.Region, int64]("pool", metrics.GaugeConfig{})
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let found = metrics(&metadata);
    assert_eq!(
        found[0].0.labels,
        [MetricLabel {
            key: "name".into(),
            description: Some("Where.".into()),
            value: Some(LabelValue::String),
        }]
    );
}

#[test]
fn rejects_label_types_that_are_not_structs_of_labels() {
    for (decl, reason) in [
        ("type L string", "is not a struct type"),
        (
            "type L struct{ F float64 }",
            "is not a string, a bool or an integer",
        ),
        (
            "type L struct{ UserID string; User_ID string }",
            "are named `user_id`",
        ),
        (
            "type Inner struct{ A string }\ntype L struct{ Inner }",
            "cannot embed",
        ),
        ("", "is not a visible type in this package"),
    ] {
        let src = format!(
            "package orders\n\nimport \"sdk.encore.dev/v2/metrics\"\n\n{decl}\n\n\
             var c = metrics.NewCounterGroup[L, uint64](\"c\", metrics.CounterConfig{{}})\n"
        );
        let (_, diagnostics) = app(&[("orders/metrics.go", &src)]);
        assert_eq!(
            codes(&diagnostics),
            [ErrorCode::InvalidConstructorArguments],
            "{decl}"
        );
        assert!(
            diagnostics[0].message.contains(reason),
            "{decl}: {}",
            diagnostics[0].message
        );
    }
}

#[test]
fn rejects_declarations_encore_cannot_read() {
    for (decl, code) in [
        (
            r#"var name = "c"
var c = metrics.NewCounter[uint64](name, metrics.CounterConfig{})"#,
            ErrorCode::InvalidConstructorArguments,
        ),
        (
            r#"var cfg = metrics.CounterConfig{}
var c = metrics.NewCounter[uint64]("c", cfg)"#,
            ErrorCode::InvalidConstructorArguments,
        ),
        (
            r#"var unit = "s"
var c = metrics.NewCounter[uint64]("c", metrics.CounterConfig{Unit: unit})"#,
            ErrorCode::InvalidConstructorArguments,
        ),
        (
            r#"var b = []float64{1}
var h = metrics.NewHistogram("h", metrics.HistogramConfig{Buckets: b})"#,
            ErrorCode::InvalidConstructorArguments,
        ),
        (
            r#"var c = metrics.NewCounter[uint64]("c", metrics.CounterConfig{}, metrics.CounterConfig{})"#,
            ErrorCode::InvalidConstructorArguments,
        ),
        (
            r#"var scope = metrics.Shared
var c = metrics.NewCounter[uint64]("c", metrics.CounterConfig{Scope: scope})"#,
            ErrorCode::InvalidConstructorArguments,
        ),
        (
            r#"var c = metrics.NewCounter[uint64]("c", metrics.CounterConfig{Scope: metrics.Scope(1)})"#,
            ErrorCode::InvalidConstructorArguments,
        ),
        (
            r#"var h = metrics.NewHistogram("h", metrics.HistogramConfig{Buckets: []float64{2, 1}})"#,
            ErrorCode::InvalidFieldValue,
        ),
        (
            r#"var c = metrics.NewCounterGroup[struct{ A string }, uint64]("c", metrics.CounterConfig{})"#,
            ErrorCode::InvalidConstructorArguments,
        ),
        (
            r#"func f() { _ = metrics.NewCounter[uint64]("c", metrics.CounterConfig{}) }"#,
            ErrorCode::InvalidResourceBinding,
        ),
        (
            r#"var c = metrics.NewCounter[uint64]("5xx", metrics.CounterConfig{})"#,
            ErrorCode::InvalidResourceName,
        ),
    ] {
        let src = format!("package orders\n\nimport \"sdk.encore.dev/v2/metrics\"\n\n{decl}\n");
        let (_, diagnostics) = app(&[("orders/metrics.go", &src)]);
        assert_eq!(codes(&diagnostics), [code], "{decl}: {diagnostics:#?}");
    }
}

#[test]
fn a_service_metric_must_be_declared_in_a_service() {
    let src = "package lib\n\nimport \"sdk.encore.dev/v2/metrics\"\n\n\
               var c = metrics.NewCounter[uint64](\"c\", metrics.CounterConfig{})\n\
               var g = metrics.NewCounter[uint64](\"g\", metrics.CounterConfig{Scope: metrics.Global})\n";
    let (_, diagnostics) = app(&[("lib/lib.go", src)]);
    assert_eq!(codes(&diagnostics), [ErrorCode::InvalidResourceBinding]);
}

#[test]
fn reads_unkeyed_config_literals() {
    let src = r#"package orders

import "sdk.encore.dev/v2/metrics"

var h = metrics.NewHistogram("h", metrics.HistogramConfig{"s", "Latency.", []float64{0.1, 1}, metrics.Shared})
var c = metrics.NewCounter[uint64]("c", metrics.CounterConfig{"{order}", "Orders.", metrics.Service})
"#;
    let (metadata, diagnostics) = app(&[("orders/metrics.go", src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let found = metrics(&metadata);
    let summary: Vec<_> = found
        .iter()
        .map(|(m, _)| {
            (
                m.name.as_str(),
                m.kind.clone(),
                m.unit.as_deref(),
                m.description.as_deref(),
                m.scope,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (
                "c",
                MetricKind::Counter,
                Some("{order}"),
                Some("Orders."),
                MetricScope::Service,
            ),
            (
                "h",
                MetricKind::Histogram {
                    buckets: vec![0.1, 1.0]
                },
                Some("s"),
                Some("Latency."),
                MetricScope::Shared,
            ),
        ]
    );
}

#[test]
fn rejects_unkeyed_config_literals_with_too_many_fields() {
    let src = r#"package orders

import "sdk.encore.dev/v2/metrics"

var c = metrics.NewCounter[uint64]("c", metrics.CounterConfig{"{order}", "Orders.", metrics.Service, nil, "x"})
"#;
    let (_, diagnostics) = app(&[("orders/metrics.go", src)]);
    assert_eq!(
        codes(&diagnostics),
        [ErrorCode::InvalidConstructorArguments],
        "{diagnostics:#?}"
    );
}

#[test]
fn reads_a_label_type_defined_as_another_struct() {
    let (metadata, diagnostics) = app(&[
        (
            "labels/labels.go",
            "package labels\n\ntype Region struct {\n\t// Where.\n\tName string\n}\n",
        ),
        (
            "orders/base.go",
            "package orders\n\ntype Base struct {\n\tMethod string\n}\n",
        ),
        (
            "orders/metrics.go",
            r#"package orders

import (
	"sdk.encore.dev/v2/metrics"

	"example.com/app/labels"
)

type Outcome Base
type Alias = Outcome
type Place labels.Region

var a = metrics.NewCounterGroup[Outcome, uint64]("a", metrics.CounterConfig{})
var b = metrics.NewCounterGroup[Alias, uint64]("b", metrics.CounterConfig{})
var c = metrics.NewCounterGroup[Place, uint64]("c", metrics.CounterConfig{})
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let found: Vec<_> = metrics(&metadata)
        .iter()
        .map(|(m, _)| {
            (
                m.name.as_str(),
                m.labels.iter().map(|l| l.key.as_str()).collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("a", vec!["method"]),
            ("b", vec!["method"]),
            ("c", vec!["name"])
        ]
    );
}

#[test]
fn rejects_the_names_of_encores_own_metrics() {
    let (_, diagnostics) = parse_app(vec![
        FileInput::new(
            "go.mod",
            "module example.com/app\n\ngo 1.25.0\n",
            FileRole::GoMod,
        ),
        FileInput::encore_service(
            "orders/encore.service.json",
            r#"{ "name": "orders", "lang": "go" }"#,
        ),
        FileInput::go(
            "orders/metrics.go",
            r#"package orders

import "sdk.encore.dev/v2/metrics"

var a = metrics.NewHistogram("http.server.request.duration", metrics.HistogramConfig{Scope: metrics.Shared})
var b = metrics.NewCounter[uint64]("encore.process.cpu.time", metrics.CounterConfig{Scope: metrics.Global})
var c = metrics.NewCounter[uint64]("db.client.operation.duration", metrics.CounterConfig{})
"#,
        ),
        FileInput::encore_service(
            "encore/encore.service.json",
            r#"{ "name": "encore", "lang": "go" }"#,
        ),
        FileInput::go(
            "encore/metrics.go",
            r#"package encore

import "sdk.encore.dev/v2/metrics"

var d = metrics.NewGauge[int64]("process.memory.usage", metrics.GaugeConfig{})
"#,
        ),
    ]);
    let mut found: Vec<(ErrorCode, &str)> = diagnostics
        .iter()
        .map(|d| (d.code, d.message.as_str()))
        .collect();
    found.sort_by_key(|f| f.1);
    use ErrorCode::InvalidResourceName;
    assert_eq!(
        found,
        [
            (
                InvalidResourceName,
                "metric \"encore.process.cpu.time\" conflicts with a built-in Encore metric"
            ),
            (
                InvalidResourceName,
                "metric \"http.server.request.duration\" conflicts with a built-in Encore metric"
            ),
            (
                InvalidResourceName,
                "metric \"process.memory.usage\" in service \"encore\" is exported as \
                 \"encore.process.memory.usage\", which conflicts with a built-in Encore metric"
            ),
        ]
    );
}

#[test]
fn a_service_metrics_exported_name_is_at_most_255_characters() {
    let fits = "a".repeat(255 - "orders.".len());
    let long = "a".repeat(255 - "orders.".len() + 1);
    let shared = "s".repeat(255);
    let src = format!(
        "package orders\n\nimport \"sdk.encore.dev/v2/metrics\"\n\n\
         var a = metrics.NewCounter[uint64](\"{fits}\", metrics.CounterConfig{{}})\n\
         var b = metrics.NewCounter[uint64](\"{long}\", metrics.CounterConfig{{}})\n\
         var c = metrics.NewCounter[uint64](\"{shared}\", metrics.CounterConfig{{Scope: metrics.Shared}})\n"
    );
    let (_, diagnostics) = app(&[("orders/metrics.go", &src)]);
    let found: Vec<(ErrorCode, &str)> = diagnostics
        .iter()
        .map(|d| (d.code, d.message.as_str()))
        .collect();
    let message = format!(
        "metric \"{long}\" in service \"orders\" is exported as \"orders.{long}\", which \
         exceeds the 255-character limit"
    );
    assert_eq!(found, [(ErrorCode::InvalidResourceName, message.as_str())]);
}
