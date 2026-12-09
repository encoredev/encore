//! The shared runtime images (build ADR 0012): `encoredotdev/runtime:node<N>-
//! python<M>`, Debian 13 with one Node major, one Python minor (free-threaded
//! for a `t` one) and Bun. A service that sets no base image of its own runs
//! on one, whatever its language, so services of different languages share an
//! image when their versions agree.
//!
//! Which images exist is `images/runtime/versions.json`, which also drives
//! their build and publishing (see `images/runtime/README.md`), so the CLI
//! never names an image that isn't published.

use std::sync::LazyLock;

/// `images/runtime/versions.json`.
#[derive(Debug, serde::Deserialize)]
struct Versions {
    repository: String,
    node: Line,
    python: Line,
}

/// One runtime's versions in the matrix, and the one a service that pins none
/// gets.
#[derive(Debug, serde::Deserialize)]
struct Line {
    versions: Vec<String>,
    default: String,
}

static VERSIONS: LazyLock<Versions> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../../images/runtime/versions.json"))
        .expect("images/runtime/versions.json is valid")
});

/// What a service needs of a runtime image: the Node major (`"24"`) and the
/// Python version (`"3.14"`, `"3.14t"` for free-threaded) it runs on, `None`
/// for a runtime it doesn't use.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Needs {
    pub node: Option<String>,
    pub python: Option<String>,
}

impl Needs {
    /// The needs of services sharing one image: `None` when two need
    /// different versions of a runtime.
    pub fn merge<'a>(needs: impl IntoIterator<Item = &'a Needs>) -> Option<Needs> {
        let mut merged = Needs::default();
        for need in needs {
            for (have, want) in [
                (&mut merged.node, &need.node),
                (&mut merged.python, &need.python),
            ] {
                match (have.as_ref(), want) {
                    (_, None) => {}
                    (None, Some(want)) => *have = Some(want.clone()),
                    (Some(have), Some(want)) if have == want => {}
                    (Some(_), Some(_)) => return None,
                }
            }
        }
        Some(merged)
    }

    /// The image these needs run on: a runtime they don't name is the
    /// default's.
    pub fn image(&self) -> String {
        image(
            self.node.as_deref().unwrap_or(&VERSIONS.node.default),
            self.python.as_deref().unwrap_or(&VERSIONS.python.default),
        )
    }
}

/// The runtime image with Node `node` and Python `python`.
pub(super) fn image(node: &str, python: &str) -> String {
    format!("{}:node{node}-python{python}", VERSIONS.repository)
}

/// The Node major a service that pins none runs on.
pub(super) fn default_node() -> &'static str {
    &VERSIONS.node.default
}

/// The Python version a service that pins none runs on.
pub(super) fn default_python() -> &'static str {
    &VERSIONS.python.default
}

/// Whether the runtime images have Node `major`.
pub(super) fn has_node(major: &str) -> bool {
    VERSIONS.node.versions.iter().any(|v| v == major)
}

/// Whether the runtime images have Python `version` (`"3.14"`, `"3.14t"`).
pub(super) fn has_python(version: &str) -> bool {
    VERSIONS.python.versions.iter().any(|v| v == version)
}

/// The user a runtime image runs as, unless its tag ends in `-root`: distroless's
/// `nonroot`, by number.
pub(super) const NONROOT_USER: &str = "65532:65532";

/// A runtime image named by its tag, as a service names one in
/// `docker.base_image` (the `-root` variant, say).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Tagged {
    pub node: String,
    pub python: String,
    /// Whether it is the `-root` variant, which runs as root.
    pub root: bool,
}

/// The runtime image `reference` names, if it is one: the repository's
/// `node<N>-python<M>`, with `-root` and a `-<YYYYMMDD>` date after it, or
/// none, and a registry (`docker.io/`) or a digest or neither.
pub(super) fn parse(reference: &str) -> Option<Tagged> {
    let reference = reference.split('@').next()?;
    let (repository, tag) = reference.rsplit_once(':')?;
    let repository = repository
        .strip_prefix("docker.io/")
        .or_else(|| repository.strip_prefix("index.docker.io/"))
        .unwrap_or(repository);
    if repository != VERSIONS.repository {
        return None;
    }
    let (node, rest) = tag.strip_prefix("node")?.split_once("-python")?;
    let mut parts = rest.split('-');
    let python = parts.next()?.to_string();
    let mut root = false;
    for (i, part) in parts.enumerate() {
        match part {
            "root" if i == 0 => root = true,
            date if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => {}
            _ => return None,
        }
    }
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    (numeric(node) && numeric(python.trim_end_matches('t'))).then(|| Tagged {
        node: node.to_string(),
        python,
        root,
    })
}

/// Whether `base` is a runtime image that runs as nonroot ([`NONROOT_USER`]).
pub(super) fn runs_as_nonroot(base: &str) -> bool {
    parse(base).is_some_and(|tagged| !tagged.root)
}

/// The images for services with `needs`, by service, for services that may
/// share images by their versions (`--group-by-base-image`): as few as there
/// can be. Each image holds one Node major and one Python version, so the
/// app's Node majors and Python versions are paired up into images, the
/// defaults first, then ascending; services that need neither (Go, Rust) go in
/// the first.
pub(super) fn assign<'a>(
    needs: impl IntoIterator<Item = (&'a str, &'a Needs)>,
) -> Vec<(String, String)> {
    let needs: Vec<(&str, &Needs)> = needs.into_iter().collect();
    let ordered = |of: fn(&Needs) -> Option<&String>, default: &str| -> Vec<String> {
        let mut versions: Vec<String> = needs.iter().filter_map(|(_, n)| of(n).cloned()).collect();
        versions.sort();
        versions.dedup();
        versions.sort_by_key(|v| v != default);
        versions
    };
    let nodes = ordered(|n| n.node.as_ref(), default_node());
    let pythons = ordered(|n| n.python.as_ref(), default_python());
    let slot = |versions: &[String], want: Option<&String>| {
        want.and_then(|want| versions.iter().position(|v| v == want))
    };
    let at = |versions: &[String], i: usize, default: &str| {
        versions
            .get(i)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    };
    needs
        .iter()
        .map(|(name, need)| {
            // A service needs one runtime at most, so its slot is that one's.
            let i = slot(&nodes, need.node.as_ref())
                .or_else(|| slot(&pythons, need.python.as_ref()))
                .unwrap_or(0);
            let image = image(
                &at(&nodes, i, default_node()),
                &at(&pythons, i, default_python()),
            );
            (name.to_string(), image)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn needs(node: Option<&str>, python: Option<&str>) -> Needs {
        Needs {
            node: node.map(str::to_string),
            python: python.map(str::to_string),
        }
    }

    #[test]
    fn the_matrix_is_read_from_versions_json() {
        assert!(has_node(default_node()));
        assert!(has_python(default_python()));
        assert!(has_python("3.15t"));
        assert!(!has_python("3.13t"));
        assert!(!has_node("20"));
        assert_eq!(
            image("24", "3.14t"),
            "encoredotdev/runtime:node24-python3.14t"
        );
    }

    #[test]
    fn a_runtime_image_is_known_by_its_tag() {
        let tagged = |node: &str, python: &str, root| {
            Some(Tagged {
                node: node.into(),
                python: python.into(),
                root,
            })
        };
        for (reference, want) in [
            (
                "encoredotdev/runtime:node24-python3.14",
                tagged("24", "3.14", false),
            ),
            (
                "encoredotdev/runtime:node24-python3.14-root",
                tagged("24", "3.14", true),
            ),
            (
                "docker.io/encoredotdev/runtime:node22-python3.15t-20261129",
                tagged("22", "3.15t", false),
            ),
            (
                "encoredotdev/runtime:node26-python3.13-root-20261129@sha256:ab",
                tagged("26", "3.13", true),
            ),
            ("encoredotdev/runtime:node24-python3.14-20261129-root", None),
            ("encoredotdev/runtime:latest", None),
            ("node:24-trixie-slim", None),
            ("example.com/encoredotdev/runtime:node24-python3.14", None),
        ] {
            assert_eq!(parse(reference), want, "{reference}");
        }
        assert!(runs_as_nonroot(&image("24", "3.14")));
        assert!(!runs_as_nonroot(
            "encoredotdev/runtime:node24-python3.14-root"
        ));
        assert!(!runs_as_nonroot("python:3.12-slim"));
    }

    #[test]
    fn services_share_an_image_when_their_versions_agree() {
        let ts = needs(Some("22"), None);
        let py = needs(None, Some("3.15t"));
        let go = needs(None, None);
        let merged = Needs::merge([&ts, &py, &go]).unwrap();
        assert_eq!(merged.image(), "encoredotdev/runtime:node22-python3.15t");
        assert_eq!(
            go.image(),
            format!(
                "encoredotdev/runtime:node{}-python{}",
                default_node(),
                default_python()
            )
        );
        assert_eq!(Needs::merge([&ts, &needs(Some("24"), None)]), None);
    }

    #[test]
    fn an_apps_versions_pair_up_into_as_few_images_as_there_can_be() {
        let (ts24, ts22) = (needs(Some("24"), None), needs(Some("22"), None));
        let (py313, go) = (needs(None, Some("3.13")), needs(None, None));
        let assigned = assign([("a", &ts22), ("b", &ts24), ("c", &py313), ("d", &go)]);
        let python = default_python();
        assert_eq!(
            assigned,
            [
                (
                    "a".to_string(),
                    format!("encoredotdev/runtime:node22-python{python}")
                ),
                (
                    "b".to_string(),
                    "encoredotdev/runtime:node24-python3.13".to_string()
                ),
                (
                    "c".to_string(),
                    "encoredotdev/runtime:node24-python3.13".to_string()
                ),
                (
                    "d".to_string(),
                    "encoredotdev/runtime:node24-python3.13".to_string()
                ),
            ]
        );
    }
}
