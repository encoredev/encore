//! Ownership shared by managers and handles that outlive them.
use std::sync::{Arc, Mutex, Weak};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[derive(Clone)]
pub(crate) struct Lifecycle(Arc<Inner>);

#[derive(Default)]
struct Inner {
    cancelled: CancellationToken,
    tasks: TaskTracker,
    resources: Mutex<Option<Vec<Weak<dyn CloseResource>>>>,
    shutdown: tokio::sync::Mutex<()>,
}

impl Lifecycle {
    pub fn new() -> Self {
        Self(Arc::new(Inner {
            resources: Mutex::new(Some(Vec::new())),
            ..Default::default()
        }))
    }

    pub fn is_closed(&self) -> bool {
        self.0.cancelled.is_cancelled()
    }
    pub fn token(&self) -> CancellationToken {
        self.0.cancelled.clone()
    }

    /// Resolves once the lifecycle is shut down. Unlike [`Self::token`], it
    /// takes no handle of its own to the token, which costs each one a lock.
    pub fn cancelled(&self) -> tokio_util::sync::WaitForCancellationFuture<'_> {
        self.0.cancelled.cancelled()
    }

    /// Registration and closure share a lock: a late resource is dropped instead
    /// of being installed, including initialization racing with shutdown.
    pub fn resource<T: Send + 'static>(&self, value: T) -> Resource<T> {
        let slot = Arc::new(Mutex::new(Some(value)));
        let mut resources = self.0.resources.lock().unwrap();
        if let Some(resources) = resources.as_mut() {
            if resources.len() % 128 == 0 {
                resources.retain(|resource| resource.strong_count() > 0);
            }
            let erased: Arc<dyn CloseResource> = slot.clone();
            resources.push(Arc::downgrade(&erased));
        } else {
            drop(resources);
            let value = slot.lock().unwrap().take();
            drop(value);
        }
        Resource(slot)
    }

    pub fn spawn(&self, future: impl std::future::Future<Output = ()> + Send + 'static) {
        let _ = self.start(future);
    }

    fn start<T: Send + 'static>(
        &self,
        future: impl std::future::Future<Output = T> + Send + 'static,
    ) -> Option<tokio::task::JoinHandle<Option<T>>> {
        let resources = self.0.resources.lock().unwrap();
        resources.as_ref()?;
        let token = self.token();
        Some(self.0.tasks.spawn(async move {
            tokio::select! { biased; _ = token.cancelled() => None, result = future => Some(result) }
        }))
    }

    /// Own the operation independently of its caller, so shutdown drops its
    /// provider future even when the caller stops polling without dropping it.
    pub async fn run<T: Send + 'static>(
        &self,
        future: impl std::future::Future<Output = T> + Send + 'static,
    ) -> Result<T, Closed> {
        let task = self.start(future).ok_or(Closed)?;
        let abort = task.abort_handle();
        struct CancelOnDrop(tokio::task::AbortHandle);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _cancel = CancelOnDrop(abort);
        match task.await {
            Ok(result) => result.ok_or(Closed),
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            Err(_) => Err(Closed),
        }
    }

    pub fn stream<T: Send + 'static>(
        &self,
        stream: std::pin::Pin<Box<dyn futures::Stream<Item = T> + Send>>,
        terminal: Option<T>,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = T> + Send>> {
        Box::pin(ManagedStream {
            stream: self.resource(stream),
            terminal,
            cancelled: Box::pin(self.token().cancelled_owned()),
        })
    }

    pub async fn shutdown(&self) {
        let _shutdown = self.0.shutdown.lock().await;
        self.0.cancelled.cancel();
        let resources = self.0.resources.lock().unwrap().take();
        if let Some(resources) = resources {
            for resource in resources {
                if let Some(resource) = resource.upgrade() {
                    resource.close();
                }
            }
        }
        self.0.tasks.close();
        self.0.tasks.wait().await;
    }
}

trait CloseResource: Send + Sync {
    fn close(&self);
}
impl<T: Send> CloseResource for Mutex<Option<T>> {
    fn close(&self) {
        // Resource destructors may schedule provider cleanup; do not run them
        // under the slot lock.
        let value = self.lock().unwrap().take();
        drop(value);
    }
}

pub(crate) struct Resource<T>(Arc<Mutex<Option<T>>>);
impl<T> Clone for Resource<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T: Clone> Resource<T> {
    pub fn get(&self) -> Option<T> {
        self.0.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl<T> Resource<T> {
    /// Whether `other` is a handle to the same resource.
    pub(crate) fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn provider_panic_reaches_caller_with_original_payload() {
        use futures::FutureExt;
        #[derive(Debug, PartialEq)]
        struct ProviderPanic(u32);

        let lifecycle = Lifecycle::new();
        let panic = std::panic::AssertUnwindSafe(lifecycle.run::<()>(async {
            std::panic::panic_any(ProviderPanic(42));
        }))
        .catch_unwind()
        .await
        .expect_err("provider panic must not become a shutdown error");
        assert_eq!(
            *panic.downcast::<ProviderPanic>().unwrap(),
            ProviderPanic(42)
        );
        assert!(!lifecycle.is_closed());
        assert_eq!(lifecycle.run(async { 17 }).await.unwrap(), 17);
    }

    #[tokio::test]
    async fn shutdown_cancellation_still_reports_closed() {
        let lifecycle = Lifecycle::new();
        let operation = lifecycle.run(std::future::pending::<()>());
        tokio::pin!(operation);
        assert!(futures::poll!(&mut operation).is_pending());
        lifecycle.shutdown().await;
        assert!(matches!(operation.await, Err(Closed)));
    }

    #[tokio::test]
    async fn shutdown_releases_live_handles_and_rejects_late_registration() {
        let lifecycle = Lifecycle::new();
        let value = Arc::new(());
        let weak = Arc::downgrade(&value);
        let handle = lifecycle.resource(value);
        let clone = handle.clone();
        lifecycle.shutdown().await;
        lifecycle.shutdown().await;
        assert!(weak.upgrade().is_none());
        assert!(clone.get().is_none());
        assert!(lifecycle.resource(Arc::new(())).get().is_none());
    }
    #[tokio::test]
    async fn pending_stream_wakes_with_error_and_releases_body() {
        use futures::StreamExt;
        let lifecycle = Lifecycle::new();
        let value = Arc::new(());
        let weak = Arc::downgrade(&value);
        let body = futures::stream::once(async move {
            let _value = value;
            std::future::pending::<Result<(), Closed>>().await
        });
        let mut stream = lifecycle.stream(Box::pin(body), Some(Err(Closed)));
        let read = tokio::spawn(async move { stream.next().await });
        tokio::task::yield_now().await;
        lifecycle.shutdown().await;
        assert!(weak.upgrade().is_none());
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), read)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn unpolled_response_releases_body_and_eof_stays_eof() {
        use futures::StreamExt;
        let lifecycle = Lifecycle::new();
        let value = Arc::new(());
        let weak = Arc::downgrade(&value);
        let mut stream = lifecycle.stream(
            Box::pin(futures::stream::once(async move { Ok::<_, Closed>(value) })),
            Some(Err(Closed)),
        );
        let mut empty = lifecycle.stream(
            Box::pin(futures::stream::empty::<Result<(), Closed>>()),
            Some(Err(Closed)),
        );
        assert!(empty.next().await.is_none());
        lifecycle.shutdown().await;
        assert!(weak.upgrade().is_none());
        assert!(stream.next().await.unwrap().is_err());
        assert!(stream.next().await.is_none());
        assert!(empty.next().await.is_none());
    }

    #[tokio::test]
    async fn short_lived_resources_do_not_accumulate() {
        let lifecycle = Lifecycle::new();
        for _ in 0..10_000 {
            drop(lifecycle.resource(()));
        }
        assert!(
            lifecycle
                .0
                .resources
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .len()
                <= 128
        );
    }

    #[tokio::test]
    async fn concurrent_registration_cannot_survive_shutdown() {
        let lifecycle = Lifecycle::new();
        let other = lifecycle.clone();
        let thread = std::thread::spawn(move || {
            (0..1000)
                .map(|_| other.resource(Arc::new(())))
                .collect::<Vec<_>>()
        });
        lifecycle.shutdown().await;
        for resource in thread.join().unwrap() {
            assert!(resource.get().is_none());
        }
    }

    #[tokio::test]
    async fn shutdown_waits_for_driver_drop() {
        let lifecycle = Lifecycle::new();
        let value = Arc::new(());
        let weak = Arc::downgrade(&value);
        lifecycle.spawn(async move {
            let _value = value;
            std::future::pending::<()>().await;
        });
        lifecycle.shutdown().await;
        assert!(weak.upgrade().is_none());
    }
}

#[derive(Debug, thiserror::Error)]
#[error("resource manager is shut down")]
pub(crate) struct Closed;

struct ManagedStream<T> {
    terminal: Option<T>,
    stream: Resource<std::pin::Pin<Box<dyn futures::Stream<Item = T> + Send>>>,
    cancelled: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
}
impl<T> Unpin for ManagedStream<T> {}
impl<T> futures::Stream for ManagedStream<T> {
    type Item = T;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<T>> {
        if self.cancelled.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(self.terminal.take());
        }
        let mut slot = self.stream.0.lock().unwrap();
        let result = match slot.as_mut() {
            Some(stream) => stream.as_mut().poll_next(cx),
            None => std::task::Poll::Ready(None),
        };
        if matches!(result, std::task::Poll::Ready(None)) {
            slot.take();
            drop(slot);
            self.terminal = None;
        }
        result
    }
}

impl std::fmt::Debug for Lifecycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lifecycle")
            .field("closed", &self.is_closed())
            .finish()
    }
}
