//! Setting and removing one value in a config file, leaving everything else
//! in it — comments, layout, the order of keys — as it was: through
//! `toml_edit` for TOML and `jsonc-parser`'s concrete syntax tree for JSON.
//!
//! A value is reached by a [`path`]: `promo.code`, `rules[0].id`, or a JSON
//! pointer (`/promo/code`) for keys a dotted path can't spell. Tables and
//! objects along it are made when missing; an array element must exist, or
//! be the one just past the end, which appends.

use jsonc_parser::cst::{CstArray, CstInputValue, CstObject, CstRootNode};
use serde_json::Value;
use toml_edit::{DocumentMut, InlineTable, Item, Table};

use super::Format;

/// The keys and indexes leading to a value: `promo.code`, `rules[0].id`, or a
/// JSON pointer, `/rules/0/id`.
pub fn path(text: &str) -> Result<Vec<String>, String> {
    if text.starts_with('/') {
        return Ok(crate::pointer::tokens(text));
    }
    let mut out = Vec::new();
    for part in text.split('.') {
        let (key, mut rest) = match part.find('[') {
            Some(i) => (&part[..i], &part[i..]),
            None => (part, ""),
        };
        if key.is_empty() && rest.is_empty() {
            return Err(format!("`{text}` has an empty key"));
        }
        if !key.is_empty() {
            out.push(key.to_string());
        }
        while let Some(stripped) = rest.strip_prefix('[') {
            let Some(end) = stripped.find(']') else {
                return Err(format!("`{text}` has an unclosed `[`"));
            };
            let index = &stripped[..end];
            if index.parse::<usize>().is_err() {
                return Err(format!("`{text}`: `[{index}]` is not an index"));
            }
            out.push(index.to_string());
            rest = &stripped[end + 1..];
        }
        if !rest.is_empty() {
            return Err(format!("`{text}` has `{rest}` after an index"));
        }
    }
    if out.is_empty() {
        return Err("path is empty".to_string());
    }
    Ok(out)
}

/// `text` with the value at `path` set to `value`.
pub fn set(format: Format, text: &str, path: &[String], value: &Value) -> Result<String, String> {
    match format {
        Format::Toml => toml_set(text, path, value),
        Format::Json => json_set(text, path, value),
    }
}

/// `text` with the value at `path` removed, and whether there was one.
pub fn remove(format: Format, text: &str, path: &[String]) -> Result<(String, bool), String> {
    match format {
        Format::Toml => toml_remove(text, path),
        Format::Json => json_remove(text, path),
    }
}

/// What a new file of `format` holding nothing reads as.
pub fn empty(format: Format) -> &'static str {
    match format {
        Format::Toml => "",
        Format::Json => "{}\n",
    }
}

// ---- TOML -----------------------------------------------------------------

fn toml_doc(text: &str) -> Result<DocumentMut, String> {
    text.parse::<DocumentMut>()
        .map_err(|e| format!("invalid TOML: {}", e.message().trim_end()))
}

fn index(segment: &str) -> Option<usize> {
    segment.parse().ok()
}

/// The item at `segment` under `item`, made (as a table of the kind `item`
/// is) when missing and `create` says to.
fn toml_child<'a>(
    item: &'a mut Item,
    segment: &str,
    create: bool,
) -> Result<Option<&'a mut Item>, String> {
    if item.is_array() || item.is_array_of_tables() {
        let Some(i) = index(segment) else {
            return Err(format!("`{segment}` is not a valid array index"));
        };
        return Ok(item.get_mut(i));
    }
    let inline = item.is_inline_table();
    let Some(table) = item.as_table_like_mut() else {
        return Err(format!(
            "cannot traverse `{segment}`: parent is not a table"
        ));
    };
    if table.get(segment).is_none() {
        if !create {
            return Ok(None);
        }
        let new = if inline {
            Item::Value(toml_edit::Value::InlineTable(InlineTable::new()))
        } else {
            let mut t = Table::new();
            t.set_implicit(true);
            Item::Table(t)
        };
        table.insert(segment, new);
    }
    Ok(table.get_mut(segment))
}

fn toml_set(text: &str, path: &[String], value: &Value) -> Result<String, String> {
    let mut doc = toml_doc(text)?;
    let (last, parents) = path.split_last().ok_or("path is empty")?;
    let mut item = doc.as_item_mut();
    for segment in parents {
        item = toml_child(item, segment, true)?
            .ok_or_else(|| format!("array element `{segment}` does not exist"))?;
    }
    if item.is_array() || item.is_array_of_tables() {
        let i = index(last).ok_or_else(|| format!("`{last}` is not a valid array index"))?;
        let in_tables = item.is_array_of_tables();
        if in_tables {
            let tables = item.as_array_of_tables_mut().expect("checked");
            let Value::Object(_) = value else {
                return Err("array-of-tables element must be a table".to_string());
            };
            let Item::Table(table) = toml_item(value, true)? else {
                unreachable!("an object is a table")
            };
            match i.cmp(&tables.len()) {
                std::cmp::Ordering::Less => *tables.get_mut(i).expect("in range") = table,
                std::cmp::Ordering::Equal => tables.push(table),
                std::cmp::Ordering::Greater => {
                    return Err(format!("array index {i} is out of bounds"));
                }
            }
        } else {
            let array = item.as_array_mut().expect("checked");
            let new = toml_value(value)?;
            match i.cmp(&array.len()) {
                std::cmp::Ordering::Less => {
                    array.replace(i, new);
                }
                std::cmp::Ordering::Equal => array.push(new),
                std::cmp::Ordering::Greater => {
                    return Err(format!("array index {i} is out of bounds"));
                }
            }
        }
        return Ok(doc.to_string());
    }

    let inline = item.is_inline_table();
    let table = item
        .as_table_like_mut()
        .ok_or_else(|| format!("cannot set `{last}`: parent is not a table"))?;
    let new = if inline {
        Item::Value(toml_value(value)?)
    } else {
        toml_item(value, true)?
    };
    match table.get_mut(last) {
        // A value replacing a value keeps the comments around it.
        Some(Item::Value(old)) if new.is_value() => {
            let decor = old.decor().clone();
            let mut replacement = new.into_value().expect("checked");
            *replacement.decor_mut() = decor;
            *old = replacement;
        }
        Some(old) => *old = new,
        None => {
            table.insert(last, new);
        }
    }
    Ok(doc.to_string())
}

fn toml_remove(text: &str, path: &[String]) -> Result<(String, bool), String> {
    let mut doc = toml_doc(text)?;
    let (last, parents) = path.split_last().ok_or("path is empty")?;
    // A key of the document itself: its comments are kept.
    if parents.is_empty() {
        let (removed, orphaned) = remove_keeping_comments(doc.as_table_mut(), last);
        if let Some(comments) = orphaned {
            let trailing = doc.trailing().as_str().unwrap_or_default().to_string();
            doc.set_trailing(format!("{comments}{trailing}"));
        }
        return Ok((doc.to_string(), removed));
    }
    let mut item = doc.as_item_mut();
    for segment in parents {
        match toml_child(item, segment, false)? {
            Some(child) => item = child,
            None => return Ok((text.to_string(), false)),
        }
    }
    let removed = if let Some(tables) = item.as_array_of_tables_mut() {
        match index(last) {
            Some(i) if i < tables.len() => {
                tables.remove(i);
                true
            }
            _ => false,
        }
    } else if let Some(array) = item.as_array_mut() {
        match index(last) {
            Some(i) if i < array.len() => {
                array.remove(i);
                true
            }
            _ => false,
        }
    } else if let Some(table) = item.as_table_mut() {
        // Comments that would be left over have nowhere to go in a table.
        remove_keeping_comments(table, last).0
    } else if let Some(table) = item.as_table_like_mut() {
        table.remove(last).is_some()
    } else {
        false
    };
    Ok((doc.to_string(), removed))
}

/// Removes `key` from `table`, keeping the comments written above it: they
/// move to the key after it, or, when none follows, are returned.
fn remove_keeping_comments(table: &mut Table, key: &str) -> (bool, Option<String>) {
    let keys: Vec<String> = table.iter().map(|(k, _)| k.to_string()).collect();
    let Some(at) = keys.iter().position(|k| k == key) else {
        return (false, None);
    };
    let comments = table
        .key(key)
        .and_then(|k| k.leaf_decor().prefix())
        .and_then(|p| p.as_str())
        .filter(|p| p.contains('#'))
        .map(str::to_string);
    table.remove(key);
    let Some(comments) = comments else {
        return (true, None);
    };
    match keys.get(at + 1).and_then(|next| table.key_mut(next)) {
        Some(mut next) => {
            let decor = next.leaf_decor_mut();
            let existing = decor
                .prefix()
                .and_then(|p| p.as_str())
                .unwrap_or_default()
                .to_string();
            decor.set_prefix(format!("{comments}{existing}"));
            (true, None)
        }
        None => (true, Some(comments)),
    }
}

/// `value` as a TOML value, which an inline table or an array holds.
fn toml_value(value: &Value) -> Result<toml_edit::Value, String> {
    Ok(match value {
        Value::Null => {
            return Err(
                "TOML does not support null; remove the key to fall back to the default in code"
                    .to_string(),
            );
        }
        Value::Bool(b) => (*b).into(),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => i.into(),
            (None, _) if n.is_u64() => return Err(format!("{n} exceeds the maximum TOML integer")),
            (None, Some(f)) => f.into(),
            (None, None) => return Err(format!("{n} cannot be represented as a TOML number")),
        },
        Value::String(s) => s.as_str().into(),
        Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(toml_value(item)?);
            }
            array.into()
        }
        Value::Object(members) => {
            let mut table = InlineTable::new();
            for (k, v) in members {
                table.insert(k, toml_value(v)?);
            }
            table.into()
        }
    })
}

/// `value` as an item of a table: an object as a table of its own, when
/// `tables` says the place can hold one.
fn toml_item(value: &Value, tables: bool) -> Result<Item, String> {
    match value {
        Value::Object(members) if tables => {
            let mut table = Table::new();
            for (k, v) in members {
                table.insert(k, toml_item(v, true)?);
            }
            Ok(Item::Table(table))
        }
        other => Ok(Item::Value(toml_value(other)?)),
    }
}

// ---- JSON -----------------------------------------------------------------

/// The JSON a config file may hold: what the reader accepts, and no more.
fn json_options() -> jsonc_parser::ParseOptions {
    jsonc_parser::ParseOptions {
        allow_comments: false,
        allow_loose_object_property_names: false,
        allow_trailing_commas: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        ..Default::default()
    }
}

fn json_root(text: &str) -> Result<CstRootNode, String> {
    let text = if text.trim().is_empty() { "{}" } else { text };
    CstRootNode::parse(text, &json_options()).map_err(|e| format!("invalid JSON: {e}"))
}

enum Container {
    Object(CstObject),
    Array(CstArray),
}

/// The container at `segment` under `container`: made (as an object) when
/// missing and `create` says to.
fn json_child(
    container: &Container,
    segment: &str,
    create: bool,
) -> Result<Option<Container>, String> {
    match container {
        Container::Object(obj) => match obj.get(segment) {
            Some(prop) => {
                let value = prop.value().ok_or("property has no value")?;
                if let Some(o) = value.as_object() {
                    Ok(Some(Container::Object(o)))
                } else if let Some(a) = value.as_array() {
                    Ok(Some(Container::Array(a)))
                } else {
                    Err(format!(
                        "cannot traverse `{segment}`: value is not an object"
                    ))
                }
            }
            None if create => Ok(Some(Container::Object(obj.object_value_or_set(segment)))),
            None => Ok(None),
        },
        Container::Array(arr) => {
            let i =
                index(segment).ok_or_else(|| format!("`{segment}` is not a valid array index"))?;
            let Some(element) = arr.elements().into_iter().nth(i) else {
                return if create {
                    Err(format!("array element {i} does not exist"))
                } else {
                    Ok(None)
                };
            };
            if let Some(o) = element.as_object() {
                Ok(Some(Container::Object(o)))
            } else if let Some(a) = element.as_array() {
                Ok(Some(Container::Array(a)))
            } else {
                Err(format!(
                    "cannot traverse element {i}: value is not an object"
                ))
            }
        }
    }
}

fn json_container(
    root: &CstRootNode,
    path: &[String],
    create: bool,
) -> Result<Option<Container>, String> {
    let mut container = match root.value() {
        Some(v) if v.as_array().is_some() => Container::Array(v.as_array().expect("checked")),
        Some(v) if v.as_object().is_none() => {
            return Err("root JSON value must be an object".to_string());
        }
        _ => Container::Object(root.object_value_or_set()),
    };
    for segment in path {
        match json_child(&container, segment, create)? {
            Some(next) => container = next,
            None => return Ok(None),
        }
    }
    Ok(Some(container))
}

fn json_set(text: &str, path: &[String], value: &Value) -> Result<String, String> {
    let root = json_root(text)?;
    let (last, parents) = path.split_last().ok_or("path is empty")?;
    let container = json_container(&root, parents, true)?.expect("made when missing");
    let input = json_input(value);
    match container {
        Container::Object(obj) => match obj.get(last) {
            Some(prop) => prop.set_value(input),
            None => {
                obj.append(last, input);
            }
        },
        Container::Array(arr) => {
            let i = index(last).ok_or_else(|| format!("`{last}` is not a valid array index"))?;
            let elements = arr.elements();
            match i.cmp(&elements.len()) {
                std::cmp::Ordering::Less => {
                    elements.into_iter().nth(i).expect("in range").remove();
                    arr.insert(i, input);
                }
                std::cmp::Ordering::Equal => {
                    arr.append(input);
                }
                std::cmp::Ordering::Greater => {
                    return Err(format!("array index {i} is out of bounds"));
                }
            }
        }
    }
    Ok(root.to_string())
}

fn json_remove(text: &str, path: &[String]) -> Result<(String, bool), String> {
    let root = json_root(text)?;
    let (last, parents) = path.split_last().ok_or("path is empty")?;
    let Some(container) = json_container(&root, parents, false)? else {
        return Ok((text.to_string(), false));
    };
    let removed = match container {
        Container::Object(obj) => match obj.get(last) {
            Some(prop) => {
                prop.remove();
                true
            }
            None => false,
        },
        Container::Array(arr) => {
            match index(last).and_then(|i| arr.elements().into_iter().nth(i)) {
                Some(element) => {
                    element.remove();
                    true
                }
                None => false,
            }
        }
    };
    Ok((root.to_string(), removed))
}

fn json_input(value: &Value) -> CstInputValue {
    match value {
        Value::Null => CstInputValue::Null,
        Value::Bool(b) => CstInputValue::Bool(*b),
        Value::Number(n) => CstInputValue::Number(n.to_string()),
        Value::String(s) => CstInputValue::String(s.clone()),
        Value::Array(items) => CstInputValue::Array(items.iter().map(json_input).collect()),
        Value::Object(members) => CstInputValue::Object(
            members
                .iter()
                .map(|(k, v)| (k.clone(), json_input(v)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn p(text: &str) -> Vec<String> {
        path(text).unwrap()
    }

    #[test]
    fn paths_are_dotted_with_indexes_or_pointers() {
        assert_eq!(p("max_items"), ["max_items"]);
        assert_eq!(p("promo.code"), ["promo", "code"]);
        assert_eq!(p("rules[0].id"), ["rules", "0", "id"]);
        assert_eq!(p("grid[1][2]"), ["grid", "1", "2"]);
        assert_eq!(p("/a~1b/0"), ["a/b", "0"]);
        assert!(path("").is_err());
        assert!(path("a..b").is_err());
        assert!(path("a[x]").is_err());
        assert!(path("a[0").is_err());
    }

    const TOML: &str = "\
# Checkout limits.
max_items = 50 # per order
currencies = [\"USD\", \"EUR\"]

[promo] # the running promotion
code = \"FALL26\"
";

    #[test]
    fn toml_keeps_what_it_does_not_change() {
        let out = set(Format::Toml, TOML, &p("max_items"), &json!(5)).unwrap();
        assert_eq!(out, TOML.replace("max_items = 50", "max_items = 5"));

        let out = set(Format::Toml, TOML, &p("promo.discount"), &json!(10)).unwrap();
        assert_eq!(out, format!("{TOML}discount = 10\n"));

        let out = set(Format::Toml, TOML, &p("currencies[2]"), &json!("SEK")).unwrap();
        assert!(
            out.contains("currencies = [\"USD\", \"EUR\", \"SEK\"]"),
            "{out}"
        );
        assert!(out.starts_with("# Checkout limits.\n"));
    }

    #[test]
    fn toml_makes_tables_along_the_way() {
        let out = set(
            Format::Toml,
            "max_items = 5\n",
            &p("limits.daily.orders"),
            &json!(3),
        )
        .unwrap();
        assert_eq!(out, "max_items = 5\n\n[limits.daily]\norders = 3\n");
        let out = set(
            Format::Toml,
            "",
            &p("promo"),
            &json!({"code": "A", "tags": ["x"]}),
        )
        .unwrap();
        assert_eq!(out, "[promo]\ncode = \"A\"\ntags = [\"x\"]\n");
        assert!(set(Format::Toml, "", &p("a"), &json!(null)).is_err());
    }

    #[test]
    fn toml_removal_keeps_the_comments_above() {
        let text = "# Checkout limits.\nmax_items = 50\nmin_items = 1\n";
        let (out, _) = remove(Format::Toml, text, &p("max_items")).unwrap();
        assert_eq!(out, "# Checkout limits.\nmin_items = 1\n");
        let (out, _) = remove(
            Format::Toml,
            "# Checkout limits.\nmax_items = 50\n",
            &p("max_items"),
        )
        .unwrap();
        assert_eq!(out, "# Checkout limits.\n");
    }

    #[test]
    fn toml_removes_and_says_whether_it_did() {
        let (out, removed) = remove(Format::Toml, TOML, &p("promo.code")).unwrap();
        assert!(removed);
        assert!(!out.contains("FALL26"));
        assert!(out.contains("[promo] # the running promotion"));
        let (out, removed) = remove(Format::Toml, TOML, &p("nothing.here")).unwrap();
        assert!(!removed);
        assert_eq!(out, TOML);
    }

    const JSON: &str =
        "{\n  \"max_items\": 50,\n  \"promo\": {\n    \"code\": \"FALL26\"\n  }\n}\n";

    #[test]
    fn json_keeps_what_it_does_not_change() {
        let out = set(Format::Json, JSON, &p("max_items"), &json!(5)).unwrap();
        assert_eq!(out, JSON.replace("50", "5"));

        let out = set(Format::Json, JSON, &p("promo.discount"), &json!(10)).unwrap();
        assert_eq!(
            out,
            "{\n  \"max_items\": 50,\n  \"promo\": {\n    \"code\": \"FALL26\",\n    \"discount\": 10\n  }\n}\n"
        );

        let out = set(Format::Json, "{}", &p("limits.daily"), &json!(3)).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!({"limits": {"daily": 3}})
        );
    }

    #[test]
    fn json_removes_and_says_whether_it_did() {
        let (out, removed) = remove(Format::Json, JSON, &p("promo")).unwrap();
        assert!(removed);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!({"max_items": 50})
        );
        let (_, removed) = remove(Format::Json, JSON, &p("promo.discount")).unwrap();
        assert!(!removed);
    }

    #[test]
    fn edited_files_read_back_as_the_value_set() {
        for (format, text) in [(Format::Toml, TOML), (Format::Json, JSON)] {
            let out = set(format, text, &p("promo.tags"), &json!(["a", "b"])).unwrap();
            let read = super::super::parse(format, &out).unwrap().value;
            assert_eq!(
                read["promo"]["tags"],
                json!(["a", "b"]),
                "{format:?}: {out}"
            );
            assert_eq!(read["promo"]["code"], json!("FALL26"));
        }
    }
}
