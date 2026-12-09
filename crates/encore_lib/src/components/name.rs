//! Component names: paths such as `postgres`, `postgres/postgis` and
//! `runtime/go`.
//!
//! A name says where a component belongs. Under a component (`postgres/postgis`)
//! it extends that component, and is built for one build of it. Under a prefix
//! that names no component (`runtime/go`, `browser/chromium`) it is a member of
//! a family. Which of the two a prefix is, is the manifest's to say: see
//! [`super::Manifest`].

use std::fmt;
use std::str::FromStr;

/// A component's name: one or more segments joined by `/`. Each segment starts
/// with a lowercase letter and holds lowercase letters, digits and `-`.
///
/// A segment can't start with a digit so that a component's directory in the
/// store, where versions and children sit side by side, never confuses a child
/// (`postgres/postgis/`) with a version (`postgres/19.1/`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(String);

/// Why a string is no component name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{0:?} is not a component name: names are segments of lowercase letters, digits and \
     `-` joined by `/`, each starting with a letter (as in `postgres/postgis`)"
)]
pub struct InvalidName(pub String);

impl Name {
    /// The name as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The name's segments, outermost first.
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    /// The name one level up: `postgres` for `postgres/postgis`. `None` for a
    /// name of one segment.
    pub fn parent(&self) -> Option<Name> {
        self.0
            .rsplit_once('/')
            .map(|(parent, _)| Name(parent.into()))
    }

    /// Whether this name is `prefix` or below it. A prefix is matched by
    /// whole segments: `runtime` selects `runtime/go`, not `runtimes`.
    pub fn is_under(&self, prefix: &str) -> bool {
        let prefix = prefix.trim_end_matches('/');
        self.0 == prefix
            || self
                .0
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

fn valid_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

impl FromStr for Name {
    type Err = InvalidName;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.split('/').all(valid_segment) {
            Ok(Name(s.to_string()))
        } else {
            Err(InvalidName(s.to_string()))
        }
    }
}

impl TryFrom<&str> for Name {
    type Error = InvalidName;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for Name {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// A name with a version, as `encore component add` and `rm` take one:
/// `postgres/postgis@3.6.1`, or a bare name for the version the manifest
/// pins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub name: String,
    pub version: Option<String>,
}

impl FromStr for Spec {
    type Err = InvalidName;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (name, version) = match s.split_once('@') {
            Some((name, version)) if !version.is_empty() => (name, Some(version.to_string())),
            Some(_) => return Err(InvalidName(s.to_string())),
            None => (s, None),
        };
        let name = name.trim_end_matches('/');
        // Validated as a name, but kept as a string: a spec may be a prefix
        // (`runtime`), which names no component.
        let _: Name = name.parse()?;
        Ok(Spec {
            name: name.to_string(),
            version,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_lowercase_segments_starting_with_a_letter() {
        for ok in [
            "postgres",
            "postgres/postgis",
            "runtime/go-gateway",
            "a1/b2",
        ] {
            assert!(ok.parse::<Name>().is_ok(), "{ok}");
        }
        for bad in [
            "",
            "/",
            "postgres/",
            "Postgres",
            "19.1",
            "postgres/1x",
            "a//b",
            "a b",
        ] {
            assert!(bad.parse::<Name>().is_err(), "{bad}");
        }
    }

    #[test]
    fn a_prefix_matches_whole_segments() {
        let go: Name = "runtime/go".parse().unwrap();
        assert!(go.is_under("runtime"));
        assert!(go.is_under("runtime/"));
        assert!(go.is_under("runtime/go"));
        assert!(!go.is_under("run"));
        assert!(!go.is_under("runtime/g"));
        assert_eq!(go.parent().unwrap().as_str(), "runtime");
        assert_eq!("postgres".parse::<Name>().unwrap().parent(), None);
    }

    #[test]
    fn a_spec_takes_a_version_after_an_at() {
        let spec: Spec = "postgres/postgis@3.6.1".parse().unwrap();
        assert_eq!(spec.name, "postgres/postgis");
        assert_eq!(spec.version.as_deref(), Some("3.6.1"));
        let spec: Spec = "runtime/".parse().unwrap();
        assert_eq!(spec.name, "runtime");
        assert_eq!(spec.version, None);
        assert!("postgres@".parse::<Spec>().is_err());
    }
}
