//! Daemonless assembly of container (OCI) images for `encore build docker` /
//! `encore build oci`.
//!
//! The crate builds an image by fetching a **base image**'s manifest/config and
//! stacking deterministic **layer** tarballs on top (Encore's runtime binaries,
//! dependencies, embedded files, the compiled service, then the image's own
//! config — rarely-changing content lowest, for cache reuse). The finished
//! image is delivered to one of three sinks: an OCI layout on disk, the local
//! Docker daemon (`docker load`), or a registry (pushing only the blobs the target
//! lacks). Layers are built into files, never held in memory whole.
//!
//! It is isolated in its own crate so the registry/OCI dependency tree does not
//! bloat every `encore_cli` rebuild, and so image assembly is testable without a
//! Docker daemon.
//!
//! This module currently exposes the layer-construction core; the base fetch,
//! manifest/config assembly, and sinks land on top of it.

mod engine;
mod image;
mod layer;
mod spec;

pub use engine::{Engine, engine, engine_in};
pub use image::{Built, BuiltLayer, ImageBuilder, ImageError, RegistryProxy};
pub use layer::{Layer, LayerError, build_layer};
pub use spec::{FileContents, ImageConfig, ImageSpec, LayerFile, LayerInput, LayerKind, Platform};
