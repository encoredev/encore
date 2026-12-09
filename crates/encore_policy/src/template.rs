//! A policy's message: text with placeholders, each a CEL expression in
//! braces whose value is written in its place.
//!
//! `{{` and `}}` are literal braces. Braces inside a placeholder nest, as in
//! a map literal, and none inside a string literal counts. A placeholder
//! starting with a map literal is written with a space between the braces,
//! `{ {'k': v}['k'] }`, as `{{` is a literal brace.

use std::collections::BTreeMap;

use crate::check::{an, check};
use crate::schema::Ty;

/// One part of a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Text(String),
    /// A placeholder's expression, and the character offset in the message
    /// of its first character.
    Placeholder {
        source: String,
        offset: u32,
    },
}

/// A problem with a message, and the character offset in it of what is
/// wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateProblem {
    pub message: String,
    pub offset: u32,
}

/// The pieces `message` is made of.
pub fn parse(message: &str) -> Result<Vec<Piece>, TemplateProblem> {
    let chars: Vec<char> = message.chars().collect();
    let mut pieces = Vec::new();
    let mut text = String::new();
    let mut i = 0;
    while i < chars.len() {
        match (chars[i], chars.get(i + 1)) {
            ('{', Some('{')) | ('}', Some('}')) => {
                text.push(chars[i]);
                i += 2;
            }
            ('}', _) => {
                return Err(TemplateProblem {
                    message: "unmatched `}`; write `}}` for a literal brace".into(),
                    offset: i as u32,
                });
            }
            ('{', _) => {
                let start = i + 1;
                let end = placeholder_end(&chars, start).ok_or(TemplateProblem {
                    message: "unclosed placeholder; missing `}`".into(),
                    offset: i as u32,
                })?;
                let source: String = chars[start..end].iter().collect();
                if source.trim().is_empty() {
                    return Err(TemplateProblem {
                        message: "empty placeholder; write `{{` for a literal brace".into(),
                        offset: i as u32,
                    });
                }
                if !text.is_empty() {
                    pieces.push(Piece::Text(std::mem::take(&mut text)));
                }
                pieces.push(Piece::Placeholder {
                    source,
                    offset: start as u32,
                });
                i = end + 1;
            }
            (c, _) => {
                text.push(c);
                i += 1;
            }
        }
    }
    if !text.is_empty() {
        pieces.push(Piece::Text(text));
    }
    Ok(pieces)
}

/// The index of the `}` closing the placeholder whose expression starts at
/// `start`.
fn placeholder_end(chars: &[char], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut i = start;
    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(q) => {
                if c == '\\' {
                    i += 1;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '\'' | '"' => quote = Some(c),
                '{' => depth += 1,
                '}' if depth == 0 => return Some(i),
                '}' => depth -= 1,
                _ => {}
            },
        }
        i += 1;
    }
    None
}

/// Checks `message`'s placeholders against what `vars` binds: each must
/// work, and its value be one a message can hold.
pub fn check_message(
    message: &str,
    vars: &BTreeMap<String, Ty>,
) -> Result<Vec<Piece>, Vec<TemplateProblem>> {
    let pieces = parse(message).map_err(|p| vec![p])?;
    let mut problems = Vec::new();
    for piece in &pieces {
        let Piece::Placeholder { source, offset } = piece else {
            continue;
        };
        match check(source, vars) {
            Ok(ty) if writable(&ty) => {}
            Ok(ty) => problems.push(TemplateProblem {
                message: format!(
                    "placeholder `{{{source}}}` evaluates to {}, which cannot be formatted \
                     in a message; use one of its fields, or a string, number, bool, duration, or \
                     enum",
                    an(&ty)
                ),
                offset: *offset,
            }),
            Err(errors) => problems.extend(errors.into_iter().map(|e| TemplateProblem {
                message: format!("placeholder `{{{source}}}`: {}", e.message),
                offset: offset + e.offset.unwrap_or(0),
            })),
        }
    }
    if problems.is_empty() {
        Ok(pieces)
    } else {
        Err(problems)
    }
}

/// Whether a value of this type can be written into a message.
fn writable(ty: &Ty) -> bool {
    match ty {
        Ty::String
        | Ty::Int
        | Ty::Uint
        | Ty::Double
        | Ty::Bool
        | Ty::Duration
        | Ty::Timestamp
        | Ty::Enum(_)
        | Ty::Dyn => true,
        Ty::List(elem) => writable(elem),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Subject, variables};

    #[test]
    fn splits_text_and_placeholders() {
        let message = "{a.b} writes {{x}} and { {'k': 1}['k']}";
        assert_eq!(
            parse(message).unwrap(),
            vec![
                Piece::Placeholder {
                    source: "a.b".into(),
                    offset: 1
                },
                Piece::Text(" writes {x} and ".into()),
                Piece::Placeholder {
                    source: " {'k': 1}['k']".into(),
                    offset: message.find("{ {").unwrap() as u32 + 1
                },
            ]
        );
        assert_eq!(
            parse("{'}' + a}").unwrap(),
            vec![Piece::Placeholder {
                source: "'}' + a".into(),
                offset: 1
            }]
        );
        assert!(parse("{a.b").is_err());
        assert!(parse("a } b").is_err());
        assert!(parse("{ }").is_err());
    }

    #[test]
    fn checks_placeholders() {
        let vars = variables(&[Subject::ResourceLink]);
        assert!(check_message(
            "{self.service.name} writes {self.resource.id} ({self.access}, {self.operations}) in {domain.id}",
            &vars
        )
        .is_ok());
        let problems = check_message("{self.service} is {self.servce.name}", &vars).unwrap_err();
        assert_eq!(problems.len(), 2);
        assert!(
            problems[0]
                .message
                .contains("evaluates to a Service, which cannot be formatted in a message")
        );
        assert!(problems[1].message.contains("has no field `servce`"));
        // At `servce`, in the second placeholder.
        assert_eq!(problems[1].offset, 24);
    }
}
