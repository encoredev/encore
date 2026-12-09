//! Where the platform is, and how this client identifies itself to it.

use url::ParseError;

use crate::error::PlatformError;

/// The production Encore Cloud API.
const DEFAULT_API_BASE_URL: &str = "https://api.encore.dev";

/// Environment variable that points the CLI at a different platform — a local
/// one during development, or a staging deployment.
const API_URL_ENV: &str = "ENCORE_PLATFORM_API_URL";

/// How to reach the Encore Cloud platform.
#[derive(Debug, Clone)]
pub struct PlatformConfig {
    api_base_url: reqwest::Url,
    cli_version: String,
}

impl PlatformConfig {
    /// The configuration for this machine, honoring `$ENCORE_PLATFORM_API_URL`.
    ///
    /// `cli_version` is reported to the platform for diagnostics and is the
    /// caller's own version — the CLI passes its build version rather than this
    /// crate's, so the platform sees the number a user would report in a bug.
    /// An empty environment value counts as unset, as elsewhere in Encore.
    pub fn from_env(cli_version: impl Into<String>) -> Result<Self, PlatformError> {
        let configured = std::env::var(API_URL_ENV)
            .ok()
            .filter(|url| !url.is_empty());
        let url = configured.as_deref().unwrap_or(DEFAULT_API_BASE_URL);
        Self::new(url, cli_version)
    }

    /// A configuration pointing at an explicit base URL.
    pub fn new(api_base_url: &str, cli_version: impl Into<String>) -> Result<Self, PlatformError> {
        let api_base_url = reqwest::Url::parse(api_base_url).map_err(|source: ParseError| {
            PlatformError::InvalidUrl {
                url: api_base_url.to_owned(),
                source,
            }
        })?;
        Ok(Self {
            api_base_url,
            cli_version: cli_version.into(),
        })
    }

    /// The platform's base URL, in normalized form.
    ///
    /// Note that parsing normalizes a bare origin to carry a root path, so this
    /// renders as `https://api.encore.dev/` — with the trailing slash. Build
    /// request URLs with [`endpoint_url`](Self::endpoint_url), which accounts
    /// for that, rather than concatenating onto this.
    pub fn api_base_url(&self) -> &reqwest::Url {
        &self.api_base_url
    }

    /// The version this client reports as its own.
    pub fn cli_version(&self) -> &str {
        &self.cli_version
    }

    /// The `User-Agent` this client sends, matching the Go CLI's format so the
    /// platform's request logs stay comparable across the two implementations.
    pub fn user_agent(&self) -> String {
        format!("EncoreCLI/{}", self.cli_version)
    }

    /// The absolute URL for an endpoint path such as `/login/auth-key`.
    ///
    /// Concatenates rather than using [`reqwest::Url::join`], because `join`
    /// with an absolute path would discard a base path prefix — a locally
    /// hosted platform mounted under `/api` must keep it. The base's trailing
    /// slash is dropped first: URL parsing adds one to a bare origin, and
    /// leaving it in would produce `https://api.encore.dev//login/auth-key`.
    pub fn endpoint_url(&self, path: &str) -> Result<reqwest::Url, PlatformError> {
        let base = self.api_base_url.as_str().trim_end_matches('/');
        let joined = format!("{base}{path}");
        reqwest::Url::parse(&joined).map_err(|source| PlatformError::InvalidUrl {
            url: joined,
            source,
        })
    }

    /// The `ws://` or `wss://` URL for a streaming endpoint such as
    /// `/apps/x/envs/@primary/log`.
    pub fn ws_endpoint_url(&self, path: &str) -> Result<reqwest::Url, PlatformError> {
        let mut url = self.endpoint_url(path)?;
        let ws_scheme = match url.scheme() {
            "https" => "wss",
            "http" => "ws",
            other => {
                return Err(PlatformError::UnusableScheme {
                    url: url.to_string(),
                    scheme: other.to_owned(),
                });
            }
        };

        url.set_scheme(ws_scheme)
            .map_err(|()| PlatformError::UnusableScheme {
                url: url.to_string(),
                scheme: ws_scheme.to_owned(),
            })?;
        Ok(url)
    }
}

/// The characters that may appear unescaped in a path segment.
///
/// The unreserved set of RFC 3986, plus `@`. `@` is a `pchar` and so legal in a
/// segment unescaped, and it has to stay that way: the platform matches the
/// literal string `@primary` when resolving an environment, and would not
/// recognise `%40primary`.
const PATH_SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'@');

/// Percent-encodes one path segment, as the Go client's `escapef` does.
///
/// Used for the parts of a request path that come from outside, an environment
/// name, a database name, etc.
/// App ids go throughv[`check_app_id`](crate::app::check_app_id) instead,
/// which refuses them rather than encoding them: an "id" containing a slash
/// is not an id.
pub(crate) fn path_segment(segment: &str) -> String {
    percent_encoding::utf8_percent_encode(segment, PATH_SEGMENT).to_string()
}

/// The processor architecture, spelled the way Go's `runtime.GOARCH` spells it.
///
/// The platform has received `amd64`/`arm64` from the Go CLI for years, and the
/// header name itself is `X-Encore-GOARCH`. Sending Rust's `x86_64`/`aarch64`
/// would introduce new values into whatever the platform does with them, so the
/// names are translated rather than the header renamed.
pub(crate) fn go_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "powerpc64" => "ppc64",
        other => other,
    }
}

/// The operating system, spelled the way Go's `runtime.GOOS` spells it. Rust and
/// Go agree on the names we care about (`linux`, `macos` is `darwin` in Go).
pub(crate) fn go_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guards the exact URL the CLI will hit in production. Parsing normalizes a
    /// bare origin to `https://api.encore.dev/`, so naive concatenation yields a
    /// doubled slash; this asserts the real request path instead.
    #[test]
    fn builds_the_production_endpoint_with_a_single_slash() {
        let config = PlatformConfig::new(DEFAULT_API_BASE_URL, "1.2.3").unwrap();
        assert_eq!(
            config.endpoint_url("/login/auth-key").unwrap().as_str(),
            "https://api.encore.dev/login/auth-key"
        );
    }

    #[test]
    fn tolerates_a_trailing_slash_in_configuration() {
        let config = PlatformConfig::new("https://api.example.com/", "1.2.3").unwrap();
        assert_eq!(
            config.endpoint_url("/login/auth-key").unwrap().as_str(),
            "https://api.example.com/login/auth-key"
        );
    }

    #[test]
    fn keeps_a_base_path_prefix() {
        // A local platform mounted under a prefix must not lose it, which is
        // what `Url::join` would do with a relative path.
        let config = PlatformConfig::new("http://localhost:4000/api", "1.2.3").unwrap();
        assert_eq!(
            config.endpoint_url("/login/auth-key").unwrap().as_str(),
            "http://localhost:4000/api/login/auth-key"
        );
    }

    /// The exact URL `encore logs --env` opens in production.
    #[test]
    fn streams_from_the_matching_secure_websocket_origin() {
        let config = PlatformConfig::new(DEFAULT_API_BASE_URL, "1.2.3").unwrap();
        assert_eq!(
            config
                .ws_endpoint_url("/apps/shop-a4b2/envs/@primary/log")
                .unwrap()
                .as_str(),
            "wss://api.encore.dev/apps/shop-a4b2/envs/@primary/log"
        );
    }

    /// A local platform is served over plain HTTP, and a `wss` URL would fail to
    /// connect to it. The scheme has to follow the base, not be assumed.
    #[test]
    fn streams_unencrypted_from_an_unencrypted_platform() {
        let config = PlatformConfig::new("http://localhost:4000/api", "1.2.3").unwrap();
        assert_eq!(
            config
                .ws_endpoint_url("/apps/shop/envs/x/log")
                .unwrap()
                .as_str(),
            "ws://localhost:4000/api/apps/shop/envs/x/log"
        );
    }

    /// A URL that parses but has no host: `Url::parse` accepts it, and
    /// `set_scheme` then refuses it because it cannot be a base. Reported rather
    /// than panicked on — this is reachable from a mistyped
    /// `$ENCORE_PLATFORM_API_URL`, which is a user's error to be told about.
    #[test]
    fn refuses_a_platform_url_that_cannot_carry_a_request() {
        for base in ["mailto:ops@example.com", "data:text/plain,hi"] {
            let config = PlatformConfig::new(base, "1.2.3").unwrap();
            let err = config.ws_endpoint_url("/apps/x/envs/y/log").unwrap_err();
            assert!(
                matches!(err, PlatformError::UnusableScheme { .. }),
                "{base} gave {err:?}"
            );
            assert!(err.hint().is_some());
        }
    }

    /// The placeholder the platform matches literally has to survive, and
    /// anything that could change which endpoint a request reaches must not.
    #[test]
    fn escapes_a_path_segment_but_keeps_the_primary_placeholder() {
        assert_eq!(path_segment("@primary"), "@primary");
        assert_eq!(path_segment("shop-a4b2"), "shop-a4b2");
        assert_eq!(
            path_segment("env_00tt2knrirfk1b3j4i5g"),
            "env_00tt2knrirfk1b3j4i5g"
        );
        assert_eq!(path_segment("../admin"), "..%2Fadmin");
        assert_eq!(path_segment("a b"), "a%20b");
        assert_eq!(path_segment("a?b#c"), "a%3Fb%23c");
    }

    #[test]
    fn rejects_an_unusable_url() {
        let err = PlatformConfig::new("not a url", "1.2.3").unwrap_err();
        assert!(matches!(err, PlatformError::InvalidUrl { .. }));
    }

    #[test]
    fn user_agent_matches_the_go_cli_format() {
        let config = PlatformConfig::new(DEFAULT_API_BASE_URL, "1.48.2").unwrap();
        assert_eq!(config.user_agent(), "EncoreCLI/1.48.2");
    }

    #[test]
    fn reports_go_style_platform_names() {
        // Whatever this host is, the values must never be Rust's spellings.
        assert!(!go_arch().contains("x86_64"));
        assert!(!go_arch().contains("aarch64"));
        assert_ne!(go_os(), "macos");
    }
}
