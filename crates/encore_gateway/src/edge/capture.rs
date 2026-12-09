use std::sync::Arc;

use http::{HeaderMap, header};

use crate::router::{EndpointCapture, Rules};
use encore_telemetry::redaction::wire::TrailerPolicy;
pub use encore_telemetry::redaction::wire::{Recorded, Recorder};
#[cfg(test)]
use encore_telemetry::redaction::wire::{decode_quantum, encode_in_place};

/// The bodies of an exchange, as far as recorded.
#[derive(Debug)]
pub(super) struct Exchange {
    request: Recorder,
    response: Recorder,
    /// The rules the response's body is recorded by, once its headers come.
    response_rules: Option<Arc<Rules>>,
    response_trailers: Arc<TrailerPolicy>,
    max_size: usize,
}

impl Exchange {
    /// The exchange of a request with `headers` that matched an endpoint
    /// `capture` says the bodies of are recorded, if any: none for a
    /// Sensitive Endpoint, a request matching no known endpoint, or one
    /// with no recording. An upgraded exchange carries frames
    /// of another protocol, not payloads: none of its bytes are recorded.
    pub(super) fn new(
        capture: Option<&EndpointCapture>,
        headers: &HeaderMap,
        max_size: usize,
        credentials: super::Credentials,
        redacted_headers: &[String],
    ) -> Option<Box<Self>> {
        let capture = capture.filter(|c| !c.sensitive)?;
        if capture.request.is_none() && capture.response.is_none() {
            return None;
        }
        let upgrade = headers.contains_key(header::UPGRADE);
        let rules = |rules: &Option<Arc<Rules>>| rules.clone().filter(|_| !upgrade);
        let policy = |names: &[String]| {
            let credentials = credentials == super::Credentials::Redacted;
            let mut headers = names.to_vec();
            if credentials {
                headers.extend_from_slice(redacted_headers);
            }
            Arc::new(TrailerPolicy {
                credentials,
                headers,
                cookies: capture.params.cookies.clone(),
            })
        };
        Some(Box::new(Exchange {
            request: Recorder::with_trailers(
                rules(&capture.request),
                headers,
                max_size,
                policy(&capture.params.request_headers),
            ),
            response: Recorder::default(),
            response_rules: rules(&capture.response),
            response_trailers: policy(&capture.params.response_headers),
            max_size,
        }))
    }

    /// Records `chunk`, the next of the request's body.
    pub(super) fn request_body(&mut self, chunk: &[u8]) {
        self.request.push(chunk);
    }

    /// Starts recording the body of a response with `headers`, dropping what
    /// was recorded of an earlier attempt's.
    pub(super) fn response_start(&mut self, headers: &HeaderMap) {
        self.response = Recorder::with_trailers(
            self.response_rules.clone(),
            headers,
            self.max_size,
            self.response_trailers.clone(),
        );
    }

    /// Records `chunk`, the next of the response's body.
    pub(super) fn response_body(&mut self, chunk: &[u8]) {
        self.response.push(chunk);
    }

    /// A retry resends the request's body: what was recorded of it is
    /// dropped.
    pub(super) fn resend(&mut self) {
        self.request.restart();
    }

    /// The request's body as recorded.
    pub(super) fn request(&mut self) -> Recorded {
        std::mem::take(&mut self.request).finish()
    }

    /// The response's body as recorded.
    pub(super) fn response(&mut self) -> Recorded {
        std::mem::take(&mut self.response).finish()
    }
}

#[cfg(test)]
mod tests;
