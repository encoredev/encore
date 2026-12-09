//! JSON with positions: a small recursive-descent parser, since serde_json
//! keeps none. Numbers are read by serde_json, so they come out exactly as it
//! would read them.

use serde_json::{Map, Number, Value};

use super::{ParseError, Parsed, Position, Positions};
use crate::pointer;

pub(super) fn parse(text: &str) -> Result<Parsed, ParseError> {
    let mut p = Parser {
        text,
        bytes: text.as_bytes(),
        at: 0,
        line: 1,
        line_start: 0,
        positions: Positions::default(),
    };
    p.skip_ws();
    if p.at == p.bytes.len() {
        // An empty file sets nothing.
        return Ok(Parsed {
            value: Value::Object(Map::new()),
            positions: p.positions,
        });
    }
    let value = p.value("", 0)?;
    p.skip_ws();
    if p.at != p.bytes.len() {
        return Err(p.error("unexpected text after the JSON value"));
    }
    Ok(Parsed {
        value,
        positions: p.positions,
    })
}

const MAX_NESTING: u32 = 256;

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    at: usize,
    line: u32,
    line_start: usize,
    positions: Positions,
}

impl Parser<'_> {
    fn position(&self) -> Position {
        Position {
            line: self.line,
            column: self.text[self.line_start..self.at].chars().count() as u32 + 1,
        }
    }

    fn error(&self, message: impl Into<String>) -> ParseError {
        ParseError {
            message: message.into(),
            position: Some(self.position()),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn bump(&mut self) {
        if self.peek() == Some(b'\n') {
            self.line += 1;
            self.line_start = self.at + 1;
        }
        self.at += 1;
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.bump();
        }
    }

    fn expect(&mut self, b: u8) -> Result<(), ParseError> {
        if self.peek() == Some(b) {
            self.bump();
            Ok(())
        } else {
            Err(self.error(format!("expected `{}`", b as char)))
        }
    }

    fn value(&mut self, at: &str, depth: u32) -> Result<Value, ParseError> {
        if depth > MAX_NESTING {
            return Err(self.error("nested too deeply"));
        }
        let here = self.position();
        self.positions.0.entry(at.to_string()).or_insert(here);
        match self.peek() {
            Some(b'{') => self.object(at, depth),
            Some(b'[') => self.array(at, depth),
            Some(b'"') => self.string().map(Value::String),
            Some(b't') => self.word("true", Value::Bool(true)),
            Some(b'f') => self.word("false", Value::Bool(false)),
            Some(b'n') => self.word("null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.error("expected a JSON value")),
            None => Err(self.error("unexpected end of file")),
        }
    }

    fn word(&mut self, word: &str, value: Value) -> Result<Value, ParseError> {
        if self.text[self.at..].starts_with(word) {
            for _ in 0..word.len() {
                self.bump();
            }
            Ok(value)
        } else {
            Err(self.error("expected a JSON value"))
        }
    }

    fn number(&mut self) -> Result<Value, ParseError> {
        let start = self.at;
        while matches!(
            self.peek(),
            Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
        ) {
            self.bump();
        }
        let text = &self.text[start..self.at];
        serde_json::from_str::<Number>(text)
            .map(Value::Number)
            .map_err(|_| ParseError {
                message: format!("`{text}` is not a valid number"),
                position: Some(self.position()),
            })
    }

    fn string(&mut self) -> Result<String, ParseError> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let Some(c) = self.text[self.at..].chars().next() else {
                return Err(self.error("unterminated string"));
            };
            match c {
                '"' => {
                    self.bump();
                    return Ok(out);
                }
                '\\' => {
                    self.bump();
                    let Some(e) = self.peek() else {
                        return Err(self.error("unterminated string"));
                    };
                    self.bump();
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let first = self.hex4()?;
                            let c = if (0xD800..0xDC00).contains(&first) {
                                if !self.text[self.at..].starts_with("\\u") {
                                    return Err(self.error("unpaired surrogate in string"));
                                }
                                self.bump();
                                self.bump();
                                let second = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&second) {
                                    return Err(self.error("unpaired surrogate in string"));
                                }
                                char::from_u32(
                                    0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00),
                                )
                            } else {
                                char::from_u32(first)
                            };
                            out.push(c.ok_or_else(|| self.error("invalid escape in string"))?);
                        }
                        _ => return Err(self.error("invalid escape in string")),
                    }
                }
                c if (c as u32) < 0x20 => {
                    return Err(self.error("control character in string"));
                }
                c => {
                    out.push(c);
                    for _ in 0..c.len_utf8() {
                        self.bump();
                    }
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, ParseError> {
        let digits = self.text.get(self.at..self.at + 4).unwrap_or("");
        let n = u32::from_str_radix(digits, 16).map_err(|_| self.error("invalid \\u escape"))?;
        for _ in 0..4 {
            self.bump();
        }
        Ok(n)
    }

    fn object(&mut self, at: &str, depth: u32) -> Result<Value, ParseError> {
        self.expect(b'{')?;
        let mut map = Map::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.bump();
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            let key_position = self.position();
            if self.peek() != Some(b'"') {
                return Err(self.error("expected a string key"));
            }
            let key = self.string()?;
            if map.contains_key(&key) {
                return Err(ParseError {
                    message: format!("duplicate key `{key}`"),
                    position: Some(key_position),
                });
            }
            let here = pointer::push(at, &key);
            self.positions.0.insert(here.clone(), key_position);
            self.skip_ws();
            self.expect(b':')?;
            self.skip_ws();
            let value = self.value(&here, depth + 1)?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.bump(),
                Some(b'}') => {
                    self.bump();
                    return Ok(Value::Object(map));
                }
                _ => return Err(self.error("expected `,` or `}`")),
            }
        }
    }

    fn array(&mut self, at: &str, depth: u32) -> Result<Value, ParseError> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.bump();
            return Ok(Value::Array(items));
        }
        loop {
            self.skip_ws();
            let here = pointer::push_index(at, items.len());
            items.push(self.value(&here, depth + 1)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.bump(),
                Some(b']') => {
                    self.bump();
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.error("expected `,` or `]`")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn values_match_serde_json_and_keys_have_positions() {
        let text = "{\n  \"checkout\": {\n    \"max_items\": 50,\n    \"tags\": [\"a\", \"\\u00e9\\ud83d\\ude00\"],\n    \"ratio\": -1.5e2\n  }\n}\n";
        let parsed = parse(text).unwrap();
        assert_eq!(parsed.value, serde_json::from_str::<Value>(text).unwrap());
        assert_eq!(parsed.value["checkout"]["tags"][1], json!("é😀"));
        let at = |p: &str| {
            parsed
                .positions
                .0
                .get(p)
                .copied()
                .map(|p| (p.line, p.column))
        };
        assert_eq!(at("/checkout"), Some((2, 3)));
        assert_eq!(at("/checkout/max_items"), Some((3, 5)));
        assert_eq!(at("/checkout/tags/1"), Some((4, 19)));
    }

    #[test]
    fn errors_say_where() {
        let err = parse("{\n  \"a\": 1,\n  \"a\": 2\n}").unwrap_err();
        assert_eq!(err.message, "duplicate key `a`");
        assert_eq!(err.position, Some(Position { line: 3, column: 3 }));
        let err = parse("{\"a\": tru}").unwrap_err();
        assert_eq!(err.position.map(|p| p.column), Some(7));
        assert!(parse("[1, 2,]").is_err());
        assert!(parse("{} {}").is_err());
    }

    #[test]
    fn an_empty_file_sets_nothing() {
        assert_eq!(parse("  \n").unwrap().value, json!({}));
    }
}
