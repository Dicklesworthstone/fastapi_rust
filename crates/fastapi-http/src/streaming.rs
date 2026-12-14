//! Streaming response body support.
//!
//! This module provides helpers for streaming large response bodies with:
//!
//! - **Memory-bounded buffering**: Configurable chunk sizes to control memory usage
//! - **Cancel-aware streaming**: Integration with asupersync Cx for graceful cancellation
//! - **File streaming**: Efficient file streaming without loading entire files into memory
//! - **Backpressure**: Works with asupersync's checkpoint system
//!
//! # Example
//!
//! ```ignore
//! use asupersync::Cx;
//! use fastapi_http::streaming::{FileStream, StreamConfig};
//! use fastapi_core::{Response, ResponseBody};
//!
//! fn stream_file(cx: &Cx) -> std::io::Result<Response> {
//!     let config = StreamConfig::default();
//!     let stream = FileStream::open("large_file.bin", cx.clone(), config)?;
//!     Ok(Response::ok()
//!         .header("content-type", b"application/octet-stream".to_vec())
//!         .body(ResponseBody::try_stream(stream)))
//! }
//! ```

use asupersync::Cx;
use asupersync::stream::Stream;
pub use fastapi_core::{
    DEFAULT_CHUNK_SIZE, DEFAULT_MAX_BUFFER_SIZE, FileStream, StreamConfig, StreamError,
};
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

/// A fallible stream that respects cancellation via Cx.
///
/// Cancellation and source failures are returned once before the stream ends.
/// The wrapped stream is dropped before that failure is observed by the caller,
/// and it is never polled again after a failure or normal completion.
/// Cancellation wakes an idle source's consumer and takes precedence over output
/// produced by the same poll that observes cancellation.
///
/// This enables handling of:
/// - Client disconnects
/// - Request timeouts (budget exhaustion)
/// - Server shutdown
pub struct CancelAwareStream<S> {
    inner: Option<S>,
    cx: Cx,
    cancellation: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    cancelled: bool,
}

impl<S> CancelAwareStream<S> {
    /// Create a cancel-aware wrapper around a fallible stream.
    pub fn new(inner: S, cx: Cx) -> Self {
        Self {
            inner: Some(inner),
            cx,
            cancellation: None,
            cancelled: false,
        }
    }

    /// Check if the stream was cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    fn finish(&mut self) {
        let source = self.inner.take();
        self.cancellation = None;
        drop(source);
    }

    fn fail<T>(&mut self, error: StreamError) -> Poll<Option<Result<T, StreamError>>> {
        self.cancelled = matches!(&error, StreamError::Cancelled);
        self.finish();
        Poll::Ready(Some(Err(error)))
    }

    fn poll_cancelled(&mut self, task: &mut Context<'_>) -> bool {
        if self.cx.is_cancel_requested() {
            return true;
        }
        if self.cancellation.is_none() {
            let context = self.cx.clone();
            self.cancellation = Some(Box::pin(async move { context.cancelled().await }));
        }
        self.cancellation
            .as_mut()
            .unwrap()
            .as_mut()
            .poll(task)
            .is_ready()
    }
}

impl<S, T> Stream for CancelAwareStream<S>
where
    S: Stream<Item = Result<T, StreamError>> + Unpin,
{
    type Item = Result<T, StreamError>;

    fn poll_next(self: Pin<&mut Self>, ctx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.inner.is_none() {
            return Poll::Ready(None);
        }

        if this.poll_cancelled(ctx) {
            return this.fail(StreamError::Cancelled);
        }

        let next =
            Pin::new(this.inner.as_mut().expect("active stream owns its source")).poll_next(ctx);
        // The producer may request cancellation while returning data or EOF.
        // Neither is successful response progress once cancellation wins.
        if this.cx.is_cancel_requested() {
            return this.fail(StreamError::Cancelled);
        }
        match next {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(item))) => Poll::Ready(Some(Ok(item))),
            Poll::Ready(Some(Err(error))) => this.fail(error),
            Poll::Ready(None) => {
                this.finish();
                Poll::Ready(None)
            }
        }
    }
}

/// A stream that yields chunks from an in-memory buffer.
///
/// Useful for testing or streaming pre-loaded data in chunks.
pub struct ChunkedBytes {
    data: Vec<u8>,
    position: usize,
    chunk_size: usize,
}

impl ChunkedBytes {
    /// Create a new chunked bytes stream.
    #[must_use]
    pub fn new(data: Vec<u8>, chunk_size: usize) -> Self {
        Self {
            data,
            position: 0,
            chunk_size: chunk_size.max(1),
        }
    }

    /// Create a chunked bytes stream with default chunk size.
    #[must_use]
    pub fn with_default_chunks(data: Vec<u8>) -> Self {
        Self::new(data, DEFAULT_CHUNK_SIZE)
    }

    /// Returns the total size of the data.
    #[must_use]
    pub fn total_size(&self) -> usize {
        self.data.len()
    }

    /// Returns the remaining bytes.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.position)
    }
}

impl Stream for ChunkedBytes {
    type Item = Vec<u8>;

    fn poll_next(mut self: Pin<&mut Self>, _ctx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.position >= self.data.len() {
            return Poll::Ready(None);
        }

        let end = (self.position + self.chunk_size).min(self.data.len());
        let chunk = self.data[self.position..end].to_vec();
        self.position = end;

        Poll::Ready(Some(chunk))
    }
}

/// Extension trait for creating streaming response bodies.
pub trait StreamingResponseExt {
    /// Create a streaming response from a file.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the file to stream
    /// * `cx` - Capability context
    /// * `content_type` - MIME type for the Content-Type header
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened.
    fn stream_file<P: AsRef<Path>>(
        path: P,
        cx: Cx,
        content_type: &[u8],
    ) -> io::Result<fastapi_core::Response>;

    /// Create a streaming response from a file with custom config.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened.
    fn stream_file_with_config<P: AsRef<Path>>(
        path: P,
        cx: Cx,
        content_type: &[u8],
        config: StreamConfig,
    ) -> io::Result<fastapi_core::Response>;

    /// Create a 206 Partial Content response for a byte range of a file.
    ///
    /// This is used to handle HTTP Range requests for partial content delivery.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the file
    /// * `range` - Byte range to serve; an oversized end is clamped to EOF
    /// * `total_size` - Expected file size, checked against the opened handle
    /// * `cx` - Capability context
    /// * `content_type` - MIME type for the Content-Type header
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened or seeked, the range is
    /// reversed or unsatisfiable, or `total_size` differs from the opened file.
    fn stream_file_range<P: AsRef<Path>>(
        path: P,
        range: crate::range::ByteRange,
        total_size: u64,
        cx: Cx,
        content_type: &[u8],
    ) -> io::Result<fastapi_core::Response>;

    /// Create a 206 Partial Content response with custom streaming config.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened or seeked, the range is
    /// reversed or unsatisfiable, or `total_size` differs from the opened file.
    fn stream_file_range_with_config<P: AsRef<Path>>(
        path: P,
        range: crate::range::ByteRange,
        total_size: u64,
        cx: Cx,
        content_type: &[u8],
        config: StreamConfig,
    ) -> io::Result<fastapi_core::Response>;
}

impl StreamingResponseExt for fastapi_core::Response {
    fn stream_file<P: AsRef<Path>>(
        path: P,
        cx: Cx,
        content_type: &[u8],
    ) -> io::Result<fastapi_core::Response> {
        Self::stream_file_with_config(path, cx, content_type, StreamConfig::default())
    }

    fn stream_file_with_config<P: AsRef<Path>>(
        path: P,
        cx: Cx,
        content_type: &[u8],
        config: StreamConfig,
    ) -> io::Result<fastapi_core::Response> {
        let stream = FileStream::open(path, cx, config)?;

        Ok(fastapi_core::Response::ok()
            .header("content-type", content_type.to_vec())
            .header("accept-ranges", b"bytes".to_vec())
            .header(
                "content-length",
                stream.file_size().to_string().into_bytes(),
            )
            .body(fastapi_core::ResponseBody::try_stream(stream)))
    }

    fn stream_file_range<P: AsRef<Path>>(
        path: P,
        range: crate::range::ByteRange,
        total_size: u64,
        cx: Cx,
        content_type: &[u8],
    ) -> io::Result<fastapi_core::Response> {
        Self::stream_file_range_with_config(
            path,
            range,
            total_size,
            cx,
            content_type,
            StreamConfig::default(),
        )
    }

    fn stream_file_range_with_config<P: AsRef<Path>>(
        path: P,
        range: crate::range::ByteRange,
        total_size: u64,
        cx: Cx,
        content_type: &[u8],
        config: StreamConfig,
    ) -> io::Result<fastapi_core::Response> {
        let mut stream = FileStream::open(path, cx, config)?;
        if total_size != stream.file_size() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "expected file size {total_size}, opened file has {} bytes",
                    stream.file_size()
                ),
            ));
        }
        let range = crate::range::RangeSpec::FromTo {
            start: range.start,
            end: range.end,
        }
        .resolve(stream.file_size())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        stream.select_range(range.start, range.len())?;

        Ok(fastapi_core::Response::partial_content()
            .header("content-type", content_type.to_vec())
            .header("accept-ranges", b"bytes".to_vec())
            .header(
                "content-range",
                range.content_range_header(stream.file_size()).into_bytes(),
            )
            .header(
                "content-length",
                stream.remaining().to_string().into_bytes(),
            )
            .body(fastapi_core::ResponseBody::try_stream(stream)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Waker;

    fn noop_waker() -> Waker {
        Waker::noop().clone()
    }

    fn file_fixture(name: &str, contents: &[u8]) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "fastapi-streaming-{name}-{}-{id}",
            std::process::id()
        ));
        std::fs::write(&path, contents).expect("write test file");
        path
    }

    fn response_header<'a>(response: &'a fastapi_core::Response, name: &str) -> &'a [u8] {
        response
            .headers()
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .unwrap_or_else(|| panic!("missing response header: {name}"))
            .1
            .as_slice()
    }

    fn collect_file_response(response: fastapi_core::Response, max_chunk_size: usize) -> Vec<u8> {
        let (_, _, body) = response.into_parts();
        let fastapi_core::ResponseBody::Stream(mut stream) = body else {
            panic!("expected a streaming file response");
        };
        let waker = noop_waker();
        let mut ctx = Context::from_waker(&waker);
        let mut bytes = Vec::new();
        loop {
            match stream.as_mut().poll_next(&mut ctx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    assert!(!chunk.is_empty());
                    assert!(
                        chunk.len() <= max_chunk_size,
                        "file chunk exceeded its bound"
                    );
                    bytes.extend_from_slice(&chunk);
                }
                Poll::Ready(Some(Err(error))) => panic!("unexpected file stream failure: {error}"),
                Poll::Ready(None) => return bytes,
                Poll::Pending => {}
            }
        }
    }

    #[test]
    fn stream_config_defaults() {
        let config = StreamConfig::default();
        assert_eq!(config.chunk_size(), DEFAULT_CHUNK_SIZE);
        assert_eq!(config.max_buffer_size(), DEFAULT_MAX_BUFFER_SIZE);
        assert!(config.checkpoint_enabled());
    }

    #[test]
    fn stream_config_custom() {
        let config = StreamConfig::new()
            .with_chunk_size(1024)
            .with_max_buffer_size(2048)
            .with_checkpoint(false);

        assert_eq!(config.chunk_size(), 1024);
        assert_eq!(config.max_buffer_size(), 2048);
        assert!(!config.checkpoint_enabled());
    }

    #[test]
    fn stream_config_minimum_chunk_size() {
        let config = StreamConfig::new().with_chunk_size(100);
        // Should be clamped to minimum of 1KB
        assert_eq!(config.chunk_size(), 1024);
    }

    #[test]
    fn chunked_bytes_basic() {
        let data = b"Hello, World!".to_vec();
        let mut stream = ChunkedBytes::new(data.clone(), 5);

        assert_eq!(stream.total_size(), 13);
        assert_eq!(stream.remaining(), 13);

        let waker = noop_waker();
        let mut ctx = Context::from_waker(&waker);

        // Chunk 1: "Hello"
        let chunk = Pin::new(&mut stream).poll_next(&mut ctx);
        assert_eq!(chunk, Poll::Ready(Some(b"Hello".to_vec())));
        assert_eq!(stream.remaining(), 8);

        // Chunk 2: ", Wor"
        let chunk = Pin::new(&mut stream).poll_next(&mut ctx);
        assert_eq!(chunk, Poll::Ready(Some(b", Wor".to_vec())));

        // Chunk 3: "ld!"
        let chunk = Pin::new(&mut stream).poll_next(&mut ctx);
        assert_eq!(chunk, Poll::Ready(Some(b"ld!".to_vec())));

        // End
        let chunk = Pin::new(&mut stream).poll_next(&mut ctx);
        assert_eq!(chunk, Poll::Ready(None));
    }

    #[test]
    fn chunked_bytes_empty() {
        let mut stream = ChunkedBytes::new(Vec::new(), 5);
        let waker = noop_waker();
        let mut ctx = Context::from_waker(&waker);

        let chunk = Pin::new(&mut stream).poll_next(&mut ctx);
        assert_eq!(chunk, Poll::Ready(None));
    }

    #[test]
    fn chunked_bytes_exact_chunk_size() {
        let data = b"12345".to_vec();
        let mut stream = ChunkedBytes::new(data, 5);

        let waker = noop_waker();
        let mut ctx = Context::from_waker(&waker);

        // Should yield one full chunk
        let chunk = Pin::new(&mut stream).poll_next(&mut ctx);
        assert_eq!(chunk, Poll::Ready(Some(b"12345".to_vec())));

        // Then end
        let chunk = Pin::new(&mut stream).poll_next(&mut ctx);
        assert_eq!(chunk, Poll::Ready(None));
    }

    #[test]
    fn cancel_aware_stream_propagates_items_and_stays_complete() {
        let inner = asupersync::stream::iter(vec![Ok::<_, StreamError>(1), Ok(2), Ok(3)]);
        let cx = Cx::for_testing();
        let mut stream = CancelAwareStream::new(inner, cx.clone());

        let waker = noop_waker();
        let mut ctx = Context::from_waker(&waker);
        for expected in [1, 2, 3] {
            let Poll::Ready(Some(Ok(item))) = Pin::new(&mut stream).poll_next(&mut ctx) else {
                panic!("expected the next source item");
            };
            assert_eq!(item, expected);
        }
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut ctx),
            Poll::Ready(None)
        ));

        // A completed stream must not produce a new error after cancellation.
        cx.set_cancel_requested(true);
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut ctx),
            Poll::Ready(None)
        ));
        assert!(!stream.is_cancelled());
    }

    struct TrackedSource {
        step: usize,
        fail: bool,
        dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Stream for TrackedSource {
        type Item = Result<Vec<u8>, StreamError>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.step += 1;
            match self.step {
                1 => Poll::Ready(Some(Ok(b"prefix".to_vec()))),
                2 if self.fail => Poll::Ready(Some(Err(StreamError::BufferFull))),
                _ => panic!("cancelled or failed source must not be polled again"),
            }
        }
    }

    impl Drop for TrackedSource {
        fn drop(&mut self) {
            self.dropped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn cancel_aware_stream_drops_source_and_fuses_after_failure_or_cancellation() {
        for cancel in [false, true] {
            let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cx = Cx::for_testing();
            let mut stream = CancelAwareStream::new(
                TrackedSource {
                    step: 0,
                    fail: !cancel,
                    dropped: std::sync::Arc::clone(&dropped),
                },
                cx.clone(),
            );
            let waker = noop_waker();
            let mut ctx = Context::from_waker(&waker);
            let Poll::Ready(Some(Ok(prefix))) = Pin::new(&mut stream).poll_next(&mut ctx) else {
                panic!("expected the prefix before failure");
            };
            assert_eq!(prefix, b"prefix");
            if cancel {
                cx.set_cancel_requested(true);
            }
            let Poll::Ready(Some(Err(error))) = Pin::new(&mut stream).poll_next(&mut ctx) else {
                panic!("failure must be explicit instead of a successful EOF");
            };
            if cancel {
                assert!(matches!(error, StreamError::Cancelled));
            } else {
                assert!(matches!(error, StreamError::BufferFull));
            }
            assert_eq!(stream.is_cancelled(), cancel);
            assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
            for _ in 0..2 {
                assert!(matches!(
                    Pin::new(&mut stream).poll_next(&mut ctx),
                    Poll::Ready(None)
                ));
            }
        }
    }

    mod cancellation_wake {
        use super::*;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::Wake;

        #[derive(Default)]
        struct WakeCount(AtomicUsize);

        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        #[derive(Default)]
        struct SourceCounts {
            polls: AtomicUsize,
            drops: AtomicUsize,
        }

        #[derive(Clone, Copy)]
        enum Step {
            Pending,
            Item,
            End,
            Error,
        }

        struct Source {
            step: Step,
            cancel: Option<Cx>,
            prefix: bool,
            counts: Arc<SourceCounts>,
        }

        impl Source {
            fn new(step: Step, counts: &Arc<SourceCounts>) -> Self {
                Self {
                    step,
                    cancel: None,
                    prefix: false,
                    counts: Arc::clone(counts),
                }
            }
        }

        impl Stream for Source {
            type Item = Result<Vec<u8>, StreamError>;

            fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                let this = self.get_mut();
                this.counts.polls.fetch_add(1, Ordering::SeqCst);
                if std::mem::take(&mut this.prefix) {
                    return Poll::Ready(Some(Ok(b"prefix".to_vec())));
                }
                if let Some(context) = &this.cancel {
                    context.set_cancel_requested(true);
                }
                match this.step {
                    Step::Pending => Poll::Pending,
                    Step::Item => Poll::Ready(Some(Ok(b"must not escape".to_vec()))),
                    Step::End => Poll::Ready(None),
                    Step::Error => Poll::Ready(Some(Err(StreamError::BufferFull))),
                }
            }
        }

        impl Drop for Source {
            fn drop(&mut self) {
                self.counts.drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        #[test]
        fn cancellation_wakes_pending_source_with_latest_waker_and_fuses() {
            let cx = Cx::for_testing();
            let counts = Arc::new(SourceCounts::default());
            let mut stream =
                CancelAwareStream::new(Source::new(Step::Pending, &counts), cx.clone());
            let first = Arc::new(WakeCount::default());
            let latest = Arc::new(WakeCount::default());
            let first_waker = Waker::from(Arc::clone(&first));
            let latest_waker = Waker::from(Arc::clone(&latest));
            for waker in [&first_waker, &latest_waker] {
                assert!(
                    Pin::new(&mut stream)
                        .poll_next(&mut Context::from_waker(waker))
                        .is_pending()
                );
            }

            cx.set_cancel_requested(true);
            assert_eq!(first.0.load(Ordering::SeqCst), 0);
            assert!(latest.0.load(Ordering::SeqCst) > 0);
            let mut task = Context::from_waker(&latest_waker);
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut task),
                Poll::Ready(Some(Err(StreamError::Cancelled)))
            ));
            assert!(stream.is_cancelled());
            assert_eq!(counts.polls.load(Ordering::SeqCst), 2);
            assert_eq!(counts.drops.load(Ordering::SeqCst), 1);
            for _ in 0..2 {
                assert!(matches!(
                    Pin::new(&mut stream).poll_next(&mut task),
                    Poll::Ready(None)
                ));
            }
            assert_eq!(counts.polls.load(Ordering::SeqCst), 2);
            assert_eq!(counts.drops.load(Ordering::SeqCst), 1);
        }

        #[test]
        fn cancellation_during_source_poll_overrides_every_output() {
            for step in [Step::Pending, Step::Item, Step::End, Step::Error] {
                let cx = Cx::for_testing();
                let counts = Arc::new(SourceCounts::default());
                let mut source = Source::new(step, &counts);
                source.cancel = Some(cx.clone());
                let mut stream = CancelAwareStream::new(source, cx);
                let mut task = Context::from_waker(Waker::noop());
                assert!(matches!(
                    Pin::new(&mut stream).poll_next(&mut task),
                    Poll::Ready(Some(Err(StreamError::Cancelled)))
                ));
                assert!(stream.is_cancelled());
                assert_eq!(counts.drops.load(Ordering::SeqCst), 1);
                assert!(matches!(
                    Pin::new(&mut stream).poll_next(&mut task),
                    Poll::Ready(None)
                ));
                assert_eq!(counts.polls.load(Ordering::SeqCst), 1);
            }
        }

        #[test]
        fn terminal_and_dropped_wrappers_unregister_only_their_own_waiter() {
            for step in [Step::End, Step::Error, Step::Pending] {
                let cx = Cx::for_testing();
                let counts = Arc::new(SourceCounts::default());
                let body_wakes = Arc::new(WakeCount::default());
                let other_wakes = Arc::new(WakeCount::default());
                let body_waker = Waker::from(Arc::clone(&body_wakes));
                let other_waker = Waker::from(Arc::clone(&other_wakes));
                let mut other = Box::pin(cx.cancelled());
                assert!(
                    other
                        .as_mut()
                        .poll(&mut Context::from_waker(&other_waker))
                        .is_pending()
                );
                let mut stream = CancelAwareStream::new(Source::new(step, &counts), cx.clone());
                let next = Pin::new(&mut stream).poll_next(&mut Context::from_waker(&body_waker));
                match step {
                    Step::End => assert!(matches!(next, Poll::Ready(None))),
                    Step::Error => assert!(matches!(
                        next,
                        Poll::Ready(Some(Err(StreamError::BufferFull)))
                    )),
                    Step::Pending => assert!(next.is_pending()),
                    Step::Item => unreachable!(),
                }
                drop(stream);
                assert_eq!(counts.drops.load(Ordering::SeqCst), 1);
                cx.set_cancel_requested(true);
                assert_eq!(body_wakes.0.load(Ordering::SeqCst), 0);
                assert!(other_wakes.0.load(Ordering::SeqCst) > 0);
                assert!(
                    other
                        .as_mut()
                        .poll(&mut Context::from_waker(&other_waker))
                        .is_ready()
                );
            }
        }

        #[test]
        fn cancellation_at_eof_cannot_publish_a_chunked_success_terminator() {
            let cx = Cx::for_testing();
            let counts = Arc::new(SourceCounts::default());
            let mut source = Source::new(Step::End, &counts);
            source.prefix = true;
            source.cancel = Some(cx.clone());
            let response = fastapi_core::Response::ok().body(
                fastapi_core::ResponseBody::try_stream(CancelAwareStream::new(source, cx)),
            );
            let crate::ResponseWrite::Stream(mut wire) =
                crate::ResponseWriter::new().write(response)
            else {
                panic!("streaming response expected");
            };
            let mut task = Context::from_waker(Waker::noop());
            let mut bytes = Vec::new();
            for _ in 0..2 {
                let Poll::Ready(Some(Ok(chunk))) = Pin::new(&mut wire).poll_next(&mut task) else {
                    panic!("response head and prefix expected");
                };
                bytes.extend(chunk);
            }
            assert!(bytes.ends_with(b"6\r\nprefix\r\n"));
            assert!(matches!(
                Pin::new(&mut wire).poll_next(&mut task),
                Poll::Ready(Some(Err(_)))
            ));
            assert!(!bytes.ends_with(b"0\r\n\r\n"));
            assert!(matches!(
                Pin::new(&mut wire).poll_next(&mut task),
                Poll::Ready(None)
            ));
            assert_eq!(counts.polls.load(Ordering::SeqCst), 2);
            assert_eq!(counts.drops.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn stream_error_display() {
        let err = StreamError::Cancelled;
        assert_eq!(format!("{err}"), "stream cancelled");

        let err = StreamError::BufferFull;
        assert_eq!(format!("{err}"), "stream buffer full");

        let io_err = io::Error::new(io::ErrorKind::NotFound, "file not found");
        let err = StreamError::Io(io_err);
        assert!(format!("{err}").contains("streaming I/O error"));
    }

    // =========================================================================
    // StreamingResponseExt tests
    // =========================================================================

    #[test]
    fn stream_file_adds_accept_ranges_header() {
        // Create a temp file
        let temp_dir = std::env::temp_dir();
        let test_file = temp_dir.join("test_stream_accept_ranges.txt");
        std::fs::write(&test_file, b"Hello, streaming world!").unwrap();

        let cx = Cx::for_testing();
        let response = fastapi_core::Response::stream_file(&test_file, cx, b"text/plain").unwrap();

        let accept_ranges = response
            .headers()
            .iter()
            .find(|(name, _)| name == "accept-ranges")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());

        assert_eq!(accept_ranges, Some("bytes".to_string()));

        // Cleanup
        let _ = std::fs::remove_file(test_file);
    }

    #[test]
    fn stream_file_range_returns_206() {
        use crate::range::ByteRange;

        // Create a temp file
        let temp_dir = std::env::temp_dir();
        let test_file = temp_dir.join("test_stream_range_206.txt");
        std::fs::write(&test_file, b"0123456789ABCDEF").unwrap();

        let cx = Cx::for_testing();
        let range = ByteRange::new(0, 4); // First 5 bytes
        let response = fastapi_core::Response::stream_file_range(
            &test_file,
            range,
            16, // Total size
            cx,
            b"text/plain",
        )
        .unwrap();

        // Should be 206 Partial Content
        assert_eq!(response.status().as_u16(), 206);

        // Cleanup
        let _ = std::fs::remove_file(test_file);
    }

    #[test]
    fn stream_file_range_sets_content_range_header() {
        use crate::range::ByteRange;

        // Create a temp file
        let temp_dir = std::env::temp_dir();
        let test_file = temp_dir.join("test_stream_content_range.txt");
        std::fs::write(&test_file, b"0123456789ABCDEF").unwrap();

        let cx = Cx::for_testing();
        let range = ByteRange::new(5, 9); // Bytes 5-9 (5 bytes)
        let response = fastapi_core::Response::stream_file_range(
            &test_file,
            range,
            16, // Total size
            cx,
            b"text/plain",
        )
        .unwrap();

        let content_range = response
            .headers()
            .iter()
            .find(|(name, _)| name == "content-range")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());

        assert_eq!(content_range, Some("bytes 5-9/16".to_string()));

        // Cleanup
        let _ = std::fs::remove_file(test_file);
    }

    #[test]
    fn stream_file_range_clamps_headers_and_body_to_opened_file() {
        use crate::range::ByteRange;

        let test_file = file_fixture("range-clamping", b"0123456789ABCDEF");
        let cases: [(u64, u64, &str, &[u8]); 6] = [
            (0, 4, "bytes 0-4/16", b"01234"),
            (5, 9, "bytes 5-9/16", b"56789"),
            (0, 99, "bytes 0-15/16", b"0123456789ABCDEF"),
            (0, u64::MAX, "bytes 0-15/16", b"0123456789ABCDEF"),
            (5, u64::MAX, "bytes 5-15/16", b"56789ABCDEF"),
            (15, u64::MAX, "bytes 15-15/16", b"F"),
        ];
        for (start, end, content_range, expected) in cases {
            let response = fastapi_core::Response::stream_file_range_with_config(
                &test_file,
                ByteRange::new(start, end),
                16,
                Cx::for_testing(),
                b"text/plain",
                StreamConfig::new().with_chunk_size(1024),
            )
            .expect("satisfiable range");
            assert_eq!(response.status(), fastapi_core::StatusCode::PARTIAL_CONTENT);
            assert_eq!(
                response_header(&response, "content-range"),
                content_range.as_bytes()
            );
            assert_eq!(
                response_header(&response, "content-length"),
                expected.len().to_string().as_bytes()
            );
            assert_eq!(collect_file_response(response, 1024), expected);
        }
        let _ = std::fs::remove_file(test_file);
    }

    #[test]
    fn stream_file_range_rejects_invalid_intervals_and_stale_size() {
        use crate::range::ByteRange;

        let test_file = file_fixture("range-rejection", b"0123456789ABCDEF");
        let cases = [
            (ByteRange { start: 5, end: 4 }, 16),
            (ByteRange::new(16, 20), 16),
            (ByteRange::new(u64::MAX, u64::MAX), 16),
            (ByteRange::new(0, 4), 0),
            (ByteRange::new(0, 4), 15),
            (ByteRange::new(0, 4), 17),
            (ByteRange::new(0, 4), u64::MAX),
        ];
        for (range, total_size) in cases {
            let error = fastapi_core::Response::stream_file_range(
                &test_file,
                range,
                total_size,
                Cx::for_testing(),
                b"text/plain",
            )
            .err()
            .expect("invalid range or stale metadata must not produce a response");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        let _ = std::fs::remove_file(test_file);
    }

    #[test]
    fn stream_file_and_head_preserve_actual_length_including_empty_files() {
        for contents in [b"".as_slice(), b"0123456789ABCDEF".as_slice()] {
            let test_file = file_fixture("full-file-length", contents);
            let response = fastapi_core::Response::stream_file(
                &test_file,
                Cx::for_testing(),
                b"application/octet-stream",
            )
            .expect("open file");
            assert_eq!(response.status(), fastapi_core::StatusCode::OK);
            assert_eq!(
                response_header(&response, "content-length"),
                contents.len().to_string().as_bytes()
            );
            assert_eq!(
                collect_file_response(response, DEFAULT_CHUNK_SIZE),
                contents
            );

            let response = fastapi_core::Response::stream_file_with_config(
                &test_file,
                Cx::for_testing(),
                b"application/octet-stream",
                StreamConfig::new().with_chunk_size(1024),
            )
            .expect("open file for HEAD");
            let mut writer = crate::response::ResponseWriter::new();
            let crate::response::ResponseWrite::Full(head) =
                writer.write_for_method(fastapi_core::Method::Head, response)
            else {
                panic!("HEAD must not poll or serialize the file stream");
            };
            let head = String::from_utf8(head).expect("ASCII response headers");
            assert!(head.contains(&format!("content-length: {}\r\n", contents.len())));
            assert!(!head.contains("transfer-encoding"));
            assert!(head.ends_with("\r\n\r\n"));
            let _ = std::fs::remove_file(test_file);
        }
    }

    #[test]
    fn file_stream_ranges_clamp_without_start_length_overflow() {
        let test_file = file_fixture("open-range", b"0123456789ABCDEF");
        let cases: [(u64, u64, &[u8]); 4] = [
            (0, u64::MAX, b"0123456789ABCDEF"),
            (5, u64::MAX, b"56789ABCDEF"),
            (15, u64::MAX, b"F"),
            (5, 3, b"567"),
        ];
        for (start, length, expected) in cases {
            let stream = FileStream::open_range(
                &test_file,
                start,
                length,
                Cx::for_testing(),
                StreamConfig::new().with_chunk_size(1024),
            )
            .expect("range clamped to available bytes");
            assert_eq!(stream.remaining(), u64::try_from(expected.len()).unwrap());
            let response =
                fastapi_core::Response::ok().body(fastapi_core::ResponseBody::try_stream(stream));
            assert_eq!(collect_file_response(response, 1024), expected);
        }
        for (start, length) in [(0, 0), (16, 1), (u64::MAX, u64::MAX)] {
            let error = FileStream::open_range(
                &test_file,
                start,
                length,
                Cx::for_testing(),
                StreamConfig::default(),
            )
            .err()
            .expect("empty or out-of-bounds interval");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        let _ = std::fs::remove_file(test_file);

        let contents: Vec<u8> = (0..4096)
            .map(|index| u8::try_from(index % 251).unwrap())
            .collect();
        let test_file = file_fixture("bounded-range", &contents);
        let stream = FileStream::open_range(
            &test_file,
            1023,
            u64::MAX,
            Cx::for_testing(),
            StreamConfig::new().with_chunk_size(1024),
        )
        .expect("large range clamped to EOF");
        assert_eq!(stream.remaining(), 3073);
        let response =
            fastapi_core::Response::ok().body(fastapi_core::ResponseBody::try_stream(stream));
        assert_eq!(collect_file_response(response, 1024), &contents[1023..]);
        let _ = std::fs::remove_file(test_file);
    }

    #[test]
    fn empty_files_have_no_satisfiable_range() {
        let test_file = file_fixture("empty-range", b"");
        let error =
            FileStream::open_range(&test_file, 0, 1, Cx::for_testing(), StreamConfig::default())
                .err()
                .expect("an empty file cannot satisfy a byte range");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        let error = fastapi_core::Response::stream_file_range(
            &test_file,
            crate::range::ByteRange::new(0, u64::MAX),
            0,
            Cx::for_testing(),
            b"text/plain",
        )
        .err()
        .expect("an empty file must not produce a 206 response");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let _ = std::fs::remove_file(test_file);
    }

    // =========================================================================
    // Large Streaming Tests (bd-3iwd)
    // =========================================================================

    #[test]
    fn stream_large_response_in_chunks() {
        // Test streaming a 10MB response in chunks
        const TARGET_SIZE: usize = 10 * 1024 * 1024; // 10MB
        const CHUNK_SIZE: usize = 64 * 1024; // 64KB chunks

        // Create 10MB of data
        let data: Vec<u8> = (0..TARGET_SIZE).map(|i| (i % 256) as u8).collect();
        let mut stream = ChunkedBytes::new(data.clone(), CHUNK_SIZE);

        let waker = noop_waker();
        let mut ctx = Context::from_waker(&waker);

        let mut total_received = 0usize;
        let mut chunk_count = 0usize;

        loop {
            match Pin::new(&mut stream).poll_next(&mut ctx) {
                Poll::Ready(Some(chunk)) => {
                    // Verify chunk size (last chunk may be smaller)
                    if total_received + CHUNK_SIZE <= TARGET_SIZE {
                        assert_eq!(
                            chunk.len(),
                            CHUNK_SIZE,
                            "Non-final chunks should be {CHUNK_SIZE} bytes"
                        );
                    }
                    total_received += chunk.len();
                    chunk_count += 1;
                }
                Poll::Ready(None) => break,
                Poll::Pending => panic!("ChunkedBytes should never return Pending"),
            }
        }

        assert_eq!(total_received, TARGET_SIZE, "Should receive all 10MB");
        let expected_chunks = TARGET_SIZE.div_ceil(CHUNK_SIZE);
        assert_eq!(
            chunk_count, expected_chunks,
            "Should have correct number of chunks"
        );
    }

    #[test]
    fn cancel_aware_stream_stops_on_cancellation() {
        // Test that stream stops when cancellation is requested
        let data = vec![Ok::<_, StreamError>(1), Ok(2), Ok(3), Ok(4), Ok(5)];
        let inner = asupersync::stream::iter(data);
        let cx = Cx::for_testing();

        // Request cancellation (testing API)
        cx.set_cancel_requested(true);

        let mut stream = CancelAwareStream::new(inner, cx);

        let waker = noop_waker();
        let mut ctx = Context::from_waker(&waker);

        // Cancellation is an explicit failure, followed by a fused end.
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut ctx),
            Poll::Ready(Some(Err(StreamError::Cancelled)))
        ));
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut ctx),
            Poll::Ready(None)
        ));
        assert!(
            stream.is_cancelled(),
            "Stream should be marked as cancelled"
        );
    }

    #[test]
    fn file_stream_reads_complete_file() {
        // Create a test file with known content
        let temp_dir = std::env::temp_dir();
        let test_file = temp_dir.join("test_file_stream_complete.bin");

        // Write 256KB of test data
        const FILE_SIZE: usize = 256 * 1024;
        let data: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 256) as u8).collect();
        std::fs::write(&test_file, &data).unwrap();

        let cx = Cx::for_testing();
        let config = StreamConfig::new().with_chunk_size(32 * 1024);
        let mut stream = FileStream::open(&test_file, cx, config).unwrap();

        let waker = noop_waker();
        let mut ctx = Context::from_waker(&waker);

        let mut total_received = 0usize;
        let mut received_data = Vec::new();

        loop {
            match Pin::new(&mut stream).poll_next(&mut ctx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    total_received += chunk.len();
                    received_data.extend(chunk);
                }
                Poll::Ready(Some(Err(error))) => panic!("unexpected file stream failure: {error}"),
                Poll::Ready(None) => break,
                Poll::Pending => {
                    // FileStream may return Pending; for sync test just continue
                }
            }
        }

        assert_eq!(total_received, FILE_SIZE, "Should receive complete file");
        assert_eq!(received_data, data, "Data should match original");

        // Cleanup
        let _ = std::fs::remove_file(test_file);
    }

    #[test]
    fn file_stream_cancellation_after_prefix_is_an_error_and_stays_fused() {
        let test_file = file_fixture("cancel-after-prefix", &vec![b'x'; 3072]);
        let cx = Cx::for_testing();
        let mut stream = FileStream::open(
            &test_file,
            cx.clone(),
            StreamConfig::new().with_chunk_size(1024),
        )
        .expect("open file");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("file runtime");
        runtime.block_on(async {
            let prefix = std::future::poll_fn(|ctx| Pin::new(&mut stream).poll_next(ctx))
                .await
                .expect("first chunk")
                .expect("successful prefix");
            assert_eq!(prefix, vec![b'x'; 1024]);
            assert_eq!(stream.remaining(), 2048);

            cx.set_cancel_requested(true);
            let error = std::future::poll_fn(|ctx| Pin::new(&mut stream).poll_next(ctx))
                .await
                .expect("cancellation must not become a successful EOF")
                .expect_err("cancelled file read");
            assert!(matches!(error, StreamError::Cancelled));
            assert!(!stream.is_complete());
            cx.set_cancel_requested(false);
            for _ in 0..2 {
                assert!(
                    std::future::poll_fn(|ctx| Pin::new(&mut stream).poll_next(ctx))
                        .await
                        .is_none()
                );
            }
        });
        let _ = std::fs::remove_file(test_file);
    }

    #[test]
    fn file_stream_from_file_resets_cursor_for_full_and_selected_ranges() {
        use std::io::Seek;

        let test_file = file_fixture("existing-cursor", b"0123456789");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("file runtime");
        runtime.block_on(async {
            for (selection, expected) in [
                (None, b"0123456789".as_slice()),
                (Some((3, 4)), b"3456".as_slice()),
            ] {
                let mut file = std::fs::File::open(&test_file).expect("open file");
                file.seek(io::SeekFrom::Start(8)).expect("move cursor");
                let mut stream =
                    FileStream::from_file(file, StreamConfig::new()).expect("wrap opened file");
                if let Some((start, length)) = selection {
                    stream.select_range(start, length).expect("select range");
                }
                let mut bytes = Vec::new();
                while let Some(chunk) =
                    std::future::poll_fn(|ctx| Pin::new(&mut stream).poll_next(ctx)).await
                {
                    bytes.extend_from_slice(&chunk.expect("file chunk"));
                }
                assert_eq!(bytes, expected);
                assert_eq!(stream.remaining(), 0);
                assert!(stream.is_complete());
            }
        });
        let _ = std::fs::remove_file(test_file);
    }

    #[test]
    fn chunked_bytes_total_size_is_correct() {
        // Verify Content-Length equivalent is known for in-memory streams
        const SIZE: usize = 1024 * 100; // 100KB
        let data: Vec<u8> = vec![0u8; SIZE];
        let stream = ChunkedBytes::new(data, 1024);

        assert_eq!(
            stream.total_size(),
            SIZE,
            "Total size should be known upfront"
        );
    }

    #[test]
    fn file_stream_size_is_known_via_remaining() {
        // Test that file size is available via remaining() for Content-Length header
        let temp_dir = std::env::temp_dir();
        let test_file = temp_dir.join("test_file_size_known.txt");

        const FILE_SIZE: usize = 12345;
        let data: Vec<u8> = vec![b'X'; FILE_SIZE];
        std::fs::write(&test_file, &data).unwrap();

        let cx = Cx::for_testing();
        let config = StreamConfig::default();
        let stream = FileStream::open(&test_file, cx, config).unwrap();

        // At the start, remaining() equals file size
        assert_eq!(
            stream.remaining(),
            FILE_SIZE as u64,
            "File size should be known via remaining()"
        );

        // Cleanup
        let _ = std::fs::remove_file(test_file);
    }
}
