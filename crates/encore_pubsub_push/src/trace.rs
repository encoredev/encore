use std::time::SystemTime;

use encore_runtimecfg::push::DeliverRequest;
use encore_telemetry::opentelemetry::trace::{
    Span as _, SpanKind, Status, TraceContextExt as _, Tracer as _,
};
use encore_telemetry::opentelemetry::{Context, KeyValue};
use encore_telemetry::semconv::{attr, value};
use encore_telemetry::{Span, SpanContext, SpanContextExt as _, TraceRoot, Tracer};
use tonic::{Code, Request};

use crate::{PUSH_PREFIX, PushRequest, Subscription};

const ROUTE: &str = "/__encore/pubsub/push/{rid}";
const DELIVER: &str = "encore.runtime.push.v1.PubSubPush/Deliver";

pub(crate) struct Receipt<'a> {
    tracer: &'a Tracer,
    span: Span,
}

impl<'a> Receipt<'a> {
    /// Backdate receipt so auth and body-read time are included. Only a verified,
    /// parsed message can override the delivery sampler.
    pub(crate) fn start(
        tracer: &'a Tracer,
        request: &PushRequest<'_>,
        sub: &Subscription,
        received: SystemTime,
        delivery: Option<&DeliverRequest>,
    ) -> Self {
        use value::http_request_method::*;
        let method = request.method.as_str();
        let (method, name_method) = match method {
            CONNECT | DELETE | GET | HEAD | OPTIONS | PATCH | POST | PUT | TRACE | QUERY => {
                (method, method)
            }
            _ => (OTHER, "HTTP"),
        };
        let builder = tracer
            .span_builder(format!("{name_method} {ROUTE}"))
            .with_kind(SpanKind::Server)
            .with_start_time(received)
            .with_attributes(vec![
                KeyValue::new(attr::HTTP_REQUEST_METHOD, method.to_owned()),
                KeyValue::new(attr::URL_PATH, format!("{PUSH_PREFIX}{}", request.rid)),
                KeyValue::new(attr::HTTP_ROUTE, ROUTE),
                KeyValue::new(attr::ENCORE_PUBSUB_SUBSCRIPTION, sub.name.clone()),
            ]);
        // Neither the HTTP caller nor the publisher is the delivery's parent.
        let root = Context::new();
        let span = match delivery.and_then(delivery_sampling) {
            Some(sampled) => tracer.build_with_sampling(builder, &root, sampled),
            None => tracer.build_with_root(
                builder,
                &root,
                TraceRoot::Subscription {
                    topic: &sub.topic,
                    subscription: &sub.name,
                },
            ),
        };
        Self { tracer, span }
    }

    pub(crate) fn handoff(&self, sub: &Subscription, req: &mut Request<DeliverRequest>) -> Span {
        let parent = Context::new().with_remote_span_context(self.span.span_context().clone());
        let builder = self
            .tracer
            .span_builder(DELIVER)
            .with_kind(SpanKind::Client)
            .with_attributes(vec![
                KeyValue::new(attr::NETWORK_TRANSPORT, value::network_transport::UNIX),
                KeyValue::new(
                    attr::ENCORE_REQUEST_PROTOCOL,
                    value::encore_request_protocol::GRPC,
                ),
                KeyValue::new(attr::ENCORE_TARGET_SERVICE_NAME, sub.service.clone()),
                KeyValue::new(attr::ENCORE_PUBSUB_SUBSCRIPTION, sub.name.clone()),
            ]);
        let span = self.tracer.build_with_context(builder, &parent);
        // Internal metadata, never copied from HTTP headers or message attributes.
        req.metadata_mut().insert(
            "traceparent",
            span.span_context()
                .to_traceparent()
                .parse()
                .expect("ASCII traceparent"),
        );
        span
    }

    pub(crate) fn finish(&mut self, status: u16) {
        self.span.set_attribute(KeyValue::new(
            attr::HTTP_RESPONSE_STATUS_CODE,
            i64::from(status),
        ));
        if status >= 500 {
            record_error(&mut self.span, status.to_string());
        }
        self.span.end();
    }
}

/// The delivery sampler used by the SDK when there is no transport parent.
fn delivery_sampling(delivery: &DeliverRequest) -> Option<bool> {
    let attrs = &delivery.attributes;
    if attrs.get("encore_force_trace").is_some_and(|v| v == "true") {
        Some(true)
    } else {
        let publisher = SpanContext::parse_traceparent(attrs.get("encore_traceparent")?, None)?;
        Some(publisher.is_sampled())
    }
}

pub(crate) fn finish_handoff(span: &mut Span, code: Code) {
    span.set_attribute(KeyValue::new(attr::ENCORE_GRPC_STATUS_CODE, code as i64));
    if code != Code::Ok {
        record_error(span, (code as i64).to_string());
    }
    span.end();
}

fn record_error(span: &mut Span, error_type: String) {
    span.set_attribute(KeyValue::new(attr::ERROR_TYPE, error_type.clone()));
    span.set_status(Status::error(error_type));
}
