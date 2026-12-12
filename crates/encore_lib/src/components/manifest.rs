//! The component manifest: every component a CLI can install, at which version,
//! and what to download for each platform.
//!
//! It has two sources:
//!
//! - **Pinned components** — built elsewhere, with versions of their own
//!   (Postgres, its extensions, Chromium) — are pinned in the repository's
//!   `components.toml`, which is compiled into the binary with every archive's
//!   SHA-256 and size.
//! - **Release components** — built with the CLI, so versioned with it (the
//!   runtimes, the image binaries) — are listed in [`RELEASE_COMPONENTS`].
//!   Their archives are built in the same release as the CLI, in parallel with
//!   it, so their checksums can't be compiled in: the release publishes them in
//!   a manifest of its own ([`ReleaseManifest`]), which the CLI downloads once
//!   and keeps.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::name::Name;
use super::platform::{ALL, Arch, Os, Platform};

/// The pins, as the repository's `components.toml` has them.
const PINS: &str = include_str!("../../../../components.toml");

/// Whether a component is built with the CLI or pinned from elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Built elsewhere and pinned in `components.toml`, with a version of its
    /// own.
    Pinned,
    /// Built in the same release as the CLI, and versioned with it.
    Release,
}

/// How an artifact is packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Format {
    #[default]
    TarGz,
    Zip,
    /// Not an archive: the component's one executable, which is installed
    /// in its directory under the last part of the component's name
    /// (ClickHouse's macOS builds are published as bare binaries).
    Binary,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::TarGz => "tar.gz",
            Format::Zip => "zip",
            Format::Binary => "bin",
        }
    }
}

/// What to download for one platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Artifact {
    /// The hex SHA-256 of the archive.
    pub sha256: String,
    /// Its size in bytes.
    pub size: u64,
    /// Where to download it from, when that isn't Encore's own download
    /// location (Chrome for Testing's archives are fetched from Google).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub format: Format,
    /// The directory inside the archive that holds the component, when the
    /// archive wraps it in one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strip: Option<String>,
    /// Direct patches from prior stable releases, if published.
    #[serde(
        default,
        deserialize_with = "parse_deltas",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub deltas: Vec<Delta>,
}

/// A zstd patch using an installed component as its reference. The result is
/// the target's uncompressed tar, checked before it is unpacked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Delta {
    pub from: String,
    pub from_sha256: String,
    pub size: u64,
    pub sha256: String,
    pub tar_size: u64,
    pub tar_sha256: String,
}

// An unreadable optional patch must not make the full archive unavailable.
fn parse_deltas<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Delta>, D::Error> {
    let value = Value::deserialize(d)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// One version of one component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: Name,
    pub version: String,
    pub kind: Kind,
    /// What it is, for `encore component list`.
    pub description: String,
    /// Whether this is the version the CLI uses. Earlier versions are listed
    /// only so that what was made with them can keep using them (a Postgres
    /// cluster made with an earlier build).
    pub current: bool,
    /// For a component that extends another (`postgres/postgis`): the version
    /// of that component it is built for. It is installed beside that version
    /// and removed with it.
    pub extends: Option<String>,
    /// The Postgres extensions it provides, by the name `CREATE EXTENSION`
    /// takes.
    pub provides: Vec<String>,
    /// The platforms it is built for. A release component's archives may not
    /// be known yet (see [`ReleaseManifest`]); its platforms are.
    pub platforms: Vec<Platform>,
    /// Each platform's archive, when known.
    pub artifacts: BTreeMap<Platform, Artifact>,
}

impl Entry {
    /// The component it extends: `postgres` for `postgres/postgis`.
    pub fn parent(&self) -> Option<Name> {
        self.extends.as_ref().and(self.name.parent())
    }

    /// The version as the store's directories and download paths spell it:
    /// an extension's adds the build of its parent it is for, so that builds
    /// for two versions of the parent can be kept side by side.
    pub fn dir_version(&self) -> String {
        match &self.extends {
            Some(parent) => format!("{}+{}", self.version, parent),
            None => self.version.clone(),
        }
    }

    pub fn supports(&self, platform: Platform) -> bool {
        self.platforms.contains(&platform)
    }
}

/// Why `components.toml` or a release manifest could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("reading the component pins: {0}")]
    Toml(#[from] toml_edit::de::Error),
    #[error("reading a release's component manifest: {0}")]
    Json(#[from] serde_json::Error),
    #[error("component pins: {0}")]
    Invalid(String),
}

/// The components a CLI knows: its pins, and its release components.
#[derive(Debug, Clone, Default)]
pub struct Manifest {
    entries: Vec<Entry>,
}

/// A release component: what it is and the platforms it is built for. Its
/// version is the CLI's release tag.
pub struct ReleaseComponent {
    pub name: &'static str,
    pub description: &'static str,
    pub platforms: &'static [Platform],
}

const LINUX: &[Platform] = &[
    Platform::new(Os::Linux, Arch::Arm64),
    Platform::new(Os::Linux, Arch::Amd64),
];

/// The components each release builds with the CLI.
///
/// The Go SDK core is one component with its gateway variant, unlike the other
/// languages': cgo links the core from the Go SDK module's own directory, so
/// both have to sit in one module. A release's holds the dynamic libraries
/// `encore run` and `encore test` link; its `encore build` links the static
/// archive in the platform's published runtime module instead. A development
/// build's, which no runtime module is published for, holds the static
/// archives too.
pub const RELEASE_COMPONENTS: &[ReleaseComponent] = &[
    ReleaseComponent {
        name: "runtime/go",
        description: "the Go SDK, with its native core's dynamic libraries, gateway variant included",
        platforms: &ALL,
    },
    ReleaseComponent {
        name: "runtime/ts",
        description: "the TypeScript SDK's native runtime",
        platforms: &ALL,
    },
    ReleaseComponent {
        name: "runtime/ts-gateway",
        description: "the TypeScript runtime's gateway variant, for gateway programs",
        platforms: &ALL,
    },
    ReleaseComponent {
        name: "runtime/python",
        description: "the Python SDK's native runtime, for each ABI (abi3 and free-threaded 3.14 and 3.15)",
        platforms: &ALL,
    },
    ReleaseComponent {
        name: "runtime/python-gateway",
        description: "the Python runtime's gateway variant, for gateway programs",
        platforms: &ALL,
    },
    ReleaseComponent {
        name: "image-bins",
        description: "the binaries Encore adds to images: the supervisor and the infra proxy",
        platforms: LINUX,
    },
];

/// The checksums and sizes of a release's own components, which the release
/// publishes beside them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    /// The release's tag (`v2.0.0-beta.8`).
    pub tag: String,
    /// Each component's archive for each platform it was built for.
    pub components: BTreeMap<String, BTreeMap<String, Artifact>>,
}

impl ReleaseManifest {
    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        Ok(serde_json::from_str(text)?)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("a release manifest serializes")
    }
}

/// The version release components have in a build that is no release: there
/// is nothing published to download for it, so they come from the checkout's
/// own builds.
pub const DEV_VERSION: &str = "dev";

static RELEASE_TAG: OnceLock<String> = OnceLock::new();

/// Sets the release tag this program's release components are versioned with.
/// The CLI does it at startup; until it does, they have [`DEV_VERSION`].
pub fn set_release_tag(tag: &str) {
    let _ = RELEASE_TAG.set(tag.to_string());
}

/// The release tag release components are versioned with.
pub fn release_tag() -> &'static str {
    RELEASE_TAG.get().map(String::as_str).unwrap_or(DEV_VERSION)
}

impl Manifest {
    /// This CLI's manifest: its pins and its release components, without the
    /// release components' archives.
    pub fn current() -> &'static Manifest {
        static MANIFEST: OnceLock<Manifest> = OnceLock::new();
        MANIFEST.get_or_init(|| {
            let mut manifest = Manifest::parse_pins(PINS).expect("components.toml is valid");
            manifest.add_release(release_tag(), None);
            manifest
        })
    }

    /// The pins in `text`, in `components.toml`'s format.
    pub fn parse_pins(text: &str) -> Result<Manifest, ManifestError> {
        let root: Value = toml_edit::de::from_str(text)?;
        let mut entries = Vec::new();
        let Value::Object(root) = root else {
            return Err(ManifestError::Invalid("expected a table".into()));
        };
        for (key, value) in root {
            collect(&key, &value, None, &mut entries)?;
        }
        Ok(Manifest { entries })
    }

    /// Adds the release components, versioned `tag`, with the archives
    /// `release` lists (when it is known).
    pub fn add_release(&mut self, tag: &str, release: Option<&ReleaseManifest>) {
        self.entries.retain(|e| e.kind != Kind::Release);
        for component in RELEASE_COMPONENTS {
            let artifacts = release
                .and_then(|r| r.components.get(component.name))
                .map(|by_platform| {
                    by_platform
                        .iter()
                        .filter_map(|(p, a)| Some((p.parse().ok()?, a.clone())))
                        .collect()
                })
                .unwrap_or_default();
            self.entries.push(Entry {
                name: component
                    .name
                    .parse()
                    .expect("a valid release component name"),
                version: tag.to_string(),
                kind: Kind::Release,
                description: component.description.to_string(),
                current: true,
                extends: None,
                provides: Vec::new(),
                platforms: component.platforms.to_vec(),
                artifacts,
            });
        }
    }

    /// This manifest with the release components' archives from `release`.
    pub fn with_release(&self, release: &ReleaseManifest) -> Manifest {
        let mut manifest = self.clone();
        manifest.add_release(&release.tag, Some(release));
        manifest
    }

    /// Every version of every component, current or not.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The versions the CLI uses.
    pub fn currents(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|e| e.current)
    }

    /// The version of `name` the CLI uses.
    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.currents().find(|e| e.name.as_str() == name)
    }

    /// The version `version` of `name`, current or earlier.
    pub fn find(&self, name: &str, version: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.name.as_str() == name && e.version == version)
    }

    /// The current components `prefix` selects: itself if it is one, and
    /// everything below it.
    pub fn select(&self, prefix: &str) -> Vec<&Entry> {
        self.currents()
            .filter(|e| e.name.is_under(prefix))
            .collect()
    }

    /// Whether `prefix` is a family: it names no component, but components
    /// below it.
    pub fn is_family(&self, prefix: &str) -> bool {
        self.get(prefix).is_none() && !self.select(prefix).is_empty()
    }

    /// The current component providing the Postgres extension `extension`
    /// (as `CREATE EXTENSION` names it), if one is optional.
    pub fn providing(&self, extension: &str) -> Option<&Entry> {
        self.currents()
            .find(|e| e.provides.iter().any(|p| p.eq_ignore_ascii_case(extension)))
    }
}

/// Reads the table `value` at `key` (the component's name so far) into
/// `entries`: a component when it has a `version`, a family otherwise, and in
/// both cases whatever is nested below it.
fn collect(
    key: &str,
    value: &Value,
    parent: Option<&Entry>,
    entries: &mut Vec<Entry>,
) -> Result<(), ManifestError> {
    let Value::Object(table) = value else {
        return Err(ManifestError::Invalid(format!("`{key}` must be a table")));
    };
    let name: Name = key
        .parse()
        .map_err(|e: super::name::InvalidName| ManifestError::Invalid(e.to_string()))?;

    let this = if table.contains_key("version") {
        let entry = entry(&name, table, parent, true)?;
        for previous in table
            .get("previous")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Value::Object(previous) = previous else {
                return Err(ManifestError::Invalid(format!(
                    "`{key}.previous` must be an array of tables"
                )));
            };
            entries.push(entry_with_defaults(&name, previous, &entry, parent)?);
        }
        entries.push(entry.clone());
        Some(entry)
    } else {
        None
    };

    // Below a component, a child extends it; below a family, a member extends
    // nothing.
    for (child, value) in table {
        if !value.is_object() || child == "artifacts" {
            continue;
        }
        collect(&format!("{key}/{child}"), value, this.as_ref(), entries)?;
    }
    Ok(())
}

fn entry(
    name: &Name,
    table: &serde_json::Map<String, Value>,
    parent: Option<&Entry>,
    current: bool,
) -> Result<Entry, ManifestError> {
    let invalid = |what: &str| ManifestError::Invalid(format!("`{name}`: {what}"));
    let string = |key: &str| table.get(key).and_then(Value::as_str).map(str::to_string);
    let version = string("version").ok_or_else(|| invalid("`version` must be a string"))?;
    let provides = match table.get("provides") {
        None => Vec::new(),
        Some(v) => serde_json::from_value(v.clone())
            .map_err(|_| invalid("`provides` must be a list of extension names"))?,
    };
    let artifacts: BTreeMap<Platform, Artifact> = match table.get("artifacts") {
        None => BTreeMap::new(),
        Some(Value::Object(by_platform)) => {
            let mut artifacts = BTreeMap::new();
            for (platform, artifact) in by_platform {
                let platform: Platform = platform
                    .parse()
                    .map_err(|e: super::platform::InvalidPlatform| invalid(&e.to_string()))?;
                let artifact: Artifact = serde_json::from_value(artifact.clone())
                    .map_err(|e| invalid(&format!("artifact for {platform}: {e}")))?;
                artifacts.insert(platform, artifact);
            }
            artifacts
        }
        Some(_) => return Err(invalid("`artifacts` must be a table of platforms")),
    };
    Ok(Entry {
        name: name.clone(),
        version,
        kind: Kind::Pinned,
        description: string("description").unwrap_or_default(),
        current,
        extends: parent.map(|p| p.version.clone()),
        provides,
        platforms: artifacts.keys().copied().collect(),
        artifacts,
    })
}

/// An earlier version listed under `previous`: what it doesn't say is as the
/// current version has it.
fn entry_with_defaults(
    name: &Name,
    table: &serde_json::Map<String, Value>,
    current: &Entry,
    parent: Option<&Entry>,
) -> Result<Entry, ManifestError> {
    let mut entry = entry(name, table, parent, false)?;
    if entry.description.is_empty() {
        entry.description.clone_from(&current.description);
    }
    if entry.provides.is_empty() {
        entry.provides.clone_from(&current.provides);
    }
    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PINS: &str = r#"
        [postgres]
        version = "19.1-abc"
        description = "Postgres"
        [postgres.artifacts]
        darwin-arm64 = { sha256 = "aa", size = 10 }
        linux-amd64 = { sha256 = "bb", size = 11 }

        [[postgres.previous]]
        version = "19beta4-abc"
        [postgres.previous.artifacts]
        darwin-arm64 = { sha256 = "cc", size = 12 }

        [postgres.postgis]
        version = "3.6.1"
        provides = ["postgis", "postgis_topology"]
        [postgres.postgis.artifacts]
        darwin-arm64 = { sha256 = "dd", size = 13 }

        [browser.chromium]
        version = "142.0.1"
        [browser.chromium.artifacts]
        darwin-arm64 = { sha256 = "ee", size = 14, url = "https://example.com/c.zip", format = "zip", strip = "chrome-headless-shell-mac-arm64" }
    "#;

    #[test]
    fn pins_read_into_components_families_and_extensions() {
        let manifest = Manifest::parse_pins(PINS).unwrap();
        let postgres = manifest.get("postgres").unwrap();
        assert_eq!(postgres.version, "19.1-abc");
        assert_eq!(postgres.platforms.len(), 2);
        assert!(postgres.extends.is_none());

        let previous = manifest.find("postgres", "19beta4-abc").unwrap();
        assert!(!previous.current);
        assert_eq!(previous.description, "Postgres");

        let postgis = manifest.get("postgres/postgis").unwrap();
        assert_eq!(postgis.extends.as_deref(), Some("19.1-abc"));
        assert_eq!(postgis.parent().unwrap().as_str(), "postgres");
        assert_eq!(postgis.dir_version(), "3.6.1+19.1-abc");
        assert_eq!(
            manifest
                .providing("POSTGIS_TOPOLOGY")
                .unwrap()
                .name
                .as_str(),
            "postgres/postgis"
        );

        let chromium = manifest.get("browser/chromium").unwrap();
        let artifact = &chromium.artifacts[&"darwin-arm64".parse().unwrap()];
        assert_eq!(artifact.format, Format::Zip);
        assert_eq!(
            artifact.strip.as_deref(),
            Some("chrome-headless-shell-mac-arm64")
        );
        assert!(
            chromium.extends.is_none(),
            "a family member extends nothing"
        );

        assert!(manifest.is_family("browser"));
        assert!(!manifest.is_family("postgres"));
        assert_eq!(manifest.select("postgres").len(), 2);
    }

    #[test]
    fn release_components_are_versioned_with_the_release() {
        let mut manifest = Manifest::parse_pins(PINS).unwrap();
        manifest.add_release("v2.0.0-beta.8", None);
        let ts = manifest.get("runtime/ts").unwrap();
        assert_eq!(ts.kind, Kind::Release);
        assert_eq!(ts.version, "v2.0.0-beta.8");
        assert!(ts.artifacts.is_empty());
        assert!(manifest.is_family("runtime"));

        let release = ReleaseManifest {
            tag: "v2.0.0-beta.8".into(),
            components: [(
                "runtime/ts".to_string(),
                [(
                    "linux-arm64".to_string(),
                    Artifact {
                        sha256: "ff".into(),
                        size: 1,
                        url: None,
                        format: Format::TarGz,
                        strip: None,
                        deltas: vec![],
                    },
                )]
                .into(),
            )]
            .into(),
        };
        let release = ReleaseManifest::parse(&release.to_json()).unwrap();
        let manifest = manifest.with_release(&release);
        let ts = manifest.get("runtime/ts").unwrap();
        assert_eq!(ts.artifacts.len(), 1);
        assert_eq!(
            manifest
                .entries()
                .iter()
                .filter(|e| e.name.as_str() == "runtime/ts")
                .count(),
            1
        );
    }

    #[test]
    fn the_repository_pins_are_valid() {
        let manifest = Manifest::parse_pins(super::PINS).unwrap();
        let postgres = manifest.get("postgres").expect("postgres is pinned");
        for platform in ALL {
            assert!(postgres.supports(platform), "postgres for {platform}");
        }
        for entry in manifest.entries() {
            for (platform, artifact) in &entry.artifacts {
                assert_eq!(artifact.sha256.len(), 64, "{} {platform}", entry.name);
                assert!(artifact.size > 0, "{} {platform}", entry.name);
            }
        }
    }
}
