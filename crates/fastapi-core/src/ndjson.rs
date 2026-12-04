//! Newline-Delimited JSON (NDJSON) streaming support.
//!
//! This module provides types for streaming large datasets as NDJSON, where each
//! JSON object is on its own line. This format is ideal for:
//!
//! - Streaming database query results
//! - Real-time log output
//! - Incremental data export
//! - Large dataset downloads
//!
//! # Overview
//!
//! NDJSON (also known as JSON Lines) is a convenient format for streaming JSON data.
//! Each line is a valid JSON value, typically an object, followed by a newline character.
//!
//! # Example
//!
//! ```ignore
//! use fastapi_core::ndjson::{NdjsonResponse, ndjson_response};
//! use fastapi_core::Response;
//! use asupersync::stream;
//! use serde::Serialize;
//!
//! #[derive(Serialize)]
//! struct LogEntry {
//!     timestamp: u64,
//!     level: String,
//!     message: String,
//! }
//!
//! async fn stream_logs() -> Response {
//!     let logs = stream::iter(vec![
//!         LogEntry { timestamp: 1, level: "INFO".into(), message: "Started".into() },
//!         LogEntry { timestamp: 2, level: "DEBUG".into(), message: "Processing".into() },
//!     ]);
//!
//!     NdjsonResponse::new(logs).into_response()
//! }
//! ```
//!
//! # Wire Format
//!
//! ```text
//! {"id":1,"name":"Alice"}
//! {"id":2,"name":"Bob"}
//! {"id":3,"name":"Charlie"}
//! ```
//!
//! Each line is a complete, valid JSON value followed by `\n`.
//!
//! # Content Type
//!
//! Responses use application/x-ndjson and the strict
//! [NDJSON framing rules](https://github.com/ndjson/ndjson-spec#31-serialization):
//! one compact UTF-8 JSON value followed by LF, including the last record.
//! Pretty printing and unterminated final records are not supported.
//!
//! # Memory Efficiency
//!
//! Each record is serialized independently when the transport polls for it.
//! Encoding memory scales with the largest serialized record, plus any storage
//! owned by the source, rather than requiring collection of the whole response.
//!
//! # Error Handling
//!
//! Serialization, source, and request cancellation failures terminate the body
//! with a StreamError. No partial record or fabricated error record is emitted,
//! and the HTTP transport closes or resets the incomplete response. Typed
//! responses bind the request's cancellation context, including wakeups while
//! a quiet source is pending. Source, observer, and cleanup ownership remain
//! with the normal response lifecycle.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use asupersync::Cx;
use asupersync::stream::{Stream, StreamExt};
use serde::Serialize;

use crate::response::{IntoResponse, Response, ResponseBody, StatusCode, StreamError};

/// The standard NDJSON content type.
pub const NDJSON_CONTENT_TYPE: &[u8] = b"application/x-ndjson";

/// A wrapper that converts an async stream of serializable items into NDJSON format.
///
/// Each item from the inner stream is serialized to JSON, followed by a newline.
/// The resulting bytes are suitable for sending over HTTP as a streaming response.
///
/// # Type Parameters
///
/// - `T`: The item type that implements `Serialize`
///
/// # Example
///
/// ```ignore
/// use fastapi_core::ndjson::NdjsonStream;
/// use asupersync::stream;
/// use serde::Serialize;
///
/// #[derive(Serialize)]
/// struct Item { id: i64, name: String }
///
/// let items = stream::iter(vec![
///     Item { id: 1, name: "Alice".into() },
///     Item { id: 2, name: "Bob".into() },
/// ]);
///
/// let ndjson_stream = NdjsonStream::new(items);
/// // Yields: b'{"id":1,"name":"Alice"}\n' then b'{"id":2,"name":"Bob"}\n'
/// ```
pub struct NdjsonStream<T> {
    inner: Option<Pin<Box<dyn Stream<Item = Result<T, StreamError>> + Send>>>,
    cancel_cx: Option<Cx>,
    cancel_wait: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl<T: Serialize + Send + 'static> NdjsonStream<T> {
    /// Pin an ordinary source and serialize each item independently.
    #[must_use]
    pub fn new<S>(stream: S) -> Self
    where
        S: Stream<Item = T> + Send + 'static,
    {
        Self::try_new(stream.map(Ok::<T, StreamError>))
    }

    /// Pin a fallible source; its first failure terminates the body.
    #[must_use]
    pub fn try_new<S, E>(stream: S) -> Self
    where
        S: Stream<Item = Result<T, E>> + Send + 'static,
        E: Into<StreamError> + 'static,
    {
        Self {
            inner: Some(Box::pin(stream.map(|item| item.map_err(Into::into)))),
            cancel_cx: None,
            cancel_wait: None,
        }
    }

    /// Observe the request's cancellation while waiting for its next record.
    ///
    /// This binding takes precedence over any ambient polling context.
    #[must_use]
    pub fn with_cx(mut self, cx: Cx) -> Self {
        self.cancel_cx = Some(cx.clone());
        self.cancel_wait = Some(Box::pin(async move { cx.cancelled().await }));
        self
    }

    fn cancelled(&self) -> bool {
        match &self.cancel_cx {
            Some(owner) => owner.is_cancel_requested(),
            None => Cx::current().as_ref().is_some_and(Cx::is_cancel_requested),
        }
    }

    fn finish(&mut self) {
        self.cancel_wait = None;
        self.inner = None;
    }
}

impl<T: Serialize + Send + 'static> Stream for NdjsonStream<T> {
    type Item = Result<Vec<u8>, StreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.inner.is_none() {
            return Poll::Ready(None);
        }
        if self.cancelled() {
            self.finish();
            return Poll::Ready(Some(Err(StreamError::Cancelled)));
        }
        let next = self
            .inner
            .as_mut()
            .expect("active NDJSON source")
            .as_mut()
            .poll_next(cx);
        if self.cancelled() {
            self.finish();
            return Poll::Ready(Some(Err(StreamError::Cancelled)));
        }
        match next {
            Poll::Ready(Some(Ok(item))) => {
                // Buffer one record so a serializer that fails after writing a
                // prefix cannot publish a partial JSON value.
                let encoded = serde_json::to_vec(&item).map_err(|error| {
                    StreamError::Io(io::Error::new(io::ErrorKind::InvalidData, error))
                });
                drop(item);
                if self.cancelled() {
                    self.finish();
                    return Poll::Ready(Some(Err(StreamError::Cancelled)));
                }
                let mut bytes = match encoded {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        self.finish();
                        return Poll::Ready(Some(Err(error)));
                    }
                };
                // RawValue preserves its original whitespace even with the
                // compact serializer. Never allow it to split one NDJSON record.
                if bytes.iter().any(|byte| matches!(byte, b'\r' | b'\n')) {
                    self.finish();
                    return Poll::Ready(Some(Err(StreamError::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "NDJSON record contains a raw carriage return or newline",
                    )))));
                }
                bytes.push(b'\n');
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(error))) => {
                self.finish();
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                self.finish();
                Poll::Ready(None)
            }
            Poll::Pending => {
                if let Some(cancelled) = &mut self.cancel_wait
                    && cancelled.as_mut().poll(cx).is_ready()
                {
                    self.finish();
                    return Poll::Ready(Some(Err(StreamError::Cancelled)));
                }
                if self.cancelled() {
                    self.finish();
                    return Poll::Ready(Some(Err(StreamError::Cancelled)));
                }
                Poll::Pending
            }
        }
    }
}

/// Builder for creating NDJSON streaming responses.
///
/// This wraps a stream of serializable items and converts it to an HTTP response
/// with the appropriate `Content-Type: application/x-ndjson` header.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::ndjson::NdjsonResponse;
/// use fastapi_core::Response;
/// use asupersync::stream;
/// use serde::Serialize;
///
/// #[derive(Serialize)]
/// struct Record { id: i64, value: f64 }
///
/// async fn export_data() -> Response {
///     let records = stream::iter(vec![
///         Record { id: 1, value: 1.5 },
///         Record { id: 2, value: 2.7 },
///         Record { id: 3, value: 3.14 },
///     ]);
///
///     NdjsonResponse::new(records).into_response()
/// }
/// ```
///
/// # Headers Set
///
/// - `Content-Type: application/x-ndjson`
/// - `Cache-Control: no-cache` (streaming data shouldn't be cached)
/// HTTP/1 and HTTP/2 framing is supplied by the transport.
pub struct NdjsonResponse<T> {
    stream: NdjsonStream<T>,
}

impl<T: Serialize + Send + 'static> NdjsonResponse<T> {
    /// Create a new NDJSON response from a stream of serializable items.
    ///
    /// The source is pinned and boxed; it does not need to implement Unpin.
    #[must_use]
    pub fn new<S>(stream: S) -> Self
    where
        S: Stream<Item = T> + Send + 'static,
    {
        Self {
            stream: NdjsonStream::new(stream),
        }
    }

    /// Create a response whose source can fail before or after sending records.
    #[must_use]
    pub fn try_new<S, E>(stream: S) -> Self
    where
        S: Stream<Item = Result<T, E>> + Send + 'static,
        E: Into<StreamError> + 'static,
    {
        Self {
            stream: NdjsonStream::try_new(stream),
        }
    }

    /// Convert to an HTTP Response.
    ///
    /// Sets the appropriate headers for NDJSON streaming:
    /// - `Content-Type: application/x-ndjson`
    /// - `Cache-Control: no-cache`
    /// - `X-Accel-Buffering: no` (disables nginx buffering)
    #[must_use]
    pub fn into_response(self) -> Response {
        self.build_response(None)
    }

    fn build_response(self, cx: Option<Cx>) -> Response {
        let mut stream = self.stream;
        if let Some(cx) = cx {
            stream = stream.with_cx(cx);
        }

        Response::with_status(StatusCode::OK)
            .header("Content-Type", NDJSON_CONTENT_TYPE.to_vec())
            .header("Cache-Control", b"no-cache".to_vec())
            .header("X-Accel-Buffering", b"no".to_vec()) // Disable nginx buffering
            .body(ResponseBody::try_stream(stream))
    }
}

impl<T: Serialize + Send + 'static> IntoResponse for NdjsonResponse<T> {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        Some((
            StatusCode::OK,
            fastapi_openapi::Response {
                description: "Newline-delimited JSON; one JSON value per line".to_owned(),
                content: std::collections::HashMap::from([(
                    "application/x-ndjson".to_owned(),
                    fastapi_openapi::MediaType {
                        schema: Some(fastapi_openapi::Schema::string()),
                        example: None,
                    },
                )]),
            },
        ))
    }

    fn into_response(self) -> Response {
        self.build_response(None)
    }

    fn into_response_with_context(
        self,
        ctx: &crate::RequestContext,
        _req: &crate::Request,
    ) -> Response {
        self.build_response(Some(ctx.cx().clone()))
    }
}

/// Convenience function to create an NDJSON response from a stream.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::ndjson::ndjson_response;
/// use serde::Serialize;
///
/// #[derive(Serialize)]
/// struct Item { id: i64 }
///
/// let items = asupersync::stream::iter(vec![Item { id: 1 }, Item { id: 2 }]);
/// let response = ndjson_response(items);
/// ```
pub fn ndjson_response<S, T>(stream: S) -> Response
where
    S: Stream<Item = T> + Send + 'static,
    T: Serialize + Send + 'static,
{
    NdjsonResponse::new(stream).into_response()
}

/// Create an NDJSON response from an iterator.
///
/// This is a convenience function for when you have an iterator rather than a stream.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::ndjson::ndjson_iter;
/// use serde::Serialize;
///
/// #[derive(Serialize)]
/// struct User { id: i64, name: String }
///
/// let users = vec![
///     User { id: 1, name: "Alice".into() },
///     User { id: 2, name: "Bob".into() },
/// ];
///
/// let response = ndjson_iter(users);
/// ```
pub fn ndjson_iter<I, T>(iter: I) -> Response
where
    I: IntoIterator<Item = T>,
    I::IntoIter: Send + 'static,
    T: Serialize + Send + 'static,
{
    ndjson_response(asupersync::stream::iter(iter))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::task::{Wake, Waker};

    struct NoopWaker;

    impl Wake for NoopWaker {
        fn wake(self: Arc<Self>) {}
    }

    fn noop_waker() -> Waker {
        Waker::from(Arc::new(NoopWaker))
    }

    #[derive(Serialize, Clone)]
    struct TestItem {
        id: i64,
        name: String,
    }

    #[test]
    fn ndjson_stream_serializes_items() {
        let items = vec![
            TestItem {
                id: 1,
                name: "Alice".to_string(),
            },
            TestItem {
                id: 2,
                name: "Bob".to_string(),
            },
        ];

        let stream = asupersync::stream::iter(items);
        let mut ndjson = NdjsonStream::<TestItem>::new(stream);

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        // First item
        let result = Pin::new(&mut ndjson).poll_next(&mut cx);
        if let Poll::Ready(Some(Ok(bytes))) = result {
            let line = String::from_utf8_lossy(&bytes);
            assert!(line.contains(r#""id":1"#));
            assert!(line.contains(r#""name":"Alice""#));
            assert!(line.ends_with('\n'));
        } else {
            panic!("Expected Ready(Some(...))");
        }

        // Second item
        let result = Pin::new(&mut ndjson).poll_next(&mut cx);
        if let Poll::Ready(Some(Ok(bytes))) = result {
            let line = String::from_utf8_lossy(&bytes);
            assert!(line.contains(r#""id":2"#));
            assert!(line.contains(r#""name":"Bob""#));
            assert!(line.ends_with('\n'));
        } else {
            panic!("Expected Ready(Some(...))");
        }

        // End of stream
        let result = Pin::new(&mut ndjson).poll_next(&mut cx);
        assert!(matches!(result, Poll::Ready(None)));
    }

    #[test]
    fn ndjson_stream_each_line_is_valid_json() {
        let items = vec![
            TestItem {
                id: 1,
                name: "Test".to_string(),
            },
            TestItem {
                id: 2,
                name: "Item".to_string(),
            },
        ];

        let stream = asupersync::stream::iter(items);
        let mut ndjson = NdjsonStream::<TestItem>::new(stream);

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        // Check each line is valid JSON
        loop {
            match Pin::new(&mut ndjson).poll_next(&mut cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    // Remove trailing newline and parse
                    let json_str = String::from_utf8_lossy(&bytes);
                    let json_str = json_str.trim_end();
                    let parsed: Result<serde_json::Value, _> = serde_json::from_str(json_str);
                    assert!(parsed.is_ok(), "Line should be valid JSON: {}", json_str);
                }
                Poll::Ready(Some(Err(error))) => panic!("unexpected record error: {error}"),
                Poll::Ready(None) => break,
                Poll::Pending => panic!("Unexpected Pending"),
            }
        }
    }

    #[test]
    fn ndjson_stream_empty() {
        let items: Vec<TestItem> = vec![];
        let stream = asupersync::stream::iter(items);
        let mut ndjson = NdjsonStream::<TestItem>::new(stream);

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        let result = Pin::new(&mut ndjson).poll_next(&mut cx);
        assert!(matches!(result, Poll::Ready(None)));
    }

    #[test]
    fn ndjson_preserves_full_width_numbers_and_terminates_last_record() {
        let mut stream = NdjsonStream::new(asupersync::stream::iter([u128::MAX]));
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready(Some(Ok(bytes))) = Pin::new(&mut stream).poll_next(&mut cx) else {
            panic!("expected serialized integer");
        };
        assert_eq!(bytes, format!("{}\n", u128::MAX).as_bytes());
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut cx),
            Poll::Ready(None)
        ));
    }

    #[test]
    fn ndjson_rejects_multiline_raw_json_without_emitting_a_partial_record() {
        let source = asupersync::stream::iter([
            serde_json::value::RawValue::from_string(r#"{"id":1}"#.to_owned()).unwrap(),
            serde_json::value::RawValue::from_string("{\n\"id\":2\n}".to_owned()).unwrap(),
            serde_json::value::RawValue::from_string(r#"{"id":3}"#.to_owned()).unwrap(),
        ]);
        let mut stream = NdjsonStream::new(source);
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready(Some(Ok(bytes))) = Pin::new(&mut stream).poll_next(&mut cx) else {
            panic!("expected compact raw JSON record");
        };
        assert_eq!(bytes, b"{\"id\":1}\n");
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut cx),
            Poll::Ready(Some(Err(StreamError::Io(error)))) if error.kind() == io::ErrorKind::InvalidData
        ));
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut cx),
            Poll::Ready(None)
        ));
    }

    #[test]
    fn ndjson_response_sets_content_type() {
        let items = vec![TestItem {
            id: 1,
            name: "Test".to_string(),
        }];

        let stream = asupersync::stream::iter(items);
        let response = NdjsonResponse::new(stream).into_response();

        let content_type = response
            .headers()
            .iter()
            .find(|(name, _)| name == "Content-Type")
            .map(|(_, value)| value.clone());

        assert_eq!(content_type, Some(b"application/x-ndjson".to_vec()));
    }

    #[test]
    fn ndjson_response_sets_cache_control() {
        let items = vec![TestItem {
            id: 1,
            name: "Test".to_string(),
        }];

        let stream = asupersync::stream::iter(items);
        let response = NdjsonResponse::new(stream).into_response();

        let cache_control = response
            .headers()
            .iter()
            .find(|(name, _)| name == "Cache-Control")
            .map(|(_, value)| value.clone());

        assert_eq!(cache_control, Some(b"no-cache".to_vec()));
    }

    #[test]
    fn ndjson_response_disables_nginx_buffering() {
        let items = vec![TestItem {
            id: 1,
            name: "Test".to_string(),
        }];

        let stream = asupersync::stream::iter(items);
        let response = NdjsonResponse::new(stream).into_response();

        let accel_buffering = response
            .headers()
            .iter()
            .find(|(name, _)| name == "X-Accel-Buffering")
            .map(|(_, value)| value.clone());

        assert_eq!(accel_buffering, Some(b"no".to_vec()));
    }

    #[test]
    fn ndjson_response_status_200() {
        let items: Vec<TestItem> = vec![];
        let stream = asupersync::stream::iter(items);
        let response = NdjsonResponse::new(stream).into_response();

        assert_eq!(response.status().as_u16(), 200);
    }

    #[test]
    fn ndjson_response_has_honest_stream_metadata() {
        let items = vec![TestItem {
            id: 1,
            name: "Test".to_string(),
        }];

        let stream = asupersync::stream::iter(items);
        let response = NdjsonResponse::new(stream).into_response();

        let content_type = response
            .headers()
            .iter()
            .find(|(name, _)| name == "Content-Type")
            .map(|(_, value)| value.clone());

        assert_eq!(content_type, Some(NDJSON_CONTENT_TYPE.to_vec()));
        let (status, schema) = NdjsonResponse::<TestItem>::openapi_success_response().unwrap();
        assert_eq!(status, StatusCode::OK);
        let value = serde_json::to_value(schema).unwrap();
        assert_eq!(
            value["content"]["application/x-ndjson"]["schema"]["type"],
            "string"
        );
        assert!(value["content"].get("application/json").is_none());
    }

    #[test]
    fn ndjson_helper_function() {
        let items = vec![TestItem {
            id: 1,
            name: "Test".to_string(),
        }];

        let stream = asupersync::stream::iter(items);
        let response = ndjson_response(stream);

        assert_eq!(response.status().as_u16(), 200);

        let content_type = response
            .headers()
            .iter()
            .find(|(name, _)| name == "Content-Type")
            .map(|(_, value)| value.clone());

        assert_eq!(content_type, Some(b"application/x-ndjson".to_vec()));
    }

    #[test]
    fn ndjson_iter_helper() {
        let items = vec![
            TestItem {
                id: 1,
                name: "Alice".to_string(),
            },
            TestItem {
                id: 2,
                name: "Bob".to_string(),
            },
        ];

        let response = ndjson_iter(items);

        assert_eq!(response.status().as_u16(), 200);
    }

    #[test]
    fn ndjson_handles_special_characters() {
        #[derive(Serialize)]
        struct SpecialItem {
            text: String,
        }

        let items = vec![
            SpecialItem {
                text: "Hello\nWorld".to_string(), // Embedded newline
            },
            SpecialItem {
                text: "Tab\there".to_string(), // Tab
            },
            SpecialItem {
                text: r#"Quote: "test""#.to_string(), // Quotes
            },
            SpecialItem {
                text: "Unicode: 你好".to_string(), // Unicode
            },
        ];

        let stream = asupersync::stream::iter(items);
        let mut ndjson = NdjsonStream::<SpecialItem>::new(stream);

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        // Each line should be valid JSON
        loop {
            match Pin::new(&mut ndjson).poll_next(&mut cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    let json_str = String::from_utf8_lossy(&bytes);
                    let json_str = json_str.trim_end();
                    let parsed: Result<serde_json::Value, _> = serde_json::from_str(json_str);
                    assert!(
                        parsed.is_ok(),
                        "Line should be valid JSON even with special chars: {}",
                        json_str
                    );
                }
                Poll::Ready(Some(Err(error))) => panic!("unexpected record error: {error}"),
                Poll::Ready(None) => break,
                Poll::Pending => panic!("Unexpected Pending"),
            }
        }
    }

    #[test]
    fn ndjson_accepts_non_unpin_items_and_sources() {
        #[derive(Serialize)]
        struct PinnedItem {
            id: u8,
            #[serde(skip)]
            _pin: std::marker::PhantomPinned,
        }
        let items = [PinnedItem {
            id: 7,
            _pin: std::marker::PhantomPinned,
        }];
        let source = asupersync::stream::iter(items).then(|item| async move { item });
        let mut stream = NdjsonStream::new(source);
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready(Some(Ok(bytes))) = Pin::new(&mut stream).poll_next(&mut cx) else {
            panic!("expected pinned item");
        };
        assert_eq!(bytes, b"{\"id\":7}\n");
    }

    #[test]
    fn ndjson_content_type_constant() {
        assert_eq!(NDJSON_CONTENT_TYPE, b"application/x-ndjson");
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TrackedSource<S> {
        inner: S,
        polls: Arc<AtomicUsize>,
        drops: Arc<AtomicUsize>,
    }

    impl<S: Stream + Unpin> Stream for TrackedSource<S> {
        type Item = S::Item;

        fn poll_next(mut self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            Pin::new(&mut self.inner).poll_next(task)
        }
    }

    impl<S> Drop for TrackedSource<S> {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn tracked<S>(source: S) -> (TrackedSource<S>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let polls = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        (
            TrackedSource {
                inner: source,
                polls: Arc::clone(&polls),
                drops: Arc::clone(&drops),
            },
            polls,
            drops,
        )
    }

    struct Record {
        id: u8,
        broken: bool,
    }

    impl Serialize for Record {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeStruct;
            let mut record = serializer.serialize_struct("Record", 1)?;
            record.serialize_field("id", &self.id)?;
            if self.broken {
                return Err(serde::ser::Error::custom(
                    "record failed after its JSON prefix",
                ));
            }
            record.end()
        }
    }

    #[test]
    fn ndjson_late_serialization_failure_drops_source_without_fake_or_partial_record() {
        let records = [
            Record {
                id: 1,
                broken: false,
            },
            Record {
                id: 2,
                broken: true,
            },
            Record {
                id: 3,
                broken: false,
            },
        ];
        let (source, polls, drops) = tracked(asupersync::stream::iter(records));
        let mut stream = NdjsonStream::new(source);
        let mut task = Context::from_waker(Waker::noop());
        let Poll::Ready(Some(Ok(first))) = Pin::new(&mut stream).poll_next(&mut task) else {
            panic!("first record must stream independently");
        };
        assert_eq!(first, b"{\"id\":1}\n");
        assert_eq!(polls.load(Ordering::SeqCst), 1, "no eager collection");
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut task),
            Poll::Ready(Some(Err(StreamError::Io(error))))
                if error.kind() == io::ErrorKind::InvalidData
                    && error.to_string().contains("record failed after its JSON prefix")
        ));
        assert_eq!(
            drops.load(Ordering::SeqCst),
            1,
            "drop before exposing failure"
        );
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut task),
            Poll::Ready(None)
        ));
        assert_eq!(
            polls.load(Ordering::SeqCst),
            2,
            "never poll a record after failure"
        );
    }

    #[test]
    fn ndjson_source_failure_preserves_error_and_fuses_after_first_failure() {
        let (source, polls, drops) = tracked(asupersync::stream::iter([
            Ok(1_u8),
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "source lost")),
            Ok(2),
        ]));
        let mut stream = NdjsonStream::try_new(source);
        let mut task = Context::from_waker(Waker::noop());
        assert!(
            matches!(Pin::new(&mut stream).poll_next(&mut task), Poll::Ready(Some(Ok(bytes))) if bytes == b"1\n")
        );
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut task),
            Poll::Ready(Some(Err(StreamError::Io(error))))
                if error.kind() == io::ErrorKind::BrokenPipe && error.to_string() == "source lost"
        ));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut task),
            Poll::Ready(None)
        ));
        assert_eq!(polls.load(Ordering::SeqCst), 2);
    }

    struct PendingSource;

    impl Stream for PendingSource {
        type Item = u8;

        fn poll_next(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<Option<u8>> {
            Poll::Pending
        }
    }

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn ndjson_request_cancellation_wakes_quiet_source_and_drop_removes_observer() {
        let foreign = Cx::for_testing();
        foreign.cancel_fast(asupersync::types::CancelKind::User);
        let _foreign = Cx::set_current(Some(foreign));
        for cancel_before_drop in [false, true] {
            let request_cx = crate::RequestContext::new(Cx::for_testing(), 1);
            let request = crate::Request::new(crate::Method::Get, "/records");
            let (source, polls, drops) = tracked(PendingSource);
            let response =
                NdjsonResponse::new(source).into_response_with_context(&request_cx, &request);
            let ResponseBody::Stream(mut body) = response.into_parts().2 else {
                panic!("NDJSON response must stream");
            };
            let wakes = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wakes));
            let mut task = Context::from_waker(&waker);
            assert!(
                body.as_mut().poll_next(&mut task).is_pending(),
                "an unrelated ambient cancellation must not abort the owning request"
            );
            assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
            if cancel_before_drop {
                request_cx
                    .cx()
                    .cancel_fast(asupersync::types::CancelKind::User);
                assert!(wakes.0.load(Ordering::SeqCst) > 0);
                assert!(matches!(
                    body.as_mut().poll_next(&mut task),
                    Poll::Ready(Some(Err(StreamError::Cancelled)))
                ));
                assert_eq!(drops.load(Ordering::SeqCst), 1);
                assert!(matches!(
                    body.as_mut().poll_next(&mut task),
                    Poll::Ready(None)
                ));
            } else {
                drop(body);
                request_cx
                    .cx()
                    .cancel_fast(asupersync::types::CancelKind::User);
                assert_eq!(
                    wakes.0.load(Ordering::SeqCst),
                    0,
                    "no stale wake after body drop"
                );
            }
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            assert_eq!(polls.load(Ordering::SeqCst), 1);
        }

        // Without an explicit owner, the ambient cancellation still applies.
        let (source, polls, drops) = tracked(asupersync::stream::iter([1_u8]));
        let mut unbound = NdjsonStream::new(source);
        let mut task = Context::from_waker(Waker::noop());
        assert!(matches!(
            Pin::new(&mut unbound).poll_next(&mut task),
            Poll::Ready(Some(Err(StreamError::Cancelled)))
        ));
        assert!(matches!(
            Pin::new(&mut unbound).poll_next(&mut task),
            Poll::Ready(None)
        ));
        assert_eq!(polls.load(Ordering::SeqCst), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ndjson_cancellation_during_serialization_cannot_publish_a_ready_record() {
        struct Cancelling(Cx);
        impl Serialize for Cancelling {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.0.cancel_fast(asupersync::types::CancelKind::User);
                serializer.serialize_u8(1)
            }
        }
        let request_cx = Cx::for_testing();
        let (source, polls, drops) =
            tracked(asupersync::stream::iter([Cancelling(request_cx.clone())]));
        let mut stream = NdjsonStream::new(source).with_cx(request_cx);
        let mut task = Context::from_waker(Waker::noop());
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut task),
            Poll::Ready(Some(Err(StreamError::Cancelled)))
        ));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut task),
            Poll::Ready(None)
        ));
        assert_eq!(polls.load(Ordering::SeqCst), 1);
    }
}
