//! What the tests compare, made comparable from run to run and between the
//! languages: `encore check`'s output, and the metadata the parser makes.

/// `encore check`'s output, made comparable from run to run and between the
/// languages: each line of JSON is written compactly with its keys sorted,
/// and the values that differ between runs are replaced by what they are.
/// Trace and span IDs are numbered in the order they first appear, so that
/// where two are the same, as a propagated trace's are, they still are.
pub fn normalize(out: &str) -> String {
    let mut normalized = String::with_capacity(out.len());
    for line in out.lines() {
        let line = match serde_json::from_str::<serde_json::Value>(line) {
            Ok(value @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
                serde_json::to_string(&sorted(value)).unwrap()
            }
            _ => line.to_string(),
        };
        normalized.push_str(&redact(&line));
        normalized.push('\n');
    }
    number_ids(&normalized)
}

/// `out` with the value of each trace and span ID field replaced by
/// `[trace N]` or `[span N]`, numbered by first appearance.
fn number_ids(out: &str) -> String {
    use std::collections::HashMap;

    let re =
        regex::Regex::new(r#""(trace_?[iI]d|(?:parent_?)?span_?[iI]d)":"([0-9a-fA-F]+)""#).unwrap();
    let mut seen: HashMap<(bool, String), usize> = HashMap::new();
    let (mut traces, mut spans) = (0, 0);
    re.replace_all(out, |caps: &regex::Captures| {
        let trace = caps[1].starts_with("trace");
        let n = *seen.entry((trace, caps[2].to_string())).or_insert_with(|| {
            let counter = if trace { &mut traces } else { &mut spans };
            *counter += 1;
            *counter
        });
        let kind = if trace { "trace" } else { "span" };
        format!(r#""{}":"[{kind} {n}]""#, &caps[1])
    })
    .into_owned()
}

/// `value` with each object's keys in sorted order, whichever order the
/// language that wrote it chose.
fn sorted(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(entries.into_iter().map(|(k, v)| (k, sorted(v))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

/// `line` with the values that differ between runs replaced.
fn redact(line: &str) -> String {
    use std::sync::LazyLock;

    use regex::Regex;

    static PATTERNS: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        [
            // An object's version and ETag are the time it was written.
            (r#""(etag|version)":"[^"]*""#, r#""$1":"[redacted]""#),
            (
                r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})",
                "[time]",
            ),
            (
                r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}",
                "[uuid]",
            ),
            // Headers `curl -i` prints that change from request to request.
            (
                r"(?i)^(date|x-encore-trace-id|traceparent|x-request-id): .*",
                "$1: [redacted]",
            ),
            // Where the instance listens: a port the OS picked.
            (r"127\.0\.0\.1:\d+", "127.0.0.1:[port]"),
            (r"localhost:\d+", "localhost:[port]"),
        ]
        .into_iter()
        .map(|(re, with)| (Regex::new(re).unwrap(), with))
        .collect()
    });
    let mut line = line.to_string();
    for (re, with) in PATTERNS.iter() {
        line = re.replace_all(&line, *with).into_owned();
    }
    line
}

/// The metadata `encore debug meta --format json` printed, without where in
/// the source each thing was found, which any edit to the app moves: what the
/// parser made of the app, and what the platform would deploy from.
///
/// Pretty-printed with sorted keys, and lists of plain values on one line.
pub fn metadata(json: &str) -> String {
    const SOURCE_POSITIONS: &[&str] = &[
        "definedAt",
        "pathIdx",
        "recordedAt",
        "revision",
        "rootDir",
        "spanIdx",
    ];
    fn strip(value: serde_json::Value) -> serde_json::Value {
        use serde_json::Value;
        match value {
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .filter(|(k, _)| !SOURCE_POSITIONS.contains(&k.as_str()))
                    .map(|(k, v)| (k, strip(v)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.into_iter().map(strip).collect()),
            other => other,
        }
    }
    let value: serde_json::Value = serde_json::from_str(json).expect("debug meta prints JSON");
    let mut out = String::new();
    pretty(&sorted(strip(value)), 0, &mut out);
    out.push('\n');
    out
}

/// Writes `value` as indented JSON, with a list of plain values on one line.
fn pretty(value: &serde_json::Value, depth: usize, out: &mut String) {
    use serde_json::Value;
    let indent = |depth| "  ".repeat(depth);
    match value {
        Value::Object(map) if !map.is_empty() => {
            out.push_str("{\n");
            for (i, (k, v)) in map.iter().enumerate() {
                out.push_str(&indent(depth + 1));
                out.push_str(&serde_json::to_string(k).unwrap());
                out.push_str(": ");
                pretty(v, depth + 1, out);
                out.push_str(if i + 1 < map.len() { ",\n" } else { "\n" });
            }
            out.push_str(&indent(depth));
            out.push('}');
        }
        Value::Array(items)
            if items
                .iter()
                .any(|v| matches!(v, Value::Object(_) | Value::Array(_))) =>
        {
            out.push_str("[\n");
            for (i, v) in items.iter().enumerate() {
                out.push_str(&indent(depth + 1));
                pretty(v, depth + 1, out);
                out.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
            }
            out.push_str(&indent(depth));
            out.push(']');
        }
        Value::Array(items) => {
            let items: Vec<_> = items
                .iter()
                .map(|v| serde_json::to_string(v).unwrap())
                .collect();
            out.push('[');
            out.push_str(&items.join(", "));
            out.push(']');
        }
        // A plain value, or an empty object.
        other => out.push_str(&serde_json::to_string(other).unwrap()),
    }
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn json_is_compact_and_sorted() {
        assert_eq!(
            normalize("{\"b\": 1, \"a\": {\"d\": 2, \"c\": 3}}"),
            "{\"a\":{\"c\":3,\"d\":2},\"b\":1}\n"
        );
    }

    #[test]
    fn varying_values_are_redacted() {
        assert_eq!(
            normalize(r#"{"etag":"1731400000","at":"2026-11-13T07:20:37.123Z"}"#),
            "{\"at\":\"[time]\",\"etag\":\"[redacted]\"}\n"
        );
        assert_eq!(
            normalize("Date: Fri, 13 Nov 2026 07:20:37 GMT"),
            "Date: [redacted]\n"
        );
    }

    #[test]
    fn metadata_drops_source_positions() {
        assert_eq!(
            super::metadata(r#"{"b":{"definedAt":{"spanIdx":1},"ops":["READ","WRITE"]},"a":{}}"#),
            "{\n  \"a\": {},\n  \"b\": {\n    \"ops\": [\"READ\", \"WRITE\"]\n  }\n}\n"
        );
    }

    #[test]
    fn ids_keep_their_equalities() {
        assert_eq!(
            normalize(
                "{\"trace_id\":\"ab\",\"span_id\":\"cd\"}\n{\"trace_id\":\"ab\",\"span_id\":\"ef\"}"
            ),
            "{\"span_id\":\"[span 1]\",\"trace_id\":\"[trace 1]\"}\n{\"span_id\":\"[span 2]\",\"trace_id\":\"[trace 1]\"}\n"
        );
    }

    #[test]
    fn text_is_kept() {
        assert_eq!(
            normalize("=== [1/2] curl / -f -s ===\nhello"),
            "=== [1/2] curl / -f -s ===\nhello\n"
        );
    }
}
