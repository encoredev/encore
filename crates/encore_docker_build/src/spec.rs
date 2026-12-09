//! The inputs that describe an image to assemble, kept as plain Rust types
//! independent of the OCI spec crate so the layer-building core is testable in
//! isolation.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// What role a layer plays in a service image. Layers are stacked bottom→top in
/// this order so the rarely-changing content (dependencies) sits below the
/// frequently-changing compiled service and caches well across builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LayerKind {
    /// Encore's own binaries (`/encore/bin/*`) and their licenses. Changes only
    /// with the Encore release, so every image built with one release shares
    /// it.
    Runtime,
    /// Installed/assembled third-party dependencies (`node_modules`, a Python
    /// venv, …). Stable across builds when the lockfile is unchanged.
    Dependencies,
    /// Embedded static assets that ship alongside the service, if any.
    Embedded,
    /// The compiled service itself (a binary, a JS bundle, source). Changes on
    /// every build.
    Compiled,
    /// What the build writes about the image itself, such as the baked
    /// container spec. Small, and changes on every build, so it is the topmost
    /// layer.
    Config,
}

impl LayerKind {
    /// The kind in lowercase, as an image's history names it.
    pub fn name(self) -> &'static str {
        match self {
            LayerKind::Runtime => "runtime",
            LayerKind::Dependencies => "dependencies",
            LayerKind::Embedded => "embedded",
            LayerKind::Compiled => "compiled",
            LayerKind::Config => "config",
        }
    }
}

/// One image layer to build: a set of paths under `src_root`, and any
/// [`files`](Self::files) from elsewhere, placed at `dest_prefix` in the
/// container filesystem.
#[derive(Debug, Clone)]
pub struct LayerInput {
    pub kind: LayerKind,
    /// The staging directory the entries are read from (typically the build's
    /// release/staging directory).
    pub src_root: PathBuf,
    /// Paths relative to `src_root` to include — files or directories (the
    /// latter recursively). Order is irrelevant: the layer is built
    /// deterministically regardless.
    pub entries: Vec<String>,
    /// Regular files to mark executable, as slash-separated paths relative to
    /// src_root. Supplements Unix mode bits on hosts such as Windows that do
    /// not store them. Paths absent from this layer are ignored.
    pub executable_paths: Vec<String>,
    /// The absolute container path the entries are placed under, e.g. `/app`.
    pub dest_prefix: String,
    /// Files that are not in `src_root`, placed under `dest_prefix` too. One
    /// replaces a staged entry at the same path.
    pub files: Vec<LayerFile>,
}

impl LayerInput {
    /// A layer of only `files`, placed under `dest_prefix`.
    pub fn files(kind: LayerKind, dest_prefix: impl Into<String>, files: Vec<LayerFile>) -> Self {
        LayerInput {
            kind,
            src_root: PathBuf::new(),
            entries: Vec::new(),
            executable_paths: Vec::new(),
            dest_prefix: dest_prefix.into(),
            files,
        }
    }
}

/// A file placed in a layer from outside its staging directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerFile {
    /// The path under the layer's `dest_prefix`, slash-separated.
    pub path: String,
    pub contents: FileContents,
    /// Whether the file is marked executable (`0755` rather than `0644`).
    pub executable: bool,
}

/// Where a [`LayerFile`]'s bytes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileContents {
    /// Bytes the build produced, such as an encoded container spec.
    Bytes(Vec<u8>),
    /// A file on disk, read when the layer is built, such as a toolchain
    /// binary. Its own mode bits are ignored in favour of
    /// [`LayerFile::executable`].
    Path(PathBuf),
}

/// The target platform of an image (`os/arch`, e.g. `linux/amd64`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub arch: String,
}

impl Platform {
    /// Parses an `os/arch` string (e.g. `linux/arm64`).
    pub fn parse(s: &str) -> Option<Platform> {
        let (os, arch) = s.split_once('/')?;
        if os.is_empty() || arch.is_empty() {
            return None;
        }
        Some(Platform {
            os: os.to_string(),
            arch: arch.to_string(),
        })
    }
}

/// The container runtime configuration baked into the image config blob.
#[derive(Debug, Clone)]
pub struct ImageConfig {
    /// The entrypoint (program + args), e.g. `["/app/users"]`.
    pub entrypoint: Vec<String>,
    /// Environment variables to set, as `(key, value)` pairs. Infra config is
    /// *not* included here — it arrives at runtime via `ENCORE_RUNTIME_CONFIG`.
    pub env: Vec<(String, String)>,
    /// The container working directory (the layers' root, `/app`).
    pub working_dir: String,
    /// Image labels, set over the base image's.
    pub labels: BTreeMap<String, String>,
    /// TCP ports to declare exposed, alongside any the base image declares.
    pub exposed_ports: Vec<u16>,
}

/// Everything needed to assemble one image: the base to build on, the target
/// platform, the layers to stack, and the runtime config.
#[derive(Debug, Clone)]
pub struct ImageSpec {
    /// The base image reference (e.g. `gcr.io/distroless/static:nonroot`).
    pub base: String,
    pub platform: Platform,
    /// Layers to add on top of the base. They are stacked by [`LayerKind`];
    /// layers of one kind keep their order here.
    pub layers: Vec<LayerInput>,
    pub config: ImageConfig,
}

impl ImageSpec {
    /// The layers in the order they are stacked on the base, bottom first.
    pub fn stacked_layers(&self) -> Vec<&LayerInput> {
        self.stacked_order()
            .into_iter()
            .map(|i| &self.layers[i])
            .collect()
    }

    /// The indices into [`layers`](Self::layers) in the order they are
    /// stacked on the base, bottom first.
    pub fn stacked_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.layers.len()).collect();
        // Stable, so layers of one kind keep the caller's order.
        order.sort_by_key(|&i| self.layers[i].kind);
        order
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(kind: LayerKind, dest_prefix: &str) -> LayerInput {
        LayerInput::files(kind, dest_prefix, Vec::new())
    }

    #[test]
    fn layers_stack_by_kind_keeping_the_order_within_one() {
        let spec = ImageSpec {
            base: "scratch".into(),
            platform: Platform::parse("linux/amd64").unwrap(),
            layers: vec![
                layer(LayerKind::Config, "/encore"),
                layer(LayerKind::Compiled, "/app"),
                layer(LayerKind::Dependencies, "/app/b"),
                layer(LayerKind::Runtime, "/encore/bin"),
                layer(LayerKind::Dependencies, "/app/a"),
            ],
            config: ImageConfig {
                entrypoint: Vec::new(),
                env: Vec::new(),
                working_dir: "/app".into(),
                labels: BTreeMap::new(),
                exposed_ports: Vec::new(),
            },
        };

        let stacked: Vec<_> = spec
            .stacked_layers()
            .into_iter()
            .map(|layer| (layer.kind, layer.dest_prefix.as_str()))
            .collect();
        assert_eq!(
            stacked,
            [
                (LayerKind::Runtime, "/encore/bin"),
                (LayerKind::Dependencies, "/app/b"),
                (LayerKind::Dependencies, "/app/a"),
                (LayerKind::Compiled, "/app"),
                (LayerKind::Config, "/encore"),
            ]
        );
    }
}
