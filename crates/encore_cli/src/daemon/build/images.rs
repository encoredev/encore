//! Image groups: the mapping of services to container images, declared in a
//! committed `encore.build.toml`.
//!
//! ```toml
//! [image.api]
//! services = ["users", "billing"]
//! ```
//!
//! Each `[image.<name>]` table names an image and its member services. A service
//! named in no group gets an **implicit singleton image** of its own name (the
//! zero-config default). A service belongs to at most one group, and image names
//! must be unique across the app — so `{name}` in a tag template is unambiguous.
//!
//! Only the daemon's build orchestrator reads this file; the parser never does.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use serde::Deserialize;

/// A parsed image group: a named image and the services it contains.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct ImageGroup {
    pub name: String,
    pub services: Vec<String>,
}

/// A resolved image to build: a name and its (sorted) member services.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Image {
    pub name: String,
    pub members: Vec<String>,
}

/// The on-disk shape of `encore.build.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    /// `[image.<name>]` tables, keyed by image name.
    #[serde(default)]
    image: BTreeMap<String, RawImage>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawImage {
    #[serde(default)]
    services: Vec<String>,
}

/// Loads and parses the image groups from `path`. Returns an empty list if the
/// file does not exist (image grouping is opt-in).
pub(super) fn load_groups(path: &Path) -> Result<Vec<ImageGroup>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_groups(path, &text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

/// Loads and parses the image groups from `path`, a file the user named, so
/// it must exist.
pub(super) fn load_named_groups(path: &Path) -> Result<Vec<ImageGroup>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    parse_groups(path, &text)
}

fn parse_groups(path: &Path, text: &str) -> Result<Vec<ImageGroup>, String> {
    let manifest: RawManifest =
        toml_edit::de::from_str(text).map_err(|e| format!("invalid {}: {e}", path.display()))?;
    Ok(manifest
        .image
        .into_iter()
        .map(|(name, img)| ImageGroup {
            name,
            services: img.services,
        })
        .collect())
}

/// Resolves the full set of images for an app: the declared groups plus an
/// implicit singleton image for every service in no group. Validates that group
/// members exist, that no service is in two groups, and that no group name
/// collides with an ungrouped service. Images are returned sorted by name.
pub(super) fn resolve_images(
    groups: &[ImageGroup],
    all_services: &[String],
) -> Result<Vec<Image>, String> {
    let known: HashSet<&str> = all_services.iter().map(String::as_str).collect();

    // Validate groups and record each service's owning group (single membership).
    let mut member_of: HashMap<&str, &str> = HashMap::new();
    for g in groups {
        if g.name.is_empty() {
            return Err("an image group has an empty name".to_string());
        }
        if g.services.is_empty() {
            return Err(format!("image group {:?} lists no services", g.name));
        }
        for s in &g.services {
            if !known.contains(s.as_str()) {
                return Err(format!(
                    "image group {:?} references unknown service {:?}",
                    g.name, s
                ));
            }
            if let Some(prev) = member_of.insert(s.as_str(), g.name.as_str())
                && prev != g.name.as_str()
            {
                return Err(format!(
                    "service {:?} is in more than one image group ({:?} and {:?})",
                    s, prev, g.name
                ));
            }
        }
    }

    let group_names: HashSet<&str> = groups.iter().map(|g| g.name.as_str()).collect();

    let mut images: Vec<Image> = Vec::new();
    for g in groups {
        let mut members = g.services.clone();
        members.sort();
        members.dedup();
        images.push(Image {
            name: g.name.clone(),
            members,
        });
    }
    // Implicit singletons for services in no group.
    for s in all_services {
        if member_of.contains_key(s.as_str()) {
            continue;
        }
        if group_names.contains(s.as_str()) {
            return Err(format!(
                "image group name {:?} collides with the ungrouped service of the same name; \
                 rename the group or add the service to it",
                s
            ));
        }
        images.push(Image {
            name: s.clone(),
            members: vec![s.clone()],
        });
    }

    images.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(images)
}

/// The images of `services`, given as `(service, base image)` pairs, grouped
/// by base: the services that share a base share an image, named after it
/// (see [`base_image_name`]). Images are returned sorted by name.
pub(super) fn group_by_base(services: impl IntoIterator<Item = (String, String)>) -> Vec<Image> {
    let mut by_base: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (service, base) in services {
        by_base.entry(base).or_default().push(service);
    }
    let mut taken: HashSet<String> = HashSet::new();
    let mut images: Vec<Image> = by_base
        .into_iter()
        .map(|(base, mut members)| {
            members.sort();
            members.dedup();
            // Two bases can share a name, such as one repository and tag in
            // two registries.
            let name = base_image_name(&base);
            let mut unique = name.clone();
            let mut n = 2;
            while !taken.insert(unique.clone()) {
                unique = format!("{name}-{n}");
                n += 1;
            }
            Image {
                name: unique,
                members,
            }
        })
        .collect();
    images.sort_by(|a, b| a.name.cmp(&b.name));
    images
}

/// An image name for the base image `reference`: the last component of its
/// repository and its tag, such as `cc-debian13-nonroot` for
/// `gcr.io/distroless/cc-debian13:nonroot`. A digest reference adds the
/// digest's first 12 characters.
pub(super) fn base_image_name(reference: &str) -> String {
    let (name, digest) = match reference.split_once('@') {
        Some((name, digest)) => (name, Some(digest)),
        None => (reference, None),
    };
    let mut out = name.rsplit('/').next().unwrap_or(name).replace(':', "-");
    if let Some(digest) = digest {
        let hex = digest.split_once(':').map_or(digest, |(_, hex)| hex);
        out.push('-');
        out.push_str(&hex[..hex.len().min(12)]);
    }
    let out: String = out
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '.' | '_' | '-' => c,
            'A'..='Z' => c.to_ascii_lowercase(),
            _ => '-',
        })
        .collect();
    match out.trim_matches(|c: char| !c.is_ascii_alphanumeric()) {
        "" => "base".to_string(),
        trimmed => trimmed.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svcs(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn group(name: &str, services: &[&str]) -> ImageGroup {
        ImageGroup {
            name: name.to_string(),
            services: svcs(services),
        }
    }

    fn image(name: &str, members: &[&str]) -> Image {
        Image {
            name: name.to_string(),
            members: svcs(members),
        }
    }

    #[test]
    fn parses_build_toml() {
        let toml = r#"
            [image.api]
            services = ["users", "billing"]

            [image.worker]
            services = ["email"]
        "#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encore.build.toml");
        std::fs::write(&path, toml).unwrap();
        let groups = load_groups(&path).unwrap();
        assert_eq!(
            groups,
            vec![
                group("api", &["users", "billing"]),
                group("worker", &["email"]),
            ]
        );
    }

    #[test]
    fn an_unknown_field_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encore.build.toml");
        std::fs::write(&path, "[image.api]\nservice = [\"users\"]\n").unwrap();
        assert!(load_groups(&path).unwrap_err().contains("service"));
    }

    #[test]
    fn missing_file_is_no_groups() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            load_groups(&dir.path().join("nope.toml"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn names_an_image_after_its_base() {
        for (reference, name) in [
            (
                "gcr.io/distroless/cc-debian13:nonroot",
                "cc-debian13-nonroot",
            ),
            ("node:24-trixie-slim", "node-24-trixie-slim"),
            ("python:3.13-slim", "python-3.13-slim"),
            ("localhost:5000/team/Base:v1", "base-v1"),
            ("ubuntu", "ubuntu"),
            ("ubuntu@sha256:0123456789abcdef0123", "ubuntu-0123456789ab"),
        ] {
            assert_eq!(base_image_name(reference), name, "{reference}");
        }
    }

    #[test]
    fn services_that_share_a_base_share_an_image() {
        let services = [
            ("web", "node:24-trixie-slim"),
            ("users", "gcr.io/distroless/cc-debian13:nonroot"),
            ("admin", "node:24-trixie-slim"),
            ("billing", "gcr.io/distroless/cc-debian13:nonroot"),
            ("jobs", "python:3.13-slim"),
        ];
        let images = group_by_base(
            services
                .iter()
                .map(|(service, base)| (service.to_string(), base.to_string())),
        );
        assert_eq!(
            images,
            vec![
                image("cc-debian13-nonroot", &["billing", "users"]),
                image("node-24-trixie-slim", &["admin", "web"]),
                image("python-3.13-slim", &["jobs"]),
            ]
        );
    }

    #[test]
    fn bases_with_one_name_get_distinct_images() {
        let images = group_by_base([
            ("a".to_string(), "registry.one/node:24".to_string()),
            ("b".to_string(), "registry.two/node:24".to_string()),
        ]);
        assert_eq!(
            images,
            vec![image("node-24", &["a"]), image("node-24-2", &["b"])]
        );
    }

    #[test]
    fn a_named_file_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        let err = load_named_groups(&dir.path().join("nope.toml")).unwrap_err();
        assert!(err.contains("nope.toml"), "{err}");
    }

    #[test]
    fn resolves_groups_plus_singletons() {
        let groups = vec![group("api", &["users", "billing"])];
        let all = svcs(&["users", "billing", "email", "cron"]);
        let images = resolve_images(&groups, &all).unwrap();
        assert_eq!(
            images,
            vec![
                image("api", &["billing", "users"]),
                image("cron", &["cron"]),
                image("email", &["email"]),
            ]
        );
    }

    #[test]
    fn no_groups_means_all_singletons() {
        let all = svcs(&["a", "b"]);
        let images = resolve_images(&[], &all).unwrap();
        assert_eq!(images, vec![image("a", &["a"]), image("b", &["b"]),]);
    }

    #[test]
    fn rejects_unknown_member() {
        let err = resolve_images(&[group("api", &["ghost"])], &svcs(&["users"])).unwrap_err();
        assert!(err.contains("unknown service"), "{err}");
    }

    #[test]
    fn rejects_service_in_two_groups() {
        let groups = vec![group("a", &["users"]), group("b", &["users"])];
        let err = resolve_images(&groups, &svcs(&["users"])).unwrap_err();
        assert!(err.contains("more than one image group"), "{err}");
    }

    #[test]
    fn rejects_group_name_colliding_with_ungrouped_service() {
        // Group "web" plus a separate ungrouped service also named "web".
        let groups = vec![group("web", &["users"])];
        let err = resolve_images(&groups, &svcs(&["users", "web"])).unwrap_err();
        assert!(err.contains("collides"), "{err}");
    }

    #[test]
    fn group_may_share_a_name_with_its_own_member() {
        // A group named "users" containing service "users" is fine (not a separate
        // singleton), as long as no *other* ungrouped service is named "users".
        let groups = vec![group("users", &["users", "billing"])];
        let images = resolve_images(&groups, &svcs(&["users", "billing"])).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].name, "users");
    }
}
