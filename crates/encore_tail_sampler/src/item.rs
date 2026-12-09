//! Private admission envelopes; OTLP values remain tenant-neutral.
use crate::{TenantId, registry::Entry};
pub(crate) use encore_telemetry::otlp::items::{
    Item, LogItem, SpanItem, TraceId, export_request, items_from_logs_request, items_from_request,
    logs_export_request,
};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(crate) struct TenantHandle {
    pub(crate) id: TenantId,
    pub(crate) entry: Arc<Entry>,
}
#[derive(Debug)]
pub(crate) struct QueuedItem {
    pub(crate) tenant: TenantHandle,
    pub(crate) item: Item,
    pub(crate) _ingest_bytes: Option<crate::receive::QueuedCharge>,
}
impl QueuedItem {
    pub(crate) fn new(tenant: TenantHandle, item: Item) -> Self {
        Self {
            tenant,
            item,
            _ingest_bytes: None,
        }
    }
}

#[cfg(test)]
pub(crate) use encore_telemetry::otlp::items::Origin;
