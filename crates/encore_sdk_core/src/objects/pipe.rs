//! The pipe a host writes a streamed upload's data into, a chunk at a time,
//! for the upload to read.
//!
//! Its end is the end of the data only when the writer finishes it. A writer
//! dropped unfinished (an upload abandoned, closed or dropped) is an error to
//! the reader: the upload must fail rather than store what had arrived. It is
//! not enough to cancel the upload before dropping the writer, because the
//! upload runs in tasks that outlive its caller's (the provider's own, and
//! the HTTP client's connection), and one of them may read on and take the
//! closed pipe for the end of the data.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};

/// A pipe that holds up to `capacity` bytes written and not yet read.
pub fn upload_pipe(capacity: usize) -> (UploadWriter, UploadReader) {
    let (writer, reader) = tokio::io::duplex(capacity);
    let finished = Arc::new(AtomicBool::new(false));
    (
        UploadWriter {
            pipe: writer,
            finished: finished.clone(),
        },
        UploadReader {
            pipe: reader,
            finished,
        },
    )
}

/// Where an upload's data is written. Dropped without `finish`, it fails the
/// upload.
pub struct UploadWriter {
    pipe: DuplexStream,
    finished: Arc<AtomicBool>,
}

impl UploadWriter {
    /// Ends the data: the reader reaches its end once it has read what was
    /// written.
    pub fn finish(self) {
        // Set before the pipe closes, so a reader that sees it closed sees
        // this too.
        self.finished.store(true, Ordering::Release);
    }
}

impl AsyncWrite for UploadWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.pipe).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

/// What an upload reads its data from.
pub struct UploadReader {
    pipe: DuplexStream,
    finished: Arc<AtomicBool>,
}

impl AsyncRead for UploadReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.pipe).poll_read(cx, buf))?;
        let at_end = buf.filled().len() == before && buf.remaining() > 0;
        if at_end && !self.finished.load(Ordering::Acquire) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the upload was abandoned before its data ended",
            )));
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn finished_data_ends() {
        let (mut writer, mut reader) = upload_pipe(16);
        writer.write_all(b"abc").await.unwrap();
        writer.finish();
        let mut all = Vec::new();
        reader.read_to_end(&mut all).await.unwrap();
        assert_eq!(all, b"abc");
    }

    #[tokio::test]
    async fn data_dropped_unfinished_is_an_error_after_what_was_written() {
        let (mut writer, mut reader) = upload_pipe(16);
        writer.write_all(b"abc").await.unwrap();
        drop(writer);
        let mut start = [0; 3];
        reader.read_exact(&mut start).await.unwrap();
        assert_eq!(&start, b"abc");
        let err = reader.read(&mut [0; 8]).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn shutting_the_writer_down_does_not_finish_it() {
        let (mut writer, mut reader) = upload_pipe(16);
        writer.shutdown().await.unwrap();
        assert!(reader.read_to_end(&mut Vec::new()).await.is_err());
    }
}
