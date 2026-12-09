//! What a Middleware declares it wants: its [`Interest`].
//!
//! These are the declarations as a gateway program states them, once, at
//! startup. They cross the FFI as JSON, so the types here *are* that format:
//! each is (de)serialized as its doc comment shows, with camelCase names, and
//! an unknown field is an error rather than ignored — a misspelt `"match"`
//! would otherwise widen a Middleware to every request.
//!
//! An Interest is only data. [`super::Chain::compile`] validates it (names,
//! paths, regexes) and compiles it into the predicates requests are matched
//! by.

use std::fmt;
use std::ops::{BitOr, BitOrAssign};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// One of the points in a request's life a Middleware can be called at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Hook {
    /// Before the request is forwarded; may answer it instead.
    Request,
    /// Each chunk of the request body, observed.
    RequestBody,
    /// The response's header, before it is written to the client; may edit
    /// its headers.
    Response,
    /// Each chunk of the response body, observed.
    ResponseBody,
    /// Once the request is done, off the request path.
    Complete,
}

impl Hook {
    pub const ALL: [Hook; 5] = [
        Hook::Request,
        Hook::RequestBody,
        Hook::Response,
        Hook::ResponseBody,
        Hook::Complete,
    ];

    /// The hook's name, as the JSON spells it.
    pub fn name(self) -> &'static str {
        match self {
            Hook::Request => "request",
            Hook::RequestBody => "requestBody",
            Hook::Response => "response",
            Hook::ResponseBody => "responseBody",
            Hook::Complete => "complete",
        }
    }
}

/// A set of [`Hook`]s.
///
/// In JSON, a list of hook names: `["request", "complete"]`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Hooks(u8);

impl Hooks {
    pub const NONE: Hooks = Hooks(0);
    pub const REQUEST: Hooks = Hooks(1);
    pub const REQUEST_BODY: Hooks = Hooks(1 << 1);
    pub const RESPONSE: Hooks = Hooks(1 << 2);
    pub const RESPONSE_BODY: Hooks = Hooks(1 << 3);
    pub const COMPLETE: Hooks = Hooks(1 << 4);
    pub const ALL: Hooks = Hooks(0b1_1111);

    /// Whether every hook in `other` is in `self`.
    pub const fn contains(self, other: Hooks) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn union(self, other: Hooks) -> Hooks {
        Hooks(self.0 | other.0)
    }

    /// The hooks in `self` that are not in `other`.
    pub const fn difference(self, other: Hooks) -> Hooks {
        Hooks(self.0 & !other.0)
    }

    pub fn iter(self) -> impl Iterator<Item = Hook> {
        Hook::ALL
            .into_iter()
            .filter(move |h| self.contains((*h).into()))
    }
}

impl From<Hook> for Hooks {
    fn from(hook: Hook) -> Self {
        match hook {
            Hook::Request => Hooks::REQUEST,
            Hook::RequestBody => Hooks::REQUEST_BODY,
            Hook::Response => Hooks::RESPONSE,
            Hook::ResponseBody => Hooks::RESPONSE_BODY,
            Hook::Complete => Hooks::COMPLETE,
        }
    }
}

impl FromIterator<Hook> for Hooks {
    fn from_iter<I: IntoIterator<Item = Hook>>(iter: I) -> Self {
        iter.into_iter()
            .fold(Hooks::NONE, |hooks, hook| hooks | hook.into())
    }
}

impl BitOr for Hooks {
    type Output = Hooks;

    fn bitor(self, other: Hooks) -> Hooks {
        self.union(other)
    }
}

impl BitOrAssign for Hooks {
    fn bitor_assign(&mut self, other: Hooks) {
        *self = self.union(other);
    }
}

impl fmt::Debug for Hooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter().map(Hook::name)).finish()
    }
}

impl Serialize for Hooks {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl<'de> Deserialize<'de> for Hooks {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Vec::<Hook>::deserialize(deserializer)?
            .into_iter()
            .collect())
    }
}

/// What a Middleware declares it wants.
///
/// ```json
/// {
///   "hooks": ["request", "complete"],
///   "match": {"all": [{"service": ["users"]}, {"header": {"name": "authorization", "cond": {"present": true}}}]},
///   "reads": {"headers": ["authorization"], "cookies": ["session"]}
/// }
/// ```
///
/// `match` absent (or `null`) matches every request; `reads` absent reads
/// nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Interest {
    /// The hooks it is called at. Hooks not here are never called.
    pub hooks: Hooks,
    /// The requests it is called for: every request when `None`.
    #[serde(rename = "match", default, skip_serializing_if = "Option::is_none")]
    pub matches: Option<Match>,
    /// The parts of a request, and of its response, it is shown.
    #[serde(default)]
    pub reads: Reads,
}

/// A boolean expression over a routed request.
///
/// In JSON, an object with one key naming the variant:
///
/// - `{"all": [m, …]}`: every one matches; an empty list matches everything.
/// - `{"anyOf": [m, …]}`: at least one matches; an empty list matches nothing.
/// - `{"not": m}`
/// - `{"service": ["users", …]}`: the request is for one of the services.
/// - `{"route": {"method": "GET", "template": "/users/{id}"}}`: the request
///   matched the route with this template, answering this method when one is
///   given. Parameter names do not matter, as they do not to the router:
///   `/users/{userId}` names the same path.
/// - `{"method": ["GET", …]}`
/// - `{"path": p}`: see [`PathMatch`].
/// - `{"header": {"name": "authorization", "cond": c}}`, likewise `query`
///   and `cookie`: see [`Cond`].
///
/// A method of `GET`, in `route` or `method`, also matches `HEAD` on a route
/// that answers `GET`, where services answer `HEAD` with the `GET` handler.
/// The Middleware still sees the method as sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum Match {
    All(Vec<Match>),
    AnyOf(Vec<Match>),
    Not(Box<Match>),
    Service(Vec<String>),
    Route(RouteMatch),
    Method(Vec<String>),
    Path(PathMatch),
    Header(FieldMatch),
    Query(FieldMatch),
    Cookie(FieldMatch),
}

/// A route of the gateway, by template, and optionally one of its methods.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RouteMatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub template: String,
}

/// A condition on a request's path, with its segments percent-decoded, as
/// the router matches it and services read it: `/a%3Ab` is `/a:b`. Write
/// the pattern decoded too. An encoded slash never reaches it: the gateway
/// refuses or normalizes it first according to its `paths` policy (ADR 0009).
///
/// A trailing slash is ignored on both sides, as the router ignores it: a
/// request for `/admin/` reaches the route `/admin` does, so a match for one
/// must not miss the other.
///
/// - `{"exact": "/healthz"}`
/// - `{"prefix": "/admin"}`, by segment: `/admin` and `/admin/users`, not
///   `/administrators`.
/// - `{"glob": "/users/*/posts/**"}`: `*` is one segment, `**` any number of
///   them, none included. A wildcard is a whole segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum PathMatch {
    Exact(String),
    Prefix(String),
    Glob(String),
}

/// A condition on a header, query parameter or cookie, by name.
///
/// Header names are case-insensitive; query parameter and cookie names are
/// not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FieldMatch {
    pub name: String,
    pub cond: Cond,
}

/// What a header, query parameter or cookie must be.
///
/// A field may appear more than once; every condition but `absent` holds
/// when any of its values satisfies it. Query values are percent-decoded
/// before they are compared; header and cookie values are compared as sent.
///
/// - `{"present": true}`, `{"absent": true}`
/// - `{"equals": "v"}`
/// - `{"prefix": "Bearer "}`
/// - `{"oneOf": ["a", "b"]}`
/// - `{"regex": "v[0-9]+"}`: RE2 syntax, matching the *whole* value. It is
///   compiled at registration, which fails on an invalid one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CondJson", into = "CondJson")]
pub enum Cond {
    Present,
    Absent,
    Equals(String),
    Prefix(String),
    OneOf(Vec<String>),
    Regex(String),
}

/// [`Cond`] as JSON spells it, where `present` and `absent` carry a `true`
/// so every condition is an object of one key.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum CondJson {
    Present(bool),
    Absent(bool),
    Equals(String),
    Prefix(String),
    OneOf(Vec<String>),
    Regex(String),
}

impl TryFrom<CondJson> for Cond {
    type Error = String;

    fn try_from(json: CondJson) -> Result<Self, Self::Error> {
        Ok(match json {
            CondJson::Present(true) => Cond::Present,
            CondJson::Absent(true) => Cond::Absent,
            // `{"present": false}` reads as `absent`, and would be one more
            // way to say it; refused, so there is one.
            CondJson::Present(false) => return Err("use {\"absent\": true}".to_string()),
            CondJson::Absent(false) => return Err("use {\"present\": true}".to_string()),
            CondJson::Equals(v) => Cond::Equals(v),
            CondJson::Prefix(v) => Cond::Prefix(v),
            CondJson::OneOf(v) => Cond::OneOf(v),
            CondJson::Regex(v) => Cond::Regex(v),
        })
    }
}

impl From<Cond> for CondJson {
    fn from(cond: Cond) -> Self {
        match cond {
            Cond::Present => CondJson::Present(true),
            Cond::Absent => CondJson::Absent(true),
            Cond::Equals(v) => CondJson::Equals(v),
            Cond::Prefix(v) => CondJson::Prefix(v),
            Cond::OneOf(v) => CondJson::OneOf(v),
            Cond::Regex(v) => CondJson::Regex(v),
        }
    }
}

/// The parts of a request, and of its response, a Middleware is shown: its
/// Declared Reads. Nothing else of a request's headers, query or cookies
/// reaches it.
///
/// The same shape as the request parameters of meta v2's `EncoreAuthHandler`,
/// so a v1 auth handler's parameters are a Middleware's reads.
///
/// ```json
/// {"headers": ["authorization"], "query": ["*"], "cookies": [], "responseHeaders": []}
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Reads {
    #[serde(default)]
    pub headers: ReadSet,
    #[serde(default)]
    pub query: ReadSet,
    #[serde(default)]
    pub cookies: ReadSet,
    #[serde(default)]
    pub response_headers: ReadSet,
}

/// Names read, or all of them.
///
/// In JSON, a list of names, or `["*"]` for all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Vec<String>", into = "Vec<String>")]
pub enum ReadSet {
    Names(Vec<String>),
    All,
}

impl ReadSet {
    /// The wildcard that reads every name.
    pub const ALL: &'static str = "*";

    /// Whether nothing is read.
    pub fn is_empty(&self) -> bool {
        matches!(self, ReadSet::Names(names) if names.is_empty())
    }
}

impl Default for ReadSet {
    fn default() -> Self {
        ReadSet::Names(Vec::new())
    }
}

impl From<Vec<String>> for ReadSet {
    fn from(names: Vec<String>) -> Self {
        if names.iter().any(|n| n == ReadSet::ALL) {
            ReadSet::All
        } else {
            ReadSet::Names(names)
        }
    }
}

impl From<ReadSet> for Vec<String> {
    fn from(set: ReadSet) -> Self {
        match set {
            ReadSet::Names(names) => names,
            ReadSet::All => vec![ReadSet::ALL.to_string()],
        }
    }
}
