//! Redacting the values of a form's Sensitive fields as its bytes pass:
//! `application/x-www-form-urlencoded`, `k=v(&k=v)*`. Each value whose
//! field a rule names is replaced with [`REPLACEMENT`] the moment it
//! begins, everything else copied to the recorded copy byte for byte.
//!
//! A key is compared percent-decoded, `+` a space, up to its first `[`: a
//! field's deep-object forms, `card[number]` or `card%5Bnumber%5D`, are the
//! field's. Only the key being read is held, cut past the longest name.
//!
//! A form's bytes are letters, digits, `-._~*+[]`, and `%` escapes of two
//! hex digits; each pair has a non-empty key and one `=`. A whole-form
//! rule replaces the entire form with `REDACTED`, including its keys.
//! Invalid input is [`Error`].

/// What a redacted value is replaced with, URL-safe.
pub const REPLACEMENT: &[u8] = b"REDACTED";

/// The bytes are not a form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error;

/// Whether a form can start with `c`.
pub fn can_start(c: u8) -> bool {
    (is_plain(c) && c != b'[' && c != b']') || c == b'%'
}

/// Whether `c` stands for itself in a form.
fn is_plain(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'~' | b'*' | b'+' | b'[' | b']')
}

/// A form's reader, fed its bytes as they come.
#[derive(Debug)]
pub struct Form {
    /// Whether it is reading a value, and whether that value is redacted.
    in_value: bool,
    whole: bool,
    redacting: bool,
    /// The key being read, decoded, up to `max_name` bytes and one more, and
    /// whether a `[` ended its name.
    key: Vec<u8>,
    named: bool,
    key_len: usize,
    /// A `%` escape's hex digits read, and its value so far.
    escape: Option<(u8, u8)>,
    max_name: usize,
    read: usize,
}

impl Form {
    /// Redacts the entire form when `whole`, otherwise the values of `fields`.
    pub fn new(fields: &[String], whole: bool) -> Self {
        Form {
            in_value: false,
            whole,
            redacting: false,
            key: Vec::new(),
            named: false,
            key_len: 0,
            escape: None,
            max_name: fields.iter().map(String::len).max().unwrap_or(0),
            read: 0,
        }
    }

    /// Its bytes read: those before a failure, and the one failing.
    pub fn read(&self) -> usize {
        self.read
    }

    /// Reads `chunk`, the form's next bytes, writing its recorded copy to
    /// `out`.
    pub fn push(
        &mut self,
        fields: &[String],
        chunk: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        if self.whole && self.read == 0 && !chunk.is_empty() {
            out.extend_from_slice(REPLACEMENT);
        }
        for &c in chunk {
            self.read += 1;
            self.byte(fields, c, out)?;
        }
        Ok(())
    }

    /// Ends the form: it must end in a value, no escape cut short.
    pub fn finish(&mut self) -> Result<(), Error> {
        match self.in_value && self.escape.is_none() {
            true => Ok(()),
            false => Err(Error),
        }
    }

    fn byte(&mut self, fields: &[String], c: u8, out: &mut Vec<u8>) -> Result<(), Error> {
        if let Some((digits, value)) = self.escape {
            let digit = (c as char).to_digit(16).ok_or(Error)? as u8;
            let value = value * 16 + digit;
            self.escape = match digits {
                0 => Some((1, value)),
                _ => {
                    if !self.in_value {
                        self.key_byte(value);
                    }
                    None
                }
            };
            return self.copy(c, out);
        }
        match c {
            b'=' if !self.in_value => {
                if self.key_len == 0 {
                    return Err(Error);
                }
                self.in_value = true;
                self.copy(c, out)?;
                let name = (self.key.len() <= self.max_name).then_some(self.key.as_slice());
                self.redacting = name.is_some_and(|n| fields.iter().any(|f| f.as_bytes() == n));
                if self.redacting && !self.whole {
                    out.extend_from_slice(REPLACEMENT);
                }
                Ok(())
            }
            b'&' if self.in_value => {
                self.in_value = false;
                self.redacting = false;
                self.key.clear();
                self.named = false;
                self.key_len = 0;
                self.copy(c, out)?;
                Ok(())
            }
            b'%' => {
                self.escape = Some((0, 0));
                if !self.in_value {
                    self.key_len += 1;
                }
                self.copy(c, out)
            }
            c if is_plain(c) => {
                if !self.in_value {
                    self.key_len += 1;
                    self.key_byte(if c == b'+' { b' ' } else { c });
                }
                self.copy(c, out)
            }
            _ => Err(Error),
        }
    }

    /// Writes `c` unless its value is redacted.
    fn copy(&self, c: u8, out: &mut Vec<u8>) -> Result<(), Error> {
        if !self.redacting && !self.whole {
            out.push(c);
        }
        Ok(())
    }

    /// Adds a decoded byte to the key's name, which a `[` ends.
    fn key_byte(&mut self, b: u8) {
        if self.named {
            return;
        }
        if b == b'[' {
            self.named = true;
            return;
        }
        if self.key.len() <= self.max_name {
            self.key.push(b);
        }
    }
}

/// `form`, whole, with the values of `fields` redacted.
pub fn redact(form: &[u8], fields: &[String]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(form.len());
    let mut reader = Form::new(fields, false);
    reader.push(fields, form, &mut out)?;
    reader.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redacted(form: &str, fields: &[&str]) -> Result<String, Error> {
        let fields: Vec<String> = fields.iter().map(|f| f.to_string()).collect();
        let whole = redact(form.as_bytes(), &fields)?;
        for size in 1..6 {
            let mut out = Vec::new();
            let mut reader = Form::new(&fields, false);
            for chunk in form.as_bytes().chunks(size) {
                reader.push(&fields, chunk, &mut out)?;
            }
            reader.finish()?;
            assert_eq!(out, whole, "{size}");
        }
        Ok(String::from_utf8(whole).unwrap())
    }

    #[test]
    fn a_fields_values_are_redacted_by_its_decoded_name() {
        assert_eq!(
            redacted("card=4242&amount=1&card=1", &["card"]).unwrap(),
            "card=REDACTED&amount=1&card=REDACTED"
        );
        // Percent-encoded and `+` keys, decoded.
        assert_eq!(
            redacted("c%61rd=1&pin+code=2&pin%20code=3", &["card", "pin code"]).unwrap(),
            "c%61rd=REDACTED&pin+code=REDACTED&pin%20code=REDACTED"
        );
        // Deep-object forms are the field's; a longer name is not.
        assert_eq!(
            redacted("card[number]=1&card%5Bcvc%5D=2&cards=3&car=4", &["card"]).unwrap(),
            "card[number]=REDACTED&card%5Bcvc%5D=REDACTED&cards=3&car=4"
        );
        // Values escaped or empty.
        assert_eq!(
            redacted("card=a%20b+c&note=x%2By&card=", &["card"]).unwrap(),
            "card=REDACTED&note=x%2By&card=REDACTED"
        );
    }

    #[test]
    fn what_is_not_a_form_is_an_error() {
        for form in [
            "", "a", "a&b=1", "=1", "a=1&", "a=1=2", "a=%2", "a=%zz", "a b=1", "a=\"1\"",
            "a=1&&b=2",
        ] {
            assert_eq!(redacted(form, &["a"]), Err(Error), "{form:?}");
        }
    }

    #[test]
    fn its_first_byte_can_rule_a_form_out() {
        for &c in b"aZ0-._~*+%" {
            assert!(can_start(c), "{}", c as char);
        }
        for c in [b'{', b'[', b'"', b' ', b'\n', b'=', b'&', 0x0a, 0xff] {
            assert!(!can_start(c), "{c:#x}");
        }
    }
}
