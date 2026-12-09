//! An endpoint's path (Go's `path=`, TypeScript's `path:`): `/`-separated
//! literal segments, `{name}` parameters, and a last `{*name}` wildcard
//! taking the rest of the path. `:name` and `*name` are accepted for them, as
//! the legacy frameworks wrote them.

use crate::{Path, Segment};

pub fn parse(s: &str) -> Result<Path, String> {
    let Some(rest) = s.strip_prefix('/') else {
        return Err(format!("the path {s:?} must start with \"/\""));
    };
    let mut segments = Vec::new();
    if rest.is_empty() {
        return Ok(Path { segments });
    }
    let count = rest.split('/').count();
    for (i, seg) in rest.split('/').enumerate() {
        if seg.is_empty() {
            return Err(format!(
                "the path {s:?} has an empty segment: no \"//\" and no trailing \"/\""
            ));
        }
        let braced = seg.strip_prefix('{').and_then(|p| p.strip_suffix('}'));
        let wildcard = braced
            .and_then(|p| p.strip_prefix('*'))
            .or_else(|| seg.strip_prefix('*'));
        if let Some(name) = wildcard {
            if !is_identifier(name) {
                return Err(format!(
                    "the path wildcard {seg:?} must be named with an identifier"
                ));
            }
            if i + 1 != count {
                return Err(format!(
                    "the path {s:?} has the wildcard {seg:?} before its end: a wildcard \
                     takes the rest of the path, so it is the last segment"
                ));
            }
            if segments
                .iter()
                .any(|s| matches!(s, Segment::Param(n) if n == name))
            {
                return Err(format!("the path names the parameter {name:?} twice"));
            }
            segments.push(Segment::Wildcard(name.to_string()));
            continue;
        }
        let param = braced.or_else(|| seg.strip_prefix(':'));
        match param {
            Some(name) => {
                if !is_identifier(name) {
                    return Err(format!(
                        "the path parameter {seg:?} must be named with a Go identifier"
                    ));
                }
                if segments
                    .iter()
                    .any(|s| matches!(s, Segment::Param(n) if n == name))
                {
                    return Err(format!("the path names the parameter {name:?} twice"));
                }
                segments.push(Segment::Param(name.to_string()));
            }
            None => {
                if seg.contains(['{', '}', '*', ':', '?', '#']) {
                    return Err(format!(
                        "the path segment {seg:?} is neither a literal, a {{param}} nor a \
                         {{*wildcard}}"
                    ));
                }
                segments.push(Segment::Literal(seg.to_string()));
            }
        }
    }
    Ok(Path { segments })
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_literals_and_params() {
        let p = parse("/users/{id}/posts/:post").unwrap();
        assert_eq!(p.template(), "/users/{id}/posts/{post}");
        assert_eq!(p.params().collect::<Vec<_>>(), ["id", "post"]);
        assert_eq!(parse("/").unwrap().template(), "/");
    }

    #[test]
    fn parses_a_wildcard_last() {
        for p in ["/files/{*rest}", "/files/*rest"] {
            let path = parse(p).unwrap();
            assert_eq!(path.template(), "/files/{*rest}", "{p}");
            assert_eq!(path.params().collect::<Vec<_>>(), ["rest"]);
            assert!(path.is_wildcard("rest"));
        }
        assert_eq!(parse("/{*all}").unwrap().template(), "/{*all}");
    }

    #[test]
    fn rejects_malformed_paths() {
        for bad in [
            "users",
            "/a//b",
            "/a/",
            "/{}",
            "/{a}/{a}",
            "/files/{*rest}/more",
            "/files/*",
            "/{a}/{*a}",
            "/a{b}",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
