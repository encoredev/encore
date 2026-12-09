//! Go's `strconv.Unquote`, for string literals.

/// The value of a Go string literal, interpreted (`"…"`) or raw (`` `…` ``),
/// as `strconv.Unquote` gives it: every escape decoded, a raw literal's
/// carriage returns dropped. `None` for text that isn't a valid literal.
///
/// A `\x` or octal escape is one byte; a value those leave invalid UTF-8
/// holds U+FFFD for the bad bytes, as Rust strings are UTF-8.
pub fn unquote(lit: &str) -> Option<String> {
    if let Some(inner) = lit.strip_prefix('`') {
        let inner = inner.strip_suffix('`')?;
        if inner.contains('`') {
            return None;
        }
        return Some(inner.replace('\r', ""));
    }
    let inner = lit.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = Vec::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' | '\n' => return None,
            '\\' => {}
            c => {
                push_char(&mut out, c);
                continue;
            }
        }
        match chars.next()? {
            'a' => out.push(0x07),
            'b' => out.push(0x08),
            'f' => out.push(0x0c),
            'n' => out.push(b'\n'),
            'r' => out.push(b'\r'),
            't' => out.push(b'\t'),
            'v' => out.push(0x0b),
            '\\' => out.push(b'\\'),
            '"' => out.push(b'"'),
            first @ '0'..='7' => {
                let value = first.to_digit(8)? * 64 + digits(&mut chars, 2, 8)?;
                out.push(u8::try_from(value).ok()?);
            }
            'x' => out.push(digits(&mut chars, 2, 16)? as u8),
            'u' => push_char(&mut out, char::from_u32(digits(&mut chars, 4, 16)?)?),
            'U' => push_char(&mut out, char::from_u32(digits(&mut chars, 8, 16)?)?),
            _ => return None,
        }
    }
    Some(match String::from_utf8(out) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

fn push_char(out: &mut Vec<u8>, c: char) {
    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
}

/// The value of the next `n` digits in `radix`.
fn digits(chars: &mut std::str::Chars<'_>, n: usize, radix: u32) -> Option<u32> {
    let mut value = 0;
    for _ in 0..n {
        value = value * radix + chars.next()?.to_digit(radix)?;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::unquote;

    #[test]
    fn decodes_every_escape() {
        assert_eq!(unquote(r#""plain""#).as_deref(), Some("plain"));
        assert_eq!(
            unquote(r#""\a\b\f\n\r\t\v\\\"""#).as_deref(),
            Some("\x07\x08\x0c\n\r\t\x0b\\\"")
        );
        assert_eq!(unquote(r#""foo-bar""#).as_deref(), Some("foo-bar"));
        assert_eq!(unquote(r#""foo\U0000002dbar""#).as_deref(), Some("foo-bar"));
        assert_eq!(unquote(r#""foo\x2dbar""#).as_deref(), Some("foo-bar"));
        assert_eq!(unquote(r#""foo\055bar""#).as_deref(), Some("foo-bar"));
        assert_eq!(unquote(r#""é\xc3\xa9""#).as_deref(), Some("éé"));
        assert_eq!(unquote(r#""\xff""#).as_deref(), Some("\u{fffd}"));
    }

    #[test]
    fn raw_literals_are_verbatim_less_carriage_returns() {
        assert_eq!(unquote("`a\\nb`").as_deref(), Some("a\\nb"));
        assert_eq!(unquote("`a\r\nb`").as_deref(), Some("a\nb"));
    }

    #[test]
    fn refuses_what_strconv_refuses() {
        for bad in [
            r#""\'""#,
            r#""\q""#,
            r#""\400""#,
            r#""\x2""#,
            r#""\ud800""#,
            r#""\U00110000""#,
            r#""a"b""#,
            "\"a\nb\"",
            r#""\""#,
            "\"",
            "plain",
        ] {
            assert_eq!(unquote(bad), None, "{bad}");
        }
    }
}
