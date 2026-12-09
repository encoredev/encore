//! The requests in flight on the local socket: what a restart of the daemon
//! would cut off. Whatever a client waits on — a build, an `encore run`
//! attached, the streams `encore test` and `encore exec` hold open — is one,
//! so none of them has to be known to be counted.
//!
//! Only the socket's are counted. The dev dashboard holds streams open over
//! HTTP for as long as a tab is, and opens them again when the daemon is back.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use encore_daemon_api as v3;
use http_body_util::BodyExt as _;
use tonic::service::AxumBody;

/// How many requests are in flight. Cheap to clone: a clone counts the same.
#[derive(Clone, Default)]
pub(crate) struct Requests(Arc<AtomicUsize>);

impl Requests {
    /// Whether none is.
    pub(crate) fn none(&self) -> bool {
        self.0.load(Ordering::SeqCst) == 0
    }

    fn hold(&self) -> Hold {
        self.0.fetch_add(1, Ordering::SeqCst);
        Hold(self.0.clone())
    }

    /// The layer that counts each request a service is given, from the moment
    /// it is given to the moment its response, stream and all, is done with.
    pub(crate) fn layer<S>(&self) -> impl tower::Layer<S, Service = Counted<S>> + Clone + use<S> {
        let requests = self.clone();
        tower::layer::layer_fn(move |inner| Counted {
            inner,
            requests: requests.clone(),
        })
    }
}

/// One request, in flight until dropped.
struct Hold(Arc<AtomicUsize>);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A service whose requests are counted in [`Requests`].
#[derive(Clone)]
pub(crate) struct Counted<S> {
    inner: S,
    requests: Requests,
}

impl<S> tower::Service<http::Request<AxumBody>> for Counted<S>
where
    S: tower::Service<
            http::Request<AxumBody>,
            Response = http::Response<AxumBody>,
            Error = Infallible,
        >,
    S::Future: Send + 'static,
{
    type Response = http::Response<AxumBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<AxumBody>) -> Self::Future {
        // `Host.Version` is what a CLI asks before anything else, to find out
        // whether a restart would cut anything off: not itself.
        let asking = request.uri().path() == v3::HOST_VERSION_SPEC.procedure;
        let held = (!asking).then(|| self.requests.hold());
        let response = self.inner.call(request);
        Box::pin(async move {
            let response = response.await?;
            // The response's body is what a stream goes on in, so the hold
            // goes with it, and is let go when it is dropped.
            Ok(response.map(|body| {
                AxumBody::new(body.map_frame(move |frame| {
                    let _held = &held;
                    frame
                }))
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use tower::{Layer as _, Service as _};

    use super::*;

    /// A service that answers at once, with nothing.
    async fn answer(_: http::Request<AxumBody>) -> Result<http::Response<AxumBody>, Infallible> {
        Ok(http::Response::new(AxumBody::empty()))
    }

    fn request(path: &str) -> http::Request<AxumBody> {
        http::Request::builder()
            .uri(path)
            .body(AxumBody::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn a_request_is_in_flight_until_its_response_is_done_with() {
        let requests = Requests::default();
        let mut service = requests.layer().layer(tower::service_fn(answer));
        let response = service
            .call(request("/encore.daemon.v3.Workspaces/Attach"))
            .await
            .unwrap();
        // Its body is what a stream goes on in.
        assert!(!requests.none());
        drop(response);
        assert!(requests.none());
    }

    #[tokio::test]
    async fn asking_whether_one_is_in_flight_is_not_one() {
        let requests = Requests::default();
        let mut service = requests.layer().layer(tower::service_fn(answer));
        let _response = service
            .call(request(v3::HOST_VERSION_SPEC.procedure))
            .await
            .unwrap();
        assert!(requests.none());
    }
}
