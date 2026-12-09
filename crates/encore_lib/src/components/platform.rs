//! The platforms components are built for: `darwin-arm64`, `linux-amd64`, …

use std::fmt;
use std::str::FromStr;

/// An operating system and a CPU architecture, as Go names them
/// (`darwin`/`linux`/`windows`, `arm64`/`amd64`): the names image platforms and
/// the release's archives already use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Platform {
    pub os: Os,
    pub arch: Arch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Os {
    Darwin,
    Linux,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Arch {
    Arm64,
    Amd64,
}

/// Every platform Encore is released for.
pub const ALL: [Platform; 5] = [
    Platform::new(Os::Darwin, Arch::Arm64),
    Platform::new(Os::Darwin, Arch::Amd64),
    Platform::new(Os::Linux, Arch::Arm64),
    Platform::new(Os::Linux, Arch::Amd64),
    Platform::new(Os::Windows, Arch::Amd64),
];

impl Platform {
    pub const fn new(os: Os, arch: Arch) -> Self {
        Platform { os, arch }
    }

    /// The platform this program was built for.
    pub fn host() -> Platform {
        let os = if cfg!(target_os = "macos") {
            Os::Darwin
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Linux
        };
        let arch = if cfg!(target_arch = "aarch64") {
            Arch::Arm64
        } else {
            Arch::Amd64
        };
        Platform { os, arch }
    }

    pub fn os_str(self) -> &'static str {
        match self.os {
            Os::Darwin => "darwin",
            Os::Linux => "linux",
            Os::Windows => "windows",
        }
    }

    pub fn arch_str(self) -> &'static str {
        match self.arch {
            Arch::Arm64 => "arm64",
            Arch::Amd64 => "amd64",
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.os_str(), self.arch_str())
    }
}

/// Why a string is no platform.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{0:?} is not a platform: expected <os>-<arch> or <os>/<arch>, with os darwin, linux or \
     windows and arch arm64 or amd64"
)]
pub struct InvalidPlatform(pub String);

impl FromStr for Platform {
    type Err = InvalidPlatform;

    /// `linux-amd64` as the store and downloads write it, or `linux/amd64` as
    /// `encore build --platform` and Docker do.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidPlatform(s.to_string());
        let (os, arch) = s
            .split_once('-')
            .or_else(|| s.split_once('/'))
            .ok_or_else(invalid)?;
        let os = match os {
            "darwin" | "macos" => Os::Darwin,
            "linux" => Os::Linux,
            "windows" => Os::Windows,
            _ => return Err(invalid()),
        };
        let arch = match arch {
            "arm64" | "aarch64" => Arch::Arm64,
            "amd64" | "x86_64" => Arch::Amd64,
            _ => return Err(invalid()),
        };
        Ok(Platform { os, arch })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platforms_read_both_spellings_and_write_one() {
        let p: Platform = "linux/amd64".parse().unwrap();
        assert_eq!(p.to_string(), "linux-amd64");
        let p: Platform = "darwin-arm64".parse().unwrap();
        assert_eq!(p, Platform::new(Os::Darwin, Arch::Arm64));
        assert!("plan9-amd64".parse::<Platform>().is_err());
        assert!("linux".parse::<Platform>().is_err());
        assert!(ALL.contains(&Platform::host()));
    }
}
