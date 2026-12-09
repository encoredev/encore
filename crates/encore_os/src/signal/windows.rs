use std::future::Future;

use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};

pub(super) fn listen_shutdown_signal() -> std::io::Result<impl Future<Output = ()> + Send + 'static>
{
    let mut ctrl_c = ctrl_c()?;
    let mut ctrl_break = ctrl_break()?;
    let mut ctrl_close = ctrl_close()?;
    let requested = listen_stop_request()?;

    Ok(async move {
        let requested = async {
            match requested {
                Some(requested) => requested.await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = ctrl_c.recv() => {}
            _ = ctrl_break.recv() => {}
            _ = ctrl_close.recv() => {}
            _ = requested => {}
        }
    })
}

pub(super) fn listen_stop_request()
-> std::io::Result<Option<impl Future<Output = ()> + Send + 'static>> {
    match crate::stop_event::Listener::from_env()? {
        Some(listener) => listener.requested().map(Some),
        None => Ok(None),
    }
}

pub(super) fn wait_stop_request() -> std::io::Result<bool> {
    match crate::stop_event::Listener::from_env()? {
        Some(listener) => listener.wait().map(|()| true),
        None => Ok(false),
    }
}

pub(super) async fn interrupt() -> std::io::Result<()> {
    let mut ctrl_c = ctrl_c()?;
    let mut ctrl_break = ctrl_break()?;
    tokio::select! {
        _ = ctrl_c.recv() => {}
        _ = ctrl_break.recv() => {}
    }
    Ok(())
}
