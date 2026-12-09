//! The console sink: records printed again on stdout and stderr.

use std::future::Future;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use encore_log_files::Stream;
use encore_telemetry::log_format::Encoder;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use super::Sink;
use crate::entry::Entry;

/// How long one write may block before its lines are dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Prints each record in a console encoder, labeled with its service, on the
/// stream it was printed on.
///
/// A write gets 5 s. Once one has not been taken, later writes
/// to that stream are offered once and dropped unless taken at once, until
/// one is: a wedged stream costs one timeout, not one per batch. Lines not
/// written in full are dropped; one written in part is ended before the
/// next.
pub struct ConsoleSink {
    encoder: Encoder,
    stdout: Writer,
    stderr: Writer,
    buf: Vec<u8>,
    /// Where each line in `buf` ends.
    ends: Vec<usize>,
}

type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

struct Writer {
    out: BoxWrite,
    timeout: Duration,
    /// A write was not taken; the next ones are not waited for.
    wedged: bool,
    /// A line was written in part; a newline goes first.
    torn: bool,
}

impl ConsoleSink {
    pub fn new(
        encoder: Encoder,
        stdout: impl AsyncWrite + Send + Unpin + 'static,
        stderr: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        let writer = |out: BoxWrite| Writer {
            out,
            timeout: WRITE_TIMEOUT,
            wedged: false,
            torn: false,
        };
        ConsoleSink {
            encoder,
            stdout: writer(Box::new(stdout)),
            stderr: writer(Box::new(stderr)),
            buf: Vec::new(),
            ends: Vec::new(),
        }
    }

    /// On this process's stdout and stderr.
    pub fn stdio(encoder: Encoder) -> Self {
        Self::new(encoder, tokio::io::stdout(), tokio::io::stderr())
    }

    /// Writes block for at most `timeout` instead of 5 s.
    pub fn with_write_timeout(mut self, timeout: Duration) -> Self {
        self.stdout.timeout = timeout;
        self.stderr.timeout = timeout;
        self
    }
}

#[async_trait]
impl Sink for ConsoleSink {
    fn name(&self) -> &str {
        "console"
    }

    /// Consecutive records of one stream are written at once.
    async fn write(&mut self, entries: &[Entry]) -> u64 {
        let mut dropped = 0;
        for run in entries.chunk_by(|a, b| a.stream == b.stream) {
            self.buf.clear();
            self.ends.clear();
            for entry in run {
                if let Some(line) = self.encoder.encode(&entry.record) {
                    self.buf.extend_from_slice(&line);
                    self.ends.push(self.buf.len());
                }
            }
            if self.ends.is_empty() {
                continue;
            }
            let writer = match run[0].stream {
                Stream::Stdout => &mut self.stdout,
                Stream::Stderr => &mut self.stderr,
            };
            dropped += writer.write(&self.buf, &self.ends).await;
        }
        dropped
    }

    async fn flush(&mut self) -> u64 {
        for writer in [&mut self.stdout, &mut self.stderr] {
            if !writer.wedged {
                let _ = tokio::time::timeout(writer.timeout, writer.out.flush()).await;
            }
        }
        0
    }
}

impl Writer {
    /// Write `lines`, each ending at its offset in `ends`. Returns how many
    /// were not written in full.
    async fn write(&mut self, lines: &[u8], ends: &[usize]) -> u64 {
        let mut written = 0;
        let wedged = self.wedged;
        let all = {
            let (out, torn, written) = (&mut self.out, &mut self.torn, &mut written);
            let all = async move {
                if *torn {
                    out.write_all(b"\n").await?;
                    *torn = false;
                }
                while *written < lines.len() {
                    match out.write(&lines[*written..]).await? {
                        0 => return Err(std::io::ErrorKind::WriteZero.into()),
                        n => *written += n,
                    }
                }
                Ok::<_, std::io::Error>(())
            };
            if wedged {
                poll_once(all).await
            } else {
                tokio::time::timeout(self.timeout, all).await.ok()
            }
        };
        if written > 0 {
            self.torn = ends.binary_search(&written).is_err();
        }
        match all {
            Some(Ok(())) => {
                if self.wedged {
                    tracing::info!("log output resumed after dropping lines");
                    self.wedged = false;
                }
            }
            _ => {
                if !self.wedged {
                    tracing::warn!("log output is not being read; dropping lines until it is");
                    self.wedged = true;
                }
            }
        }
        ends.iter().filter(|&&end| end > written).count() as u64
    }
}

/// `future`'s output if it is ready when first polled.
async fn poll_once<F: Future>(future: F) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(output) => Poll::Ready(Some(output)),
        Poll::Pending => Poll::Ready(None),
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::Context;
    use std::time::SystemTime;

    use encore_telemetry::log_format::Record;

    use super::*;

    fn entry(stream: Stream, body: &str) -> Entry {
        Entry::in_process(
            Record {
                body: Some(body.into()),
                service: Some("users".into()),
                ..Default::default()
            },
            SystemTime::UNIX_EPOCH,
        )
        .with_stream(stream)
    }

    impl Entry {
        fn with_stream(mut self, stream: Stream) -> Self {
            self.stream = stream;
            self
        }
    }

    /// Takes nothing, and never wakes anyone.
    struct Wedged;

    impl AsyncWrite for Wedged {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn records_go_to_their_stream() {
        let (out, mut out_rx) = tokio::io::duplex(4096);
        let (err, mut err_rx) = tokio::io::duplex(4096);
        let mut sink = ConsoleSink::new(Encoder::Json, out, err);
        let dropped = sink
            .write(&[
                entry(Stream::Stdout, "a"),
                entry(Stream::Stdout, "b"),
                entry(Stream::Stderr, "c"),
            ])
            .await;
        assert_eq!(dropped, 0);
        drop(sink);

        assert_eq!(bodies(&mut out_rx).await, ["a", "b"]);
        assert_eq!(bodies(&mut err_rx).await, ["c"]);
    }

    async fn bodies(rx: &mut tokio::io::DuplexStream) -> Vec<String> {
        let mut s = String::new();
        tokio::io::AsyncReadExt::read_to_string(rx, &mut s)
            .await
            .unwrap();
        s.lines()
            .map(|l| {
                encore_telemetry::log_format::parse(l.as_bytes())
                    .into_record()
                    .body
                    .unwrap()
            })
            .collect()
    }

    /// Takes up to `room` bytes, then nothing until given more.
    #[derive(Clone, Default)]
    struct Trickle(Arc<Mutex<(Vec<u8>, usize)>>);

    impl Trickle {
        fn give(&self, room: usize) {
            self.0.lock().unwrap().1 = room;
        }

        fn lines(&self) -> Vec<String> {
            let taken = self.0.lock().unwrap().0.clone();
            String::from_utf8(taken)
                .unwrap()
                .lines()
                .map(
                    |l| match encore_telemetry::log_format::parse(l.as_bytes()) {
                        encore_telemetry::log_format::Parsed::Json(r) => r.body.unwrap(),
                        _ => format!("torn: {l}"),
                    },
                )
                .collect()
        }
    }

    impl AsyncWrite for Trickle {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let mut s = self.0.lock().unwrap();
            let n = buf.len().min(s.1);
            if n == 0 {
                return Poll::Pending;
            }
            s.0.extend_from_slice(&buf[..n]);
            s.1 -= n;
            Poll::Ready(Ok(n))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_torn_line_is_ended_before_the_next() {
        let out = Trickle::default();
        let (err, _err_rx) = tokio::io::duplex(4096);
        let mut sink = ConsoleSink::new(Encoder::Json, out.clone(), err);
        let records = [
            entry(Stream::Stdout, "a"),
            entry(Stream::Stdout, "b"),
            entry(Stream::Stdout, "c"),
        ];
        let a = Encoder::Json.encode(&records[0].record).unwrap().len();
        out.give(a + 3);
        // `b` torn, `c` not written.
        assert_eq!(sink.write(&records).await, 2);
        out.give(usize::MAX);
        assert_eq!(sink.write(&[entry(Stream::Stdout, "d")]).await, 0);
        let lines = out.lines();
        assert_eq!(lines[0], "a");
        assert!(lines[1].starts_with("torn: "), "{lines:?}");
        assert_eq!(lines[2], "d");
        assert_eq!(lines.len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wedged_stream_costs_one_timeout() {
        let (err, _err_rx) = tokio::io::duplex(4096);
        let mut sink = ConsoleSink::new(Encoder::Json, Wedged, err);
        let started = tokio::time::Instant::now();
        let out = |body| [entry(Stream::Stdout, body)];
        assert_eq!(sink.write(&out("one")).await, 1);
        assert_eq!(sink.write(&out("two")).await, 1);
        assert_eq!(started.elapsed(), WRITE_TIMEOUT);
        // The other stream is unaffected.
        assert_eq!(sink.write(&[entry(Stream::Stderr, "x")]).await, 0);
        assert_eq!(sink.flush().await, 0);
    }
}
