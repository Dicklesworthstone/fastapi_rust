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
//! ```
//! use fastapi_core::{SseEvent, SseResponse};
//!
//! async fn event_stream() -> SseResponse {
//!     SseResponse::from_events([
//!         SseEvent::message("Hello!"),
//!         SseEvent::new("World!")
//!             .event_type("greeting")
//!             .id("1"),
//!     ])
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
//! [`SseConfig`] enables idle keep-alive comments by default. Their timer uses
//! the serving request's asupersync context and clock. No extra runtime, task,
//! or producer queue is created. Ready events take priority over keep-alives.
//! A pending stream with keep-alives enabled requires an authorized timer
//! driver; finite ready streams and disabled keep-alives need no timer.
//!
//! # Cancellation
//!
//! Request cancellation wakes pending streams, including those with keep-alives
//! disabled. Cancellation and producer errors end the body
//! with a [`StreamError`]. The producer and timer are released before request
//! dependency cleanup. Dropping the response also releases both immediately.

use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use asupersync::stream::{Stream, StreamExt};
use asupersync::time::{SleepError, sleep_until_cx};
use asupersync::{Cx, Time};

use crate::response::{IntoResponse, Response, ResponseBody, StatusCode, StreamError};

/// An SSE field that cannot be represented without changing event boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseEventError {
    /// Event names cannot contain carriage returns or line feeds.
    InvalidEventType,
    /// Event IDs cannot contain carriage returns, line feeds, or NUL bytes.
    InvalidId,
}

impl fmt::Display for SseEventError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidEventType => "SSE event types cannot contain CR or LF",
            Self::InvalidId => "SSE event IDs cannot contain CR, LF, or NUL",
        })
    }
}

impl std::error::Error for SseEventError {}

impl From<SseEventError> for StreamError {
    fn from(error: SseEventError) -> Self {
        Self::Io(io::Error::new(io::ErrorKind::InvalidInput, error))
    }
}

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
    /// If not set, the event type defaults to "message".
    /// Carriage returns and line feeds are removed by [`Self::to_bytes`].
    /// Use [`Self::try_to_bytes`] to reject them instead.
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
    /// The client stores this ID and sends it in the `Last-Event-ID` header
    /// when reconnecting, allowing the server to resume from where it left off.
    /// An empty ID resets that value. [`Self::to_bytes`] removes CR and LF,
    /// and omits IDs containing NUL. [`Self::try_to_bytes`] rejects them instead.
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
    /// Returns UTF-8 bytes ready to be sent to the client. Data and comments
    /// accept LF, CRLF, and CR line endings, normalized to LF. Empty and trailing
    /// data lines are preserved so an EventSource receives the complete payload.
    /// CR and LF in event types and IDs are removed to contain field injection.
    /// IDs containing NUL are omitted, matching the event-stream parser.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut output = Vec::with_capacity(256);

        if let Some(ref comment) = self.comment {
            write_lines(&mut output, b": ", comment);
        }
        if let Some(ref event_type) = self.event_type {
            output.extend_from_slice(b"event: ");
            write_single_line(&mut output, event_type);
            output.push(b'\n');
        }
        if let Some(ref id) = self.id
            && !id.contains('\0')
        {
            output.extend_from_slice(b"id: ");
            write_single_line(&mut output, id);
            output.push(b'\n');
        }
        if let Some(retry) = self.retry {
            output.extend_from_slice(b"retry: ");
            output.extend_from_slice(retry.to_string().as_bytes());
            output.push(b'\n');
        }
        if let Some(ref data) = self.data {
            write_lines(&mut output, b"data: ", data);
        }
        output.push(b'\n');
        output
    }

    /// Encode an event without sanitizing its event type or ID.
    ///
    /// Invalid metadata fails before any bytes are returned. Regular SSE
    /// streams use [`Self::to_bytes`]; producers may opt into strict validation
    /// and propagate this error through a fallible event stream.
    pub fn try_to_bytes(&self) -> Result<Vec<u8>, SseEventError> {
        if self
            .event_type
            .as_ref()
            .is_some_and(|value| value.contains(['\r', '\n']))
        {
            return Err(SseEventError::InvalidEventType);
        }
        if self
            .id
            .as_ref()
            .is_some_and(|value| value.contains(['\r', '\n', '\0']))
        {
            return Err(SseEventError::InvalidId);
        }
        Ok(self.to_bytes())
    }
}

// SSE recognizes CR, LF, and CRLF. `str::lines` misses lone CR and discards a
// trailing empty line, which would silently change the delivered payload.
fn write_lines(output: &mut Vec<u8>, prefix: &[u8], value: &str) {
    let bytes = value.as_bytes();
    let mut start = 0;
    let mut offset = 0;
    while offset < bytes.len() {
        if matches!(bytes[offset], b'\r' | b'\n') {
            output.extend_from_slice(prefix);
            output.extend_from_slice(&bytes[start..offset]);
            output.push(b'\n');
            if bytes[offset] == b'\r' && bytes.get(offset + 1) == Some(&b'\n') {
                offset += 1;
            }
            start = offset + 1;
        }
        offset += 1;
    }
    output.extend_from_slice(prefix);
    output.extend_from_slice(&bytes[start..]);
    output.push(b'\n');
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

/// A producer item accepted by [`SseStream`] and [`SseResponse`].
///
/// Both `SseEvent` and `Result<SseEvent, E>` are accepted, where `E` converts to
/// [`StreamError`], including `std::io::Error`.
pub trait IntoSseEvent {
    /// Convert a producer item without losing a body-production error.
    fn into_sse_event(self) -> Result<SseEvent, StreamError>;
}

impl IntoSseEvent for SseEvent {
    fn into_sse_event(self) -> Result<SseEvent, StreamError> {
        Ok(self)
    }
}

impl<E: Into<StreamError>> IntoSseEvent for Result<SseEvent, E> {
    fn into_sse_event(self) -> Result<SseEvent, StreamError> {
        self.map_err(Into::into)
    }
}

type EventStream = Pin<Box<dyn Stream<Item = Result<SseEvent, StreamError>> + Send>>;
type KeepAliveTimer = Pin<Box<dyn Future<Output = Result<(), SleepError>> + Send>>;
type Cancellation = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A demand-driven SSE encoder with idle keep-alives and cancellation.
///
/// Each poll consumes at most one producer item. The source need not be `Unpin`.
/// EOF and errors are terminal: subsequent polls return `None`. This stream can
/// be composed with [`ResponseBody::try_stream`] or other stream adapters.
/// Returning [`SseResponse`] directly from a handler binds the request's context
/// automatically; other users can supply one with [`Self::with_context`].
pub struct SseStream<S> {
    inner: Option<Pin<Box<S>>>,
    config: SseConfig,
    context: Option<Cx>,
    context_bound: bool,
    cancellation: Option<Cancellation>,
    deadline: Option<Time>,
    timer: Option<KeepAliveTimer>,
}

impl<S> fmt::Debug for SseStream<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SseStream")
            .field("config", &self.config)
            .field("finished", &self.inner.is_none())
            .finish_non_exhaustive()
    }
}

impl<S> SseStream<S> {
    /// Encode events with the default keep-alive configuration.
    #[must_use]
    pub fn new(stream: S) -> Self {
        Self::with_config(stream, SseConfig::default())
    }

    /// Encode events with a custom keep-alive configuration.
    ///
    /// The idle interval starts on the first poll, including when a context is
    /// explicitly bound before polling. The source need not be Send or 'static.
    #[must_use]
    pub fn with_config(stream: S, config: SseConfig) -> Self {
        let context = Cx::current();
        Self {
            inner: Some(Box::pin(stream)),
            config,
            context_bound: context.is_some(),
            context,
            cancellation: None,
            deadline: None,
            timer: None,
        }
    }

    /// Bind cancellation and timing to the request that owns this stream.
    #[must_use]
    pub fn with_cx(self, context: Cx) -> Self {
        self.with_context(&context)
    }

    /// Bind cancellation and timing to an explicitly supplied runtime context.
    ///
    /// The binding survives polls under a different ambient context. Without
    /// an explicit binding, construction or the first poll captures the current
    /// context. No independent runtime or clock is created.
    #[must_use]
    pub fn with_context(mut self, context: &Cx) -> Self {
        self.context = Some(context.clone());
        self.context_bound = true;
        self.cancellation = None;
        self.timer = None;
        self.deadline = None;
        self
    }

    fn reset_keep_alive(&mut self) {
        self.timer = None;
        self.deadline = if self.config.keep_alive_secs == 0 {
            None
        } else {
            self.context
                .as_ref()
                .and_then(Cx::timer_driver)
                .map(|driver| driver.now() + Duration::from_secs(self.config.keep_alive_secs))
        };
    }

    fn finish(&mut self) {
        // Mark the producer terminal before running any destructors.
        let producer = self.inner.take();
        self.timer = None;
        self.cancellation = None;
        self.deadline = None;
        drop(producer);
    }

    fn fail(&mut self, error: StreamError) -> Poll<Option<Result<Vec<u8>, StreamError>>> {
        self.finish();
        Poll::Ready(Some(Err(error)))
    }

    fn poll_keep_alive(&mut self, task: &mut Context<'_>) -> Poll<Result<Vec<u8>, StreamError>> {
        if self.config.keep_alive_secs == 0 {
            return Poll::Pending;
        }
        if self.timer.is_none() {
            let Some(context) = self.context.clone() else {
                return Poll::Ready(Err(StreamError::Io(io::Error::other(
                    SleepError::TimerUnavailable,
                ))));
            };
            let Some(deadline) = self.deadline else {
                return Poll::Ready(Err(StreamError::Io(io::Error::other(
                    SleepError::TimerUnavailable,
                ))));
            };
            self.timer = Some(Box::pin(
                async move { sleep_until_cx(&context, deadline).await },
            ));
        }
        match std::task::ready!(self.timer.as_mut().unwrap().as_mut().poll(task)) {
            Ok(()) => {
                self.reset_keep_alive();
                Poll::Ready(Ok(SseEvent::comment(
                    self.config.keep_alive_comment.clone(),
                )
                .to_bytes()))
            }
            Err(SleepError::Cancelled(_)) => Poll::Ready(Err(StreamError::Cancelled)),
            Err(error) => Poll::Ready(Err(StreamError::Io(io::Error::other(error)))),
        }
    }
}

impl<S> Stream for SseStream<S>
where
    S: Stream,
    S::Item: IntoSseEvent,
{
    type Item = Result<Vec<u8>, StreamError>;

    fn poll_next(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.inner.is_none() {
            return Poll::Ready(None);
        }
        if !this.context_bound {
            this.context = Cx::current();
            this.context_bound = true;
        }
        if this.deadline.is_none() && this.timer.is_none() {
            this.reset_keep_alive();
        }
        if let Some(context) = &this.context {
            if context.checkpoint().is_err() {
                return this.fail(StreamError::Cancelled);
            }
            if this.cancellation.is_none() {
                let context = context.clone();
                this.cancellation = Some(Box::pin(async move { context.cancelled().await }));
            }
            if this
                .cancellation
                .as_mut()
                .unwrap()
                .as_mut()
                .poll(task)
                .is_ready()
            {
                return this.fail(StreamError::Cancelled);
            }
        }
        let next = this.inner.as_mut().unwrap().as_mut().poll_next(task);
        // A producer can request cancellation while returning an event or EOF.
        // The abandoned body must never be reported as a successful completion.
        if this.context.as_ref().is_some_and(Cx::is_cancel_requested) {
            return this.fail(StreamError::Cancelled);
        }
        match next {
            Poll::Ready(Some(item)) => match item.into_sse_event() {
                Ok(event) => {
                    this.reset_keep_alive();
                    Poll::Ready(Some(Ok(event.to_bytes())))
                }
                Err(error) => this.fail(error),
            },
            Poll::Ready(None) => {
                this.finish();
                Poll::Ready(None)
            }
            Poll::Pending => match this.poll_keep_alive(task) {
                Poll::Ready(Ok(bytes)) => Poll::Ready(Some(Ok(bytes))),
                Poll::Ready(Err(error)) => this.fail(error),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

/// Configuration for SSE responses.
#[derive(Debug, Clone)]
pub struct SseConfig {
    /// Idle keep-alive interval in seconds (0 = disabled).
    ///
    /// Every emitted event or comment restarts the interval. Missed intervals
    /// are never queued while the client applies backpressure.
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
/// ```
/// use fastapi_core::{SseEvent, SseResponse};
///
/// async fn events() -> SseResponse {
///     SseResponse::from_events([
///         SseEvent::message("Hello"),
///         SseEvent::message("World"),
///     ])
/// }
/// ```
///
/// SSE is an explicit streaming response: its successful status is always 200,
/// and route status defaults and staged [`crate::ResponseContext`] metadata do
/// not replace its headers or status. Add custom response headers or cookies
/// after conversion, or in middleware.
#[derive(Debug)]
#[must_use]
pub struct SseResponse {
    stream: SseStream<EventStream>,
}

impl SseResponse {
    /// Create an SSE response from an infallible or fallible event stream.
    pub fn new<S>(stream: S) -> Self
    where
        S: Stream + Send + 'static,
        S::Item: IntoSseEvent,
    {
        Self::with_config(stream, SseConfig::default())
    }

    /// Create an SSE response with custom configuration.
    pub fn with_config<S>(stream: S, config: SseConfig) -> Self
    where
        S: Stream + Send + 'static,
        S::Item: IntoSseEvent,
    {
        let stream: EventStream = Box::pin(stream.map(IntoSseEvent::into_sse_event));
        Self {
            stream: SseStream::with_config(stream, config),
        }
    }

    /// Create an SSE response from a finite, synchronous event iterator.
    ///
    /// The iterator is consumed on demand, without collecting its events.
    pub fn from_events<I>(events: I) -> Self
    where
        I: IntoIterator,
        I::IntoIter: Send + 'static,
        I::Item: IntoSseEvent,
    {
        Self::new(asupersync::stream::iter(events))
    }

    /// Replace the keep-alive configuration.
    pub fn config(mut self, config: SseConfig) -> Self {
        self.stream.config = config;
        self.stream.timer = None;
        self.stream.deadline = None;
        self
    }

    /// Bind an explicit context before converting to a plain [`Response`].
    ///
    /// Typed route handlers returning `SseResponse` bind their request context
    /// automatically through [`IntoResponse::into_response_with_context`].
    pub fn with_context(mut self, context: &Cx) -> Self {
        self.stream = self.stream.with_context(context);
        self
    }

    /// Convert to an HTTP Response.
    ///
    /// Sets the appropriate headers for SSE:
    /// - `Content-Type: text/event-stream`
    /// - `Cache-Control: no-cache`
    /// - `X-Accel-Buffering: no`
    ///
    /// Connection and transfer-framing headers belong to the HTTP transport;
    /// this response also works over HTTP/2, which forbids `Connection`.
    #[must_use]
    pub fn into_response(self) -> Response {
        Response::with_status(StatusCode::OK)
            .header("content-type", b"text/event-stream".to_vec())
            .header("cache-control", b"no-cache".to_vec())
            .header("x-accel-buffering", b"no".to_vec()) // Disable nginx buffering
            .body(ResponseBody::try_stream(self.stream))
    }
}

impl IntoResponse for SseResponse {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        Some((
            StatusCode::OK,
            fastapi_openapi::Response {
                description: "Server-sent event stream".into(),
                content: std::collections::HashMap::from([(
                    "text/event-stream".into(),
                    fastapi_openapi::MediaType {
                        schema: Some(fastapi_openapi::Schema::string()),
                        example: None,
                    },
                )]),
            },
        ))
    }

    fn into_response(self) -> Response {
        self.into_response()
    }

    fn into_response_with_context(
        self,
        context: &crate::RequestContext,
        _request: &crate::Request,
    ) -> Response {
        self.with_context(context.cx()).into_response()
    }
}

/// Convenience function to create a plain response from an event stream.
///
/// # Example
///
/// ```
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
    S: Stream + Send + 'static,
    S::Item: IntoSseEvent,
{
    SseResponse::new(stream).into_response()
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use asupersync::runtime::{Runtime, RuntimeBuilder};
    use asupersync::time::{TimerDriverHandle, VirtualClock};
    use std::collections::VecDeque;
    use std::marker::PhantomPinned;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Wake, Waker};

    enum SourceStep {
        Event(Result<SseEvent, io::Error>),
        End,
    }

    #[derive(Default)]
    struct SourceState {
        steps: VecDeque<SourceStep>,
        waker: Option<Waker>,
        polls: usize,
        drops: usize,
    }

    #[derive(Clone, Default)]
    struct SourceControl(Arc<Mutex<SourceState>>);

    impl SourceControl {
        fn push(&self, step: SourceStep) {
            let waker = {
                let mut state = self.0.lock().unwrap();
                state.steps.push_back(step);
                state.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }

        fn event(&self, data: &str) {
            self.push(SourceStep::Event(Ok(SseEvent::new(data))));
        }

        fn drops(&self) -> usize {
            self.0.lock().unwrap().drops
        }

        fn polls(&self) -> usize {
            self.0.lock().unwrap().polls
        }
    }

    // A producer that cannot be moved after polling. This exercises the public
    // source contract as well as explicit EOF/error and backpressure control.
    struct PinnedSource {
        control: SourceControl,
        _pin: PhantomPinned,
    }

    impl PinnedSource {
        fn new() -> (Self, SourceControl) {
            let control = SourceControl::default();
            (
                Self {
                    control: control.clone(),
                    _pin: PhantomPinned,
                },
                control,
            )
        }
    }

    impl Stream for PinnedSource {
        type Item = Result<SseEvent, io::Error>;

        fn poll_next(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let mut state = self.as_ref().get_ref().control.0.lock().unwrap();
            state.polls += 1;
            match state.steps.pop_front() {
                Some(SourceStep::Event(event)) => Poll::Ready(Some(event)),
                Some(SourceStep::End) => Poll::Ready(None),
                None => {
                    state.waker = Some(task.waker().clone());
                    Poll::Pending
                }
            }
        }
    }

    impl Drop for PinnedSource {
        fn drop(&mut self) {
            let mut state = self.control.0.lock().unwrap();
            state.drops += 1;
            state.waker = None;
        }
    }

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct ClockContext {
        clock: Arc<VirtualClock>,
        driver: TimerDriverHandle,
        context: Cx,
        _runtime: Runtime,
    }

    impl ClockContext {
        fn new(start: u64) -> Self {
            let clock = Arc::new(VirtualClock::starting_at(Time::from_secs(start)));
            let driver = TimerDriverHandle::with_virtual_clock(Arc::clone(&clock));
            let runtime = RuntimeBuilder::current_thread()
                .with_timer_driver(driver.clone())
                .build()
                .unwrap();
            let context = runtime.request_cx_with_budget(asupersync::Budget::INFINITE);
            Self {
                clock,
                driver,
                context,
                _runtime: runtime,
            }
        }

        fn advance(&self, seconds: u64) {
            self.clock
                .advance_to(self.driver.now() + Duration::from_secs(seconds));
            let _ = self.driver.process_timers();
        }
    }

    fn poll<S>(
        stream: &mut SseStream<S>,
        waker: &Waker,
    ) -> Poll<Option<Result<Vec<u8>, StreamError>>>
    where
        S: Stream,
        S::Item: IntoSseEvent,
    {
        Pin::new(stream).poll_next(&mut Context::from_waker(waker))
    }

    fn chunk<S>(stream: &mut SseStream<S>, waker: &Waker) -> Vec<u8>
    where
        S: Stream,
        S::Item: IntoSseEvent,
    {
        match poll(stream, waker) {
            Poll::Ready(Some(Ok(bytes))) => bytes,
            result => panic!("expected a body chunk, received {result:?}"),
        }
    }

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
    fn wire_format_preserves_empty_trailing_and_all_sse_line_endings() {
        for (data, wire) in [
            ("", "data: \n\n"),
            ("\n", "data: \ndata: \n\n"),
            ("one\n", "data: one\ndata: \n\n"),
            ("one\r", "data: one\ndata: \n\n"),
            ("one\r\n", "data: one\ndata: \n\n"),
            (
                "one\rtwo\r\nthree\n",
                "data: one\ndata: two\ndata: three\ndata: \n\n",
            ),
            ("💬\n\n", "data: 💬\ndata: \ndata: \n\n"),
        ] {
            assert_eq!(SseEvent::new(data).to_bytes(), wire.as_bytes());
        }
        assert_eq!(SseEvent::comment("").to_bytes(), b": \n\n");
        assert_eq!(
            SseEvent::comment("alive\revent: injected\r\n\n").to_bytes(),
            b": alive\n: event: injected\n: \n: \n\n"
        );
    }

    #[test]
    fn event_and_id_fields_reject_injection_but_allow_id_reset() {
        for value in ["update\ndata: injected", "update\rid: injected"] {
            assert_eq!(
                SseEvent::new("safe").event_type(value).try_to_bytes(),
                Err(SseEventError::InvalidEventType)
            );
        }
        for value in ["1\ndata: injected", "1\revent: injected", "1\0ignored"] {
            assert_eq!(
                SseEvent::new("safe").id(value).try_to_bytes(),
                Err(SseEventError::InvalidId)
            );
        }
        assert_eq!(
            SseEvent::new("safe").id("").try_to_bytes().unwrap(),
            b"id: \ndata: safe\n\n"
        );
    }

    #[test]
    fn oversized_retry_duration_saturates_instead_of_wrapping() {
        assert_eq!(
            SseEvent::new("payload").retry(Duration::MAX).to_bytes(),
            format!("retry: {}\ndata: payload\n\n", u64::MAX).as_bytes()
        );
    }

    #[test]
    fn idle_keep_alive_uses_owner_clock_and_wakes_without_polling() {
        let owner = ClockContext::new(1_000);
        let foreign = ClockContext::new(90_000);
        let (source, control) = PinnedSource::new();
        let wake_count = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wake_count));
        let mut stream = SseStream::with_config(
            source,
            SseConfig::new()
                .keep_alive_secs(10)
                .keep_alive_comment("still here"),
        )
        .with_context(&owner.context);
        let _foreign = Cx::set_current(Some(foreign.context.clone()));

        assert!(poll(&mut stream, &waker).is_pending());
        assert_eq!(owner.driver.pending_count(), 1);
        assert_eq!(foreign.driver.pending_count(), 0);
        foreign.advance(1_000);
        owner.advance(9);
        assert_eq!(wake_count.0.load(Ordering::SeqCst), 0);
        assert!(poll(&mut stream, &waker).is_pending());
        owner.advance(1);
        assert!(wake_count.0.load(Ordering::SeqCst) > 0);
        assert_eq!(chunk(&mut stream, &waker), b": still here\n\n");
        assert_eq!(control.drops(), 0);
        assert!(poll(&mut stream, &waker).is_pending());
        drop(stream);
        assert_eq!(owner.driver.pending_count(), 0);
        assert_eq!(control.drops(), 1);
    }

    #[test]
    fn ready_events_restart_idle_interval_and_missed_heartbeats_do_not_accumulate() {
        let owner = ClockContext::new(1_000);
        let (source, control) = PinnedSource::new();
        let mut stream = SseStream::with_config(source, SseConfig::new().keep_alive_secs(10))
            .with_context(&owner.context);
        let waker = Waker::noop();
        assert!(poll(&mut stream, waker).is_pending());

        // A ready real event wins even when the keep-alive deadline has elapsed.
        owner.advance(10);
        control.event("update");
        assert_eq!(chunk(&mut stream, waker), b"data: update\n\n");
        assert_eq!(owner.driver.pending_count(), 0);
        assert!(poll(&mut stream, waker).is_pending());
        owner.advance(9);
        assert!(poll(&mut stream, waker).is_pending());
        owner.advance(1);
        assert_eq!(chunk(&mut stream, waker), b": keep-alive\n\n");

        // No producer polls or background sends occur under downstream pressure.
        let polls = control.polls();
        owner.advance(100);
        assert_eq!(control.polls(), polls);
        assert_eq!(chunk(&mut stream, waker), b": keep-alive\n\n");
        assert!(poll(&mut stream, waker).is_pending());
        owner.advance(9);
        assert!(poll(&mut stream, waker).is_pending());
    }

    #[test]
    fn dropping_next_future_preserves_timer_and_first_poll_context_binding() {
        let owner = ClockContext::new(123);
        let (source, _control) = PinnedSource::new();
        let mut stream = {
            let _no_context = Cx::set_current(None);
            SseStream::with_config(source, SseConfig::new().keep_alive_secs(5))
        };
        {
            let _owner = Cx::set_current(Some(owner.context.clone()));
            let mut next = std::pin::pin!(stream.next());
            assert!(
                next.as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }
        owner.advance(4);
        assert!(poll(&mut stream, Waker::noop()).is_pending());
        owner.advance(1);
        assert_eq!(chunk(&mut stream, Waker::noop()), b": keep-alive\n\n");
    }

    #[test]
    fn disabled_keep_alive_still_wakes_on_cancellation_and_drops_source() {
        let owner = ClockContext::new(100);
        let (source, control) = PinnedSource::new();
        let mut stream = SseStream::with_config(source, SseConfig::new().disable_keep_alive())
            .with_context(&owner.context);
        let wake_count = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wake_count));
        assert!(poll(&mut stream, &waker).is_pending());
        assert_eq!(owner.driver.pending_count(), 0);
        owner.advance(10_000);
        assert_eq!(wake_count.0.load(Ordering::SeqCst), 0);
        owner.context.set_cancel_requested(true);
        assert!(wake_count.0.load(Ordering::SeqCst) > 0);
        assert!(matches!(
            poll(&mut stream, &waker),
            Poll::Ready(Some(Err(StreamError::Cancelled)))
        ));
        assert_eq!(control.drops(), 1);
        let polls = control.polls();
        assert!(matches!(poll(&mut stream, &waker), Poll::Ready(None)));
        assert_eq!(control.polls(), polls);
    }

    #[test]
    fn eof_and_producer_errors_are_terminal_and_release_timer() {
        for fail in [false, true] {
            let owner = ClockContext::new(100);
            let (source, control) = PinnedSource::new();
            let mut stream = SseStream::new(source).with_context(&owner.context);
            assert!(poll(&mut stream, Waker::noop()).is_pending());
            assert_eq!(owner.driver.pending_count(), 1);
            control.push(if fail {
                SourceStep::Event(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "source lost",
                )))
            } else {
                SourceStep::End
            });
            // A source allowed to produce after failure/end must not be polled again.
            control.event("must not escape");
            let result = poll(&mut stream, Waker::noop());
            if fail {
                assert!(
                    matches!(result, Poll::Ready(Some(Err(StreamError::Io(error))))
                    if error.kind() == io::ErrorKind::UnexpectedEof)
                );
            } else {
                assert!(matches!(result, Poll::Ready(None)));
            }
            assert_eq!(control.drops(), 1);
            assert_eq!(owner.driver.pending_count(), 0);
            let polls = control.polls();
            owner.advance(100);
            assert!(matches!(
                poll(&mut stream, Waker::noop()),
                Poll::Ready(None)
            ));
            assert_eq!(control.polls(), polls);
        }
    }

    #[test]
    fn invalid_event_fails_atomically_and_releases_its_producer() {
        let (source, control) = PinnedSource::new();
        control.push(SourceStep::Event(Ok(
            SseEvent::new("safe").id("1\ninjected")
        )));
        control.event("must not escape");
        let strict = source.map(|event| {
            let event = event.map_err(StreamError::from)?;
            event.try_to_bytes()?;
            Ok::<_, StreamError>(event)
        });
        let mut stream = SseStream::new(strict);
        assert!(matches!(
            poll(&mut stream, Waker::noop()),
            Poll::Ready(Some(Err(StreamError::Io(error))))
                if error.kind() == io::ErrorKind::InvalidInput
        ));
        assert_eq!(control.drops(), 1);
        assert_eq!(control.polls(), 1);
        assert!(matches!(
            poll(&mut stream, Waker::noop()),
            Poll::Ready(None)
        ));
    }

    #[test]
    fn dropped_body_unregisters_only_its_own_timer_and_cancellation_wait() {
        let owner = ClockContext::new(500);
        let (source, control) = PinnedSource::new();
        let stream_wakes = Arc::new(WakeCount::default());
        let other_wakes = Arc::new(WakeCount::default());
        let stream_waker = Waker::from(Arc::clone(&stream_wakes));
        let other_waker = Waker::from(Arc::clone(&other_wakes));
        let mut other = std::pin::pin!(owner.context.cancelled());
        assert!(
            other
                .as_mut()
                .poll(&mut Context::from_waker(&other_waker))
                .is_pending()
        );
        let response = SseResponse::new(source)
            .with_context(&owner.context)
            .into_response();
        let ResponseBody::Stream(mut body) = response.into_parts().2 else {
            panic!("expected an SSE response body");
        };
        assert!(
            body.as_mut()
                .poll_next(&mut Context::from_waker(&stream_waker))
                .is_pending()
        );
        assert_eq!(owner.driver.pending_count(), 1);
        drop(body);
        assert_eq!(control.drops(), 1);
        assert_eq!(owner.driver.pending_count(), 0);
        owner.context.set_cancel_requested(true);
        assert_eq!(stream_wakes.0.load(Ordering::SeqCst), 0);
        assert!(other_wakes.0.load(Ordering::SeqCst) > 0);
        assert!(
            other
                .as_mut()
                .poll(&mut Context::from_waker(&other_waker))
                .is_ready()
        );
    }

    #[test]
    fn pending_keep_alive_reports_missing_timer_and_disabled_stream_needs_none() {
        let context = Cx::for_testing();
        let (source, control) = PinnedSource::new();
        let mut stream = SseStream::new(source).with_context(&context);
        assert!(matches!(
            poll(&mut stream, Waker::noop()),
            Poll::Ready(Some(Err(StreamError::Io(error))))
                if error.to_string().contains("timer driver")
        ));
        assert_eq!(control.drops(), 1);
        assert!(matches!(
            poll(&mut stream, Waker::noop()),
            Poll::Ready(None)
        ));

        let (source, control) = PinnedSource::new();
        let mut stream = SseStream::with_config(source, SseConfig::new().disable_keep_alive())
            .with_context(&context);
        assert!(poll(&mut stream, Waker::noop()).is_pending());
        control.event("without a timer");
        assert_eq!(
            chunk(&mut stream, Waker::noop()),
            b"data: without a timer\n\n"
        );
        control.push(SourceStep::End);
        assert!(matches!(
            poll(&mut stream, Waker::noop()),
            Poll::Ready(None)
        ));
        assert_eq!(control.drops(), 1);
    }
}

// Preserve the regression coverage published with the original generic SSE
// stream API. Separate helpers keep both producer-control fixtures intact.
#[cfg(test)]
mod compatibility_tests {
    use super::*;
    use asupersync::runtime::RuntimeBuilder;
    use asupersync::time::{TimerDriverHandle, VirtualClock, wall_now};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Wake, Waker};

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

    #[test]
    fn explicit_context_binding_keeps_the_idle_timer_lazy() {
        for owned_binding in [false, true] {
            with_native_clock(|clock, timers| {
                let state = Arc::new(Mutex::new(SourceState::default()));
                let request_cx = Cx::current().unwrap();
                let stream = SseStream::with_config(
                    ControlledSource(Arc::clone(&state)),
                    SseConfig::new().keep_alive_secs(1),
                );
                let mut stream = if owned_binding {
                    stream.with_cx(request_cx)
                } else {
                    stream.with_context(&request_cx)
                };
                assert!(stream.deadline.is_none());
                assert!(stream.timer.is_none());
                clock.advance(10_000_000_000);
                let mut cx = Context::from_waker(Waker::noop());
                assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());
                assert_eq!(timers.next_deadline(), Some(Time::from_secs(21)));
                drop(stream);
                assert_eq!(timers.pending_count(), 0);
            });
        }
    }

    #[test]
    fn producer_cancellation_cannot_escape_as_an_event_or_successful_eof() {
        struct CancellingSource {
            context: Cx,
            eof: bool,
        }

        impl Stream for CancellingSource {
            type Item = SseEvent;

            fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                self.context
                    .cancel_fast(asupersync::types::CancelKind::User);
                Poll::Ready((!self.eof).then(|| SseEvent::new("must not escape")))
            }
        }

        for eof in [false, true] {
            let context = Cx::for_testing();
            let mut stream = SseStream::with_config(
                CancellingSource {
                    context: context.clone(),
                    eof,
                },
                SseConfig::new().disable_keep_alive(),
            )
            .with_cx(context);
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut cx),
                Poll::Ready(Some(Err(StreamError::Cancelled)))
            ));
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut cx),
                Poll::Ready(None)
            ));
        }
    }

    #[test]
    fn generic_stream_accepts_borrowed_non_send_sources() {
        struct LocalSource<'a> {
            value: &'a str,
            polls: std::rc::Rc<std::cell::Cell<usize>>,
        }

        impl Stream for LocalSource<'_> {
            type Item = SseEvent;

            fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                let previous = self.polls.get();
                self.polls.set(previous + 1);
                Poll::Ready((previous == 0).then(|| SseEvent::new(self.value)))
            }
        }

        let value = String::from("local");
        let polls = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut stream: SseStream<LocalSource<'_>> = SseStream::with_config(
            LocalSource {
                value: &value,
                polls: std::rc::Rc::clone(&polls),
            },
            SseConfig::new().disable_keep_alive(),
        );
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(take_chunk(&mut stream, &mut cx), b"data: local\n\n");
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut cx),
            Poll::Ready(None)
        ));
        assert_eq!(polls.get(), 2);
    }
}
