//! What `encore build --metadata-out` writes: the app metadata the build was
//! made from, its source information, what the build produced, and each
//! database's migrations. A deployer reads these instead of the source.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use encore_docker_build::{Built, LayerKind as OciKind};
use encore_lib::{buildpb, metapb};
use prost::Message;

use super::packaging::PackagedImage;

#[derive(Debug, thiserror::Error)]
pub(super) enum MetadataError {
    #[error("writing {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("copying the migration {from} to {to}: {source}")]
    Migration {
        from: PathBuf,
        to: PathBuf,
        source: std::io::Error,
    },
    #[error("migration for database {0:?} is missing a file path in metadata")]
    UnresolvedMigration(String),
}

/// An image the build delivered, and its part of the build's layer graph.
#[derive(Debug, Default)]
pub(super) struct DeliveredImage {
    pub image: buildpb::Image,
    /// Each of the image's services' own layer, by service name.
    pub services: BTreeMap<String, String>,
    /// The layers of the image's graph, by digest.
    pub layers: BTreeMap<String, buildpb::Layer>,
}

/// An image the docker buildx backend delivered. It reports neither the
/// image's digest nor its layers, so the image has no part in the graph.
pub(super) fn buildx_image(
    name: &str,
    reference: Option<String>,
    services: Vec<String>,
) -> DeliveredImage {
    DeliveredImage {
        image: buildpb::Image {
            name: name.to_string(),
            reference,
            services,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// An image assembled from `packaged` and delivered as `built`, with the
/// graph of its layers.
///
/// Each service's layers form a chain: the lowest requires the base image and
/// the runtime layer, and each layer above requires the one beneath it. The
/// topmost is the service's own layer.
pub(super) fn assembled_image(
    name: &str,
    reference: Option<String>,
    services: Vec<String>,
    packaged: &PackagedImage,
    built: &Built,
) -> DeliveredImage {
    let mut layers = BTreeMap::from([(
        built.base.clone(),
        buildpb::Layer {
            kind: buildpb::LayerKind::Base as i32,
            requires: Vec::new(),
            content: Some(buildpb::layer::Content::Base(buildpb::BaseImage {
                reference: packaged.spec.base.clone(),
            })),
        },
    )]);
    let runtime = built
        .layers
        .iter()
        .find(|layer| packaged.spec.layers[layer.input].kind == OciKind::Runtime)
        .map(|layer| layer.digest.clone());

    // The layers come bottom first, so each service's come in its chain's
    // order, and `tops` holds the topmost of each service's so far.
    let mut tops: BTreeMap<String, String> = BTreeMap::new();
    let mut stacked = vec![built.base.clone()];
    for layer in &built.layers {
        let requires = match &packaged.owners[layer.input] {
            Some(service) => match tops.insert(service.clone(), layer.digest.clone()) {
                Some(beneath) => vec![beneath],
                None => std::iter::once(built.base.clone())
                    .chain(runtime.clone())
                    .collect(),
            },
            None => Vec::new(),
        };
        layers.insert(
            layer.digest.clone(),
            buildpb::Layer {
                kind: layer_kind(packaged.spec.layers[layer.input].kind) as i32,
                requires,
                content: Some(buildpb::layer::Content::Blob(buildpb::Blob {
                    diff_id: layer.diff_id.clone(),
                    size: layer.size as i64,
                    media_type: layer.media_type.clone(),
                })),
            },
        );
        stacked.push(layer.digest.clone());
    }

    DeliveredImage {
        image: buildpb::Image {
            name: name.to_string(),
            reference,
            digest: Some(built.manifest.clone()),
            services,
            layers: stacked,
        },
        services: tops,
        layers,
    }
}

fn layer_kind(kind: OciKind) -> buildpb::LayerKind {
    match kind {
        OciKind::Runtime => buildpb::LayerKind::Runtime,
        OciKind::Dependencies => buildpb::LayerKind::Dependencies,
        OciKind::Embedded => buildpb::LayerKind::Embedded,
        OciKind::Compiled => buildpb::LayerKind::Compiled,
        OciKind::Config => buildpb::LayerKind::Config,
    }
}

/// What the build produced: the `delivered` images and the graph they make up
/// together, sorted by image name, and the `frontends` it built, sorted by
/// name.
pub(super) fn build_info(
    revision: Option<String>,
    platform: &str,
    delivered: Vec<DeliveredImage>,
    mut frontends: Vec<buildpb::Frontend>,
) -> buildpb::BuildInfo {
    let mut info = buildpb::BuildInfo {
        revision,
        encore_version: crate::version::VERSION.to_string(),
        platform: platform.to_string(),
        ..Default::default()
    };
    for image in delivered {
        info.services.extend(image.services);
        info.layers.extend(image.layers);
        info.images.push(image.image);
    }
    info.images.sort_by(|a, b| a.name.cmp(&b.name));
    frontends.sort_by(|a, b| a.name.cmp(&b.name));
    info.frontends = frontends;
    info
}

/// Writes the build's metadata into `dir`, creating it:
///
/// - `meta`: the app metadata the build was made from.
/// - `repo_info`: its source information, with the paths under `app_root`
///   made relative to it, since a deployer reads them without the source.
/// - `build_info`: what the build produced.
/// - `migrations/<database>/`: each database's migration files, as `meta`
///   lists them. Any left from an earlier build are removed first.
/// - `clickhouse_migrations/<database>/`: each ClickHouse database's,
///   likewise.
/// - `config_values`: the values a deployer can give the app's configs, when
///   it declares any (`configs`). One left from an earlier build is removed.
///
/// Blocking.
pub(super) fn write(
    dir: &Path,
    app_root: &Path,
    meta: &metapb::Data,
    repo: &metapb::RepoInfo,
    info: &buildpb::BuildInfo,
    configs: Option<&buildpb::ConfigValues>,
) -> Result<(), MetadataError> {
    let write_err = |path: &Path| {
        let path = path.to_path_buf();
        move |source| MetadataError::Write { path, source }
    };
    std::fs::create_dir_all(dir).map_err(write_err(dir))?;

    // Postgres's under `migrations/`, ClickHouse's under
    // `clickhouse_migrations/`: a ClickHouse database may share a Postgres
    // one's name.
    let sql = meta
        .resources
        .iter()
        .flat_map(|r| &r.sql_databases)
        .map(|(name, db)| {
            let def = db.def.as_ref();
            (
                name,
                def.and_then(|d| d.migrations_dir.as_ref()),
                def.map(|d| d.migrations.as_slice()).unwrap_or_default(),
            )
        });
    copy_migrations(&dir.join("migrations"), repo, sql)?;
    let clickhouse = meta
        .resources
        .iter()
        .flat_map(|r| &r.clickhouse_databases)
        .map(|(name, db)| {
            let def = db.def.as_ref();
            (
                name,
                def.and_then(|d| d.migrations_dir.as_ref()),
                def.map(|d| d.migrations.as_slice()).unwrap_or_default(),
            )
        });
    copy_migrations(&dir.join("clickhouse_migrations"), repo, clickhouse)?;

    let mut repo = repo.clone();
    if let Some(index) = repo.source_index.as_mut() {
        encore_lib::source_index::make_relative(index, app_root);
    }
    for (file, bytes) in [
        ("meta", meta.encode_to_vec()),
        ("repo_info", repo.encode_to_vec()),
        ("build_info", info.encode_to_vec()),
    ] {
        let path = dir.join(file);
        std::fs::write(&path, bytes).map_err(write_err(&path))?;
    }
    let path = dir.join("config_values");
    match configs {
        Some(configs) => {
            std::fs::write(&path, configs.encode_to_vec()).map_err(write_err(&path))?
        }
        None => match std::fs::remove_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                return Err(write_err(&path)(err));
            }
            _ => {}
        },
    }
    Ok(())
}

/// Copies each database's migration files into `migrations/<database>/`,
/// as below its migrations directory, removing what an earlier build left
/// there first.
fn copy_migrations<'a>(
    migrations: &Path,
    repo: &metapb::RepoInfo,
    databases: impl Iterator<
        Item = (
            &'a String,
            Option<&'a encore_lib::sourcepb::PathRef>,
            &'a [metapb::DbMigration],
        ),
    >,
) -> Result<(), MetadataError> {
    let write_err = |path: &Path| {
        let path = path.to_path_buf();
        move |source| MetadataError::Write { path, source }
    };
    match std::fs::remove_dir_all(migrations) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(write_err(migrations)(err));
        }
        _ => {}
    }
    for (name, migrations_dir, files) in databases {
        let resolve = |path: &encore_lib::sourcepb::PathRef| {
            repo.source_index
                .as_ref()
                .and_then(|index| encore_lib::source_index::resolve(index, path))
        };
        // Below the migrations directory as they are in it: Prisma's are each
        // a `migration.sql` of a directory of its own.
        let source_dir = migrations_dir.and_then(resolve);
        for migration in files {
            let from = migration
                .file
                .as_ref()
                .and_then(resolve)
                .filter(|path| path.file_name().is_some())
                .ok_or_else(|| MetadataError::UnresolvedMigration(name.clone()))?;
            let relative = source_dir
                .as_deref()
                .and_then(|dir| from.strip_prefix(dir).ok())
                .unwrap_or_else(|| Path::new(from.file_name().expect("checked above")));
            let to = migrations.join(name).join(relative);
            let to_dir = to.parent().expect("joined below the migrations directory");
            std::fs::create_dir_all(to_dir).map_err(write_err(to_dir))?;
            std::fs::copy(&from, &to).map_err(|source| MetadataError::Migration {
                from,
                to,
                source,
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_docker_build::{
        BuiltLayer, ImageConfig, ImageSpec, LayerInput, LayerKind, Platform,
    };
    use encore_lib::source_index::IndexBuilder;

    const BASE: &str = "sha256:base";

    fn layer(kind: LayerKind) -> LayerInput {
        LayerInput::files(kind, "/", Vec::new())
    }

    /// An image with a runtime layer, `users`' dependencies and binary, `web`'s
    /// bundle, and the config layer, built with digests named after them.
    fn image() -> (PackagedImage, Built) {
        let inputs = [
            (layer(LayerKind::Runtime), None),
            (layer(LayerKind::Dependencies), Some("users")),
            (layer(LayerKind::Compiled), Some("users")),
            (layer(LayerKind::Compiled), Some("web")),
            (layer(LayerKind::Config), None),
        ];
        let packaged = PackagedImage {
            spec: ImageSpec {
                base: "gcr.io/distroless/cc-debian13:nonroot".into(),
                platform: Platform::parse("linux/amd64").unwrap(),
                layers: inputs.iter().map(|(layer, _)| layer.clone()).collect(),
                config: ImageConfig {
                    entrypoint: Vec::new(),
                    env: Vec::new(),
                    working_dir: "/app".into(),
                    labels: Default::default(),
                    exposed_ports: Vec::new(),
                },
            },
            owners: inputs
                .iter()
                .map(|(_, owner)| owner.map(str::to_string))
                .collect(),
        };
        let names = ["runtime", "users-deps", "users-bin", "web-bundle", "config"];
        let built = Built {
            manifest: "sha256:image".into(),
            config: "sha256:image-config".into(),
            base: BASE.into(),
            layers: names
                .iter()
                .enumerate()
                .map(|(input, name)| BuiltLayer {
                    input,
                    digest: format!("sha256:{name}"),
                    diff_id: format!("sha256:{name}-tar"),
                    size: 10,
                    media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
                })
                .collect(),
        };
        (packaged, built)
    }

    fn requires(image: &DeliveredImage, digest: &str) -> Vec<String> {
        image.layers[digest].requires.clone()
    }

    #[test]
    fn each_services_layers_chain_down_to_the_base_and_runtime() {
        let (packaged, built) = image();
        let image = assembled_image(
            "api",
            Some("registry/api:1".into()),
            vec!["users".into(), "web".into()],
            &packaged,
            &built,
        );

        assert_eq!(
            image.services,
            BTreeMap::from([
                ("users".to_string(), "sha256:users-bin".to_string()),
                ("web".to_string(), "sha256:web-bundle".to_string()),
            ])
        );
        assert_eq!(requires(&image, "sha256:users-bin"), ["sha256:users-deps"]);
        assert_eq!(
            requires(&image, "sha256:users-deps"),
            [BASE, "sha256:runtime"]
        );
        assert_eq!(
            requires(&image, "sha256:web-bundle"),
            [BASE, "sha256:runtime"]
        );
        for shared in [BASE, "sha256:runtime", "sha256:config"] {
            assert!(requires(&image, shared).is_empty(), "{shared}");
        }

        let base = &image.layers[BASE];
        assert_eq!(base.kind, buildpb::LayerKind::Base as i32);
        assert_eq!(
            base.content,
            Some(buildpb::layer::Content::Base(buildpb::BaseImage {
                reference: "gcr.io/distroless/cc-debian13:nonroot".into()
            }))
        );
        assert_eq!(
            image.layers["sha256:config"].kind,
            buildpb::LayerKind::Config as i32
        );
        assert_eq!(
            image.image.layers,
            [
                BASE,
                "sha256:runtime",
                "sha256:users-deps",
                "sha256:users-bin",
                "sha256:web-bundle",
                "sha256:config"
            ]
        );
        assert_eq!(image.image.digest.as_deref(), Some("sha256:image"));
    }

    #[test]
    fn images_share_the_layers_they_have_in_common() {
        let (packaged, built) = image();
        let api = assembled_image("api", None, vec!["users".into()], &packaged, &built);
        let jobs = assembled_image("jobs", None, vec!["web".into()], &packaged, &built);
        let other = buildx_image(
            "other",
            Some("registry/other:1".into()),
            vec!["mail".into()],
        );
        let info = build_info(
            Some("abc123".into()),
            "linux/amd64",
            vec![other, jobs, api],
            Vec::new(),
        );

        let names: Vec<&str> = info.images.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["api", "jobs", "other"]);
        assert_eq!(info.layers.len(), 6);
        // The buildx image is listed, but its service has no place in the graph.
        assert_eq!(info.images[2].services, ["mail"]);
        assert!(info.images[2].layers.is_empty() && info.images[2].digest.is_none());
        assert_eq!(info.services.len(), 2);
        assert_eq!(info.revision.as_deref(), Some("abc123"));
    }

    #[test]
    fn writes_the_metadata_with_each_databases_migrations() {
        let app = tempfile::tempdir().unwrap();
        let migrations = app.path().join("users").join("migrations");
        std::fs::create_dir_all(&migrations).unwrap();
        let up = migrations.join("1_create.up.sql");
        std::fs::write(&up, "CREATE TABLE users ();").unwrap();

        let mut paths = IndexBuilder::new();
        let file = paths.intern(&up);
        let service = paths.intern(app.path().join("users"));
        let repo = metapb::RepoInfo {
            source_index: Some(paths.finish()),
            ..Default::default()
        };
        let meta = metapb::Data {
            resources: Some(metapb::Resources {
                sql_databases: BTreeMap::from([(
                    "users".to_string(),
                    metapb::SqlDatabase {
                        name: "users".into(),
                        def: Some(metapb::SqlDatabaseDef {
                            migrations: vec![metapb::DbMigration {
                                file,
                                number: 1,
                                is_up: true,
                                ..Default::default()
                            }],
                            ..Default::default()
                        }),
                    },
                )]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let out = tempfile::tempdir().unwrap();
        let stale = out.path().join("migrations").join("gone");
        std::fs::create_dir_all(&stale).unwrap();
        let stale_configs = out.path().join("config_values");
        std::fs::write(&stale_configs, b"").unwrap();

        let info = build_info(None, "linux/amd64", Vec::new(), Vec::new());
        write(out.path(), app.path(), &meta, &repo, &info, None).unwrap();

        assert_eq!(
            std::fs::read_to_string(out.path().join("migrations/users/1_create.up.sql")).unwrap(),
            "CREATE TABLE users ();"
        );
        assert!(!stale.exists(), "migrations from an earlier build are gone");
        assert!(
            !stale_configs.exists(),
            "config values from an earlier build are gone when the app declares no configs"
        );
        let read = |name: &str| std::fs::read(out.path().join(name)).unwrap();
        assert_eq!(metapb::Data::decode(read("meta").as_slice()).unwrap(), meta);
        assert_eq!(
            buildpb::BuildInfo::decode(read("build_info").as_slice()).unwrap(),
            info
        );
        let written = metapb::RepoInfo::decode(read("repo_info").as_slice()).unwrap();
        let index = written.source_index.unwrap();
        assert_eq!(
            encore_lib::source_index::resolve(&index, &service.unwrap()),
            Some(PathBuf::from("users"))
        );
    }

    #[test]
    fn writes_the_config_values_when_given() {
        let (app, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let configs = buildpb::ConfigValues {
            targets: vec![buildpb::ConfigTarget {
                env_type: "production".into(),
                env_name: String::new(),
                values: vec![buildpb::ConfigValue {
                    name: "checkout".into(),
                    service: Some("orders".into()),
                    value: br#"{"max_items":10}"#.to_vec(),
                }],
                errors: Vec::new(),
                sources: Vec::new(),
                diagnostics: Vec::new(),
            }],
        };
        let info = build_info(None, "linux/amd64", Vec::new(), Vec::new());
        let (meta, repo) = (metapb::Data::default(), metapb::RepoInfo::default());
        write(out.path(), app.path(), &meta, &repo, &info, Some(&configs)).unwrap();

        let read = std::fs::read(out.path().join("config_values")).unwrap();
        assert_eq!(
            buildpb::ConfigValues::decode(read.as_slice()).unwrap(),
            configs
        );
    }
}
