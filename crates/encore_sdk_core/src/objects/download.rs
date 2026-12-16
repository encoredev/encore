use std::pin::Pin;

use bytes::Bytes;
use futures::StreamExt;

use super::{DownloadStream, Error};

/// A streaming download for hosts that cross an async boundary per chunk.
pub struct DownloadReader {
    length: u64,
    chunks: futures::stream::Peekable<DownloadStream>,
    started: bool,
}

impl DownloadReader {
    pub(super) fn new(stream: DownloadStream, length: u64) -> Self {
        Self {
            length,
            chunks: stream.peekable(),
            started: false,
        }
    }

    /// Combine small, available chunks in one trip to the host event loop.
    /// Never split a provider chunk or wait for the next one to arrive.
    pub async fn next(&mut self) -> Option<Result<Bytes, Error>> {
        const MAX_BYTES: usize = 64 * 1024;
        const MAX_CHUNKS: usize = 64;

        // Hand the first chunk straight to the caller. Even a large
        // transfer may start with a short read alongside the headers.
        let chunk = self.chunks.next().await;
        if !self.started {
            self.started = true;
            return chunk;
        }
        let first = match chunk {
            Some(Ok(chunk)) if !chunk.is_empty() && chunk.len() < MAX_BYTES => chunk,
            other => return other,
        };
        let mut data = Vec::new();
        let mut remaining = MAX_BYTES - first.len();
        for _ in 1..MAX_CHUNKS {
            // Hyper can hand off HTTP/1 frames one at a time. Give the
            // connection a turn. Leave any error for the following call
            // so the caller still receives the bytes before it.
            let pinned = Pin::new(&mut self.chunks);
            let available = pinned.next_if(|item| {
                item.as_ref()
                    .is_ok_and(|b| !b.is_empty() && b.len() <= remaining)
            });
            let next = tokio::select! {
                biased;
                next = available => next,
                _ = tokio::task::yield_now() => break,
            };
            let Some(Ok(chunk)) = next else { break };
            if data.is_empty() {
                data.extend_from_slice(&first);
            }
            data.extend_from_slice(&chunk);
            remaining -= chunk.len();
            if remaining == 0 {
                break;
            }
        }
        Some(Ok(if data.is_empty() { first } else { data.into() }))
    }

    /// The rest of the download, in one piece.
    pub async fn read(&mut self) -> Result<Vec<u8>, Error> {
        // Sized up front, but never by more than this on the provider's word.
        const MAX_PREALLOC: u64 = 8 << 20;
        let mut bytes = Vec::with_capacity(self.length.min(MAX_PREALLOC) as usize);
        while let Some(chunk) = self.chunks.next().await {
            bytes.extend_from_slice(&chunk?);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn download(items: Vec<Result<Bytes, Error>>) -> DownloadReader {
        let stream: DownloadStream = Box::pin(futures::stream::iter(items));
        DownloadReader::new(stream, 0)
    }

    #[tokio::test]
    async fn a_download_returns_data_before_a_later_error() {
        let mut stream = download(vec![
            Ok(Bytes::from_static(b"first")),
            Ok(Bytes::from_static(b"ab")),
            Ok(Bytes::from_static(b"cd")),
            Err(Error::NotFound),
        ]);
        assert_eq!(stream.next().await.unwrap().unwrap(), "first");
        assert_eq!(stream.next().await.unwrap().unwrap(), "abcd");
        // read() can take over from iteration at any point.
        assert!(matches!(stream.read().await, Err(Error::NotFound)));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn iteration_delivers_a_buffered_error_on_the_next_pull() {
        let mut stream = download(vec![
            Ok(Bytes::from_static(b"first")),
            Ok(Bytes::from_static(b"ab")),
            Ok(Bytes::from_static(b"cd")),
            Err(Error::NotFound),
        ]);
        assert_eq!(stream.next().await.unwrap().unwrap(), "first");
        assert_eq!(stream.next().await.unwrap().unwrap(), "abcd");
        assert!(matches!(stream.next().await, Some(Err(Error::NotFound))));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn a_download_does_not_wait_to_fill_a_chunk() {
        let stream: DownloadStream = Box::pin(
            futures::stream::iter([
                Ok(Bytes::from_static(b"first")),
                Ok(Bytes::from_static(b"available")),
            ])
            .chain(futures::stream::pending()),
        );
        let mut stream = DownloadReader::new(stream, 0);
        assert_eq!(stream.next().await.unwrap().unwrap(), "first");
        let data = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("waited for a second chunk");
        assert_eq!(data.unwrap().unwrap(), "available");
    }

    #[tokio::test]
    async fn read_keeps_the_chunk_that_did_not_fit() {
        let almost_full = Bytes::from(vec![1; 64 * 1024 - 1]);
        let rest = Bytes::from_static(b"yz");
        let mut stream = download(vec![
            Ok(Bytes::from_static(b"first")),
            Ok(almost_full.clone()),
            Ok(rest.clone()),
        ]);
        assert_eq!(stream.next().await.unwrap().unwrap(), "first");
        assert_eq!(stream.next().await.unwrap().unwrap(), almost_full);
        assert_eq!(stream.read().await.unwrap(), rest);
        assert!(stream.read().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn download_batches_are_bounded_and_keep_chunk_order() {
        let mut items: Vec<_> = (0..66).map(|_| Ok(Bytes::from_static(b"x"))).collect();
        let large = Bytes::from(vec![42; 64 * 1024 + 1]);
        items.extend([
            Ok(large.clone()),
            Ok(Bytes::new()),
            Ok(Bytes::from_static(b"tail")),
        ]);
        let mut stream = download(items);
        assert_eq!(stream.next().await.unwrap().unwrap(), "x");
        assert_eq!(stream.next().await.unwrap().unwrap(), vec![b'x'; 64]);
        assert_eq!(stream.next().await.unwrap().unwrap(), "x");
        assert_eq!(stream.next().await.unwrap().unwrap(), large);
        assert!(stream.next().await.unwrap().unwrap().is_empty());
        assert_eq!(stream.next().await.unwrap().unwrap(), "tail");
        assert!(stream.next().await.is_none());
    }
}
