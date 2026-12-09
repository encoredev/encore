//! Redact telemetry copies using the service's deployed policy.

use encore_sdk_core::redaction as core;
use encore_sdk_core::redaction_binding::{parse_headers, text_headers};
use http::{Method, uri::PathAndQuery};
use prost_reflect::MethodDescriptor;

pub use core::{Payload, RequestUrl, TopicRedactor, WithholdReason};

/// Original header or metadata names and values. Binary gRPC metadata uses its
/// base64 wire representation.
pub type HeaderPairs<'a> = &'a [(&'a str, &'a str)];
/// Safe header or metadata names and values.
pub type Headers = Vec<(String, String)>;

/// The current service's deployed policy.
///
/// ```no_run
/// use encore::redaction::{redactor, HttpInput};
/// use http::Method;
///
/// let redact = redactor();
/// let target = "/jobs".parse().unwrap();
/// let http = redact.http(&Method::POST, &target);
/// let safe = http.request(HttpInput {
///     headers: &[("content-type", "application/json")],
///     body: Some(br#"{"text":"private draft"}"#),
/// }).unwrap();
/// ```
pub fn redactor() -> Redactor<'static> {
    Redactor(crate::runtime::core().redactor())
}

pub struct Redactor<'a>(&'a core::Redactor);

impl Redactor<'_> {
    pub fn http(&self, method: &Method, path_and_query: &PathAndQuery) -> HttpRedactor<'_> {
        HttpRedactor(self.0.http(method, path_and_query))
    }

    pub fn grpc(&self, method: &MethodDescriptor) -> GrpcRedactor<'_> {
        GrpcRedactor(self.0.grpc(method))
    }

    pub fn topic(&self, name: &str) -> TopicRedactor<'_> {
        self.0.topic(name)
    }
}

pub struct HttpInput<'a> {
    pub headers: HeaderPairs<'a>,
    pub body: Option<&'a [u8]>,
}

pub struct HttpOutput {
    pub headers: Headers,
    pub body: Option<Payload>,
}

pub struct HttpRedactor<'a>(core::HttpRedactor<'a>);

impl HttpRedactor<'_> {
    pub fn request_url(&self) -> RequestUrl {
        self.0.request_url()
    }

    pub fn request(&self, input: HttpInput<'_>) -> Result<HttpOutput, &'static str> {
        self.exchange(input, false)
    }

    pub fn response(&self, input: HttpInput<'_>) -> Result<HttpOutput, &'static str> {
        self.exchange(input, true)
    }

    fn exchange(&self, input: HttpInput<'_>, response: bool) -> Result<HttpOutput, &'static str> {
        let headers = parse_headers(input.headers.iter().copied())?;
        let input = core::HttpInput {
            headers: &headers,
            body: input.body,
        };
        let safe = if response {
            self.0.response(input)
        } else {
            self.0.request(input)
        };
        Ok(HttpOutput {
            headers: text_headers(safe.headers)?,
            body: safe.body,
        })
    }
}

pub struct GrpcInput<'a> {
    pub metadata: HeaderPairs<'a>,
    pub message: Option<&'a [u8]>,
}

pub struct GrpcResponseInput<'a> {
    pub metadata: HeaderPairs<'a>,
    pub message: Option<&'a [u8]>,
    pub trailers: Option<HeaderPairs<'a>>,
}

pub struct GrpcOutput {
    pub metadata: Headers,
    pub message: Option<Payload>,
}

pub struct GrpcResponse {
    pub metadata: Headers,
    pub message: Option<Payload>,
    pub trailers: Headers,
}

pub struct GrpcRedactor<'a>(core::GrpcRedactor<'a>);

impl GrpcRedactor<'_> {
    pub fn request(&self, input: GrpcInput<'_>) -> Result<GrpcOutput, &'static str> {
        let metadata = parse_headers(input.metadata.iter().copied())?;
        let safe = self.0.request(core::GrpcInput {
            metadata: &metadata,
            message: input.message,
        });
        Ok(GrpcOutput {
            metadata: text_headers(safe.metadata)?,
            message: safe.message,
        })
    }

    pub fn response(&self, input: GrpcResponseInput<'_>) -> Result<GrpcResponse, &'static str> {
        let metadata = parse_headers(input.metadata.iter().copied())?;
        let trailers = input
            .trailers
            .map(|pairs| parse_headers(pairs.iter().copied()))
            .transpose()?;
        let safe = self.0.response(core::GrpcResponseInput {
            metadata: &metadata,
            message: input.message,
            trailers: trailers.as_ref(),
        });
        Ok(GrpcResponse {
            metadata: text_headers(safe.metadata)?,
            message: safe.message,
            trailers: text_headers(safe.trailers)?,
        })
    }
}
