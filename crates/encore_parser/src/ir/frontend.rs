//! Frontend definitions discovered from `encore.frontend.json` files.
//!
//! A **Frontend** is a web-delivered application surface. Like a
//! [`Service`](super::Service) it is declared by a dedicated config file (no
//! constructor expression, no [`NodeId`] machinery — the whole file *is* the
//! frontend), parsed by the config frontend in [`crate::frontend`].
//!
//! What varies between frontends is their **host** — the compute profile
//! behind the surface:
//!
//! - `static`: no server-side component; the code runs only in end-user
//!   browsers. Every file-declared frontend is static.
//! - service-hosted: an ordinary [`Service`](super::Service) additionally
//!   hosts a frontend, declared via the `frontend` section of its
//!   `encore.service.json` (see [`ServiceFrontend`]). A frontend with any
//!   server-side code uses this host — declaring infra resources under a
//!   file-declared frontend's root is a validation error (see ADR 0002).
//!
//! Service-hosted frontends are *not* represented here: they live on the
//! [`Service`](super::Service) itself, and the two are merged only in the
//! proto output (`Resources.frontends`).
//!
//! [`NodeId`]: super::NodeId

use serde::{Deserialize, Serialize};

use std::collections::BTreeMap;

use super::{BuildConfig, BuildHooks, Hooks, RunConfig, ServiceLang, TestConfig};

/// A frontend discovered from an `encore.frontend.json` file.
///
/// Span-free, like [`Service`](super::Service): its identity is its `name`.
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct Frontend {
    pub name: String,
    pub lang: ServiceLang,
    /// How the frontend is built for release. CLI/daemon-only native metadata,
    /// never enters the proto (like the service strategies).
    pub build: BuildConfig,
    /// The commands `encore build` runs before and after `build`: its
    /// `build.before` and `build.after` (build ADR 0011). CLI/daemon-only,
    /// like `build`.
    #[serde(skip_serializing_if = "BuildHooks::is_empty")]
    pub build_hooks: BuildHooks,
    /// Where its build writes its files: its `build.output`, relative to
    /// [`root_dir`](Self::root_dir), `dist` by default. What `encore build`
    /// delivers of it (build ADR 0009). CLI/daemon-only, like `build`.
    pub output: String,
    /// The files of [`output`](Self::output) not delivered: its
    /// `build.exclude`, `/`-rooted globs, a leading `!` re-including, later
    /// entries winning. Dotfiles and dot-directories are excluded before
    /// these, except `/.well-known/**`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// How the frontend's dev server is launched by `encore run`: its `dev`.
    /// CLI/daemon-only.
    pub run: RunConfig,
    /// What `encore run` runs around its dev server: its `dev`'s `before`
    /// and `after`.
    #[serde(skip_serializing_if = "Hooks::is_empty")]
    pub dev_hooks: Hooks,
    /// How the frontend's tests are run by `encore test`. CLI/daemon-only.
    pub test: TestConfig,
    /// What `encore test` runs around its tests: its `test`'s `before` and
    /// `after`.
    #[serde(skip_serializing_if = "Hooks::is_empty")]
    pub test_hooks: Hooks,
    /// How its files are served: what a deployment's static host applies.
    #[serde(skip_serializing_if = "Serving::is_default")]
    pub serving: Serving,
    /// The frontend's root directory — the directory containing its
    /// `encore.frontend.json`. Strategy commands run relative to it.
    pub root_dir: String,
    /// The gateways this frontend calls (the config's `gateways` list),
    /// sorted. Drives Gateway Client generation into the frontend's root, and
    /// gives its dev server and its build each one's URL as environment
    /// variables (ADR 0018, [`crate::frontend::gateway_url_env`]); empty (the
    /// default) generates no client and sets no variable. CLI/daemon-native
    /// for now — nothing platform-side consumes it, so it stays out of the
    /// proto.
    pub gateways: Vec<String>,
    /// Per-gateway GraphQL query file patterns declared in `gateways` entries,
    /// keyed by gateway name.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub gateway_graphql: std::collections::BTreeMap<String, super::GatewayGraphQl>,
    /// Its `tags`: the key/value classification policies read.
    #[serde(skip_serializing_if = "super::Tags::is_empty")]
    pub tags: super::Tags,
    /// The id of the innermost domain whose directory holds its root
    /// directory, that directory included. Computed during metadata assembly,
    /// as a service's is: `None` until then, and for one in no domain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

/// A service's `frontend` section: the declaration that the service hosts a
/// frontend, granting it the frontend delivery features. The shared frontend
/// feature config (domains, image optimization, …) lands here when the
/// platform consumes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct ServiceFrontend {
    /// The gateways the hosted frontend consumes, sorted (see
    /// [`Frontend::gateways`]).
    #[serde(default)]
    pub gateways: Vec<String>,
    /// Per-gateway GraphQL query file patterns declared in `frontend.gateways`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub gateway_graphql: std::collections::BTreeMap<String, super::GatewayGraphQl>,
}

/// How a static frontend's files are served: its `not_found`,
/// `trailing_slash`, `redirects`, `rewrites`, `headers`,
/// `content_security_policy` and `files`. Checked by the parser; applied by
/// whatever serves the built files.
///
/// Order a request is answered in: `redirects`, then files (with clean-URL
/// resolution, [`TrailingSlash`]), then `rewrites`, then `not_found`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Serving {
    /// What a path no redirect, file or rewrite answers gets. `None`: the
    /// output's top-level `404.html` with status 404 if there is one, else
    /// `index.html` with status 200 and the derived exclusions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_found: Option<NotFound>,
    pub trailing_slash: TrailingSlash,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redirects: Vec<Redirect>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rewrites: Vec<Rewrite>,
    /// Added to every response: files, fallbacks, 404s and redirects. Names
    /// as written, unique case-insensitively.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_security_policy: Option<ContentSecurityPolicy>,
    /// Per-file rules, in order: every one whose `match` matches the file
    /// served applies, a later one's header replacing an earlier one's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileRule>,
}

impl Serving {
    /// Whether nothing is configured.
    pub fn is_default(&self) -> bool {
        *self == Serving::default()
    }
}

/// A frontend's `not_found`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct NotFound {
    /// A file of the output, without a leading `/`, that doesn't leave it.
    pub file: String,
    /// 200 for a single-page app's routes; 404 or 410 for a not-found page.
    pub status: u16,
    /// Paths that get a plain 404 instead of `file`: literal paths, or
    /// prefixes ending in `/**`. `None`: every top-level directory of the
    /// output with no `.html` file in it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<String>>,
}

/// How a frontend's page URLs end.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, salsa::Update)]
#[serde(rename_all = "lowercase")]
pub enum TrailingSlash {
    /// As the files are laid out (`about.html` at `/about`,
    /// `about/index.html` at `/about/`), the other form redirected with a 308.
    #[default]
    Auto,
    /// Every page URL ends in `/`.
    Always,
    /// None does but `/`.
    Never,
}

/// One of a frontend's `redirects`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Redirect {
    /// A `matchit` template: literal segments, `{name}`, a final `{*name}`.
    pub src: String,
    /// A path or an absolute URL, which may use `src`'s parameters and the
    /// named groups of `when`'s `matches`. The query string is kept unless it
    /// has its own.
    pub dst: String,
    /// 301, 302, 307 or 308.
    pub status: u16,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub when: Vec<Condition>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unless: Vec<Condition>,
}

/// One of a frontend's `rewrites`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Rewrite {
    /// A `matchit` template, as a redirect's.
    pub src: String,
    pub dst: RewriteDst,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub when: Vec<Condition>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unless: Vec<Condition>,
}

/// Where a rewrite sends a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum RewriteDst {
    /// A file of the output, `/`-rooted, which may use `src`'s parameters.
    File(String),
    /// One of the frontend's `gateways`, proxied to in each environment, at
    /// `path` (a template using `src`'s parameters), else the request's own.
    Gateway {
        gateway: String,
        path: Option<String>,
    },
}

/// A condition of a redirect or rewrite on the request: a header, cookie or
/// query parameter, present, equal to `value`, or matching `matches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Condition {
    pub on: ConditionOn,
    /// The header's, cookie's or query parameter's name.
    pub name: String,
    pub test: ConditionTest,
}

/// What a [`Condition`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, salsa::Update)]
#[serde(rename_all = "lowercase")]
pub enum ConditionOn {
    Header,
    Cookie,
    Query,
}

/// What a [`Condition`] checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum ConditionTest {
    Present,
    Value(String),
    /// An RE2-syntax regular expression matched against the whole value;
    /// its named groups usable in `dst`.
    Matches(String),
}

/// A frontend's `content_security_policy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ContentSecurityPolicy {
    /// Directive → sources, keywords quoted (`'self'`). `encore://gateways`
    /// stands for the origins of every gateway in the frontend's
    /// `gateways`, `encore://gateways/<name>` for one's, in each
    /// environment.
    pub directives: BTreeMap<String, Vec<String>>,
    /// Sent as `Content-Security-Policy-Report-Only`. Always so under
    /// `encore run`.
    pub report_only: bool,
}

/// One of a frontend's `files` rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct FileRule {
    /// A glob over a file's `/`-rooted path in the output: `*` within one
    /// segment, `**` only as a whole segment.
    pub r#match: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Overrides content-hash detection for the files it matches: whether
    /// they are cached as immutable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hashed: Option<bool>,
}
