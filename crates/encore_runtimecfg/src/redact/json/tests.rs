use super::*;
use crate::scrub::{field, fields, map_key, map_value};

fn redacted(doc: &str, paths: &[Path]) -> String {
    String::from_utf8(redact(doc.as_bytes(), paths).unwrap()).unwrap()
}

/// `doc` read in chunks of `size` bytes, or the error.
fn in_chunks(doc: &[u8], qs: &[Path], size: usize) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    let mut json = Json::new(qs);
    for chunk in doc.chunks(size) {
        json.push(qs, chunk, &mut out)?;
    }
    json.finish()?;
    Ok(out)
}

#[test]
fn fields_match_exactly_and_aliases_have_separate_paths() {
    assert_eq!(
        redacted(
            r#"{"apiKey": "a", "api_key":"b", "ApiKey": "c", "x": 1}"#,
            &[fields(&["apiKey"]), fields(&["api_key"])]
        ),
        r#"{"apiKey": "[REDACTED]", "api_key":"[REDACTED]", "ApiKey": "c", "x": 1}"#
    );
    // Escaped, the key is still the key; and the name.
    assert_eq!(
        redacted(r#"{"api\u004bey": 1}"#, &[fields(&["apiKey"])]),
        r#"{"api\u004bey": "[REDACTED]"}"#
    );
    assert_eq!(
        redacted(
            r#"{"a\"b": 1, "\ud83d\ude00": 2}"#,
            &[fields(&["a\"b"]), fields(&["😀"])]
        ),
        r#"{"a\"b": "[REDACTED]", "\ud83d\ude00": "[REDACTED]"}"#
    );
    // A key longer than any name selects none.
    assert_eq!(
        redacted(r#"{"apiKeys": 1, "apiKe": 2}"#, &[fields(&["apiKey"])]),
        r#"{"apiKeys": 1, "apiKe": 2}"#
    );
}

#[test]
fn a_path_through_a_scalar_is_a_shape_error() {
    let through = vec![fields(&["card", "number"])];
    for doc in [
        r#"{"card": "4242"}"#,
        r#"{"card": 4242}"#,
        r#"{"card": true}"#,
    ] {
        assert_eq!(redact(doc.as_bytes(), &through), Err(Error::Shape), "{doc}");
    }
    // An unset message is no value to go through.
    assert_eq!(
        redacted(r#"{"card": null, "x": 1}"#, &[fields(&["card", "number"])]),
        r#"{"card": null, "x": 1}"#
    );
    // A path ending at a string or number redacts it.
    assert_eq!(
        redacted(r#"{"card": 4242}"#, &[fields(&["card"])]),
        r#"{"card": "[REDACTED]"}"#
    );
    // Strings and numbers no path goes through are kept.
    assert_eq!(
        redacted(
            r#"{"card": {"number": 1, "kind": "visa"}, "n": 2}"#,
            &[fields(&["card", "number"])]
        ),
        r#"{"card": {"number": "[REDACTED]", "kind": "visa"}, "n": 2}"#
    );
}

#[test]
fn every_duplicate_key_is_selected() {
    assert_eq!(
        redacted(
            r#"{"secret":1,"secret":{"a":[1,2]},"secret":null}"#,
            &[fields(&["secret"])]
        ),
        r#"{"secret":"[REDACTED]","secret":"[REDACTED]","secret":"[REDACTED]"}"#
    );
}

#[test]
fn arrays_are_traversed_without_consuming_path_entries() {
    assert_eq!(
        redacted(
            r#"{"cards":[[{"number":"secret"}]],"number":"kept"}"#,
            &[fields(&["cards", "number"])]
        ),
        r#"{"cards":[[{"number":"[REDACTED]"}]],"number":"kept"}"#
    );
    assert_eq!(
        redacted(r#"{"tags":["a",{"b":1}]}"#, &[fields(&["tags"])]),
        r#"{"tags":"[REDACTED]"}"#
    );
}

#[test]
fn map_value_steps_into_every_value_of_a_map() {
    assert_eq!(
        redacted(
            r#"{"byName":{"a":"1","b":{"c":2}}}"#,
            &[Path {
                entries: vec![field("byName"), map_value()]
            }]
        ),
        r#"{"byName":{"a":"[REDACTED]","b":"[REDACTED]"}}"#
    );
    assert_eq!(
        redacted(
            r#"{"byName":{"a":{"number":1,"n":2},"b":{}}}"#,
            &[Path {
                entries: vec![field("byName"), map_value(), field("number")]
            }]
        ),
        r#"{"byName":{"a":{"number":"[REDACTED]","n":2},"b":{}}}"#
    );
    // A map itself, whole.
    assert_eq!(
        redacted(r#"{"byName":{"a":"1"}}"#, &[fields(&["byName"])]),
        r#"{"byName":"[REDACTED]"}"#
    );
}

#[test]
fn the_root_alone_redacts_the_document_and_nothing_selected_copies_it() {
    let doc = r#" {"a": [1, -2.5e+3, true, false, null, "s\"\\"]} "#;
    assert_eq!(redacted(doc, &[fields(&["secret"])]), doc);
    assert_eq!(redacted(doc, &[]), doc);
    assert_eq!(redacted(doc, &[fields(&[])]), r#" "[REDACTED]" "#);
    assert_eq!(redacted("12", &[fields(&[])]), r#""[REDACTED]""#);
    assert_eq!(redacted("12 ", &[]), "12 ");
}

#[test]
fn what_is_not_json_is_a_syntax_error() {
    let qs = vec![fields(&[])];
    for doc in [
        "",
        "{",
        r#"{"secret": }"#,
        r#"{"a" 1}"#,
        r#"{"a": 1,}"#,
        "[1 2]",
        "01",
        "1.",
        "-",
        "1e",
        "tru",
        "nul",
        r#""unterminated"#,
        r#"{"a": "\x"}"#,
        "{} {}",
        r#"{"secret": [1,]}"#,
        "\"\u{1}\"",
        r#"{"\ud800": 1}"#,
        r#"{"\udc00": 1}"#,
        r#"{"secret": "x"} x"#,
    ] {
        assert_eq!(redact(doc.as_bytes(), &qs), Err(Error::Syntax), "{doc:?}");
    }
    // Not UTF-8, and a character cut short.
    assert_eq!(redact(b"\"\xff\"", &qs), Err(Error::Syntax));
    assert_eq!(redact(b"\"\xe2\x82\"", &qs), Err(Error::Syntax));
    assert_eq!(redact(b"\"\xed\xa0\x80\"", &qs), Err(Error::Syntax));
    let deep = "[".repeat(MAX_DEPTH + 1) + &"]".repeat(MAX_DEPTH + 1);
    assert_eq!(redact(deep.as_bytes(), &qs), Err(Error::Shape));
    let deep = "[".repeat(MAX_DEPTH) + &"]".repeat(MAX_DEPTH);
    assert!(redact(deep.as_bytes(), &qs).is_ok());
}

#[test]
fn the_copy_does_not_depend_on_the_chunks() {
    let qs = vec![
        fields(&["apiKey"]),
        fields(&["api_key"]),
        fields(&["card", "number"]),
        fields(&["deep", "pin"]),
        Path {
            entries: vec![field("byName"), map_value()],
        },
        Path {
            entries: vec![field("labels"), map_key()],
        },
    ];
    let docs: [&[u8]; 4] = [
        br#" {"api\u004bey": "a", "card": [{"number": -1.5e3, "x": "\ud83d\ude00"}], "byName": {"a": [true, null]}, "deep": {"pin": "1"}, "labels": {"private\\key": "kept"}, "n": 12} "#,
        "{\"caf\u{e9}\": \"\u{20ac}\", \"pin\": false}".as_bytes(),
        b"{\"list\": [1, 2, {\"pin\": [3]}]}",
        b"{\"n\": 123}",
    ];
    for doc in docs {
        let whole = in_chunks(doc, &qs, doc.len()).unwrap();
        for size in 1..8 {
            assert_eq!(in_chunks(doc, &qs, size).unwrap(), whole, "{size}");
        }
    }
    // Random splits.
    let doc = docs[0];
    let whole = in_chunks(doc, &qs, doc.len()).unwrap();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    for _ in 0..200 {
        let mut out = Vec::new();
        let mut json = Json::new(&qs);
        let mut rest = doc;
        while !rest.is_empty() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let n = 1 + (seed as usize) % rest.len().min(9);
            json.push(&qs, &rest[..n], &mut out).unwrap();
            rest = &rest[n..];
        }
        json.finish().unwrap();
        assert_eq!(out, whole);
    }
}

#[test]
fn map_keys_and_values_use_original_keys() {
    let paths = vec![
        Path {
            entries: vec![map_key()],
        },
        fields(&["secret"]),
        Path {
            entries: vec![field("nested"), map_value(), field("pin")],
        },
    ];
    let doc = br#"{"sec\u0072et":"value","nested":{"a":{"pin":1,"other":2}},"secret":null}"#;
    let want = br#"{"[REDACTED]":"[REDACTED]","[REDACTED]":{"a":{"pin":"[REDACTED]","other":2}},"[REDACTED]":"[REDACTED]"}"#;
    for size in 1..=doc.len() {
        assert_eq!(in_chunks(doc, &paths, size).unwrap(), want);
    }
    let both = [
        Path {
            entries: vec![map_key()],
        },
        Path {
            entries: vec![map_value()],
        },
    ];
    assert_eq!(
        redacted(r#"{"a":1,"b":{"c":2}}"#, &both),
        r#"{"[REDACTED]":"[REDACTED]","[REDACTED]":"[REDACTED]"}"#
    );
    assert_eq!(
        redacted(
            r#"[{"a":1},[{"b":2}]]"#,
            &[Path {
                entries: vec![map_key()]
            }]
        ),
        r#"[{"[REDACTED]":1},[{"[REDACTED]":2}]]"#
    );
}

#[test]
fn string_runs_preserve_the_copy_across_chunk_boundaries() {
    let paths = [fields(&["secret"])];
    let text = format!(r#"{}\"é\\{}😀\u0041"#, "a".repeat(63), "b".repeat(130));
    let doc = format!(r#"{{"keep":"{text}","secret":["{text}"],"after":"{text}"}}"#);
    let want = format!(r#"{{"keep":"{text}","secret":"[REDACTED]","after":"{text}"}}"#);
    for size in 1..=doc.len() {
        assert_eq!(
            in_chunks(doc.as_bytes(), &paths, size).unwrap(),
            want.as_bytes(),
            "{size}"
        );
    }
}

#[test]
fn errors_in_kept_and_redacted_strings_count_the_failing_byte() {
    let paths = [fields(&["secret"])];
    for key in ["keep", "secret"] {
        for len in [0, 63, 64, 65, 127, 128] {
            let prefix = format!(r#"{{"{key}":"{}"#, "x".repeat(len));
            for bad in [&b"\x1f"[..], b"\xff", b"\xe2\x82x", b"\\q"] {
                let doc = [prefix.as_bytes(), bad, b"more\"}"].concat();
                for size in [1, 64, doc.len()] {
                    let mut json = Json::new(&paths);
                    let mut out = Vec::new();
                    let result = doc
                        .chunks(size)
                        .try_for_each(|chunk| json.push(&paths, chunk, &mut out));
                    assert_eq!(result, Err(Error::Syntax));
                    assert_eq!(json.read(), prefix.len() + bad.len());
                }
            }
        }
    }
}
