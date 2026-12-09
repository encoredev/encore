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
/// - Prerelease example: 2.0.0-beta.45+abc123
/// - Local build example: 2.0.0-dev
pub static VERSION: LazyLock<String> = LazyLock::new(|| {
    format_version(
        env!("CARGO_PKG_VERSION"),
        *RELEASE_CHANNEL,
        option_env!("BUILD_ID"),
        option_env!("COMMIT_SHA"),
    )
});

/// The tag this CLI was released under: [`VERSION`] with a `v` and without the
/// commit, as in `v2.0.0-beta.45`. Release artifacts are stored under it.
pub static RELEASE_TAG: LazyLock<String> = LazyLock::new(|| {
    let version = format_version(
        env!("CARGO_PKG_VERSION"),
        *RELEASE_CHANNEL,
        option_env!("BUILD_ID"),
        None,
    );
    format!("v{version}")
});

fn format_version(
    base: &str,
    channel: ReleaseChannel,
    build_id: Option<&str>,
    commit_sha: Option<&str>,
) -> String {
    let build_suffix = build_id
        .filter(|id| !id.is_empty())
        .map(|id| format!(".{id}"))
        .unwrap_or_default();

    let prerelease = match channel {
        ReleaseChannel::Stable => String::new(),
        channel => {
            format!("-{channel}{build_suffix}")
        }
    };
    let metadata = commit_sha
        .filter(|sha| !sha.is_empty())
        .map(|sha| format!("+{sha}"))
        .unwrap_or_default();

    format!("{base}{prerelease}{metadata}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_id_is_prerelease_and_sha_is_metadata() {
        assert_eq!(
            format_version(
                "2.0.0",
                "alpha".parse().unwrap(),
                Some("42"),
                Some("abc123")
            ),
            "2.0.0-alpha.42+abc123"
        );
        assert_eq!(
            format_version("2.0.0", ReleaseChannel::Beta, Some("42"), Some("abc123")),
            "2.0.0-beta.42+abc123"
        );
        assert_eq!(
            format_version("2.0.0", ReleaseChannel::Nightly, Some("20260908.1"), None),
            "2.0.0-nightly.20260908.1"
        );
        assert_eq!(
            format_version("2.0.0", ReleaseChannel::Stable, Some("42"), Some("abc123")),
            "2.0.0+abc123"
        );
        assert_eq!(
            format_version("0.1.0", ReleaseChannel::Dev, None, Some("")),
            "0.1.0-dev"
        );
    }
}
