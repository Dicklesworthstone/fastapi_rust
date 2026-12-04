//! Server-Sent Events (SSE) support.
//!
//! This module provides types and utilities for implementing server-sent events
//! as defined in the [HTML Living Standard](https://html.spec.whatwg.org/multipage/server-sent-events.html).
//!
//! # Overview
//!
//! Server-Sent Events allow servers to push data to clients over HTTP. The connection
//! stays open and the server can send events whenever new data is available.
//!
//! # Example
//!
//! ```ignore
//! use fastapi_core::sse::{SseEvent, SseResponse};
//! use fastapi_core::Response;
//! use asupersync::stream;
//!
//! async fn event_stream() -> Response {
//!     // Create an async stream of events
//!     let events = stream::iter(vec![
//!         SseEvent::message("Hello!"),
//!         SseEvent::new("World!")
//!             .event_type("greeting")
//!             .id("1"),
//!     ]);
//!
//!     SseResponse::new(events).into_response()
//! }
//! ```
//!
//! # Event Format
//!
//! Each event is sent as a text block with the following format:
//!
//! ```text
//! event: <event-type>\n
//! id: <id>\n
//! retry: <milliseconds>\n
//! data: <data-line-1>\n
//! data: <data-line-2>\n
//! \n
//! ```
//!
//! - `event`: Optional event type (default is "message")
//! - `id`: Optional event ID for resumption
//! - `retry`: Optional reconnection time in milliseconds
//! - `data`: The actual payload (required, can be multiple lines)
//!
//! # Keep-Alive
//!
//! Idle streams send a keep-alive comment every 30 seconds by default.
//! [`SseConfig`] changes the interval and comment, or disables heartbeats.
//! [`SseEvent::comment()`] also allows application-supplied comments.
//!
//! # Cancellation
//!
//! Typed SSE responses bind the request's cancellation context. Transport failures
//! are detected by normal response writes, including heartbeats. Dropping the
//! response drops its event source and owned timer; cancellation is a body error,
//! so an interrupted stream is not reported as a successfully completed response.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use asupersync::stream::Stream;
use asupersync::time::{Sleep, wall_now};
use asupersync::{Cx, Time};

use crate::response::{IntoResponse, Response, ResponseBody, StatusCode, StreamError};

/// A Server-Sent Event.
///
/// Events consist of one or more fields:
/// - `data`: The message payload (required, can contain newlines)
/// - `event`: The event type (optional, defaults to "message")
/// - `id`: An identifier for the event (optional, used for resumption)
/// - `retry`: Reconnection time in milliseconds (optional)
/// - `comment`: A comment (not delivered to the event listener)
///
/// # Example
///
/// ```ignore
/// use fastapi_core::sse::SseEvent;
///
/// // Simple message
/// let event = SseEvent::message("Hello, World!");
///
/// // Event with type and ID
/// let event = SseEvent::new("user joined")
///     .event_type("join")
///     .id("123");
///
/// // JSON data
/// let event = SseEvent::new(r#"{"user":"alice","action":"login"}"#)
///     .event_type("user_event");
///
/// // Keep-alive comment
/// let event = SseEvent::comment("keep-alive");
/// ```
#[derive(Debug, Clone)]
pub struct SseEvent {
    data: Option<String>,
    event_type: Option<String>,
    id: Option<String>,
    retry: Option<u64>,
    comment: Option<String>,
}

impl SseEvent {
    /// Create a new SSE event with the given data.
    ///
    /// The data can contain newlines - each line will be prefixed with `data: `.
    #[must_use]
    pub fn new(data: impl Into<String>) -> Self {
        Self {
            data: Some(data.into()),
            event_type: None,
            id: None,
            retry: None,
            comment: None,
        }
    }

    /// Create a simple message event.
    ///
    /// Equivalent to `SseEvent::new(data)`.
    #[must_use]
    pub fn message(data: impl Into<String>) -> Self {
        Self::new(data)
    }

    /// Create a keep-alive comment.
    ///
    /// Comments are sent but not delivered to event listeners.
    /// Use these to prevent connection timeouts.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let keepalive = SseEvent::comment("heartbeat");
    /// ```
    #[must_use]
    pub fn comment(comment: impl Into<String>) -> Self {
        Self {
            data: None,
            event_type: None,
            id: None,
            retry: None,
            comment: Some(comment.into()),
        }
    }

    /// Set the event type.
    ///
    /// Carriage returns and line feeds are removed when encoding this single-line
    /// field, so a field value cannot inject additional events or fields.
    ///
    /// If not set, the event type defaults to "message".
    ///
    /// # Example
    ///
    /// ```ignore
    /// let event = SseEvent::new("user logged in")
    ///     .event_type("login");
    /// ```
    #[must_use]
    pub fn event_type(mut self, event_type: impl Into<String>) -> Self {
        self.event_type = Some(event_type.into());
        self
    }

    /// Set the event ID.
    ///
    /// Carriage returns and line feeds are removed when encoding. IDs containing
    /// a NUL character are omitted, as required by the event-stream parser.
    /// An empty ID is preserved to reset the client's last event ID.
    ///
    /// The client stores this ID and sends it in the `Last-Event-ID` header
    /// when reconnecting, allowing the server to resume from where it left off.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let event = SseEvent::new("data")
    ///     .id("12345");
    /// ```
    #[must_use]
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Set the retry timeout in milliseconds.
    ///
    /// This tells the client how long to wait before attempting to reconnect
    /// if the connection is lost.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let event = SseEvent::new("data")
    ///     .retry_ms(5000); // 5 seconds
    /// ```
    #[must_use]
    pub fn retry_ms(mut self, milliseconds: u64) -> Self {
        self.retry = Some(milliseconds);
        self
    }

    /// Set the retry timeout from a Duration.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use std::time::Duration;
    ///
    /// let event = SseEvent::new("data")
    ///     .retry(Duration::from_secs(5));
    /// ```
    #[must_use]
    pub fn retry(self, duration: Duration) -> Self {
        self.retry_ms(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
    }

    /// Format the event as SSE wire format.
    ///
    /// Returns bytes ready to be sent to the client.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut output = Vec::with_capacity(256);

        // Write comment if present
        if let Some(ref comment) = self.comment {
            write_lines(&mut output, b": ", comment);
        }

        // Write event type if present
        if let Some(ref event_type) = self.event_type {
            output.extend_from_slice(b"event: ");
            write_single_line(&mut output, event_type);
            output.push(b'\n');
        }

        // Write ID if present
        if let Some(ref id) = self.id
            && !id.contains('\0')
        {
            output.extend_from_slice(b"id: ");
            write_single_line(&mut output, id);
            output.push(b'\n');
        }

        // Write retry if present
        if let Some(retry) = self.retry {
            output.extend_from_slice(b"retry: ");
            output.extend_from_slice(retry.to_string().as_bytes());
            output.push(b'\n');
        }

        // Write data lines (each line gets "data: " prefix)
        if let Some(ref data) = self.data {
            write_lines(&mut output, b"data: ", data);
        }

        // Events are terminated by a blank line
        output.push(b'\n');

        output
    }
}

// The event-stream grammar recognizes CR, LF, and CRLF as line endings. Preserve
// the final empty line: the browser removes exactly one trailing LF from data.
fn write_lines(output: &mut Vec<u8>, prefix: &[u8], mut value: &str) {
    loop {
        let end = value.find(['\r', '\n']).unwrap_or(value.len());
        output.extend_from_slice(prefix);
        output.extend_from_slice(value[..end].as_bytes());
        output.push(b'\n');
        if end == value.len() {
            break;
        }
        let delimiter = if value[end..].starts_with("\r\n") {
            2
        } else {
            1
        };
        value = &value[end + delimiter..];
    }
}

fn write_single_line(output: &mut Vec<u8>, value: &str) {
    output.extend(value.bytes().filter(|byte| !matches!(byte, b'\r' | b'\n')));
}

impl From<&str> for SseEvent {
    fn from(data: &str) -> Self {
        Self::new(data)
    }
}

impl From<String> for SseEvent {
    fn from(data: String) -> Self {
        Self::new(data)
    }
}

/// A wrapper that converts an async stream of SSE events into formatted bytes.
///
/// This stream produces fallible byte chunks suitable for [`ResponseBody::try_stream`].
/// Cancellation is an error; source completion is the only successful end-of-stream.
pub struct SseStream<S> {
    inner: Option<S>,
    interval: Duration,
    heartbeat: Vec<u8>,
    last_output_at: Option<Time>,
    timer: Option<Sleep>,
    cancel_cx: Option<Cx>,
    cancel_wait: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl<S> SseStream<S> {
    /// Create a stream with the default 30-second idle heartbeat.
    #[must_use]
    pub fn new(stream: S) -> Self {
        Self::with_config(stream, SseConfig::default())
    }

    /// Create a stream with a configurable idle heartbeat.
    ///
    /// The timer starts when the stream is first polled, not when it is built.
    /// Each delivered event or heartbeat starts a fresh interval. A zero interval
    /// disables the timer. Ready events and end-of-stream take priority over it.
    #[must_use]
    pub fn with_config(stream: S, config: SseConfig) -> Self {
        Self {
            inner: Some(stream),
            interval: Duration::from_secs(config.keep_alive_secs),
            heartbeat: SseEvent::comment(config.keep_alive_comment).to_bytes(),
            last_output_at: None,
            timer: None,
            cancel_cx: None,
            cancel_wait: None,
        }
    }

    /// Bind cancellation to the request that owns this stream.
    #[must_use]
    pub fn with_cx(mut self, cx: Cx) -> Self {
        self.cancel_cx = Some(cx.clone());
        self.cancel_wait = Some(Box::pin(async move { cx.cancelled().await }));
        self
    }

    fn cancelled(&self) -> bool {
        self.cancel_cx.as_ref().is_some_and(Cx::is_cancel_requested)
            || Cx::current().as_ref().is_some_and(Cx::is_cancel_requested)
    }

    fn finish(&mut self) {
        self.timer = None;
        self.cancel_wait = None;
        self.inner = None;
        self.last_output_at = None;
    }
}

impl<S> Stream for SseStream<S>
where
    S: Stream<Item = SseEvent> + Unpin,
{
    type Item = Result<Vec<u8>, StreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.inner.is_none() {
            return Poll::Ready(None);
        }
        if self.cancelled() {
            self.finish();
            return Poll::Ready(Some(Err(StreamError::Cancelled)));
        }

        let next = Pin::new(self.inner.as_mut().expect("active SSE source")).poll_next(cx);
        if self.cancelled() {
            self.finish();
            return Poll::Ready(Some(Err(StreamError::Cancelled)));
        }
        match next {
            Poll::Ready(Some(event)) => {
                self.timer = None;
                self.last_output_at = Some(wall_now());
                return Poll::Ready(Some(Ok(event.to_bytes())));
            }
            Poll::Ready(None) => {
                self.finish();
                return Poll::Ready(None);
            }
            Poll::Pending => {}
        }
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
        if self.interval.is_zero() {
            return Poll::Pending;
        }

        if self.timer.is_none() {
            let started = *self.last_output_at.get_or_insert_with(wall_now);
            self.timer = Some(Sleep::after(started, self.interval));
        }
        if Pin::new(self.timer.as_mut().expect("active SSE heartbeat"))
            .poll(cx)
            .is_pending()
        {
            return Poll::Pending;
        }

        // Sleep also completes when its ambient task is cancelled. That must
        // terminate the body with an error, never emit a spurious heartbeat.
        if self.cancelled() {
            self.finish();
            return Poll::Ready(Some(Err(StreamError::Cancelled)));
        }
        self.timer = None;
        self.last_output_at = Some(wall_now());
        Poll::Ready(Some(Ok(self.heartbeat.clone())))
    }
}

/// Configuration for SSE responses.
#[derive(Debug, Clone)]
pub struct SseConfig {
    /// Keep-alive interval in seconds (0 = disabled).
    pub keep_alive_secs: u64,
    /// Comment to send for keep-alive.
    pub keep_alive_comment: String,
}

impl Default for SseConfig {
    fn default() -> Self {
        Self {
            keep_alive_secs: 30,
            keep_alive_comment: "keep-alive".to_string(),
        }
    }
}

impl SseConfig {
    /// Create a new SSE configuration with defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the keep-alive interval.
    #[must_use]
    pub fn keep_alive_secs(mut self, seconds: u64) -> Self {
        self.keep_alive_secs = seconds;
        self
    }

    /// Disable keep-alive.
    #[must_use]
    pub fn disable_keep_alive(mut self) -> Self {
        self.keep_alive_secs = 0;
        self
    }

    /// Set the keep-alive comment text.
    #[must_use]
    pub fn keep_alive_comment(mut self, comment: impl Into<String>) -> Self {
        self.keep_alive_comment = comment.into();
        self
    }
}

/// Builder for creating SSE responses.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::sse::{SseEvent, SseResponse};
/// use asupersync::stream;
///
/// async fn events() -> SseResponse {
///     let events = stream::iter(vec![
///         SseEvent::message("Hello"),
///         SseEvent::message("World"),
///     ]);
///
///     SseResponse::new(events)
/// }
/// ```
pub struct SseResponse {
    stream: Pin<Box<dyn Stream<Item = SseEvent> + Send>>,
    config: SseConfig,
}

impl SseResponse {
    /// Create a new SSE response from an event stream.
    ///
    /// The source is pinned and boxed so handlers can return this nameable type
    /// directly, including when their source does not implement Unpin.
    #[must_use]
    pub fn new<S>(stream: S) -> Self
    where
        S: Stream<Item = SseEvent> + Send + 'static,
    {
        Self {
            stream: Box::pin(stream),
            config: SseConfig::default(),
        }
    }

    /// Create an SSE response with custom configuration.
    #[must_use]
    pub fn with_config<S>(stream: S, config: SseConfig) -> Self
    where
        S: Stream<Item = SseEvent> + Send + 'static,
    {
        Self {
            stream: Box::pin(stream),
            config,
        }
    }

    /// Convert to an HTTP Response.
    ///
    /// Sets the appropriate headers for SSE:
    /// - `Content-Type: text/event-stream`
    /// - `Cache-Control: no-cache`
    /// - `X-Accel-Buffering: no`
    #[must_use]
    pub fn into_response(self) -> Response {
        self.build_response(None)
    }

    fn build_response(self, cx: Option<Cx>) -> Response {
        let mut sse_stream = SseStream::with_config(self.stream, self.config);
        if let Some(cx) = cx {
            sse_stream = sse_stream.with_cx(cx);
        }

        Response::with_status(StatusCode::OK)
            .header("content-type", b"text/event-stream".to_vec())
            .header("cache-control", b"no-cache".to_vec())
            .header("x-accel-buffering", b"no".to_vec()) // Disable nginx buffering
            .body(ResponseBody::try_stream(sse_stream))
    }
}

impl IntoResponse for SseResponse {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        Some((
            StatusCode::OK,
            fastapi_openapi::Response {
                description: "Server-sent event stream".to_owned(),
                content: std::collections::HashMap::from([(
                    "text/event-stream".to_owned(),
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
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
    ) -> Response {
        self.build_response(Some(ctx.cx().clone()))
    }
}

/// Convenience function to create an SSE response from an iterator.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::sse::{sse_response, SseEvent};
///
/// let events = vec![
///     SseEvent::message("Hello"),
///     SseEvent::message("World"),
/// ];
///
/// let response = sse_response(asupersync::stream::iter(events));
/// ```
pub fn sse_response<S>(stream: S) -> Response
where
    S: Stream<Item = SseEvent> + Send + 'static,
{
    SseResponse::new(stream).into_response()
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_simple_message() {
        let event = SseEvent::message("Hello, World!");
        let bytes = event.to_bytes();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("data: Hello, World!\n"));
        assert!(output.ends_with("\n\n"));
    }

    #[test]
    fn event_with_type() {
        let event = SseEvent::new("user joined").event_type("join");
        let bytes = event.to_bytes();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("event: join\n"));
        assert!(output.contains("data: user joined\n"));
    }

    #[test]
    fn event_with_id() {
        let event = SseEvent::new("data").id("12345");
        let bytes = event.to_bytes();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("id: 12345\n"));
    }

    #[test]
    fn event_with_retry() {
        let event = SseEvent::new("data").retry_ms(5000);
        let bytes = event.to_bytes();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("retry: 5000\n"));
    }

    #[test]
    fn event_multiline_data() {
        let event = SseEvent::new("line1\nline2\nline3");
        let bytes = event.to_bytes();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("data: line1\n"));
        assert!(output.contains("data: line2\n"));
        assert!(output.contains("data: line3\n"));
    }

    #[test]
    fn event_comment() {
        let event = SseEvent::comment("keep-alive");
        let bytes = event.to_bytes();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains(": keep-alive\n"));
    }

    #[test]
    fn event_full_format() {
        let event = SseEvent::new("payload")
            .event_type("update")
            .id("42")
            .retry_ms(3000);
        let bytes = event.to_bytes();
        let output = String::from_utf8_lossy(&bytes);

        // Check order: event, id, retry, data
        let event_pos = output.find("event:").unwrap();
        let id_pos = output.find("id:").unwrap();
        let retry_pos = output.find("retry:").unwrap();
        let data_pos = output.find("data:").unwrap();

        assert!(event_pos < id_pos);
        assert!(id_pos < retry_pos);
        assert!(retry_pos < data_pos);
    }

    #[test]
    fn event_from_str() {
        let event: SseEvent = "Hello".into();
        let bytes = event.to_bytes();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("data: Hello\n"));
    }

    #[test]
    fn event_from_string() {
        let event: SseEvent = String::from("World").into();
        let bytes = event.to_bytes();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("data: World\n"));
    }

    #[test]
    fn config_defaults() {
        let config = SseConfig::default();
        assert_eq!(config.keep_alive_secs, 30);
        assert_eq!(config.keep_alive_comment, "keep-alive");
    }

    #[test]
    fn config_custom() {
        let config = SseConfig::new()
            .keep_alive_secs(60)
            .keep_alive_comment("heartbeat");
        assert_eq!(config.keep_alive_secs, 60);
        assert_eq!(config.keep_alive_comment, "heartbeat");
    }

    #[test]
    fn config_disable_keepalive() {
        let config = SseConfig::new().disable_keep_alive();
        assert_eq!(config.keep_alive_secs, 0);
    }

    #[test]
    fn event_empty_data() {
        let event = SseEvent::new("");
        let bytes = event.to_bytes();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("data: \n"));
    }

    #[test]
    fn retry_from_duration() {
        let event = SseEvent::new("data").retry(Duration::from_secs(10));
        let bytes = event.to_bytes();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("retry: 10000\n"));
    }

    #[test]
    fn encoder_preserves_trailing_data_and_contains_field_injection() {
        assert_eq!(
            SseEvent::new("one\r\ntwo\rthree\n\n").to_bytes(),
            b"data: one\ndata: two\ndata: three\ndata: \ndata: \n\n"
        );
        assert_eq!(
            SseEvent::comment("beat\r\ndata: forged\r\rid: forged\n").to_bytes(),
            b": beat\n: data: forged\n: \n: id: forged\n: \n\n"
        );
        assert_eq!(
            SseEvent::new("hello")
                .event_type("update\r\nid: forged")
                .id("123\n\ndata: forged")
                .to_bytes(),
            b"event: updateid: forged\nid: 123data: forged\ndata: hello\n\n"
        );
        assert_eq!(SseEvent::comment("").to_bytes(), b": \n\n");
        assert_eq!(SseEvent::new("").to_bytes(), b"data: \n\n");
        assert_eq!(
            SseEvent::new("unicode: \u{1f30d}\0")
                .id("bad\0id")
                .to_bytes(),
            "data: unicode: \u{1f30d}\0\n\n".as_bytes()
        );
        assert_eq!(
            SseEvent::new("reset").id("").to_bytes(),
            b"id: \ndata: reset\n\n"
        );
        assert_eq!(
            SseEvent::new("retry").retry(Duration::MAX).to_bytes(),
            format!("retry: {}\ndata: retry\n\n", u64::MAX).as_bytes()
        );
    }

    use asupersync::runtime::RuntimeBuilder;
    use asupersync::time::{TimerDriverHandle, VirtualClock};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Wake, Waker};

    #[derive(Default)]
    struct SourceState {
        ready: VecDeque<SseEvent>,
        eof: bool,
        polls: usize,
        drops: usize,
    }

    struct ControlledSource(Arc<Mutex<SourceState>>);

    impl Stream for ControlledSource {
        type Item = SseEvent;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<SseEvent>> {
            let mut state = self.0.lock().unwrap();
            state.polls += 1;
            if let Some(event) = state.ready.pop_front() {
                Poll::Ready(Some(event))
            } else if state.eof {
                Poll::Ready(None)
            } else {
                Poll::Pending
            }
        }
    }

    impl Drop for ControlledSource {
        fn drop(&mut self) {
            self.0.lock().unwrap().drops += 1;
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

    fn with_native_clock(test: impl FnOnce(Arc<VirtualClock>, TimerDriverHandle)) {
        let clock = Arc::new(VirtualClock::starting_at(Time::from_secs(10)));
        let timers = TimerDriverHandle::with_virtual_clock(Arc::clone(&clock));
        let runtime = RuntimeBuilder::current_thread()
            .with_timer_driver(timers.clone())
            .build()
            .expect("native SSE timer runtime");
        runtime.block_on(async move {
            assert_eq!(wall_now(), Time::from_secs(10));
            test(clock, timers);
        });
    }

    fn take_chunk<S: Stream<Item = SseEvent> + Unpin>(
        stream: &mut SseStream<S>,
        cx: &mut Context<'_>,
    ) -> Vec<u8> {
        match Pin::new(stream).poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => bytes,
            value => panic!("expected a ready SSE chunk, got {value:?}"),
        }
    }

    #[test]
    fn native_heartbeat_wakes_lazily_without_catch_up_and_drops_timer() {
        with_native_clock(|clock, timers| {
            let state = Arc::new(Mutex::new(SourceState::default()));
            let mut stream = SseStream::with_config(
                ControlledSource(Arc::clone(&state)),
                SseConfig::new()
                    .keep_alive_secs(1)
                    .keep_alive_comment("tick\r\n"),
            );
            let wakes = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wakes));
            let mut cx = Context::from_waker(&waker);
            assert_eq!(timers.pending_count(), 0);
            clock.advance(10_000_000_000);
            assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());
            assert_eq!(timers.next_deadline(), Some(Time::from_secs(21)));
            assert_eq!(timers.pending_count(), 1);
            clock.advance(999_000_000);
            assert_eq!(timers.process_timers(), 0);
            assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
            clock.advance(1_000_000);
            assert_eq!(timers.process_timers(), 1);
            assert!(wakes.0.load(Ordering::SeqCst) > 0);
            assert_eq!(take_chunk(&mut stream, &mut cx), b": tick\n: \n\n");

            clock.advance(10_000_000_000);
            assert_eq!(take_chunk(&mut stream, &mut cx), b": tick\n: \n\n");
            assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());
            assert_eq!(timers.next_deadline(), Some(Time::from_secs(32)));
            assert_eq!(timers.pending_count(), 1);
            drop(stream);
            assert_eq!(timers.pending_count(), 0);
            assert_eq!(state.lock().unwrap().drops, 1);
        });
    }

    #[test]
    fn native_events_reset_idle_and_events_or_eof_win_due_heartbeats() {
        with_native_clock(|clock, timers| {
            let state = Arc::new(Mutex::new(SourceState::default()));
            let mut stream = SseStream::with_config(
                ControlledSource(Arc::clone(&state)),
                SseConfig::new().keep_alive_secs(1),
            );
            let mut cx = Context::from_waker(Waker::noop());
            assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());
            clock.advance(500_000_000);
            state
                .lock()
                .unwrap()
                .ready
                .push_back(SseEvent::new("first"));
            assert_eq!(take_chunk(&mut stream, &mut cx), b"data: first\n\n");
            assert_eq!(timers.pending_count(), 0);
            assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());
            clock.advance(500_000_000);
            assert_eq!(timers.process_timers(), 0, "event reset the old deadline");
            assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());
            clock.advance(500_000_000);
            assert_eq!(timers.process_timers(), 1);
            state.lock().unwrap().ready.push_back(SseEvent::new("due"));
            assert_eq!(take_chunk(&mut stream, &mut cx), b"data: due\n\n");
            assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());
            clock.advance(1_000_000_000);
            assert_eq!(timers.process_timers(), 1);
            state.lock().unwrap().eof = true;
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut cx),
                Poll::Ready(None)
            ));
            assert_eq!(timers.pending_count(), 0);
            assert_eq!(state.lock().unwrap().drops, 1);
            let polls = state.lock().unwrap().polls;
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut cx),
                Poll::Ready(None)
            ));
            assert_eq!(state.lock().unwrap().polls, polls, "EOF is fused");
        });
    }

    #[test]
    fn native_disabled_heartbeat_has_no_timer_and_typed_cancellation_is_an_error() {
        with_native_clock(|clock, timers| {
            let state = Arc::new(Mutex::new(SourceState::default()));
            let request_cx = crate::RequestContext::new(Cx::for_testing(), 1);
            let request = crate::Request::new(crate::Method::Get, "/events");
            let response = SseResponse::with_config(
                ControlledSource(Arc::clone(&state)),
                SseConfig::new().disable_keep_alive(),
            )
            .into_response_with_context(&request_cx, &request);
            let ResponseBody::Stream(mut body) = response.into_parts().2 else {
                panic!("SSE response must stream");
            };
            let wakes = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wakes));
            let mut cx = Context::from_waker(&waker);
            assert!(body.as_mut().poll_next(&mut cx).is_pending());
            clock.advance(3_600_000_000_000);
            assert_eq!(timers.process_timers(), 0);
            assert!(body.as_mut().poll_next(&mut cx).is_pending());
            assert_eq!(timers.pending_count(), 0);
            assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
            request_cx
                .cx()
                .cancel_fast(asupersync::types::CancelKind::User);
            assert!(
                wakes.0.load(Ordering::SeqCst) > 0,
                "bound request cancellation must wake a parked source"
            );
            assert!(matches!(
                body.as_mut().poll_next(&mut cx),
                Poll::Ready(Some(Err(StreamError::Cancelled)))
            ));
            assert_eq!(state.lock().unwrap().drops, 1);
            assert!(matches!(
                body.as_mut().poll_next(&mut cx),
                Poll::Ready(None)
            ));
        });
    }

    #[test]
    fn dropped_sse_unregisters_request_cancellation_observer() {
        let state = Arc::new(Mutex::new(SourceState::default()));
        let request_cx = Cx::for_testing();
        let mut stream = SseStream::with_config(
            ControlledSource(Arc::clone(&state)),
            SseConfig::new().disable_keep_alive(),
        )
        .with_cx(request_cx.clone());
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());
        drop(stream);
        assert_eq!(state.lock().unwrap().drops, 1);
        request_cx.cancel_fast(asupersync::types::CancelKind::User);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
    }
}
