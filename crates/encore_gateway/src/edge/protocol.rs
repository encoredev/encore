//! What a hop's span reads of a request's protocol beyond what it records
//! of any HTTP request: whether it is a gRPC call or a GraphQL request, told
//! from the request and its response as they pass, whatever endpoint it is
//! for.
//!
//! A request is a gRPC call when its content type is gRPC's
//! (`application/grpc`, `application/grpc+proto`, …, gRPC-Web's too). Its
//! span has `encore.request.protocol` `grpc` and, once it ends,
//! `encore.grpc.status_code`: the response's `grpc-status` trailer, else
//! its header, which a trailers-only response sends; none when the call
//! ended without one.
//!
//! A request is a GraphQL request when it sends a GraphQL document: the
//! `query` parameter of a GET, an `application/graphql` body, or the `query`
//! string of a JSON body's top-level object, a document being text whose
//! first token starts a definition (`{`, `query`, `mutation`,
//! `subscription`, `fragment`). One that accepts, or whose response has,
//! the GraphQL response media type (`application/graphql-response+json`)
//! is one too. Its span has `encore.request.protocol` `graphql` and, where
//! the hop may record its values (not a Sensitive Endpoint's, nor a request
//! relayed to another container), the operation it ran and the errors its
//! response lists. The operation `operationName` names is the one run, else
//! the document's only one; a shorthand `{ … }` is a query. Its type is
//! `encore.graphql.operation.type` and its name
//! `encore.graphql.operation.name`. The errors are the elements of the
//! response's top-level JSON `errors`, 0 without one, as
//! `encore.graphql.error_count`.
//!
//! Bodies are read as they pass, a chunk at a time, as [`super::capture`]
//! reads them, whatever their size: a JSON body by a scanner that keeps its
//! depth and which top-level member it is in ([`Json`]), a document by a
//! lexer that keeps which definition it is in ([`Document`]). Neither holds
//! the body: only a name being read, up to [`MAX_NAME`], and up to
//! [`MAX_OPERATIONS`] of a document's operations. A compressed body, a
//! batch (a JSON array), and a stream's events are not read, and leave what
//! they would have said unset. The bytes sent on are never held or touched.

use encore_telemetry::opentelemetry::KeyValue;
use encore_telemetry::semconv::attr;
use encore_telemetry::semconv::value::{encore_graphql_operation_type, encore_request_protocol};
use http::{HeaderMap, Method, header};
use pingora::http::RequestHeader;

/// The media type of a GraphQL response (GraphQL over HTTP).
const GRAPHQL_RESPONSE: &str = "application/graphql-response+json";

/// The most of a document's operations kept.
pub const MAX_OPERATIONS: usize = 64;

/// The longest name kept: an operation's, its `operationName`, a key.
pub const MAX_NAME: usize = 256;

/// What a span reads of its request's protocol.
#[derive(Debug)]
pub enum Tap {
    Grpc {
        /// The status the call ended with, once known.
        status: Option<i64>,
    },
    /// Any other request: a GraphQL request when what it sends or gets back
    /// says so.
    Http(Box<Http>),
}

/// What a span reads of a request that is not a gRPC call.
#[derive(Debug)]
pub struct Http {
    /// Whether the operation and errors of a GraphQL request are recorded.
    record: bool,
    /// Whether its headers, or its response's, say it is GraphQL.
    said: bool,
    /// A GET's `query` parameter's document, and its `operationName`.
    query: Option<(Document, Option<String>)>,
    /// Its body's reader; `None` when it is not read.
    body: Option<Body>,
    /// Its response's body's reader; `None` when it is not read.
    response: Option<Json>,
}

/// How a request's body is read.
#[derive(Debug)]
enum Body {
    /// As a document (`application/graphql`).
    Document(Document),
    /// As JSON, `{"query": …, "operationName": …}`.
    Json(Json),
}

/// The GraphQL operation a request ran, as far as its document says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Operation {
    /// `query`, `mutation` or `subscription`; `None` when the document did
    /// not say.
    pub kind: Option<&'static str>,
    /// Its name; `None` for an anonymous one.
    pub name: Option<String>,
}

impl Tap {
    /// The tap of `req`, recording a GraphQL request's operation and errors
    /// only when `record`.
    pub fn new(req: &RequestHeader, record: bool) -> Self {
        if is_grpc(&req.headers) {
            return Tap::Grpc { status: None };
        }
        let get = req.method == Method::GET;
        let query = req.uri.query().filter(|_| get).and_then(document_of_query);
        let body = if get || encoded(&req.headers) {
            None
        } else {
            match content_type(&req.headers).as_deref() {
                Some("application/graphql") => Some(Body::Document(Document::default())),
                Some(ct) if ct == "application/json" || ct.ends_with("+json") => {
                    Some(Body::Json(Json::default()))
                }
                None => Some(Body::Json(Json::default())),
                Some(_) => None,
            }
        };
        Tap::Http(Box::new(Http {
            record,
            said: accepts_graphql_response(&req.headers),
            query,
            body,
            response: None,
        }))
    }

    /// Reads `chunk`, the next of the request's body.
    pub fn request_body(&mut self, chunk: &[u8]) {
        let Tap::Http(h) = self else { return };
        match &mut h.body {
            Some(Body::Document(doc)) => doc.read(chunk),
            Some(Body::Json(json)) => json.read(chunk),
            None => {}
        }
    }

    /// Reads the headers of the response, before its body: its errors are
    /// read when the request is a GraphQL one, as far as it said.
    pub fn response_start(&mut self, headers: &HeaderMap) {
        let Tap::Http(h) = self else { return };
        let media = content_type(headers);
        if media.as_deref() == Some(GRAPHQL_RESPONSE) {
            h.said = true;
        }
        if !h.record || encoded(headers) || !(h.said || h.document().is_some()) {
            return;
        }
        let json = match media.as_deref() {
            None => true,
            Some(ct) => ct == "application/json" || ct.ends_with("+json"),
        };
        if json {
            h.response = Some(Json::default());
        }
    }

    /// Reads `chunk`, the next of the response's body.
    pub fn response_body(&mut self, chunk: &[u8]) {
        if let Tap::Http(h) = self
            && let Some(json) = &mut h.response
        {
            json.read(chunk);
        }
    }

    /// Reads the response's trailers.
    pub fn response_trailers(&mut self, trailers: &HeaderMap) {
        if let Tap::Grpc { status } = self
            && let Some(code) = grpc_status(trailers)
        {
            *status = Some(code);
        }
    }

    /// Reads the headers of the response sent: a trailers-only gRPC
    /// response's status is among them.
    pub fn response_headers(&mut self, headers: &HeaderMap) {
        if let Tap::Grpc { status } = self
            && status.is_none()
        {
            *status = grpc_status(headers);
        }
    }

    /// The attributes the span ends with, and the gRPC status that fails
    /// it, if any. A request that is neither gRPC nor GraphQL has none.
    pub fn finish(self) -> (Vec<KeyValue>, Option<GrpcFailure>) {
        match self {
            Tap::Grpc { status } => {
                let mut attrs = vec![KeyValue::new(
                    attr::ENCORE_REQUEST_PROTOCOL,
                    encore_request_protocol::GRPC,
                )];
                let mut failure = None;
                if let Some(code) = status {
                    attrs.push(KeyValue::new(attr::ENCORE_GRPC_STATUS_CODE, code));
                    failure = server_error(code);
                }
                (attrs, failure)
            }
            Tap::Http(h) => {
                let operation = h.document().map(|(doc, name)| doc.select(name));
                if !h.said && operation.is_none() {
                    return (Vec::new(), None);
                }
                let mut attrs = vec![KeyValue::new(
                    attr::ENCORE_REQUEST_PROTOCOL,
                    encore_request_protocol::GRAPHQL,
                )];
                if !h.record {
                    return (attrs, None);
                }
                if let Some(op) = operation {
                    if let Some(kind) = op.kind {
                        attrs.push(KeyValue::new(attr::ENCORE_GRAPHQL_OPERATION_TYPE, kind));
                    }
                    if let Some(name) = op.name {
                        attrs.push(KeyValue::new(attr::ENCORE_GRAPHQL_OPERATION_NAME, name));
                    }
                }
                if let Some(count) = h.response.as_ref().and_then(Json::errors) {
                    attrs.push(KeyValue::new(attr::ENCORE_GRAPHQL_ERROR_COUNT, count));
                }
                (attrs, None)
            }
        }
    }
}

impl Http {
    /// The GraphQL document the request sent, and the `operationName` it
    /// sent with it; `None` when it sent none.
    fn document(&self) -> Option<(&Document, Option<&str>)> {
        let (doc, name) = match (&self.query, &self.body) {
            (Some((doc, name)), _) => (doc, name.as_deref()),
            (None, Some(Body::Document(doc))) => (doc, None),
            (None, Some(Body::Json(json))) => (json.query.as_ref()?, json.operation_name()),
            (None, None) => return None,
        };
        doc.is_graphql().then_some((doc, name))
    }
}

/// A gRPC status that fails the call's span: one of those the server, not
/// its client, is to blame for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrpcFailure(pub &'static str);

/// The name of `code` when it is a server error, as OpenTelemetry's RPC
/// conventions list them for a server's span.
fn server_error(code: i64) -> Option<GrpcFailure> {
    let name = match code {
        2 => "UNKNOWN",
        4 => "DEADLINE_EXCEEDED",
        12 => "UNIMPLEMENTED",
        13 => "INTERNAL",
        14 => "UNAVAILABLE",
        15 => "DATA_LOSS",
        _ => return None,
    };
    Some(GrpcFailure(name))
}

/// Whether `headers` say the body is gRPC frames.
fn is_grpc(headers: &HeaderMap) -> bool {
    content_type(headers).is_some_and(|ct| ct.starts_with("application/grpc"))
}

/// Whether `headers` accept a GraphQL response.
fn accepts_graphql_response(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|media| {
            let media = media.split(';').next().unwrap_or_default().trim();
            media.eq_ignore_ascii_case(GRAPHQL_RESPONSE)
        })
}

/// The `grpc-status` in `headers`, if a number.
fn grpc_status(headers: &HeaderMap) -> Option<i64> {
    headers
        .get("grpc-status")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// The media type `headers` give, lowercase, without its parameters.
fn content_type(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let media = value.split(';').next().unwrap_or_default().trim();
    Some(media.to_ascii_lowercase())
}

/// Whether `headers` say the body is encoded other than as sent.
fn encoded(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| !v.trim().eq_ignore_ascii_case("identity"))
}

/// The document a GET's `query` parameter holds, and its `operationName`.
fn document_of_query(query: &str) -> Option<(Document, Option<String>)> {
    let mut document = None;
    let mut name = None;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        match &*key {
            "query" => {
                let mut doc = Document::default();
                doc.read(value.as_bytes());
                document = Some(doc);
            }
            "operationName" if !value.is_empty() => name = Some(value.into_owned()),
            _ => {}
        }
    }
    Some((document?, name))
}

/// A GraphQL document's reader, fed its bytes as they come: it keeps the
/// operations it defines, not the document.
#[derive(Debug, Default)]
pub struct Document {
    lex: Lex,
    /// The name being read, up to [`MAX_NAME`] bytes and one more.
    name: Vec<u8>,
    at: At,
    ops: Vec<Operation>,
    /// Whether its first token starts a definition; `None` before one.
    starts: Option<bool>,
}

/// Where a document's lexer is.
#[derive(Debug, Default, Clone, Copy)]
enum Lex {
    /// Between tokens.
    #[default]
    Between,
    /// In a `#` comment, to the end of its line.
    Comment,
    /// In a name.
    Name,
    /// In a number, which a name may follow without a break, as in `1e5`.
    Number,
    /// After a `"`, or two: a string, an empty one, or a block string.
    Quotes(u8),
    /// In a quoted string, after a `\` when `escaped`.
    Str { escaped: bool },
    /// In a block string (`"""…"""`), after `quotes` of its `"` in a row,
    /// the next `escaped` of which, after a `\`, do not end it.
    Block { quotes: u8, escaped: u8 },
}

/// Which part of a definition a document's reader is in.
#[derive(Debug, Default)]
enum At {
    /// Between definitions.
    #[default]
    Top,
    /// A definition's header, up to its selection set: its name, variables
    /// (`parens` deep in them) and directives (a directive's name next when
    /// `directive`).
    Header {
        kind: Option<&'static str>,
        name: Option<String>,
        parens: u32,
        directive: bool,
    },
    /// A definition's selection set, this many `{` deep.
    Selection(u32),
}

impl Document {
    /// Reads `chunk`, the next of the document.
    pub fn read(&mut self, chunk: &[u8]) {
        for &b in chunk {
            self.byte(b);
        }
    }

    /// Whether it is a GraphQL document, as far as read: its first token
    /// starts a definition.
    pub fn is_graphql(&self) -> bool {
        self.starts == Some(true)
    }

    /// The operation of the document that `name` names, else its only one.
    /// Its name is `name` even where the document does not define it.
    pub fn select(&self, name: Option<&str>) -> Operation {
        let found = match name {
            Some(name) => self.ops.iter().find(|op| op.name.as_deref() == Some(name)),
            None if self.ops.len() == 1 => self.ops.first(),
            None => None,
        };
        match found {
            Some(op) => op.clone(),
            None => Operation {
                kind: None,
                name: name.map(str::to_string),
            },
        }
    }

    fn byte(&mut self, b: u8) {
        match self.lex {
            Lex::Between => self.between(b),
            Lex::Comment => {
                if matches!(b, b'\n' | b'\r') {
                    self.lex = Lex::Between;
                }
            }
            Lex::Name if is_name(b) => {
                if self.name.len() <= MAX_NAME {
                    self.name.push(b);
                }
            }
            Lex::Name => {
                self.lex = Lex::Between;
                self.name_read();
                self.between(b);
            }
            Lex::Number => {
                if !(is_name(b) || matches!(b, b'.' | b'+' | b'-')) {
                    self.lex = Lex::Between;
                    self.between(b);
                }
            }
            Lex::Quotes(1) if b == b'"' => self.lex = Lex::Quotes(2),
            Lex::Quotes(1) => {
                self.lex = Lex::Str { escaped: false };
                self.byte(b);
            }
            Lex::Quotes(_) if b == b'"' => {
                self.lex = Lex::Block {
                    quotes: 0,
                    escaped: 0,
                }
            }
            // `""`, an empty string.
            Lex::Quotes(_) => {
                self.lex = Lex::Between;
                self.between(b);
            }
            Lex::Str { escaped: true } => self.lex = Lex::Str { escaped: false },
            Lex::Str { escaped: false } => match b {
                b'\\' => self.lex = Lex::Str { escaped: true },
                b'"' | b'\n' | b'\r' => self.lex = Lex::Between,
                _ => {}
            },
            Lex::Block { quotes, escaped } => {
                self.lex = match b {
                    // `\"""` does not end it.
                    b'\\' => Lex::Block {
                        quotes: 0,
                        escaped: 3,
                    },
                    b'"' if escaped > 0 => Lex::Block {
                        quotes: 0,
                        escaped: escaped - 1,
                    },
                    b'"' if quotes == 2 => Lex::Between,
                    b'"' => Lex::Block {
                        quotes: quotes + 1,
                        escaped: 0,
                    },
                    _ => Lex::Block {
                        quotes: 0,
                        escaped: 0,
                    },
                };
            }
        }
    }

    fn between(&mut self, b: u8) {
        match b {
            // Insignificant: whitespace, commas, a byte order mark's bytes,
            // and a spread's dots.
            b' ' | b'\t' | b'\n' | b'\r' | b',' | b'.' | 0x80.. => {}
            b'#' => self.lex = Lex::Comment,
            b'"' => self.lex = Lex::Quotes(1),
            b'-' | b'0'..=b'9' => self.lex = Lex::Number,
            _ if is_name(b) => {
                self.name.clear();
                self.name.push(b);
                self.lex = Lex::Name;
            }
            _ => self.punctuator(b),
        }
    }

    /// The name just read ends.
    fn name_read(&mut self) {
        let word = self.name.as_slice();
        match &mut self.at {
            At::Top => {
                let kind = match word {
                    b"query" => Some(encore_graphql_operation_type::QUERY),
                    b"mutation" => Some(encore_graphql_operation_type::MUTATION),
                    b"subscription" => Some(encore_graphql_operation_type::SUBSCRIPTION),
                    _ => None,
                };
                self.starts
                    .get_or_insert(kind.is_some() || word == b"fragment");
                self.at = At::Header {
                    kind,
                    name: None,
                    parens: 0,
                    directive: false,
                };
            }
            At::Header {
                name,
                parens: 0,
                directive,
                ..
            } => {
                if *directive {
                    // A directive's name is not the operation's.
                    *directive = false;
                } else if name.is_none() && word.len() <= MAX_NAME {
                    *name = std::str::from_utf8(word).ok().map(str::to_string);
                }
            }
            At::Header { .. } | At::Selection(_) => {}
        }
    }

    fn punctuator(&mut self, b: u8) {
        self.starts.get_or_insert(b == b'{');
        match (&mut self.at, b) {
            (At::Top, b'{') => {
                self.push(Operation {
                    kind: Some(encore_graphql_operation_type::QUERY),
                    name: None,
                });
                self.at = At::Selection(1);
            }
            (At::Header { parens, .. }, b'(') => *parens += 1,
            (At::Header { parens, .. }, b')') if *parens > 0 => *parens -= 1,
            (
                At::Header {
                    parens: 0,
                    directive,
                    ..
                },
                b'@',
            ) => *directive = true,
            (At::Header { parens: 0, .. }, b'{') => {
                if let At::Header {
                    kind: Some(kind),
                    name,
                    ..
                } = std::mem::replace(&mut self.at, At::Selection(1))
                {
                    self.push(Operation {
                        kind: Some(kind),
                        name,
                    });
                }
            }
            (At::Selection(depth), b'{') => *depth += 1,
            (At::Selection(depth), b'}') => {
                *depth -= 1;
                if *depth == 0 {
                    self.at = At::Top;
                }
            }
            _ => {}
        }
    }

    fn push(&mut self, op: Operation) {
        if self.ops.len() < MAX_OPERATIONS {
            self.ops.push(op);
        }
    }
}

/// Whether `b` may be in a GraphQL name.
fn is_name(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// A JSON body's reader, fed its bytes as they come, for what a GraphQL
/// request or response says at its top level: the document of a request's
/// `query` string, its `operationName`, and the elements of a response's
/// `errors` array. It keeps its depth and which top-level member it is in,
/// not the body.
#[derive(Debug, Default)]
pub struct Json {
    lex: JsonLex,
    /// How deep in arrays and objects it is; the top-level object is 1.
    depth: u32,
    /// Whether the top-level object began.
    started: bool,
    /// Not a JSON object, as far as read.
    bad: bool,
    /// Whether the next string in the top-level object is a key.
    key_next: bool,
    /// The key being read, unescaped, up to [`MAX_NAME`] bytes and one more.
    key: Vec<u8>,
    /// The top-level member whose value is being read.
    member: Member,
    /// The document of its `query` string.
    query: Option<Document>,
    /// Its `operationName` string, up to [`MAX_NAME`] bytes and one more.
    operation_name: Option<Vec<u8>>,
    /// The elements of its `errors` array; `None` without one.
    error_count: Option<u32>,
    /// Whether an element of `errors` comes next.
    element_next: bool,
}

#[derive(Debug, Default, Clone, Copy)]
enum JsonLex {
    /// Between tokens.
    #[default]
    Between,
    /// In a string, which goes to `to`.
    Str { to: To, escape: Escape },
    /// In a number or a literal.
    Scalar,
}

/// Where a string's characters go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum To {
    Key,
    Query,
    OperationName,
    Nowhere,
}

#[derive(Debug, Clone, Copy)]
enum Escape {
    None,
    Backslash,
    /// `\u`, with `left` hex digits to read of `unit`.
    Hex {
        left: u8,
        unit: u32,
    },
}

/// A top-level member read.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Member {
    #[default]
    Other,
    Query,
    OperationName,
    Errors,
}

impl Json {
    /// Reads `chunk`, the next of the body.
    pub fn read(&mut self, mut chunk: &[u8]) {
        while let Some((&b, rest)) = chunk.split_first() {
            if self.bad {
                return;
            }
            match self.lex {
                JsonLex::Between => self.between(b),
                JsonLex::Scalar => {
                    if matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
                        self.lex = JsonLex::Between;
                        self.between(b);
                    }
                }
                JsonLex::Str {
                    to: To::Nowhere,
                    escape: Escape::None,
                } => {
                    // In a string we discard, only its end or an escape changes
                    // the reader's state. Leave escapes to the usual decoder.
                    let Some(i) = memchr::memchr2(b'"', b'\\', chunk) else {
                        return;
                    };
                    self.string(To::Nowhere, Escape::None, chunk[i]);
                    chunk = &chunk[i + 1..];
                    continue;
                }
                JsonLex::Str { to, escape } => self.string(to, escape, b),
            }
            chunk = rest;
        }
    }

    /// How many errors the response lists: the elements of its top-level
    /// `errors` array, 0 without one; `None` when it is no JSON object.
    pub fn errors(&self) -> Option<i64> {
        (self.started && !self.bad).then(|| self.error_count.unwrap_or(0).into())
    }

    /// Its `operationName`; `None` without one, or one too long.
    fn operation_name(&self) -> Option<&str> {
        let name = self.operation_name.as_deref()?;
        if name.is_empty() || name.len() > MAX_NAME {
            return None;
        }
        std::str::from_utf8(name).ok()
    }

    fn between(&mut self, b: u8) {
        match b {
            b' ' | b'\t' | b'\n' | b'\r' | b':' => {}
            b',' => match (self.depth, self.member) {
                (1, _) => {
                    self.key_next = true;
                    self.member = Member::Other;
                }
                (2, Member::Errors) => self.element_next = true,
                _ => {}
            },
            b'}' | b']' => match self.depth {
                0 => self.bad = true,
                _ => self.depth -= 1,
            },
            b'"' if self.depth == 1 && self.key_next => {
                self.key.clear();
                self.key_next = false;
                self.lex = JsonLex::Str {
                    to: To::Key,
                    escape: Escape::None,
                };
            }
            _ if self.depth == 0 => {
                // The body is one object, or not read.
                if b != b'{' || self.started {
                    self.bad = true;
                    return;
                }
                self.started = true;
                self.depth = 1;
                self.key_next = true;
            }
            _ => {
                let to = self.value_starts(b);
                match b {
                    b'{' | b'[' => self.depth += 1,
                    b'"' => {
                        self.lex = JsonLex::Str {
                            to,
                            escape: Escape::None,
                        }
                    }
                    _ => self.lex = JsonLex::Scalar,
                }
            }
        }
    }

    /// A value starts with `b` in the top-level object or deeper: where its
    /// characters go, if it is a string.
    fn value_starts(&mut self, b: u8) -> To {
        match (self.depth, self.member, b) {
            (1, Member::Query, b'"') => {
                self.query = Some(Document::default());
                return To::Query;
            }
            (1, Member::OperationName, b'"') => {
                self.operation_name = Some(Vec::new());
                return To::OperationName;
            }
            (1, Member::Errors, b'[') => {
                self.error_count = Some(0);
                self.element_next = true;
            }
            (2, Member::Errors, _) if self.element_next => {
                if let Some(count) = &mut self.error_count {
                    *count += 1;
                }
                self.element_next = false;
            }
            _ => {}
        }
        To::Nowhere
    }

    fn string(&mut self, to: To, escape: Escape, b: u8) {
        let text = |escape| JsonLex::Str { to, escape };
        match escape {
            Escape::None => match b {
                b'"' => {
                    self.lex = JsonLex::Between;
                    if to == To::Key {
                        self.member = match self.key.as_slice() {
                            b"query" => Member::Query,
                            b"operationName" => Member::OperationName,
                            b"errors" => Member::Errors,
                            _ => Member::Other,
                        };
                    }
                }
                b'\\' => self.lex = text(Escape::Backslash),
                _ => self.char_byte(to, b),
            },
            Escape::Backslash => {
                let c = match b {
                    b'"' | b'\\' | b'/' => b,
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'u' => {
                        self.lex = text(Escape::Hex { left: 4, unit: 0 });
                        return;
                    }
                    _ => {
                        self.bad = true;
                        return;
                    }
                };
                self.lex = text(Escape::None);
                self.char_byte(to, c);
            }
            Escape::Hex { left, unit } => {
                let Some(digit) = (b as char).to_digit(16) else {
                    self.bad = true;
                    return;
                };
                let unit = unit << 4 | digit;
                if left > 1 {
                    self.lex = text(Escape::Hex {
                        left: left - 1,
                        unit,
                    });
                    return;
                }
                self.lex = text(Escape::None);
                // A surrogate, paired or not, is no character of a name.
                let c = char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER);
                for &b in c.encode_utf8(&mut [0; 4]).as_bytes() {
                    self.char_byte(to, b);
                }
            }
        }
    }

    /// The next byte of the string going `to`, unescaped.
    fn char_byte(&mut self, to: To, b: u8) {
        let kept = match to {
            To::Key => &mut self.key,
            To::OperationName => match &mut self.operation_name {
                Some(name) => name,
                None => return,
            },
            To::Query => {
                if let Some(doc) = &mut self.query {
                    doc.byte(b);
                }
                return;
            }
            To::Nowhere => return,
        };
        if kept.len() <= MAX_NAME {
            kept.push(b);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(kind: &'static str, name: Option<&str>) -> Operation {
        Operation {
            kind: Some(kind),
            name: name.map(str::to_string),
        }
    }

    /// `doc`, read a byte at a time.
    fn document(doc: &str) -> Document {
        let mut read = Document::default();
        for b in doc.as_bytes() {
            read.read(std::slice::from_ref(b));
        }
        read
    }

    #[test]
    fn a_documents_operations_are_its_definitions_but_fragments() {
        let doc = r#"
            # A comment with { braces } and "quotes"
            query GetProduct($id: ID! = "}") @cached { product(id: $id) { ...Fields } }
            fragment Fields on Product { id name(format: "{x}") }
            mutation Rename { renameProduct(id: "1", name: """a "{" \""" b""") { id } }
            subscription { charges { id } }
            query @live(throttle: 5) { stock(min: 1e5) { id } }
        "#;
        let read = document(doc);
        assert!(read.is_graphql());
        assert_eq!(
            read.ops,
            [
                op("query", Some("GetProduct")),
                op("mutation", Some("Rename")),
                op("subscription", None),
                op("query", None),
            ]
        );
    }

    #[test]
    fn a_shorthand_document_is_an_anonymous_query() {
        let read = document("{ nope }");
        assert!(read.is_graphql());
        assert_eq!(read.select(None), op("query", None));
    }

    #[test]
    fn a_document_starts_a_definition() {
        assert!(document("fragment F on T { a }").is_graphql());
        assert!(!document("red shoes").is_graphql());
        assert!(!document("\"query\"").is_graphql());
        assert!(!document("").is_graphql());
    }

    #[test]
    fn the_operation_run_is_the_one_named_else_the_only_one() {
        let read = document("query A { a } mutation B { b }");
        assert_eq!(read.select(Some("B")), op("mutation", Some("B")));
        // Several, none named: which one runs is not known.
        assert_eq!(read.select(None), Operation::default());
        // Named but not defined: its name, no type.
        assert_eq!(
            read.select(Some("C")),
            Operation {
                kind: None,
                name: Some("C".into()),
            }
        );
    }

    #[test]
    fn a_json_bodys_document_and_operation_name_are_read_unescaped() {
        let body = br#"{"variables":{"query":"x"},"operationName":"GetProduct","query":"query GetProduct { product(id: \"}\") { id } }\nmutation M { m }"}"#;
        let mut json = Json::default();
        for b in body {
            json.read(std::slice::from_ref(b));
        }
        let doc = json.query.as_ref().unwrap();
        assert!(doc.is_graphql());
        assert_eq!(json.operation_name(), Some("GetProduct"));
        assert_eq!(
            doc.select(json.operation_name()),
            op("query", Some("GetProduct"))
        );
    }

    #[test]
    fn discarded_strings_keep_their_escapes_across_chunks() {
        let body = br#"{"variables":{"text":"a long string with \"quotes\", \\ and \u0022 inside"},"query":"query A { a } query B { b }","operationName":"B","errors":[{"message":"a\"b"},{}]}"#;
        for split in 0..=body.len() {
            let mut json = Json::default();
            json.read(&body[..split]);
            json.read(&body[split..]);
            assert_eq!(json.errors(), Some(2), "split at {split}");
            assert_eq!(json.operation_name(), Some("B"));
            assert_eq!(
                json.query.as_ref().unwrap().select(json.operation_name()),
                op("query", Some("B"))
            );
        }
    }

    #[test]
    fn invalid_escapes_in_discarded_strings_still_fail() {
        for body in [
            br#"{"data":"some text before \z"}"#.as_slice(),
            br#"{"data":"some text before \u00x0"}"#,
        ] {
            for split in 0..=body.len() {
                let mut json = Json::default();
                json.read(&body[..split]);
                json.read(&body[split..]);
                assert_eq!(json.errors(), None, "split at {split}");
            }
        }
    }

    #[test]
    fn a_responses_errors_are_counted() {
        let errors = |body: &[u8]| {
            let mut json = Json::default();
            json.read(body);
            json.errors()
        };
        assert_eq!(errors(br#"{"data":{"errors":[1,2,3]}}"#), Some(0));
        assert_eq!(
            errors(br#"{"errors":[{"message":"a","path":["x",1]},{"message":"b"}],"data":null}"#),
            Some(2)
        );
        assert_eq!(errors(br#"{"errors":[]}"#), Some(0));
        assert_eq!(errors(b"not json"), None);
        assert_eq!(errors(b"[{\"errors\":[1]}]"), None);
    }

    fn req(method: &str, uri: &str, headers: &[(&str, &str)]) -> RequestHeader {
        let mut req = RequestHeader::build(method, uri.as_bytes(), None).unwrap();
        for (k, v) in headers {
            req.insert_header(k.to_string(), *v).unwrap();
        }
        req
    }

    fn json_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        headers
    }

    fn attrs(tap: Tap) -> Vec<(String, String)> {
        tap.finish()
            .0
            .into_iter()
            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
            .collect()
    }

    /// A tap of `req` that read `body` and a JSON response `response`, each
    /// a chunk at a time.
    fn exchange(req: &RequestHeader, record: bool, body: &[&[u8]], response: &[u8]) -> Tap {
        let mut tap = Tap::new(req, record);
        for chunk in body {
            tap.request_body(chunk);
        }
        tap.response_start(&json_headers());
        tap.response_body(response);
        tap
    }

    #[test]
    fn a_graphql_request_has_its_operation_and_errors() {
        let post = req("POST", "/graphql", &[("content-type", "application/json")]);
        let tap = exchange(
            &post,
            true,
            &[
                br#"{"query":"query GetProduct "#,
                br#"{ product { id } }"}"#,
            ],
            br#"{"errors":[{"message":"x"}]}"#,
        );
        assert_eq!(
            attrs(tap),
            [
                ("encore.request.protocol".into(), "graphql".into()),
                ("encore.graphql.operation.type".into(), "query".into()),
                ("encore.graphql.operation.name".into(), "GetProduct".into()),
                ("encore.graphql.error_count".into(), "1".into()),
            ]
        );
    }

    #[test]
    fn a_get_or_a_document_body_is_a_graphql_request() {
        let get = req("GET", "/graphql?query=query%20Q%20%7B%20a%20%7D", &[]);
        assert_eq!(
            attrs(exchange(&get, true, &[], br#"{"data":{}}"#)),
            [
                ("encore.request.protocol".into(), "graphql".into()),
                ("encore.graphql.operation.type".into(), "query".into()),
                ("encore.graphql.operation.name".into(), "Q".into()),
                ("encore.graphql.error_count".into(), "0".into()),
            ]
        );
        let post = req("POST", "/", &[("content-type", "application/graphql")]);
        assert_eq!(
            attrs(exchange(&post, true, &[b"mutation M { m }"], b"{}"))[..3],
            [
                ("encore.request.protocol".into(), "graphql".into()),
                ("encore.graphql.operation.type".into(), "mutation".into()),
                ("encore.graphql.operation.name".into(), "M".into()),
            ]
        );
    }

    #[test]
    fn a_request_whose_query_is_no_document_is_plain_http() {
        let post = req("POST", "/search", &[("content-type", "application/json")]);
        for body in [
            &br#"{"query":"red shoes"}"#[..],
            br#"{"query":{"color":"red"}}"#,
            br#"{"filter":"{ a }"}"#,
            br#"[{"query":"{ a }"}]"#,
        ] {
            let tap = exchange(&post, true, &[body], br#"{"errors":[1]}"#);
            assert_eq!(attrs(tap), [], "{}", String::from_utf8_lossy(body));
        }
        let get = req("GET", "/search?query=red+shoes", &[]);
        assert_eq!(attrs(exchange(&get, true, &[], b"{}")), []);
    }

    #[test]
    fn what_accepts_or_answers_a_graphql_response_is_graphql() {
        let accepts = req(
            "POST",
            "/graphql",
            &[
                ("content-encoding", "gzip"),
                (
                    "accept",
                    "application/json, application/graphql-response+json;q=0.9",
                ),
            ],
        );
        assert_eq!(
            attrs(exchange(
                &accepts,
                true,
                &[b"\x1f\x8b"],
                br#"{"errors":[1,2]}"#
            )),
            [
                ("encore.request.protocol".into(), "graphql".into()),
                ("encore.graphql.error_count".into(), "2".into()),
            ]
        );

        let mut answered = Tap::new(&req("POST", "/", &[("content-encoding", "br")]), true);
        let mut headers = HeaderMap::new();
        headers.insert("content-type", GRAPHQL_RESPONSE.parse().unwrap());
        answered.response_start(&headers);
        answered.response_body(br#"{"data":{}}"#);
        assert_eq!(
            attrs(answered),
            [
                ("encore.request.protocol".into(), "graphql".into()),
                ("encore.graphql.error_count".into(), "0".into()),
            ]
        );
    }

    #[test]
    fn a_graphql_request_not_recorded_has_its_protocol_only() {
        let post = req("POST", "/graphql", &[]);
        let tap = exchange(
            &post,
            false,
            &[br#"{"query":"{ a }"}"#],
            br#"{"errors":[1]}"#,
        );
        assert_eq!(
            attrs(tap),
            [("encore.request.protocol".into(), "graphql".into())]
        );
    }

    #[test]
    fn a_compressed_response_is_not_read() {
        let mut tap = Tap::new(&req("POST", "/graphql", &[]), true);
        tap.request_body(br#"{"query":"{ a }"}"#);
        let mut headers = json_headers();
        headers.insert("content-encoding", "gzip".parse().unwrap());
        tap.response_start(&headers);
        tap.response_body(b"\x1f\x8b");
        assert_eq!(
            attrs(tap),
            [
                ("encore.request.protocol".into(), "graphql".into()),
                ("encore.graphql.operation.type".into(), "query".into()),
            ]
        );
    }

    #[test]
    fn a_grpc_calls_status_is_its_trailers_else_its_headers() {
        let grpc = || {
            req(
                "POST",
                "/pkg.Svc/Do",
                &[("content-type", "application/grpc")],
            )
        };
        let mut ok = Tap::new(&grpc(), true);
        let mut trailers = HeaderMap::new();
        trailers.insert("grpc-status", "0".parse().unwrap());
        ok.response_trailers(&trailers);
        ok.response_headers(&HeaderMap::new());
        assert_eq!(
            ok.finish(),
            (
                vec![
                    KeyValue::new("encore.request.protocol", "grpc"),
                    KeyValue::new("encore.grpc.status_code", 0i64),
                ],
                None,
            )
        );

        let mut only = Tap::new(&grpc(), true);
        let mut headers = HeaderMap::new();
        headers.insert("grpc-status", "14".parse().unwrap());
        only.response_headers(&headers);
        assert_eq!(only.finish().1, Some(GrpcFailure("UNAVAILABLE")));

        let mut client = Tap::new(&grpc(), true);
        headers.insert("grpc-status", "3".parse().unwrap());
        client.response_headers(&headers);
        assert_eq!(client.finish().1, None);
    }
}
