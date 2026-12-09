//! The app manifest (`encore.app.json`).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::ManifestError;

/// App-level settings parsed from `<app-root>/encore.app.json`.
///
/// `encore.app.json` marks the root of an Encore app; it always exists for a valid
/// app, so [`load`](Self::load) surfaces a missing file as an error rather than
/// `None`.
///
/// Editors validate the file against the JSON schema a new manifest names in
/// `$schema` (see `NEW_MANIFEST_TEXT`), which lists exactly these keys: a key
/// added here has to be added there too, in `public/schemas/app.schema.json`
/// in the `encoredev/www` repo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct AppManifest {
    /// The Encore Cloud app id (`id` in `encore.app.json`). Empty for apps that
    /// have not been linked to Encore Cloud.
    #[serde(rename = "id", default)]
    pub app_id: String,

    /// App-level API configuration (the `api` key).
    #[serde(default)]
    pub api: AppApiManifest,

    /// The experimental features the app opts into (the `features` key), by
    /// name, as written. There are none at the moment: the parser warns of
    /// a name that was one (`"workers"`, `"clickhouse"`) and refuses any other.
    #[serde(default)]
    pub features: Vec<String>,
}

/// App-level API configuration in `encore.app.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct AppApiManifest {
    /// Global protobuf import roots, relative to the app root, in resolution
    /// order. Every service's gRPC compilation may import files from these
    /// directories (in addition to its own `protos` dir); they carry no
    /// exposure implications.
    #[serde(default)]
    pub protos: Vec<String>,
}

/// The contents of a freshly created `encore.app.json`. Every key has a
/// default, so it holds only `$schema` until something (`encore platform link`)
/// has a value to record.
///
/// The parser ignores `$schema`. Editors use the schema for completion and
/// validation, and its `allowComments` and `allowTrailingCommas` tell them the
/// file is HuJSON, so they do not flag comments in a file named `.json`.
const NEW_MANIFEST_TEXT: &str =
    "{\n  \"$schema\": \"https://encore.dev/schemas/app.schema.json\"\n}\n";

/// Replaces `path`'s contents atomically, keeping the mode it had.
///
/// Written to a temporary file in the same directory and renamed over the
/// target, so a reader — `encore run` in another terminal, or a parser mid-parse
/// — sees either the old manifest or the new one and never a partial file. The
/// same directory matters: a rename across filesystems is not atomic.
fn replace_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;

    // Keep the mode the manifest had: `tempfile` creates its files private to
    // their owner, so persisting without this would turn a `0644` manifest into
    // a `0600` one. Ignored on failure — a filesystem with no modes to set has
    // nothing to preserve.
    if let Ok(existing) = std::fs::metadata(path) {
        let _ = tmp.as_file().set_permissions(existing.permissions());
    }

    tmp.write_all(contents.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

impl AppManifest {
    /// The manifest's path relative to the app root.
    pub const RELATIVE_PATH: &'static str = "encore.app.json";

    /// The name an Encore v1 app's manifest has, and an Encore v2 app's had
    /// before it was renamed (parser ADR 0003). A directory holding one is not
    /// an app root to the v2 tooling: see
    /// [`RootError::LegacyManifest`](crate::paths::RootError::LegacyManifest).
    pub const LEGACY_RELATIVE_PATH: &'static str = "encore.app";

    /// Loads the app manifest from `<app_root>/encore.app.json`.
    pub fn load(app_root: &Path) -> Result<Self, ManifestError> {
        Self::load_file(&app_root.join(Self::RELATIVE_PATH))
    }

    /// Loads the app manifest directly from `path`.
    pub fn load_file(path: &Path) -> Result<Self, ManifestError> {
        let text = std::fs::read_to_string(path).map_err(|source| ManifestError::Read {
            path: path.display().to_string(),
            source,
        })?;
        Self::parse(&text).map_err(|source| ManifestError::ParseJson {
            path: path.display().to_string(),
            source,
        })
    }

    /// Writes a new `encore.app.json` into `app_root`, returning the path written.
    ///
    /// Refuses to overwrite. The caller has already established that the
    /// directory is not an app, and `create_new` closes the gap between that
    /// decision and this write — so a manifest that appeared in between is
    /// never destroyed.
    pub fn create(app_root: &Path) -> Result<PathBuf, ManifestError> {
        let path = app_root.join(Self::RELATIVE_PATH);
        let display = || path.display().to_string();

        let mut file = match std::fs::File::create_new(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(ManifestError::Exists { path: display() });
            }
            Err(source) => {
                return Err(ManifestError::Write {
                    path: display(),
                    source,
                });
            }
        };

        if let Err(source) = file.write_all(NEW_MANIFEST_TEXT.as_bytes()) {
            // Leave no half-written manifest behind: the directory would then
            // look like an app to every command while parsing as none, and
            // re-running `init` would decline to fix it.
            let _ = std::fs::remove_file(&path);
            return Err(ManifestError::Write {
                path: display(),
                source,
            });
        }
        Ok(path)
    }

    /// Records the Encore Cloud app id in `<app_root>/encore.app.json`.
    ///
    /// The manifest is *edited*, not regenerated: comments, key order,
    /// indentation and line endings all survive, because the file belongs to
    /// whoever wrote it and `encore platform link` is only there to change one
    /// value. See [`super::hujson::set_top_level_string`] for how.
    ///
    /// The slug, not the EID. The id written here is also the git remote's URL
    /// (`encore://<id>`), and the platform's git server resolves that by slug —
    /// so an EID here would leave `git push encore` reporting a missing app.
    ///
    /// Refuses rather than guesses when the file is not a JSON object: the id is
    /// worth less than the file it lives in.
    pub fn set_app_id(app_root: &Path, app_id: &str) -> Result<(), ManifestError> {
        let path = app_root.join(Self::RELATIVE_PATH);
        let display = || path.display().to_string();

        let text = std::fs::read_to_string(&path).map_err(|source| ManifestError::Read {
            path: display(),
            source,
        })?;

        let updated = super::hujson::set_top_level_string(&text, "id", app_id).map_err(|err| {
            ManifestError::NotEditable {
                path: display(),
                reason: err.to_string(),
            }
        })?;

        replace_file(&path, &updated).map_err(|source| ManifestError::Write {
            path: display(),
            source,
        })
    }

    /// Parses the contents of an `encore.app.json` file.
    ///
    /// The single entry point for *reading* a manifest, so that every caller
    /// agrees on the dialect: `encore.app.json` is HuJSON — JSON plus comments and
    /// trailing commas — rather than strict JSON (see [`super::hujson`]).
    ///
    /// The error's line and column address the original `text`, since
    /// standardizing preserves offsets.
    pub fn parse(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(&super::hujson::standardize(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_app(app_root: &Path, contents: &str) {
        std::fs::write(app_root.join("encore.app.json"), contents).unwrap();
    }

    #[test]
    fn a_created_manifest_parses_back_to_the_defaults() {
        // `create` writes a new app, not a linked or configured one.
        let tmp = tempfile::tempdir().unwrap();
        let path = AppManifest::create(tmp.path()).unwrap();
        assert_eq!(path, tmp.path().join("encore.app.json"));

        let manifest = AppManifest::load(tmp.path()).unwrap();
        assert_eq!(manifest, AppManifest::default());
    }

    #[test]
    fn create_refuses_to_overwrite_an_existing_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        write_app(tmp.path(), r#"{"id": "already-here-x2y3"}"#);

        let err = AppManifest::create(tmp.path()).unwrap_err();
        assert!(matches!(err, ManifestError::Exists { .. }), "{err:?}");
        // And the original survived untouched.
        assert_eq!(
            AppManifest::load(tmp.path()).unwrap().app_id,
            "already-here-x2y3"
        );
    }

    #[test]
    fn parses_app_id() {
        let tmp = tempfile::tempdir().unwrap();
        write_app(tmp.path(), r#"{"id": "my-app-x2y3"}"#);

        let manifest = AppManifest::load(tmp.path()).unwrap();
        assert_eq!(manifest.app_id, "my-app-x2y3");
    }

    #[test]
    fn missing_id_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        write_app(tmp.path(), "{}");

        let manifest = AppManifest::load(tmp.path()).unwrap();
        assert_eq!(manifest.app_id, "");
    }

    #[test]
    fn parses_api_protos() {
        let tmp = tempfile::tempdir().unwrap();
        write_app(
            tmp.path(),
            r#"{"id": "app", "api": {"protos": ["./proto", "vendor/proto"]}}"#,
        );

        let manifest = AppManifest::load(tmp.path()).unwrap();
        assert_eq!(manifest.api.protos, vec!["./proto", "vendor/proto"]);

        // Omitted api (or api.protos) means no include roots.
        write_app(tmp.path(), r#"{"id": "app"}"#);
        let manifest = AppManifest::load(tmp.path()).unwrap();
        assert!(manifest.api.protos.is_empty());
    }

    #[test]
    fn parses_features() {
        let tmp = tempfile::tempdir().unwrap();
        write_app(tmp.path(), r#"{"id": "app", "features": ["workers"]}"#);
        let manifest = AppManifest::load(tmp.path()).unwrap();
        assert_eq!(manifest.features, vec!["workers"]);

        // Omitted, it names none.
        write_app(tmp.path(), r#"{"id": "app"}"#);
        assert!(AppManifest::load(tmp.path()).unwrap().features.is_empty());
    }

    #[test]
    fn ignores_unknown_fields() {
        let tmp = tempfile::tempdir().unwrap();
        write_app(tmp.path(), r#"{"id": "app", "lang": "go", "build": {}}"#);

        let manifest = AppManifest::load(tmp.path()).unwrap();
        assert_eq!(manifest.app_id, "app");
    }

    #[test]
    fn missing_file_is_read_error() {
        let tmp = tempfile::tempdir().unwrap();
        let err = AppManifest::load(tmp.path()).unwrap_err();
        assert!(matches!(err, ManifestError::Read { .. }));
    }

    #[test]
    fn invalid_json_is_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        write_app(tmp.path(), "{ not json");

        let err = AppManifest::load(tmp.path()).unwrap_err();
        assert!(matches!(err, ManifestError::ParseJson { .. }));
    }

    /// `encore.app.json` is HuJSON, so comments and trailing commas are valid input —
    /// the app templates ship manifests written that way.
    #[test]
    fn parses_hujson() {
        let tmp = tempfile::tempdir().unwrap();
        write_app(
            tmp.path(),
            r#"{
  "id": "app",
  // Include roots for every service's gRPC entries.
  "api": {"protos": ["proto"]},
  /* Trailing commas are fine, too. */
  "global_cors": {
    "allow_headers": [
      "*"
    ],
  },
}"#,
        );

        let manifest = AppManifest::load(tmp.path()).unwrap();
        assert_eq!(manifest.app_id, "app");
        assert_eq!(manifest.api.protos, vec!["proto"]);
    }

    /// A parse error's position addresses the original text, which is what lets
    /// the parser anchor its diagnostic on the offending token.
    #[test]
    fn parse_error_position_survives_standardizing() {
        // The `1` on line 4 is where the object should have ended.
        let err = AppManifest::parse("{\n  // comment\n  \"id\": \"app\"\n  1\n}").unwrap_err();
        assert_eq!((err.line(), err.column()), (4, 3), "{err}");
    }

    #[test]
    fn setting_the_id_makes_it_load_back() {
        // The round trip is what callers actually rely on: `platform link` writes,
        // and every later command reads.
        let tmp = tempfile::tempdir().unwrap();
        AppManifest::create(tmp.path()).unwrap();

        AppManifest::set_app_id(tmp.path(), "shop-a4b2").unwrap();

        let manifest = AppManifest::load(tmp.path()).unwrap();
        assert_eq!(manifest.app_id, "shop-a4b2");
    }

    #[test]
    fn linking_a_created_manifest_adds_just_the_id() {
        // `app new` then `platform link` is the sequence almost every app goes
        // through, and what it leaves behind is the schema and the id.
        let tmp = tempfile::tempdir().unwrap();
        AppManifest::create(tmp.path()).unwrap();

        AppManifest::set_app_id(tmp.path(), "shop-a4b2").unwrap();

        let after = std::fs::read_to_string(tmp.path().join("encore.app.json")).unwrap();
        assert_eq!(
            after,
            "{\n  \"$schema\": \"https://encore.dev/schemas/app.schema.json\",\n  \"id\": \"shop-a4b2\"\n}\n"
        );
    }

    #[test]
    fn relinking_replaces_the_id_rather_than_adding_one() {
        let tmp = tempfile::tempdir().unwrap();
        AppManifest::create(tmp.path()).unwrap();

        AppManifest::set_app_id(tmp.path(), "first-a1b2").unwrap();
        AppManifest::set_app_id(tmp.path(), "second-c3d4").unwrap();

        assert_eq!(AppManifest::load(tmp.path()).unwrap().app_id, "second-c3d4");
        let text = std::fs::read_to_string(tmp.path().join("encore.app.json")).unwrap();
        assert_eq!(
            text.matches("\"id\"").count(),
            1,
            "duplicated key in:\n{text}"
        );
    }

    #[test]
    fn setting_the_id_keeps_the_file_permissions() {
        // A `0600` manifest would still work for the user who linked and fail
        // for anyone else — a container, a second account, a CI runner.
        let tmp = tempfile::tempdir().unwrap();
        let path = AppManifest::create(tmp.path()).unwrap();
        let before = std::fs::metadata(&path).unwrap().permissions();

        AppManifest::set_app_id(tmp.path(), "shop-a4b2").unwrap();

        assert_eq!(std::fs::metadata(&path).unwrap().permissions(), before);
    }

    #[test]
    fn a_missing_manifest_is_a_read_error() {
        // `platform link` outside an app must report that, not create one — writing
        // `encore.app.json` is `app init`'s job and its absence is a different fix.
        let tmp = tempfile::tempdir().unwrap();
        let err = AppManifest::set_app_id(tmp.path(), "shop-a4b2").unwrap_err();
        assert!(matches!(err, ManifestError::Read { .. }), "{err:?}");
    }

    #[test]
    fn a_manifest_that_is_not_an_object_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        write_app(tmp.path(), "[1, 2, 3]\n");

        let err = AppManifest::set_app_id(tmp.path(), "shop-a4b2").unwrap_err();
        assert!(matches!(err, ManifestError::NotEditable { .. }), "{err:?}");
        // Refused means untouched, not partially rewritten.
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("encore.app.json")).unwrap(),
            "[1, 2, 3]\n"
        );
    }
}
