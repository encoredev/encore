use encore_tail_sampler::Pipeline;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(crate) async fn supervise(
    pipeline: &mut Pipeline,
    server: &mut tokio::task::JoinHandle<Result<(), encore_tail_sampler::otlp::server::ServeError>>,
    signal: impl std::future::Future<Output = std::io::Result<()>>,
) -> (bool, bool) {
    tokio::pin!(signal);
    tokio::select! {
        result = &mut signal => {
            if result.is_err() { eprintln!("runtime: signal failed"); }
            (false, result.is_err())
        },
        _ = &mut *server => { eprintln!("runtime: server failed"); (true, true) },
        _ = pipeline.failure() => { eprintln!("runtime: pipeline failed"); (false, true) },
    }
}

pub(crate) async fn stop_transport(shutdown: &CancellationToken, delay: Duration, failed: bool) {
    if !failed {
        tokio::time::sleep(delay).await;
    }
    shutdown.cancel();
}

pub(crate) fn shutdown_outcome(
    report: &encore_tail_sampler::ShutdownReport,
    failed: bool,
    log: &mut impl std::io::Write,
) -> u8 {
    let runtime_failed =
        failed || report.failure.is_some() || (!report.drained && !report.deadline_exceeded);
    if runtime_failed {
        let _ = writeln!(log, "shutdown: runtime failure");
    }
    if report.deadline_exceeded {
        let _ = writeln!(log, "shutdown: deadline exceeded");
    }
    if runtime_failed || report.deadline_exceeded {
        1
    } else {
        let _ = writeln!(
            log,
            "shutdown: drained (not a loss-free delivery guarantee)"
        );
        0
    }
}

pub(crate) fn signals() -> std::io::Result<impl std::future::Future<Output = std::io::Result<()>>> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        Ok(async move {
            tokio::select! { _ = term.recv() => Ok(()), _ = interrupt.recv() => Ok(()) }
        })
    }
    #[cfg(not(unix))]
    {
        Ok(tokio::signal::ctrl_c())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn runtime_failure_skips_not_serving_delay() {
        let shutdown = CancellationToken::new();
        let start = Instant::now();

        stop_transport(&shutdown, Duration::from_secs(5), true).await;

        assert!(shutdown.is_cancelled());
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn clean_signal_keeps_not_serving_delay() {
        let shutdown = CancellationToken::new();
        let delay = Duration::from_secs(5);
        let start = Instant::now();

        tokio::join!(stop_transport(&shutdown, delay, false), async {
            shutdown.cancelled().await;
            assert_eq!(start.elapsed(), delay);
        });
    }
}
