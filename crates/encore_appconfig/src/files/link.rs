//! Naming a config file's schema in the file, the way each format's editor
//! tooling reads it:
//!
//! - TOML: a `#:schema <url>` comment on its first line (taplo, and the
//!   editors built on it, such as Even Better TOML).
//! - JSON: a top-level `"$schema"` key, so only a file whose root is an
//!   object can name one.
//!
//! The `$schema` key is not part of the config's value: [`super::parse`]
//! leaves it out.

use super::Format;

/// `text` with its schema named as `url`: the reference added, or the one it
/// has replaced. The rest of the text is left as it was. `None` when the file
/// can't name a schema: a JSON file whose root is not an object.
pub fn link(format: Format, text: &str, url: &str) -> Option<String> {
    match format {
        Format::Toml => Some(comment_line(text, "#:schema ", &format!("#:schema {url}"))),
        Format::Json => json_key(text, url),
    }
}

/// Replaces the first line starting with `prefix`, if one comes before any
/// content, or else puts `line` first.
fn comment_line(text: &str, prefix: &str, line: &str) -> String {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
    for l in lines.iter_mut() {
        let trimmed = l.trim_start();
        let ours = trimmed.starts_with(prefix);
        // Only the leading comments are looked through.
        let content = !trimmed.is_empty() && !trimmed.starts_with('#');
        if ours {
            let ending = if l.ends_with('\n') { "\n" } else { "" };
            *l = format!("{line}{ending}");
            return lines.concat();
        }
        if content {
            break;
        }
    }
    format!("{line}\n{text}")
}

/// Sets the top-level `"$schema"` key of a JSON object: its value replaced
/// if it has one, or else added as the first key, indented like the next.
/// `None` when the root is not an object (an empty file is one: `{}`).
fn json_key(text: &str, url: &str) -> Option<String> {
    let quoted = serde_json::to_string(url).expect("a string serializes");
    let content = text.trim_start_matches([' ', '\t', '\n', '\r']);
    if content.is_empty() {
        return Some(format!("{{\"$schema\": {quoted}}}\n"));
    }
    if !content.starts_with('{') {
        return None;
    }
    if let Some((start, end)) = schema_value(text) {
        return Some(format!("{}{quoted}{}", &text[..start], &text[end..]));
    }
    let open = text.len() - content.len();
    let rest = &text[open + 1..];
    if rest.trim_start().starts_with('}') {
        return Some(format!(
            "{}{{\"$schema\": {quoted}{}",
            &text[..open],
            rest.trim_start()
        ));
    }
    // The indentation of the first key.
    let indent: String = rest
        .trim_start_matches(['\r', '\n'])
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    Some(if rest.starts_with(['\n', '\r']) {
        format!("{}{{\n{indent}\"$schema\": {quoted},{rest}", &text[..open])
    } else {
        format!(
            "{}{{\"$schema\": {quoted}, {}",
            &text[..open],
            rest.trim_start()
        )
    })
}

/// The byte range of the top-level `"$schema"` value, if the object has one:
/// found by walking the text at depth one, skipping strings. The value is
/// replaced whatever its type, so the object never gets a second key.
fn schema_value(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut depth = 0;
    let mut i = 0;
    let mut expect_key = false;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                expect_key = depth == 1 && bytes[i] == b'{';
            }
            b'}' | b']' => depth -= 1,
            b',' if depth == 1 => expect_key = true,
            b'"' => {
                let end = string_end(bytes, i)?;
                if depth == 1 && expect_key && &text[i..end] == "\"$schema\"" {
                    // `: value`
                    let after = text[end..].trim_start().strip_prefix(':')?;
                    let value_start = text.len() - after.trim_start().len();
                    return Some((value_start, value_end(bytes, value_start)?));
                }
                expect_key = false;
                i = end;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Where the JSON value starting at `start` ends (one past its last byte):
/// a string, an object or array with what it holds, or a scalar.
fn value_end(bytes: &[u8], start: usize) -> Option<usize> {
    match bytes.get(start)? {
        b'"' => string_end(bytes, start),
        b'{' | b'[' => {
            let mut depth = 0;
            let mut i = start;
            while i < bytes.len() {
                match bytes[i] {
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i + 1);
                        }
                    }
                    b'"' => {
                        i = string_end(bytes, i)?;
                        continue;
                    }
                    _ => {}
                }
                i += 1;
            }
            None
        }
        // A number, `true`, `false` or `null`.
        _ => {
            let len = bytes[start..]
                .iter()
                .take_while(|b| !matches!(b, b',' | b'}' | b']') && !b.is_ascii_whitespace())
                .count();
            (len > 0).then_some(start + len)
        }
    }
}

/// Where the JSON string starting at `start` ends (one past its quote).
fn string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://127.0.0.1:9400/schemas/shop/shop.checkout.json";

    #[test]
    fn toml_gets_a_schema_comment_first() {
        assert_eq!(
            link(Format::Toml, "max_items = 5\n", URL).unwrap(),
            format!("#:schema {URL}\nmax_items = 5\n")
        );
        // Linking again changes nothing; a new URL replaces the old.
        let linked = link(
            Format::Toml,
            "# limits\n#:schema http://old\nmax_items = 5\n",
            URL,
        )
        .unwrap();
        assert_eq!(linked, format!("# limits\n#:schema {URL}\nmax_items = 5\n"));
        assert_eq!(link(Format::Toml, &linked, URL).unwrap(), linked);
    }

    #[test]
    fn json_gets_a_schema_key_first() {
        assert_eq!(
            link(Format::Json, "{\n  \"max_items\": 5\n}\n", URL).unwrap(),
            format!("{{\n  \"$schema\": \"{URL}\",\n  \"max_items\": 5\n}}\n")
        );
        assert_eq!(
            link(Format::Json, "{\"max_items\": 5}", URL).unwrap(),
            format!("{{\"$schema\": \"{URL}\", \"max_items\": 5}}")
        );
        assert_eq!(
            link(Format::Json, "{}", URL).unwrap(),
            format!("{{\"$schema\": \"{URL}\"}}")
        );
        // An empty file is `{}`.
        assert_eq!(
            link(Format::Json, "\n", URL).unwrap(),
            format!("{{\"$schema\": \"{URL}\"}}\n")
        );
        // An existing key is replaced in place; a nested one is left alone.
        let text = "{\"promo\": {\"$schema\": \"x\"}, \"$schema\": \"http://old\"}";
        assert_eq!(
            link(Format::Json, text, URL).unwrap(),
            format!("{{\"promo\": {{\"$schema\": \"x\"}}, \"$schema\": \"{URL}\"}}")
        );
    }

    #[test]
    fn json_without_a_root_object_is_not_linked() {
        // `$schema` would land in an element, or nowhere a key can go.
        for text in [
            "[{\"max_items\": 5}, {\"$schema\": \"x\"}]",
            "\n  [\"a\", {}]\n",
            "\"{not an object}\"",
            "5",
        ] {
            assert_eq!(link(Format::Json, text, URL), None, "{text}");
        }
    }

    #[test]
    fn json_replaces_a_schema_key_of_any_type() {
        // A non-string `$schema` is still the one key: replaced, not joined
        // by a second that the next read would reject as a duplicate.
        for value in [
            "5",
            "-1.5e3",
            "true",
            "null",
            "{\"url\": \"}\", \"n\": [1, {}]}",
            "[\"a\", [\"]\"]]",
        ] {
            for text in [
                format!("{{\"$schema\": {value}, \"max_items\": 9}}"),
                format!("{{\"max_items\": 9, \"$schema\": {value}}}"),
                format!("{{\n  \"$schema\" : {value}\n}}\n"),
            ] {
                let linked = link(Format::Json, &text, URL).unwrap();
                assert_eq!(linked, text.replace(value, &format!("\"{URL}\"")), "{text}");
                assert!(
                    super::super::parse(Format::Json, &linked).is_ok(),
                    "{linked}"
                );
            }
        }
    }

    #[test]
    fn linked_files_parse_to_the_same_value() {
        for (format, text) in [
            (Format::Toml, "max_items = 5\n"),
            (Format::Json, "{\"max_items\": 5}"),
        ] {
            let before = super::super::parse(format, text).unwrap().value;
            let after = super::super::parse(format, &link(format, text, URL).unwrap())
                .unwrap()
                .value;
            assert_eq!(before, after, "{format:?}");
        }
    }
}
