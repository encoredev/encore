//! The server this process takes Pub/Sub push messages on.
//!
//! The provider sends a push subscription's messages to the container's
//! gateway, which verifies each request and delivers its message here
//! (`encore.runtime.push.v1.PubSubPush`), over the unix socket the supervisor
//! names in the process's runtime config (`HostedService.push_socket`). The
//! app serves no HTTP route for them. The socket's directory is the
//! container user's alone, and the socket itself is restricted to its owner.
//!
//! A message is acknowledged when its handler succeeds. Otherwise the call
//! fails, and the gateway answers the provider with an error status, so the
//! provider redelivers it: before the app has subscribed, and once the
//! process is shutting down, as much as when the handler fails.

use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use encore_os::ipc::{SocketIdentity, UnixListener};
use encore_runtimecfg::push::pub_sub_push_server::{PubSubPush, PubSubPushServer};
use encore_runtimecfg::push::{DeliverRequest, DeliverResponse};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

use super::push_registry::PushHandlerRegistry;
use super::{Message, MessageData, PushError};
use crate::telemetry::{SpanContext, SpanContextExt as _};

/// The largest delivery taken: a GCP message is at most 10 MiB, with room
/// for its attributes.
const MAX_DELIVERY_SIZE: usize = 16 * 1024 * 1024;

/// Delivers pushed messages to the handlers of this process's push
/// subscriptions.
#[derive(Clone)]
pub(crate) struct PushServer {
    registry: PushHandlerRegistry,
    /// The rids of the push subscriptions in the runtime config: one without
    /// a handler yet is not ready, rather than unknown.
    configured: Arc<HashSet<String>>,
    /// Cancelled as the process shuts down, when the subscriptions stop.
    cancel: CancellationToken,
}

impl PushServer {
    pub(super) fn new(
        registry: PushHandlerRegistry,
        configured: HashSet<String>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            registry,
            configured: Arc::new(configured),
            cancel,
        }
    }

    /// Listens at `path`, replacing a socket an earlier run of the process
    /// left there, and serves on `handle` until the subscriptions stop. Then
    /// it takes no new connections, finishes the deliveries in flight, and
    /// removes the socket, if it is still this server's: a process started
    /// at `path` since has replaced it with its own, which stays.
    pub(crate) fn serve(self, path: PathBuf, handle: &tokio::runtime::Handle) -> io::Result<()> {
        let listener = {
            let _entered = handle.enter();
            UnixListener::bind_private(&path)?
        };
        let bound = SocketIdentity::read(&path)?;
        let incoming = futures::stream::poll_fn(move |cx| {
            listener
                .poll_accept(cx)
                .map(|result| Some(result.map(|stream| stream.into_inner())))
        });
        let stop = self.cancel.clone();
        handle.spawn(async move {
            let service = PubSubPushServer::new(self).max_decoding_message_size(MAX_DELIVERY_SIZE);
            let served = tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming_shutdown(incoming, stop.cancelled_owned())
                .await;
            if let Err(err) = served {
                tracing::error!(
                    "the Pub/Sub push server at {} failed, and no more pushed messages are \
                     delivered: {err}",
                    path.display()
                );
            }
            if SocketIdentity::read(&path).is_ok_and(|now| now == bound) {
                let _ = std::fs::remove_file(&path);
            }
        });
        Ok(())
    }
}

#[tonic::async_trait]
impl PubSubPush for PushServer {
    async fn deliver(
        &self,
        request: Request<DeliverRequest>,
    ) -> Result<Response<DeliverResponse>, Status> {
        if self.cancel.is_cancelled() {
            return Err(Status::unavailable("the process is shutting down"));
        }
        // The private socket carries the runtime hop's parent independently of
        // the broker message's producer context. The metadata is optional.
        let transport_parent = request
            .metadata()
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .and_then(|tp| SpanContext::parse_traceparent(tp, None));
        let req = request.into_inner();
        let Some(handler) = self.registry.get(&req.subscription_rid) else {
            return Err(if self.configured.contains(&req.subscription_rid) {
                Status::unavailable("the subscription has no handler yet")
            } else {
                Status::not_found(format!(
                    "this process has no push subscription {:?}",
                    req.subscription_rid
                ))
            });
        };
        let publish_time = req
            .publish_time
            .and_then(|ts| {
                chrono::DateTime::from_timestamp(ts.seconds, u32::try_from(ts.nanos).ok()?)
            })
            .ok_or_else(|| Status::invalid_argument("the message has no valid publish time"))?;
        let msg = Message {
            id: req.message_id,
            publish_time,
            attempt: req.delivery_attempt.max(1),
            ordering_key: (!req.ordering_key.is_empty()).then_some(req.ordering_key),
            data: MessageData {
                attrs: req.attributes,
                raw_body: req.data,
            },
        };
        match handler.deliver(msg, transport_parent).await {
            Ok(()) => Ok(Response::new(DeliverResponse {})),
            Err(PushError::NotReady) => {
                Err(Status::unavailable("the subscription has no handler yet"))
            }
            Err(PushError::Failed(err)) => Err(Status::aborted(err.message)),
        }
    }
}

#[cfg(test)]
mod tests;
