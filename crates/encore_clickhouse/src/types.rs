//! ClickHouse data types, parsed from the names the server gives them in a
//! `RowBinaryWithNamesAndTypes` header (`Nullable(DateTime64(3, 'UTC'))`,
//! `Tuple(a String, b Array(UInt8))`, `Enum8('x' = 1, 'y' = 2)`, …).

use std::fmt;
use std::sync::Arc;

use crate::Error;

/// A column's type, as far as decoding it needs. Wrappers that don't change
/// the binary form (`LowCardinality`, `SimpleAggregateFunction`) and aliases
/// (`Nested`, the geo types, `Object('json')`) are resolved while parsing.
#[derive(Debug, Clone, PartialEq)]
pub enum Type {
    Bool,
    Int8,
    Int16,
    Int32,
    Int64,
    Int128,
    Int256,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    UInt128,
    UInt256,
    Float32,
    Float64,
    BFloat16,
    /// `Decimal(P, S)` and its sized aliases. The width in bytes follows from
    /// the precision.
    Decimal {
        precision: u8,
        scale: u8,
    },
    String,
    FixedString(usize),
    Uuid,
    Date,
    Date32,
    DateTime(Option<Arc<str>>),
    DateTime64(u8, Option<Arc<str>>),
    Time,
    Time64(u8),
    Enum8(Vec<(String, i8)>),
    Enum16(Vec<(String, i16)>),
    Ipv4,
    Ipv6,
    Nullable(Box<Type>),
    Array(Box<Type>),
    /// Element names are set for a named tuple.
    Tuple(Vec<(Option<String>, Type)>),
    Map(Box<Type>, Box<Type>),
    /// In the order the server names them, which is the discriminators'.
    Variant(Vec<Type>),
    /// `JSON`, read as its text (`output_format_binary_write_json_as_string`).
    Json,
    /// `Interval*`: an Int64 count of its unit.
    Interval,
    Nothing,
    /// Types the decoder refuses, by name: `Dynamic`, `AggregateFunction(...)`.
    Unsupported(String),
}

impl Type {
    /// Parses a type name as ClickHouse prints it.
    pub fn parse(name: &str) -> Result<Type, Error> {
        let mut p = Parser {
            s: name.as_bytes(),
            pos: 0,
            src: name,
            depth: 0,
        };
        let ty = p.ty()?;
        p.ws();
        if p.pos != p.s.len() {
            return Err(p.err("unexpected trailing input"));
        }
        Ok(ty)
    }

    /// Whether the type is `Nullable(...)`.
    pub fn is_nullable(&self) -> bool {
        matches!(self, Type::Nullable(_))
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn list<T>(
            f: &mut fmt::Formatter<'_>,
            items: &[T],
            each: impl Fn(&mut fmt::Formatter<'_>, &T) -> fmt::Result,
        ) -> fmt::Result {
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                each(f, it)?;
            }
            Ok(())
        }
        fn tz(f: &mut fmt::Formatter<'_>, tz: &Option<Arc<str>>) -> fmt::Result {
            match tz {
                Some(tz) => write!(f, "'{}'", tz.replace('\'', "\\'")),
                None => Ok(()),
            }
        }
        match self {
            Type::Bool => f.write_str("Bool"),
            Type::Int8 => f.write_str("Int8"),
            Type::Int16 => f.write_str("Int16"),
            Type::Int32 => f.write_str("Int32"),
            Type::Int64 => f.write_str("Int64"),
            Type::Int128 => f.write_str("Int128"),
            Type::Int256 => f.write_str("Int256"),
            Type::UInt8 => f.write_str("UInt8"),
            Type::UInt16 => f.write_str("UInt16"),
            Type::UInt32 => f.write_str("UInt32"),
            Type::UInt64 => f.write_str("UInt64"),
            Type::UInt128 => f.write_str("UInt128"),
            Type::UInt256 => f.write_str("UInt256"),
            Type::Float32 => f.write_str("Float32"),
            Type::Float64 => f.write_str("Float64"),
            Type::BFloat16 => f.write_str("BFloat16"),
            Type::Decimal { precision, scale } => write!(f, "Decimal({precision}, {scale})"),
            Type::String => f.write_str("String"),
            Type::FixedString(n) => write!(f, "FixedString({n})"),
            Type::Uuid => f.write_str("UUID"),
            Type::Date => f.write_str("Date"),
            Type::Date32 => f.write_str("Date32"),
            Type::DateTime(None) => f.write_str("DateTime"),
            Type::DateTime(z) => {
                f.write_str("DateTime(")?;
                tz(f, z)?;
                f.write_str(")")
            }
            Type::DateTime64(p, None) => write!(f, "DateTime64({p})"),
            Type::DateTime64(p, z) => {
                write!(f, "DateTime64({p}, ")?;
                tz(f, z)?;
                f.write_str(")")
            }
            Type::Time => f.write_str("Time"),
            Type::Time64(p) => write!(f, "Time64({p})"),
            Type::Enum8(v) => {
                f.write_str("Enum8(")?;
                list(f, v, |f, (n, i)| {
                    write!(f, "'{}' = {i}", n.replace('\'', "\\'"))
                })?;
                f.write_str(")")
            }
            Type::Enum16(v) => {
                f.write_str("Enum16(")?;
                list(f, v, |f, (n, i)| {
                    write!(f, "'{}' = {i}", n.replace('\'', "\\'"))
                })?;
                f.write_str(")")
            }
            Type::Ipv4 => f.write_str("IPv4"),
            Type::Ipv6 => f.write_str("IPv6"),
            Type::Nullable(t) => write!(f, "Nullable({t})"),
            Type::Array(t) => write!(f, "Array({t})"),
            Type::Tuple(v) => {
                f.write_str("Tuple(")?;
                list(f, v, |f, (n, t)| match n {
                    Some(n) => write!(f, "{n} {t}"),
                    None => write!(f, "{t}"),
                })?;
                f.write_str(")")
            }
            Type::Map(k, v) => write!(f, "Map({k}, {v})"),
            Type::Variant(v) => {
                f.write_str("Variant(")?;
                list(f, v, |f, t| write!(f, "{t}"))?;
                f.write_str(")")
            }
            Type::Json => f.write_str("JSON"),
            Type::Interval => f.write_str("Int64"),
            Type::Nothing => f.write_str("Nothing"),
            Type::Unsupported(name) => f.write_str(name),
        }
    }
}

/// The deepest a type parses nested: far past any table's, and shallow
/// enough that parsing it, and decoding and encoding its values, which recurse
/// as deep, can't exhaust a thread's stack.
const MAX_DEPTH: usize = 128;

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
    src: &'a str,
    /// How many types the one being parsed is inside.
    depth: usize,
}

impl Parser<'_> {
    fn err(&self, what: &str) -> Error {
        Error::Decode(format!(
            "parse type {:?} at offset {}: {what}",
            self.src, self.pos
        ))
    }

    fn ws(&mut self) {
        while self.pos < self.s.len() && self.s[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.s.get(self.pos).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, c: u8) -> Result<(), Error> {
        if self.eat(c) {
            Ok(())
        } else {
            Err(self.err(&format!("expected '{}'", c as char)))
        }
    }

    fn ident(&mut self) -> Result<String, Error> {
        self.ws();
        // A backquoted or double-quoted identifier, as a named tuple's
        // element may be.
        if let Some(q @ (b'`' | b'"')) = self.s.get(self.pos).copied() {
            return self.quoted(q);
        }
        let start = self.pos;
        while self.pos < self.s.len()
            && (self.s[self.pos].is_ascii_alphanumeric() || self.s[self.pos] == b'_')
        {
            self.pos += 1;
        }
        if start == self.pos {
            return Err(self.err("expected an identifier"));
        }
        Ok(self.src[start..self.pos].to_string())
    }

    /// A quoted string or identifier, with backslash escapes and doubled quotes.
    fn quoted(&mut self, q: u8) -> Result<String, Error> {
        self.ws();
        if self.s.get(self.pos) != Some(&q) {
            return Err(self.err("expected a quoted string"));
        }
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            let Some(&c) = self.s.get(self.pos) else {
                return Err(self.err("unterminated quoted string"));
            };
            self.pos += 1;
            if c == b'\\' {
                let Some(&e) = self.s.get(self.pos) else {
                    return Err(self.err("unterminated escape"));
                };
                self.pos += 1;
                out.push(match e {
                    b'n' => b'\n',
                    b't' => b'\t',
                    b'r' => b'\r',
                    b'0' => 0,
                    b'b' => 8,
                    b'f' => 12,
                    other => other,
                });
            } else if c == q {
                if self.s.get(self.pos) == Some(&q) {
                    self.pos += 1;
                    out.push(q);
                } else {
                    break;
                }
            } else {
                out.push(c);
            }
        }
        String::from_utf8(out).map_err(|_| self.err("quoted string is not UTF-8"))
    }

    fn number(&mut self) -> Result<i64, Error> {
        self.ws();
        let start = self.pos;
        if self.s.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.pos < self.s.len() && self.s[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        self.src[start..self.pos]
            .parse()
            .map_err(|_| self.err("expected a number"))
    }

    fn small<T: TryFrom<i64>>(&mut self) -> Result<T, Error> {
        let n = self.number()?;
        T::try_from(n).map_err(|_| self.err("number out of range"))
    }

    /// Skips a balanced argument list's contents up to its closing paren,
    /// returning the text (for types kept by name).
    fn skip_args(&mut self) -> Result<&str, Error> {
        let start = self.pos;
        let mut depth = 1usize;
        while self.pos < self.s.len() {
            match self.s[self.pos] {
                q @ (b'\'' | b'`' | b'"') => {
                    self.quoted(q)?;
                    continue;
                }
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        let text = &self.src[start..self.pos];
                        self.pos += 1;
                        return Ok(text);
                    }
                }
                _ => {}
            }
            self.pos += 1;
        }
        Err(self.err("unbalanced parentheses"))
    }

    fn ty(&mut self) -> Result<Type, Error> {
        if self.depth >= MAX_DEPTH {
            return Err(self.err(&format!("nested more than {MAX_DEPTH} deep")));
        }
        self.depth += 1;
        let ty = self.nested_ty();
        self.depth -= 1;
        ty
    }

    fn nested_ty(&mut self) -> Result<Type, Error> {
        let start = {
            self.ws();
            self.pos
        };
        let name = self.ident()?;
        let simple = match name.as_str() {
            "Bool" | "Boolean" => Some(Type::Bool),
            "Int8" => Some(Type::Int8),
            "Int16" => Some(Type::Int16),
            "Int32" => Some(Type::Int32),
            "Int64" => Some(Type::Int64),
            "Int128" => Some(Type::Int128),
            "Int256" => Some(Type::Int256),
            "UInt8" => Some(Type::UInt8),
            "UInt16" => Some(Type::UInt16),
            "UInt32" => Some(Type::UInt32),
            "UInt64" => Some(Type::UInt64),
            "UInt128" => Some(Type::UInt128),
            "UInt256" => Some(Type::UInt256),
            "Float32" => Some(Type::Float32),
            "Float64" => Some(Type::Float64),
            "BFloat16" => Some(Type::BFloat16),
            "String" => Some(Type::String),
            "UUID" => Some(Type::Uuid),
            "Date" => Some(Type::Date),
            "Date32" => Some(Type::Date32),
            "Time" => Some(Type::Time),
            "IPv4" => Some(Type::Ipv4),
            "IPv6" => Some(Type::Ipv6),
            "Nothing" => Some(Type::Nothing),
            "Point" => Some(point()),
            "Ring" | "LineString" => Some(Type::Array(Box::new(point()))),
            "Polygon" | "MultiLineString" => {
                Some(Type::Array(Box::new(Type::Array(Box::new(point())))))
            }
            "MultiPolygon" => Some(Type::Array(Box::new(Type::Array(Box::new(Type::Array(
                Box::new(point()),
            )))))),
            n if n.starts_with("Interval") => Some(Type::Interval),
            _ => None,
        };
        if let Some(t) = simple {
            return Ok(t);
        }
        let has_args = self.eat(b'(');
        let ty = match (name.as_str(), has_args) {
            ("DateTime", false) => Type::DateTime(None),
            ("DateTime", true) => {
                let tz = self.quoted(b'\'')?;
                self.expect(b')')?;
                Type::DateTime(Some(tz.into()))
            }
            ("DateTime64", true) => {
                let p = self.small()?;
                let tz = if self.eat(b',') {
                    Some(self.quoted(b'\'')?.into())
                } else {
                    None
                };
                self.expect(b')')?;
                Type::DateTime64(p, tz)
            }
            ("Time64", true) => {
                let p = self.small()?;
                self.expect(b')')?;
                Type::Time64(p)
            }
            ("FixedString", true) => {
                let n = self.small()?;
                self.expect(b')')?;
                Type::FixedString(n)
            }
            ("Decimal", true) => {
                let precision = self.small()?;
                let scale = if self.eat(b',') { self.small()? } else { 0 };
                self.expect(b')')?;
                Type::Decimal { precision, scale }
            }
            (sized @ ("Decimal32" | "Decimal64" | "Decimal128" | "Decimal256"), true) => {
                let scale = self.small()?;
                self.expect(b')')?;
                let precision = match sized {
                    "Decimal32" => 9,
                    "Decimal64" => 18,
                    "Decimal128" => 38,
                    _ => 76,
                };
                Type::Decimal { precision, scale }
            }
            ("Enum8", true) => Type::Enum8(self.enum_values()?),
            ("Enum16", true) => Type::Enum16(self.enum_values()?),
            ("Nullable", true) => {
                let t = self.ty()?;
                self.expect(b')')?;
                Type::Nullable(Box::new(t))
            }
            ("LowCardinality", true) => {
                let t = self.ty()?;
                self.expect(b')')?;
                t
            }
            ("Array", true) => {
                let t = self.ty()?;
                self.expect(b')')?;
                Type::Array(Box::new(t))
            }
            ("Map", true) => {
                let k = self.ty()?;
                self.expect(b',')?;
                let v = self.ty()?;
                self.expect(b')')?;
                Type::Map(Box::new(k), Box::new(v))
            }
            ("Tuple", true) => Type::Tuple(self.elements()?),
            ("Nested", true) => Type::Array(Box::new(Type::Tuple(self.elements()?))),
            ("Variant", true) => {
                let mut v = vec![self.ty()?];
                while self.eat(b',') {
                    v.push(self.ty()?);
                }
                self.expect(b')')?;
                Type::Variant(v)
            }
            ("SimpleAggregateFunction", true) => {
                // The function's name (with parameters, maybe), then the type.
                self.ident()?;
                if self.eat(b'(') {
                    self.skip_args()?;
                }
                self.expect(b',')?;
                let t = self.ty()?;
                self.expect(b')')?;
                t
            }
            ("JSON" | "Object", true) => {
                self.skip_args()?;
                Type::Json
            }
            ("JSON", false) => Type::Json,
            (_, true) => {
                self.skip_args()?;
                Type::Unsupported(self.src[start..self.pos].to_string())
            }
            ("Dynamic", false) => Type::Unsupported(name),
            (_, false) => return Err(self.err(&format!("unknown type {name}"))),
        };
        Ok(ty)
    }

    fn enum_values<T: TryFrom<i64>>(&mut self) -> Result<Vec<(String, T)>, Error> {
        let mut v = Vec::new();
        loop {
            let name = self.quoted(b'\'')?;
            self.expect(b'=')?;
            v.push((name, self.small()?));
            if !self.eat(b',') {
                break;
            }
        }
        self.expect(b')')?;
        Ok(v)
    }

    /// A tuple's elements: types, or `name Type` pairs.
    fn elements(&mut self) -> Result<Vec<(Option<String>, Type)>, Error> {
        let mut v = Vec::new();
        loop {
            // A name is an identifier followed by a type (not by `(`, `,`
            // or `)`, which would make the identifier the type itself).
            let save = self.pos;
            let named = match self.ident() {
                Ok(id) => {
                    let after = self.pos;
                    let follows_type = matches!(self.peek(), Some(c) if c.is_ascii_alphabetic() || c == b'`' || c == b'"')
                        && self.s[after..]
                            .first()
                            .is_some_and(|c| c.is_ascii_whitespace());
                    if follows_type {
                        Some(id)
                    } else {
                        self.pos = save;
                        None
                    }
                }
                Err(_) => {
                    self.pos = save;
                    None
                }
            };
            let t = self.ty()?;
            v.push((named, t));
            if !self.eat(b',') {
                break;
            }
        }
        self.expect(b')')?;
        Ok(v)
    }
}

fn point() -> Type {
    Type::Tuple(vec![(None, Type::Float64), (None, Type::Float64)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn round(name: &str, want: &str) {
        let t = Type::parse(name).unwrap();
        assert_eq!(t.to_string(), want, "{name}");
    }

    fn nested(wrapper: &str, depth: usize) -> String {
        format!("{}UInt8{}", wrapper.repeat(depth), ")".repeat(depth))
    }

    /// A type nested deeper than any table's is refused, not parsed until the
    /// stack runs out.
    #[test]
    fn types_nest_at_most_max_depth() {
        let deepest = nested("Array(", MAX_DEPTH - 1);
        assert_eq!(Type::parse(&deepest).unwrap().to_string(), deepest);
        for wrapper in [
            "Array(",
            "Nullable(",
            "Map(String, ",
            "Variant(String, ",
            "Tuple(a ",
        ] {
            let err = Type::parse(&nested(wrapper, MAX_DEPTH)).unwrap_err();
            assert!(
                err.to_string().contains("nested more than"),
                "{wrapper}: {err}"
            );
        }
        assert!(Type::parse(&nested("Array(", 1_000_000)).is_err());
    }

    #[test]
    fn parses_types() {
        round("UInt64", "UInt64");
        round("Nullable(String)", "Nullable(String)");
        round("LowCardinality(Nullable(String))", "Nullable(String)");
        round("DateTime64(3, 'UTC')", "DateTime64(3, 'UTC')");
        round("DateTime('Europe/Oslo')", "DateTime('Europe/Oslo')");
        round("Decimal(10, 2)", "Decimal(10, 2)");
        round("Decimal64(4)", "Decimal(18, 4)");
        round(
            "Enum8('a' = 1, 'b\\'c' = -2)",
            "Enum8('a' = 1, 'b\\'c' = -2)",
        );
        round(
            "Map(String, Array(Tuple(UInt8, Nullable(Float64))))",
            "Map(String, Array(Tuple(UInt8, Nullable(Float64))))",
        );
        round(
            "Tuple(a String, b Array(UInt8))",
            "Tuple(a String, b Array(UInt8))",
        );
        round(
            "Nested(x UInt32, y String)",
            "Array(Tuple(x UInt32, y String))",
        );
        round("Variant(String, UInt64)", "Variant(String, UInt64)");
        round(
            "SimpleAggregateFunction(anyLast, Nullable(String))",
            "Nullable(String)",
        );
        round(
            "SimpleAggregateFunction(quantiles(0.5, 0.9), Array(Float64))",
            "Array(Float64)",
        );
        round("Point", "Tuple(Float64, Float64)");
        round("JSON(max_dynamic_paths = 10)", "JSON");
        round("Object('json')", "JSON");
        round("IntervalSecond", "Int64");
        assert!(matches!(
            Type::parse("AggregateFunction(uniq, UInt64)").unwrap(),
            Type::Unsupported(_)
        ));
        assert!(matches!(
            Type::parse("Dynamic").unwrap(),
            Type::Unsupported(_)
        ));
        assert!(Type::parse("Nope").is_err());
        assert!(Type::parse("Array(UInt8").is_err());
    }
}
