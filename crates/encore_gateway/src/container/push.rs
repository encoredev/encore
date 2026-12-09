//! Pub/Sub pushes: `POST /__encore/pubsub/push/<rid>` on the external
//! listener.
//!
//! A push for a service in this container is taken here, with
//! `encore_pubsub_push`, as the supervisor takes them in a container without
//! a gateway: its token is verified (a Google-signed OIDC token for the
//! subscription's push service account, and its audience when one is
//! configured), its message read from the body, and handed to the process
//! serving the service over that process's push socket
//! ([`Tables::push_sockets`]), with `encore.runtime.push.v1.PubSubPush`. The
//! service serves no route for it. The provider is answered 204 once the
//! subscription's handler succeeds, and with an error otherwise, so it
//! redelivers the message: when the token is refused, before the process is
//! listening or has subscribed, once it is shutting down, and when the
//! handler fails.
//!
//! A push for a service in another container is relayed there, unverified,
//! and that container's gateway takes it.

use encore_pubsub_push::{Answer, MAX_BODY_SIZE, PushRequest, Pusher, Subscription};
use encore_telemetry::Tracer;
use pingora::proxy::Session;

use super::tables::Tables;

/// Takes a local push with the receiving process's runtime tracer, if configured.
pub(super) async fn take_with_tracer(
    pusher: &Pusher,
    session: &mut Session,
    tables: &Tables,
    rid: &str,
    sub: &Subscription,
    tracer: Option<&Tracer>,
) -> Answer {
    let req = session.req_header();
    let (method, headers) = (req.method.clone(), req.headers.clone());
    let socket = tables.push_sockets.get(&sub.process()).map(|p| p.as_path());
    pusher
        .take(
            PushRequest {
                method: &method,
                headers: &headers,
                rid,
                tracer,
            },
            sub,
            socket,
            read_body(session),
        )
        .await
}

/// Whether the process consuming `sub` runs in this container: its service,
/// for one its main process consumes, or its Worker, for one a Worker does
/// (parser ADR 0014), whose push socket is here then. Elsewhere, the push is
/// relayed to its service's container.
pub(super) fn here(tables: &Tables, sub: &Subscription) -> bool {
    match &sub.worker {
        None => tables.local.contains(&sub.service),
        Some(_) => tables.push_sockets.contains_key(&sub.process()),
    }
}

/// The body of a push, up to [`MAX_BODY_SIZE`].
async fn read_body(session: &mut Session) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        match session.read_request_body().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_BODY_SIZE {
                    return Err(format!("the body is larger than {MAX_BODY_SIZE} bytes"));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(err) => return Err(format!("reading the body: {err}")),
        }
    }
}
