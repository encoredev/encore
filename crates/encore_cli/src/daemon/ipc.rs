//! Tonic adapters for the OS-independent local socket transport.
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use encore_os::ipc::{UnixListener, UnixStream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_stream::Stream;
use tonic::transport::server::Connected;

pub(super) struct Incoming(pub UnixListener);

impl Stream for Incoming {
    type Item = io::Result<Connection>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0
            .poll_accept(cx)
            .map(|result| Some(result.map(Connection)))
    }
}

pub(super) struct Connection(UnixStream);

impl Connected for Connection {
    type ConnectInfo = ();

    fn connect_info(&self) -> Self::ConnectInfo {}
}

impl AsyncRead for Connection {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write_vectored(cx, bufs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{DaemonService, connect, pb};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;
    use tonic::transport::Server;

    #[tokio::test]
    async fn daemon_rpc_over_local_socket() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("daemon.sock");
            let incoming = Incoming(UnixListener::bind(&path).unwrap());
            let shutdown = CancellationToken::new();
            let server = Server::builder()
                .add_service(pb::daemon_server::DaemonServer::new(DaemonService::new()))
                .serve_with_incoming_shutdown(incoming, shutdown.cancelled());
            let client = async {
                let mut client = connect(&path).await.unwrap();
                // A stream that ends before saying which app it is about is
                // refused: the daemon answered.
                let refused = client
                    .test_orchestration(tokio_stream::empty())
                    .await
                    .unwrap_err();
                assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{refused}");
                drop(client);
                shutdown.cancel();
            };
            let (result, ()) = tokio::join!(server, client);
            result.unwrap();
        })
        .await
        .expect("daemon RPC stalled");
    }
}
