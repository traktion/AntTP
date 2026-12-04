use std::pin::Pin;
use std::task::{Context, Poll};
use bytes::Bytes;
use futures_core::Stream;
use log::warn;

/// Wraps a byte stream so that it yields no more than `limit` bytes in total.
///
/// Guards against an upstream stream returning more data than was requested (e.g. a range read
/// that overruns `range_to`), which could otherwise leak neighbouring data into a response or
/// produce a response that does not match its `Content-Range`. Once the limit is reached, the
/// inner stream is not polled again, so no further data is fetched.
pub struct LimitedStream<S> {
    inner: S,
    remaining: u64,
    truncated: bool,
}

impl<S> LimitedStream<S> {
    pub fn new(inner: S, limit: u64) -> Self {
        Self { inner, remaining: limit, truncated: false }
    }

    /// Limit for an inclusive byte range `range_from..=range_to`.
    pub fn for_range(inner: S, range_from: u64, range_to: u64) -> Self {
        Self::new(inner, range_to.saturating_sub(range_from).saturating_add(1))
    }

    pub fn remaining(&self) -> u64 {
        self.remaining
    }
}

impl<S, E> Stream for LimitedStream<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    type Item = Result<Bytes, E>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(mut bytes))) => {
                let len = bytes.len() as u64;
                if len > self.remaining {
                    if !self.truncated {
                        warn!("stream returned more bytes than expected: truncating [{}] byte item to [{}] bytes", len, self.remaining);
                        self.truncated = true;
                    }
                    bytes.truncate(self.remaining as usize);
                    self.remaining = 0;
                } else {
                    self.remaining -= len;
                }
                Poll::Ready(Some(Ok(bytes)))
            }
            other => other,
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.remaining == 0 {
            (0, Some(0))
        } else {
            let (_, upper) = self.inner.size_hint();
            (0, upper)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{stream, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    type Item = Result<Bytes, String>;

    fn items(chunks: &[&[u8]]) -> Vec<Item> {
        chunks.iter().map(|c| Ok(Bytes::copy_from_slice(c))).collect()
    }

    async fn collect(mut s: LimitedStream<impl Stream<Item = Item> + Unpin>) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(item) = s.next().await {
            out.extend_from_slice(&item.unwrap());
        }
        out
    }

    #[actix_web::test]
    async fn test_exact_length_passes_through() {
        let s = LimitedStream::new(stream::iter(items(&[b"abc", b"def"])), 6);
        assert_eq!(collect(s).await, b"abcdef");
    }

    #[actix_web::test]
    async fn test_truncates_single_oversized_item() {
        let s = LimitedStream::new(stream::iter(items(&[b"abcdefgh"])), 5);
        assert_eq!(collect(s).await, b"abcde");
    }

    #[actix_web::test]
    async fn test_truncates_overrun_across_items() {
        let s = LimitedStream::new(stream::iter(items(&[b"abc", b"def", b"ghi", b"jkl"])), 7);
        assert_eq!(collect(s).await, b"abcdefg");
    }

    #[actix_web::test]
    async fn test_short_stream_is_not_padded() {
        let s = LimitedStream::new(stream::iter(items(&[b"abc"])), 10);
        assert_eq!(collect(s).await, b"abc");
    }

    #[actix_web::test]
    async fn test_zero_limit_yields_nothing() {
        let s = LimitedStream::new(stream::iter(items(&[b"abc"])), 0);
        assert!(collect(s).await.is_empty());
    }

    #[actix_web::test]
    async fn test_for_range_is_inclusive() {
        let s = LimitedStream::for_range(stream::iter(items(&[b"0123456789"])), 2, 5);
        assert_eq!(s.remaining(), 4);
        assert_eq!(collect(s).await, b"0123");
    }

    #[actix_web::test]
    async fn test_errors_pass_through() {
        let inner = stream::iter(vec![Ok(Bytes::from_static(b"ab")), Err("boom".to_string())]);
        let mut s = LimitedStream::new(inner, 10);
        assert_eq!(s.next().await.unwrap().unwrap(), Bytes::from_static(b"ab"));
        assert_eq!(s.next().await.unwrap().unwrap_err(), "boom");
    }

    #[actix_web::test]
    async fn test_inner_not_polled_after_limit() {
        let polls = Arc::new(AtomicUsize::new(0));
        let counter = polls.clone();
        let inner = stream::iter(items(&[b"abc", b"def", b"ghi"])).inspect(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let s = LimitedStream::new(Box::pin(inner), 4);
        assert_eq!(collect(s).await, b"abcd");
        assert_eq!(polls.load(Ordering::SeqCst), 2);
    }
}
