//! The constructs for Encore's CLI versioning
use std::{fmt, str::FromStr, sync::LazyLock};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReleaseChannel {
    #[default]
    Dev,
    Nightly,
    Alpha,
    Beta,
    Stable,
}

#[derive(Debug)]
pub struct InvalidReleaseChannel;

impl fmt::Display for InvalidReleaseChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected dev, nightly, alpha, beta, or stable")
    }
}

impl std::error::Error for InvalidReleaseChannel {}

impl FromStr for ReleaseChannel {
    type Err = InvalidReleaseChannel;

    fn from_str(channel: &str) -> Result<Self, Self::Err> {
        match channel.trim() {
            "dev" => Ok(Self::Dev),
            "nightly" => Ok(Self::Nightly),
            "alpha" => Ok(Self::Alpha),
            "beta" => Ok(Self::Beta),
            "stable" => Ok(Self::Stable),
            _ => Err(InvalidReleaseChannel),
        }
    }
}

impl fmt::Display for ReleaseChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dev => "dev",
            Self::Nightly => "nightly",
            Self::Alpha => "alpha",
            Self::Beta => "beta",
            Self::Stable => "stable",
        })
    }
}

pub static RELEASE_CHANNEL: LazyLock<ReleaseChannel> = LazyLock::new(|| {
    include_str!("../RELEASE_CHANNEL")
        .parse()
        .expect("invalid RELEASE_CHANNEL")
});

/// The CLI version, inputs embedded at compile time and assembled at runtime.
///
/// - Stable release example: 2.0.0
/// - Prerelease example: 2.0.0-beta.45
/// - Local build example: 2.0.0-dev
pub static VERSION: LazyLock<String> = LazyLock::new(|| {
    // Nightlies build main without changing Cargo.toml. xtask dist stamps
    // the same release tag into the CLI and the language runtimes.
    if *RELEASE_CHANNEL == ReleaseChannel::Nightly
        && let Some(tag) = option_env!("ENCORE_VERSION")
    {
        return tag.strip_prefix('v').unwrap_or(tag).to_owned();
    }
    format_version(
        env!("CARGO_PKG_VERSION"),
        *RELEASE_CHANNEL,
        option_env!("BUILD_ID"),
    )
});

/// The tag this CLI was released under: [`VERSION`] with a `v`, as in
/// `v2.0.0-beta.45`. Release artifacts are stored under it.
pub static RELEASE_TAG: LazyLock<String> = LazyLock::new(|| format!("v{}", *VERSION));

fn format_version(base: &str, channel: ReleaseChannel, build_id: Option<&str>) -> String {
    let build_suffix = build_id
        .filter(|id| !id.is_empty())
        .map(|id| format!(".{id}"))
        .unwrap_or_default();

    match channel {
        ReleaseChannel::Stable => base.to_string(),
        channel => format!("{base}-{channel}{build_suffix}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_id_is_prerelease() {
        assert_eq!(
            format_version("2.0.0", "alpha".parse().unwrap(), Some("42")),
            "2.0.0-alpha.42"
        );
        assert_eq!(
            format_version("2.0.0", ReleaseChannel::Beta, Some("42")),
            "2.0.0-beta.42"
        );
        assert_eq!(
            format_version("2.0.0", ReleaseChannel::Nightly, Some("20260908.1")),
            "2.0.0-nightly.20260908.1"
        );
        assert_eq!(
            format_version("2.0.0", ReleaseChannel::Stable, Some("42")),
            "2.0.0"
        );
        assert_eq!(
            format_version("0.1.0", ReleaseChannel::Dev, Some("")),
            "0.1.0-dev"
        );
    }
}
