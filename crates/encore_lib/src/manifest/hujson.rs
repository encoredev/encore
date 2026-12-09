//! HuJSON ("human JSON") — JSON plus comments and trailing commas.
//!
//! The app manifest has always been read as HuJSON: the Go CLI parses its
//! `encore.app` with `github.com/tailscale/hujson` (see `pkg/appfile`), and the
//! app templates ship manifests with comments in them. `encore.app.json` keeps
//! the dialect despite its name (parser ADR 0003), so a manifest carrying a
//! `// note` or a trailing comma is valid input, not a typo, and has to stay
//! parseable here.
//!
//! `serde_json` is strict, so [`standardize`] lowers HuJSON to plain JSON first.
//!
//! Writing is a separate path. [`set_top_level_string`] edits a manifest
//! through `jsonc-parser`'s lossless concrete syntax tree, so everything the
//! edit does not touch stays the text the author wrote — comments included.
//!
//! Two front ends for one file looks odd until you notice they answer different
//! questions: reading turns a manifest into typed values and wants positioned
//! errors, editing changes one value and wants everything else left alone. The
//! settings system is split the same way, with `toml_edit` writing and serde
//! reading.

/// Rewrites HuJSON as the equivalent plain JSON.
///
/// Comment bytes and trailing commas are *overwritten with spaces* rather than
/// removed — the mirror of Go's `hujson.Standardize`. Preserving length is the
/// point: every byte offset in the result still addresses the same byte of the
/// original text, so a `serde_json` error's line and column point into the file
/// the user actually wrote, and a diagnostic can anchor to it.
///
/// This is a lowering, not a validator: input that is not valid HuJSON is passed
/// through as-is (an unterminated comment blanks the rest of the text) and left
/// for `serde_json` to reject with a positioned error.
pub fn standardize(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    // The most recent `,`, once nothing but whitespace and comments has followed
    // it — so it is a trailing comma if the next significant byte turns out to
    // close its object or array. Cleared by any byte that starts a value.
    let mut pending_comma: Option<usize> = None;
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            // A string is skipped wholesale: a `//`, `/*` or `,` inside one is
            // data. Only ASCII bytes are compared, and every byte of a
            // multi-byte UTF-8 sequence is >= 0x80, so this never splits a
            // character.
            b'"' => {
                pending_comma = None;
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => i += 2,
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
            }

            // Line comment: blank through to (but not including) the newline,
            // which stays so the following line keeps its number.
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
            }

            // Block comment: blank the delimiters and the body, keeping any
            // newlines inside it for the same reason.
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                out[i] = b' ';
                out[i + 1] = b' ';
                i += 2;
                while i < bytes.len() {
                    let closing = bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/');
                    if bytes[i] != b'\n' {
                        out[i] = b' ';
                    }
                    i += 1;
                    if closing {
                        out[i] = b' ';
                        i += 1;
                        break;
                    }
                }
            }

            b',' => {
                pending_comma = Some(i);
                i += 1;
            }

            b'}' | b']' => {
                if let Some(comma) = pending_comma.take() {
                    out[comma] = b' ';
                }
                i += 1;
            }

            // Whitespace and comments may separate a trailing comma from its
            // closing bracket, so neither clears `pending_comma`; anything else
            // is the start of a value, which means the comma was a separator.
            c if c.is_ascii_whitespace() => i += 1,
            _ => {
                pending_comma = None;
                i += 1;
            }
        }
    }

    String::from_utf8(out).expect("only ASCII bytes are replaced, and only with spaces")
}

/// Why a manifest could not be edited in place.
///
/// Both cases mean the same thing to a user — the file is not something we can
/// safely rewrite — so they carry no data beyond the distinction itself. The
/// caller turns them into a message naming the path.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum EditError {
    /// The document's top level is not a JSON object, so it has no members to
    /// set. An `encore.app.json` holding an array or a bare string is not a manifest.
    #[error("its top level is not a JSON object")]
    NotAnObject,

    /// The document does not parse, so there is nothing to edit. Rewriting a
    /// file we could not read is how a broken manifest becomes a destroyed one.
    #[error("it is not valid JSON")]
    Malformed,
}

/// The dialect [`set_top_level_string`] edits: exactly HuJSON, no wider.
///
/// `jsonc-parser` defaults to something closer to JSON5 — single-quoted
/// strings, hexadecimal numbers, unquoted property names, commas it can do
/// without. Every one of those is turned off here, because the writer must
/// refuse precisely what [`standardize`] and `serde_json` refuse when reading.
/// A writer more permissive than the reader would happily rewrite a manifest
/// that no other command can load.
fn hujson_options() -> jsonc_parser::ParseOptions {
    jsonc_parser::ParseOptions {
        // The two that make HuJSON what it is.
        allow_comments: true,
        allow_trailing_commas: true,
        // ...and nothing else.
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
    }
}

/// Sets a top-level string member, leaving every other byte as it was.
///
/// The member is replaced where it exists and appended where it does not.
/// Appending goes *last* rather than first for a reason worth keeping in mind
/// when reading a manifest: a comment sits above the key it documents, so
/// inserting ahead of the first member would slide that comment onto a
/// different key.
///
/// Editing rather than regenerating is the whole point — comments, key order,
/// indentation, trailing-comma style and line endings all survive, because the
/// document is a concrete syntax tree in which the untouched parts are the
/// original text.
pub(super) fn set_top_level_string(
    text: &str,
    key: &str,
    value: &str,
) -> Result<String, EditError> {
    use jsonc_parser::cst::{CstInputValue, CstRootNode};

    let root = CstRootNode::parse(text, &hujson_options()).map_err(|_| EditError::Malformed)?;
    // Deliberately not `object_value_or_set`, which *replaces* a document whose
    // root is not an object — turning "this is not a manifest" into "it is now".
    let object = root.object_value().ok_or(EditError::NotAnObject)?;

    match last_property(&object, key) {
        Some(property) => property.set_value(CstInputValue::String(value.to_string())),
        None => {
            object.append(key, CstInputValue::String(value.to_string()));
        }
    }
    Ok(root.to_string())
}

/// The last member of `object` named `key`, if any.
///
/// The last, not the first: `serde_json` resolves a repeated key to the final
/// occurrence, so that is the one whose value the rest of the CLI will read.
/// `CstObject::get` returns the first, which would leave us changing a value
/// that has no effect.
fn last_property(
    object: &jsonc_parser::cst::CstObject,
    key: &str,
) -> Option<jsonc_parser::cst::CstObjectProp> {
    object.properties().into_iter().rfind(|property| {
        property
            .name()
            .and_then(|name| name.decoded_value().ok())
            .is_some_and(|name| name == key)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Standardizes `text`, checking the invariant every caller depends on:
    /// not a single byte moves, so offsets (and hence `serde_json` line/column
    /// positions) still address the original text.
    fn standardized(text: &str) -> String {
        let out = standardize(text);
        assert_eq!(
            out.len(),
            text.len(),
            "standardizing moved bytes: {text:?} -> {out:?}"
        );
        out
    }

    /// Standardizes `text` and asserts it now parses as plain JSON, equal to the
    /// value `plain` parses to.
    fn assert_reads_as(text: &str, plain: &str) {
        let out = standardized(text);
        let got: serde_json::Value =
            serde_json::from_str(&out).unwrap_or_else(|e| panic!("{out:?} is not plain JSON: {e}"));
        let want: serde_json::Value = serde_json::from_str(plain).unwrap();
        assert_eq!(got, want, "standardized: {out:?}");
    }

    #[test]
    fn strips_line_comments() {
        let text = "{\n  // the app id\n  \"id\": \"app\"\n}";
        assert_reads_as(text, r#"{"id": "app"}"#);
        // Blanked in place, and the newline kept so line 3 stays line 3.
        assert_eq!(standardized(text).lines().nth(1).unwrap().trim(), "");
        assert_eq!(standardized(text).lines().count(), text.lines().count());
    }

    #[test]
    fn strips_block_comments_but_keeps_newlines() {
        let text = "{/* a\nb */\"id\": \"app\"}";
        assert_reads_as(text, r#"{"id": "app"}"#);
        assert_eq!(standardized(text).lines().count(), 2);
    }

    #[test]
    fn drops_trailing_commas() {
        assert_reads_as(r#"{"a": 1,}"#, r#"{"a": 1}"#);
        assert_reads_as("[1,2,]", "[1,2]");
        // Nested, and separated from its bracket by whitespace and a comment.
        assert_reads_as(r#"{"a": [1, ], /* c */ }"#, r#"{"a": [1]}"#);
    }

    #[test]
    fn keeps_separating_commas() {
        let text = r#"{"a": 1, "b": [1, 2]}"#;
        assert_eq!(standardized(text), text);
        // A `[` starts a value, so the comma before it is a separator, not a
        // trailing one.
        assert_eq!(standardized("[1, [2]]"), "[1, [2]]");
    }

    #[test]
    fn leaves_string_contents_alone() {
        // `//`, `/*` and `,` inside a string are data, not syntax.
        let text = r#"{"a": "// not a comment, and not a trailing comma,", "b": "/* nor this */"}"#;
        assert_eq!(standardized(text), text);
        // An escaped quote must not read as the end of the string.
        let escaped = r#"{"a": "he said \"1,\"", "b": 2}"#;
        assert_eq!(standardized(escaped), escaped);
    }

    #[test]
    fn passes_through_unterminated_constructs() {
        // Not valid HuJSON. The point is that it neither panics nor moves bytes,
        // leaving `serde_json` to report a positioned error.
        assert_eq!(
            standardized(r#"{"a": "unterminated"#),
            r#"{"a": "unterminated"#
        );
        assert_eq!(standardized("{} /* unterminated").trim(), "{}");
    }

    #[test]
    fn preserves_multibyte_characters_in_strings() {
        let text = r#"{"a": "héllo, wörld"}"#;
        assert_eq!(standardized(text), text);
    }

    /// Sets `id`, asserting the result is still readable as HuJSON and that the
    /// key now decodes to `want` — the two things every caller depends on.
    fn set_id(text: &str, want: &str) -> String {
        let out = set_top_level_string(text, "id", want).expect("should be editable");
        let value: serde_json::Value = serde_json::from_str(&standardize(&out))
            .unwrap_or_else(|e| panic!("result is not HuJSON: {e}\n{out}"));
        assert_eq!(value["id"], serde_json::json!(want), "in {out:?}");
        out
    }

    #[test]
    fn replaces_an_existing_id() {
        assert_eq!(
            set_id(r#"{"id": "old-a1b2"}"#, "new-c3d4"),
            r#"{"id": "new-c3d4"}"#
        );
    }

    #[test]
    fn an_empty_id_is_replaced_like_any_other() {
        // What the Go CLI wrote for an unlinked app, so it is real input.
        assert_eq!(
            set_id(r#"{"id": ""}"#, "shop-a4b2"),
            r#"{"id": "shop-a4b2"}"#
        );
    }

    #[test]
    fn adds_the_id_after_the_last_member() {
        let text = "{\n    \"lang\": \"go\",\n}\n";
        assert_eq!(
            set_id(text, "shop-a4b2"),
            "{\n    \"lang\": \"go\",\n    \"id\": \"shop-a4b2\",\n}\n"
        );
    }

    #[test]
    fn a_comment_keeps_the_key_it_documents() {
        // The reason the new member goes last. Inserting before the first member
        // would leave the comment sitting above `"id"`, describing the wrong key.
        let text = "{\n    // what lang means\n    \"lang\": \"go\",\n}\n";
        let out = set_id(text, "shop-a4b2");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[1].trim(), "// what lang means");
        assert_eq!(lines[2].trim(), "\"lang\": \"go\",");
        assert_eq!(lines[3].trim(), "\"id\": \"shop-a4b2\",");
    }

    #[test]
    fn every_comment_survives_being_edited() {
        let text = "\
{
    // leading note
    \"id\": \"old\", // trailing note
    /* a block
       spanning lines */
    \"lang\": \"go\",
}
";
        let out = set_id(text, "new-c3d4");
        for comment in ["// leading note", "// trailing note", "a block"] {
            assert!(out.contains(comment), "lost {comment:?} from:\n{out}");
        }
        assert!(!out.contains("\"old\""), "kept the old id:\n{out}");
    }

    #[test]
    fn the_trailing_comma_style_is_followed() {
        // With one, the new member gets one too.
        assert_eq!(
            set_id("{\n    \"a\": 1,\n}", "x"),
            "{\n    \"a\": 1,\n    \"id\": \"x\",\n}"
        );
        // Without, none is added — the file stays strict JSON if it was.
        assert_eq!(
            set_id("{\n    \"a\": 1\n}", "x"),
            "{\n    \"a\": 1,\n    \"id\": \"x\"\n}"
        );
    }

    #[test]
    fn the_surrounding_indentation_is_matched() {
        for indent in ["  ", "    ", "\t", "        "] {
            let text = format!("{{\n{indent}\"a\": 1,\n}}");
            let out = set_id(&text, "x");
            assert!(
                out.contains(&format!("{indent}\"id\": \"x\",")),
                "indent {indent:?} not matched in {out:?}"
            );
        }
    }

    #[test]
    fn an_empty_object_is_opened_up() {
        // Laid out rather than left as a one-liner, which is where a reader of
        // the file would go on to add the next key.
        assert_eq!(set_id("{}", "shop-a4b2"), "{\n  \"id\": \"shop-a4b2\"\n}");
    }

    #[test]
    fn windows_line_endings_are_kept() {
        let text = "{\r\n    \"lang\": \"go\",\r\n}\r\n";
        let out = set_id(text, "shop-a4b2");
        assert!(out.contains("\r\n    \"id\": \"shop-a4b2\","), "{out:?}");
        // No stray lone newline was introduced alongside the CRLFs.
        assert_eq!(out.matches('\n').count(), out.matches("\r\n").count());
    }

    #[test]
    fn nested_objects_are_never_mistaken_for_the_top_level() {
        // An `id` inside `api` is a different key entirely, and the braces and
        // quotes in between must not confuse the scan.
        let text = r#"{"api": {"id": "inner", "protos": ["a}b", "c,d"]}, "lang": "go"}"#;
        let out = set_id(text, "outer");
        assert!(out.contains(r#""id": "inner""#), "{out}");
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["api"]["id"], "inner");
        assert_eq!(value["id"], "outer");
    }

    #[test]
    fn a_duplicated_key_changes_the_one_that_counts() {
        // serde_json resolves a repeated key to the last, so that is the one to
        // rewrite: the effective value is what the caller asked to change.
        let out = set_id(r#"{"id": "first", "id": "second"}"#, "new");
        assert_eq!(out, r#"{"id": "first", "id": "new"}"#);
    }

    #[test]
    fn the_id_is_escaped_rather_than_interpolated() {
        // Slugs are `[a-z0-9-]`, so this is defence against a caller passing
        // something else rather than an expected input — but a manifest that
        // stops parsing is the worst outcome here, so it is worth closing.
        let out = set_top_level_string("{}", "id", "a\"b\\c\nd").unwrap();
        let value: serde_json::Value = serde_json::from_str(&standardize(&out)).unwrap();
        assert_eq!(value["id"], "a\"b\\c\nd");
    }

    #[test]
    fn a_file_we_cannot_read_is_refused_rather_than_rewritten() {
        // Editing a manifest we failed to parse is how a broken file becomes a
        // destroyed one, so each of these must be an error and not a guess.
        for (text, want) in [
            ("[]", EditError::NotAnObject),
            (r#""just a string""#, EditError::NotAnObject),
            ("", EditError::NotAnObject),
            (r#"{"a": }"#, EditError::Malformed),
            (r#"{"a" 1}"#, EditError::Malformed),
            (r#"{"unterminated"#, EditError::Malformed),
            ("{1: 2}", EditError::Malformed),
        ] {
            assert_eq!(
                set_top_level_string(text, "id", "x"),
                Err(want),
                "for {text:?}"
            );
        }
    }

    #[test]
    fn nothing_outside_the_edit_moves() {
        // The whole point of splicing at standardized offsets: everything before
        // the value and everything after it is the original, byte for byte.
        let text = "{\n  // note\n  \"id\": \"old\",\n  \"lang\": \"go\",\n}\n";
        let out = set_id(text, "new");
        let (before, after) = text.split_once("\"old\"").unwrap();
        assert_eq!(out, format!("{before}\"new\"{after}"));
    }
}
