//! TOML with positions, through `toml_edit`'s spanned documents.
//!
//! A datetime becomes its RFC 3339 string: JSON has no datetime, and that is
//! the form the SDKs' timestamp types read.

use serde_json::{Map, Number, Value};
use toml_edit::{ImDocument, Item, Table};

use super::{ParseError, Parsed, Position, Positions};
use crate::pointer;

pub(super) fn parse(text: &str) -> Result<Parsed, ParseError> {
    let lines = LineIndex::new(text);
    let doc: ImDocument<String> = text.parse().map_err(|e: toml_edit::TomlError| ParseError {
        message: e.message().trim_end().to_string(),
        position: e.span().map(|s| lines.position(s.start)),
    })?;
    let mut c = Converter {
        lines,
        positions: Positions::default(),
    };
    c.positions
        .0
        .insert(String::new(), Position { line: 1, column: 1 });
    let value = c.table(doc.as_table(), "")?;
    Ok(Parsed {
        value,
        positions: c.positions,
    })
}

struct Converter {
    lines: LineIndex,
    positions: Positions,
}

impl Converter {
    fn mark(&mut self, at: &str, span: Option<std::ops::Range<usize>>) {
        if let Some(span) = span {
            let position = self.lines.position(span.start);
            self.positions.0.entry(at.to_string()).or_insert(position);
        }
    }

    fn table(&mut self, table: &Table, at: &str) -> Result<Value, ParseError> {
        let mut map = Map::new();
        for (key, item) in table.iter() {
            let here = pointer::push(at, key);
            if let Some((k, _)) = table.get_key_value(key) {
                self.mark(&here, k.span());
            }
            self.mark(&here, item.span());
            if let Some(value) = self.item(item, &here)? {
                map.insert(key.to_string(), value);
            }
        }
        Ok(Value::Object(map))
    }

    fn item(&mut self, item: &Item, at: &str) -> Result<Option<Value>, ParseError> {
        Ok(Some(match item {
            Item::None => return Ok(None),
            Item::Value(v) => self.value(v, at)?,
            Item::Table(t) => self.table(t, at)?,
            Item::ArrayOfTables(tables) => {
                let mut items = Vec::new();
                for (i, t) in tables.iter().enumerate() {
                    let here = pointer::push_index(at, i);
                    self.mark(&here, t.span());
                    items.push(self.table(t, &here)?);
                }
                Value::Array(items)
            }
        }))
    }

    fn value(&mut self, value: &toml_edit::Value, at: &str) -> Result<Value, ParseError> {
        use toml_edit::Value as V;
        self.mark(at, value.span());
        Ok(match value {
            V::String(s) => Value::String(s.value().clone()),
            V::Integer(i) => Value::from(*i.value()),
            V::Float(f) => match Number::from_f64(*f.value()) {
                Some(n) => Value::Number(n),
                None => {
                    return Err(ParseError {
                        message: format!("{} cannot be represented as a JSON number", f.value()),
                        position: value.span().map(|s| self.lines.position(s.start)),
                    });
                }
            },
            V::Boolean(b) => Value::Bool(*b.value()),
            V::Datetime(d) => Value::String(d.value().to_string()),
            V::Array(items) => {
                let mut out = Vec::new();
                for (i, item) in items.iter().enumerate() {
                    out.push(self.value(item, &pointer::push_index(at, i))?);
                }
                Value::Array(out)
            }
            V::InlineTable(t) => {
                let mut map = Map::new();
                for (key, v) in t.iter() {
                    let here = pointer::push(at, key);
                    if let Some((k, _)) = t.get_key_value(key) {
                        self.mark(&here, k.span());
                    }
                    map.insert(key.to_string(), self.value(v, &here)?);
                }
                Value::Object(map)
            }
        })
    }
}

/// Byte offsets to lines and columns.
pub(super) struct LineIndex {
    text: String,
    starts: Vec<usize>,
}

impl LineIndex {
    pub(super) fn new(text: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        LineIndex {
            text: text.to_string(),
            starts,
        }
    }

    pub(super) fn position(&self, offset: usize) -> Position {
        let line = self
            .starts
            .partition_point(|&s| s <= offset)
            .saturating_sub(1);
        let start = self.starts[line];
        let column = self
            .text
            .get(start..offset.min(self.text.len()))
            .map_or(0, |s| s.chars().count());
        Position {
            line: line as u32 + 1,
            column: column as u32 + 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn tables_inline_tables_and_arrays_of_tables() {
        let text = r#"
[checkout]
max_items = 50
currencies = ["USD", "EUR"]
promo = { code = "FALL26", discount = 10 }
starts = 2026-10-01T00:00:00Z

[[checkout.rules]]
id = "a"

[[checkout.rules]]
id = "b"
"#;
        let parsed = parse(text).unwrap();
        assert_eq!(
            parsed.value,
            json!({"checkout": {
                "max_items": 50,
                "currencies": ["USD", "EUR"],
                "promo": {"code": "FALL26", "discount": 10},
                "starts": "2026-10-01T00:00:00Z",
                "rules": [{"id": "a"}, {"id": "b"}],
            }})
        );
        let at = |p: &str| parsed.positions.0.get(p).map(|p| (p.line, p.column));
        assert_eq!(at("/checkout/max_items"), Some((3, 1)));
        assert_eq!(at("/checkout/promo/discount"), Some((5, 28)));
        assert_eq!(at("/checkout/rules/1/id"), Some((12, 1)));
    }

    #[test]
    fn syntax_errors_say_where() {
        let err = parse("[checkout]\nmax_items = \n").unwrap_err();
        assert_eq!(err.position.map(|p| p.line), Some(2));
    }
}
