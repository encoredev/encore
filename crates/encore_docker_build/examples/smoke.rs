//! End-to-end smoke test: assemble a real image on top of a base image and write
//! it as an OCI layout, so it can be `docker load`ed and run.
//!
//!   cargo run -p encore-docker-build --example smoke -- <out-layout-dir> [base] [os/arch]
//!
//! The image's single added layer is an executable `/app/run.sh` that prints a
//! marker; the entrypoint runs it. Loading the layout into Docker and running it
//! should print `ENCORE_SMOKE_OK`.

use std::path::PathBuf;

use encore_docker_build::{ImageBuilder, ImageConfig, ImageSpec, LayerInput, LayerKind, Platform};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let out = PathBuf::from(
        args.next()
            .expect("usage: smoke <out-layout-dir> [base] [os/arch]"),
    );
    let base = args
        .next()
        .unwrap_or_else(|| "docker.io/library/alpine:latest".to_string());
    let host_arch = std::env::consts::ARCH
        .replace("aarch64", "arm64")
        .replace("x86_64", "amd64");
    let platform = args
        .next()
        .and_then(|s| Platform::parse(&s))
        .unwrap_or(Platform {
            os: "linux".to_string(),
            arch: host_arch,
        });

    // A staging dir with an executable run.sh (the "compiled service").
    let staging = out
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("smoke-staging");
    std::fs::create_dir_all(&staging)?;
    let script = staging.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho ENCORE_SMOKE_OK\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    }

    let spec = ImageSpec {
        base: base.clone(),
        platform: platform.clone(),
        layers: vec![LayerInput {
            kind: LayerKind::Compiled,
            src_root: staging.clone(),
            entries: vec!["run.sh".to_string()],
            executable_paths: vec!["run.sh".to_string()],
            dest_prefix: "/app".to_string(),
            files: vec![],
        }],
        config: ImageConfig {
            entrypoint: vec!["/app/run.sh".to_string()],
            env: vec![],
            working_dir: "/app".to_string(),
            labels: Default::default(),
            exposed_ports: vec![],
        },
    };

    eprintln!(
        "assembling image: base={base} platform={}/{}",
        platform.os, platform.arch
    );
    let builder = ImageBuilder::new(platform, vec![], None);
    // ENCORE_SMOKE_NOTAG=1 writes the layout with no ref.name (to observe how
    // `docker load` reports/tags it).
    let tag = if std::env::var_os("ENCORE_SMOKE_NOTAG").is_some() {
        None
    } else {
        Some("encore-smoke:latest")
    };
    builder.write_oci_layout(&spec, &out, tag).await?;
    eprintln!("OK: wrote OCI layout to {}", out.display());
    Ok(())
}
