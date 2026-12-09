//! `ProductTelemetry`: how a client reports how Encore is used.

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;

use super::Api;

#[allow(refining_impl_trait)]
impl v3::ProductTelemetry for Api {
    async fn report(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ReportEventRequest>,
    ) -> ServiceResult<v3::ReportEventResponse> {
        let request = request.to_owned_message();
        if request.event.is_empty() {
            return Err(ConnectError::invalid_argument("event is required"));
        }
        let properties = request
            .properties
            .into_option()
            .map(|properties| match serde_json::to_value(properties) {
                Ok(serde_json::Value::Object(map)) => map,
                // A Struct always encodes as an object; anything else is
                // dropped rather than failing the request over telemetry.
                _ => serde_json::Map::new(),
            })
            .unwrap_or_default();
        if request.once {
            crate::telemetry::send_once(&request.event, properties);
        } else {
            crate::telemetry::send(&request.event, properties);
        }
        Response::ok(v3::ReportEventResponse::default())
    }
}
