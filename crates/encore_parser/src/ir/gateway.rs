//! Gateway definitions: the stock gateways `encore.gateway.json` files
//! declare, and the gateways Services host.
//!
//! A **Gateway** is a named exposure surface: the edge an endpoint is reachable
//! through, and the CORS policy applied there.
//!
//! Gateways are *referenced* by name from a service's `api.expose` rules and
//! a frontend's `gateways` list, and declared in one of two ways, its
//! **host** (ADR 0008):
//!
//! - **stock**: an `encore.gateway.json` file, the whole of which *is* the
//!   gateway. It carries no code: Encore's own pre-compiled pingora gateway
//!   (the `encore_gateway` crate) serves it, so there is no `lang`, no build or
//!   run strategy, and no middleware. Its [`root_dir`](Gateway::root_dir)
//!   holds nothing, and is infra-free (`ENC0027`).
//! - **service**: a Service declares that it hosts a gateway with a `gateway`
//!   section in its `encore.service.json` ([`ServiceGateway`]). Middleware —
//!   user code at the edge — needs what any backend code needs, so a gateway
//!   with code is a Service, with the Service's name, root, language,
//!   strategies and infrastructure.
//!
//! Unlike service-hosted frontends, which appear only on their
//! [`Service`](super::Service), a service-hosted gateway is also listed as a
//! [`Gateway`] wherever the app's gateways are (see
//! [`Service::hosted_gateway`](super::Service::hosted_gateway)): everything
//! that routes, exposes or generates clients treats the two hosts alike, and
//! only what runs the gateway tells them apart.

use serde::{Deserialize, Serialize};

pub use encore_runtimecfg::csrf::{Csrf, CsrfSettings};

/// A gateway the app declares: a stock one from an `encore.gateway.json`
/// file, or one a Service hosts.
///
/// Span-free, like [`Service`](super::Service): its identity is its `name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Gateway {
    pub name: String,
    /// The CORS policy for this gateway's origin, or that its CORS handling
    /// is off. `None` means the config declared none, which allows any
    /// origin without credentials and none with them; local runs substitute
    /// a permissive policy of their own.
    pub cors: Option<Cors>,
    /// How the gateway handles non-canonical public request paths (gateway ADR
    /// 0009). `None` means the defaults (`reject` for both).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<GatewayPaths>,
    /// Its check of where a browser's unsafe request comes from (gateway ADR
    /// 0010), or that it is off. `None` means the default: on, trusting only
    /// what its CORS policy allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csrf: Option<Csrf>,
    /// The gateway's root directory: the directory containing its
    /// `encore.gateway.json`, or its hosting Service's root.
    pub root_dir: String,
    /// What serves the gateway.
    pub host: GatewayHost,
    /// The routes it declares itself, in its `expose` (parser ADR 0020):
    /// merged with the rules naming it in services' `api.expose`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub expose: Vec<GatewayExpose>,
    /// The frontends, by name, that list it in their `gateways`: a static
    /// frontend's, or a Service's that hosts one. Unless its CORS is off,
    /// their every origin is allowed with credentials, besides those its
    /// policy lists (parser ADR 0020). Computed during metadata assembly, which knows
    /// the app's frontends: empty until then. Sorted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub frontends: Vec<String>,
    /// Its `tags`. A gateway a Service hosts has the Service's: it is the
    /// Service.
    #[serde(skip_serializing_if = "super::Tags::is_empty")]
    pub tags: super::Tags,
    /// The id of the innermost domain whose directory holds its root
    /// directory, that directory included. Computed during metadata assembly,
    /// as a service's is: `None` until then, and for one in no domain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

/// What serves a [`Gateway`]: Encore's own gateway, or a Service with code at
/// the edge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
#[serde(rename_all = "lowercase")]
pub enum GatewayHost {
    /// Encore's pre-compiled gateway, with no code of the app's. Declared by
    /// an `encore.gateway.json` file.
    Stock,
    /// The named Service hosts the gateway, declared by the `gateway` section
    /// of its `encore.service.json`. The gateway takes the Service's name.
    Service(String),
}

/// A service's `gateway` section: the declaration that the service hosts a
/// gateway. It takes what `encore.gateway.json` takes, minus `name`: the
/// gateway is named after its Service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct ServiceGateway {
    /// The CORS policy for this gateway's origin (see [`Gateway::cors`]).
    #[serde(default)]
    pub cors: Option<Cors>,
    /// How the gateway handles non-canonical public request paths (see
    /// [`Gateway::paths`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<GatewayPaths>,
    /// Its CSRF check (see [`Gateway::csrf`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csrf: Option<Csrf>,
    /// The routes it declares itself (see [`Gateway::expose`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expose: Vec<GatewayExpose>,
}

impl Gateway {
    /// The CORS policy it declares, if it declares one: none for a gateway
    /// that declares none, or whose CORS is off.
    pub fn cors_policy(&self) -> Option<&GatewayCors> {
        self.cors.as_ref().and_then(Cors::policy)
    }

    /// Whether its CORS handling is off (`"cors": false`).
    pub fn cors_off(&self) -> bool {
        matches!(self.cors, Some(Cors::Off))
    }

    /// How it handles non-canonical public request paths, with defaults applied.
    pub fn paths_policy(&self) -> GatewayPaths {
        self.paths.unwrap_or_default()
    }
}

/// How a gateway handles a non-canonical path construct (gateway ADR 0009).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update,
)]
#[serde(rename_all = "snake_case")]
pub enum PathAction {
    /// Refuse the request with `400 invalid_argument`.
    #[default]
    Reject,
    /// Rewrite to the canonical form before routing, Middleware, and forwarding.
    Normalize,
}

/// A gateway's `paths` configuration (gateway ADR 0009).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update,
)]
#[serde(default, deny_unknown_fields)]
pub struct GatewayPaths {
    /// How `%2F` / `%2f` is handled. Defaults to `reject`.
    pub encoded_slashes: PathAction,
    /// How consecutive slashes (`//`) are handled. Defaults to `reject`.
    pub duplicate_slashes: PathAction,
}

/// A gateway's `cors`: a policy, or `false`, which turns the gateway's CORS
/// handling off (parser ADR 0020). Then a preflight is routed to the service
/// like any request, Middleware included, and the gateway adds no CORS header
/// to a response: the service, or the framework it runs, answers CORS itself.
///
/// `true` is refused rather than meaning the default policy: a gateway's CORS
/// is on unless turned off, so `true` would say nothing, and could be read as
/// allowing more than the default does. Leave `cors` out, or give `{}`, for
/// the default.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub enum Cors {
    /// `"cors": false`.
    Off,
    /// A policy.
    On(GatewayCors),
}

impl Cors {
    /// The policy, unless CORS is off.
    pub fn policy(&self) -> Option<&GatewayCors> {
        match self {
            Cors::Off => None,
            Cors::On(policy) => Some(policy),
        }
    }
}

impl Serialize for Cors {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Cors::Off => serializer.serialize_bool(false),
            Cors::On(policy) => policy.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Cors {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Cors;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a CORS policy object, or false to turn the gateway's CORS off")
            }

            fn visit_bool<E: serde::de::Error>(self, on: bool) -> Result<Cors, E> {
                match on {
                    false => Ok(Cors::Off),
                    true => Err(E::custom(
                        "\"cors\": true is not a policy: a gateway's CORS is on unless turned \
                         off, so leave `cors` out, or give {}, for the default policy, or \
                         false to turn it off",
                    )),
                }
            }

            // Through the policy's own deserializer, so its errors (an
            // unknown key, a misspelled one) are worded as they were.
            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Cors, A::Error> {
                GatewayCors::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(Cors::On)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// A gateway's CORS policy.
///
/// Mirrors meta v2's `GatewayCORS`. Its `static_allowed_headers` /
/// `static_exposed_headers` are not authored: with [`auto_allow_headers`]
/// and [`auto_expose_headers`] on, they are *computed* from the endpoints
/// exposed on the gateway.
///
/// [`auto_allow_headers`]: Self::auto_allow_headers
/// [`auto_expose_headers`]: Self::auto_expose_headers
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct GatewayCors {
    /// Headers allowed beyond the set Encore always permits. `["*"]` allows any.
    #[serde(default)]
    pub allow_headers: Vec<String>,
    /// Headers exposed to the browser beyond the set Encore always exposes.
    #[serde(default)]
    pub expose_headers: Vec<String>,
    /// Whether the request headers of the endpoints exposed on the gateway
    /// are allowed too, as Encore v1 always allowed them. On unless turned off.
    #[serde(default = "on")]
    pub auto_allow_headers: bool,
    /// Whether the response headers of the endpoints exposed on the gateway
    /// are exposed too, as Encore v1 always exposed them. On unless turned
    /// off.
    #[serde(default = "on")]
    pub auto_expose_headers: bool,
    /// Origins allowed for requests *without* credentials. Entries may contain
    /// a single `*` wildcard (`https://*.example.com`); a bare `"*"` allows any.
    /// Any origin unless given, as on Encore Cloud. An empty list is refused
    /// (see [`listed_origins`]).
    #[serde(default, deserialize_with = "listed_origins")]
    pub allow_origins_without_credentials: Option<Vec<String>>,
    /// Origins allowed for requests *with* credentials (a cookie or an
    /// `Authorization` header). Kept separate from the list above because
    /// echoing an arbitrary origin back on a credentialed request is what makes
    /// CORS unsafe: entries may contain a single `*` wildcard
    /// (`https://*.example.com`), but none may be `"*"`, and there is no
    /// allowing every origin (see [`credentialed_origins`]).
    #[serde(default, deserialize_with = "credentialed_origins")]
    pub allow_origins_with_credentials: Vec<String>,
    /// What `allow_frontends` once said, refused: a frontend's origins are
    /// allowed by its listing the gateway in its `gateways` (parser ADR
    /// 0020). Never set.
    #[serde(
        default,
        rename = "allow_frontends",
        deserialize_with = "refused_allow_frontends",
        skip_serializing
    )]
    #[doc(hidden)]
    pub allow_frontends_refused: (),
    /// What applies only to local runs, as `encore run` serves the gateway.
    /// Never read elsewhere: a deployed or self-hosted gateway is served by
    /// the policy above alone.
    #[serde(default)]
    pub local: Option<LocalCors>,
}

impl Default for GatewayCors {
    fn default() -> Self {
        GatewayCors {
            allow_headers: Vec::new(),
            expose_headers: Vec::new(),
            auto_allow_headers: true,
            auto_expose_headers: true,
            allow_origins_without_credentials: None,
            allow_origins_with_credentials: Vec::new(),
            allow_frontends_refused: (),
            local: None,
        }
    }
}

fn on() -> bool {
    true
}

/// Refuses `allow_frontends`, saying what replaced it.
fn refused_allow_frontends<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<(), D::Error> {
    use serde::de::Error;
    serde::de::IgnoredAny::deserialize(deserializer)?;
    Err(D::Error::custom(
        "`allow_frontends` is no longer supported: a frontend's origins are allowed with \
         credentials when it lists the gateway in its `gateways`, so remove it, and add the \
         gateway to each frontend's `gateways`",
    ))
}

/// Origins allowed without credentials, refused when none are listed: a
/// deployed gateway's metadata has no way to tell an empty list from none
/// given, which allows any origin, so an empty one would deny every origin
/// locally and allow every one deployed.
fn listed_origins<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    use serde::de::Error;
    match Option::<Vec<String>>::deserialize(deserializer)? {
        Some(origins) if origins.is_empty() => Err(D::Error::custom(
            "allow_origins_without_credentials lists no origin: list the ones allowed, \
             or leave it out to allow any",
        )),
        origins => Ok(origins),
    }
}

/// Origins allowed with credentials: a list, none of which is `"*"`.
/// `{"unsafe": "*"}`, which once allowed every origin, is refused, saying what
/// to write instead (parser ADR 0020).
fn credentialed_origins<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    use serde::de::Error;
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Origins(Vec<String>),
        Other(serde_json::Value),
    }
    const LIST: &str = "list the origins allowed with credentials; the app's frontends that \
                        list the gateway in their `gateways` are allowed theirs besides";
    match Raw::deserialize(deserializer)? {
        Raw::Origins(origins) if origins.iter().any(|o| o == "*") => {
            Err(D::Error::custom(format!(
                "\"*\" can't allow every origin with credentials: whatever site a user \
                 visits could then make requests with their cookies and read the answers; {LIST}"
            )))
        }
        Raw::Origins(origins) => Ok(origins),
        Raw::Other(value) if value.get("unsafe").is_some() => Err(D::Error::custom(format!(
            "{{\"unsafe\": \"*\"}} is no longer supported: credentials are allowed only from \
             origins the policy names; {LIST}"
        ))),
        Raw::Other(_) => Err(D::Error::custom(format!(
            "expected a list of origins; {LIST}"
        ))),
    }
}

/// A gateway's CORS policy where it applies only to local runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct LocalCors {
    /// The origins allowed without credentials locally, in place of the
    /// gateway's own.
    #[serde(default, deserialize_with = "listed_origins")]
    pub allow_origins_without_credentials: Option<Vec<String>>,
    /// The origins allowed with credentials locally, in place of the
    /// gateway's own. The run's own origins (loopback, and the interface it
    /// listens on), and those of the frontends listing the gateway, are
    /// allowed besides, whatever this says.
    #[serde(default, deserialize_with = "local_credentialed_origins")]
    pub allow_origins_with_credentials: Option<Vec<String>>,
    /// Whether a page on a public origin may make requests to the gateway,
    /// on this machine's private network (Chrome's Private Network Access).
    /// Off unless turned on, and only ever locally.
    #[serde(default)]
    pub allow_private_network_access: bool,
}

/// [`credentialed_origins`], for a key that may be left out.
fn local_credentialed_origins<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    credentialed_origins(deserializer).map(Some)
}

/// One route of a gateway's (parser ADR 0020): what requests it takes, and
/// where on the service it sends them. Templates are `matchit`'s: literal
/// segments, `{name}` for one segment, and a final `{*name}` for the rest.
/// Every method is routed, except on the route a Go framework endpoint's
/// `expose=` makes ([`GatewayRoute::methods`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum ExposeRoute {
    /// `path`: requests matching it go to the service at the same path.
    Path(String),
    /// `src` and `dst`: requests matching `src` go to the service at `dst`,
    /// built from the parameters `src` binds.
    Rewrite { src: String, dst: String },
    /// `grpc`: fully-qualified gRPC services or methods the service's `grpc`
    /// specs serve, each method at its own path.
    Grpc(Vec<String>),
}

/// An expose rule in a service's `api.expose`: one of its routes on the
/// gateway it names.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct ServiceExpose {
    pub gateway: String,
    pub route: ExposeRoute,
}

/// An expose rule in a gateway's own `expose`: a route to the service it
/// names.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct GatewayExpose {
    pub service: String,
    pub route: ExposeRoute,
}

impl<'de> Deserialize<'de> for GatewayExpose {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let value = serde_json::Value::deserialize(deserializer)?;
        let (service, route) =
            crate::expose::parse_rule(value, "service").map_err(D::Error::custom)?;
        Ok(GatewayExpose { service, route })
    }
}

/// A route of a gateway, resolved from the expose rules naming it: a `grpc`
/// rule's methods each one, a `path` rule its own `src` and `dst`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, salsa::Update)]
pub struct GatewayRoute {
    pub gateway: String,
    /// The service it sends requests to.
    pub service: String,
    /// The template requests to the gateway match.
    pub src: String,
    /// The template of the path the service is sent, filled from the
    /// parameters `src` binds. Equal to `src` for a route that doesn't
    /// rewrite.
    pub dst: String,
    /// The methods it takes, uppercase and sorted; empty for every method.
    /// Only routes from a Go framework endpoint's `expose=` list them, so
    /// the endpoint's other methods at its path stay private.
    pub methods: Vec<String>,
}
