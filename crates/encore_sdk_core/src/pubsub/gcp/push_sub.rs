use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use crate::api::APIResult;
use crate::encore::runtime::v1 as pb;
use crate::pubsub::manager::SubHandler;
use crate::pubsub::{self, PushError};
use crate::telemetry::SpanContext;

/// A GCP subscription delivered by push: the provider sends each message to
/// the container's gateway, which verifies the request and hands the message
/// to this process over its push socket (see [`crate::pubsub::push_server`]).
#[derive(Debug, Clone)]
pub struct PushSubscription {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    subscription_id: String,
    handler: RwLock<Option<Arc<SubHandler>>>,
}

impl PushSubscription {
    pub(super) fn new(cfg: &pb::PubSubSubscription) -> Self {
        Self {
            inner: Arc::new(Inner {
                subscription_id: cfg.rid.clone(),
                handler: RwLock::new(None),
            }),
        }
    }
}

impl pubsub::Subscription for PushSubscription {
    fn subscribe(
        &self,
        handler: Arc<SubHandler>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Pin<Box<dyn Future<Output = APIResult<()>> + Send + 'static>> {
        self.inner.handler.write().unwrap().replace(handler);

        // Block until cancelled; the handler is called by the push server.
        Box::pin(async move {
            cancel.cancelled().await;
            Ok(())
        })
    }

    fn push_handler(&self) -> Option<(String, Arc<dyn pubsub::PushRequestHandler>)> {
        Some((
            self.inner.subscription_id.clone(),
            Arc::new(PushHandler {
                inner: self.inner.clone(),
            }),
        ))
    }
}

#[derive(Debug, Clone)]
struct PushHandler {
    inner: Arc<Inner>,
}

impl pubsub::PushRequestHandler for PushHandler {
    fn deliver(
        &self,
        msg: pubsub::Message,
        transport_parent: Option<SpanContext>,
    ) -> Pin<Box<dyn Future<Output = Result<(), PushError>> + Send + 'static>> {
        // No handler yet: the app has not subscribed, so the message is
        // refused, for the provider to redeliver.
        let handler = self.inner.handler.read().unwrap().clone();
        Box::pin(async move {
            let handler = handler.ok_or(PushError::NotReady)?;
            // The core logged the handler's failure.
            handler
                .handle_delivery(msg, transport_parent)
                .await
                .map_err(PushError::Failed)
        })
    }
}
