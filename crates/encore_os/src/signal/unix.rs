use std::future::Future;

use tokio::signal::unix::{SignalKind, signal};

pub(super) fn listen_shutdown_signal() -> std::io::Result<impl Future<Output = ()> + Send + 'static>
{
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;

    Ok(async move {
        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
        }
    })
}

pub(super) async fn interrupt() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}

pub(super) fn listen_stop_request() -> std::io::Result<Option<std::future::Pending<()>>> {
    Ok(None)
}

pub(super) fn wait_stop_request() -> std::io::Result<bool> {
    Ok(false)
}
