//! HTTP server with asupersync integration.
//!
//! This module provides a TCP server that uses asupersync for structured
//! concurrency and cancel-correct request handling.
//!
// NOTE: This server implementation is used by `serve`/`serve_with_config` and is
// intentionally asupersync-only (no tokio). Some ancillary types are still
// evolving as the runtime's I/O surface matures.
#![allow(dead_code)]
//!
//! # Architecture
//!
//! The server creates a region hierarchy:
//!
//! ```text
//! Server Region (root)
//! ├── Connection Region 1
//! │   ├── Request Task 1 (with Cx, Budget)
//! │   ├── Request Task 2 (with Cx, Budget)
//! │   └── ...
//! ├── Connection Region 2
//! │   └── ...
//! └── ...
//! ```
//!
//! Each request runs with its own [`RequestContext`](fastapi_core::RequestContext)
//! that wraps the asupersync [`Cx`](asupersync::Cx), providing:
//!
//! - Cancel-correct request handling via checkpoints
//! - Budget-based request timeouts
//! - Structured concurrency for background work
//!
//! # Example
//!
//! ```ignore
//! use fastapi_http::TcpServer;
//! use fastapi_core::{RequestContext, Request, Response};
//!
//! async fn handler(ctx: &RequestContext, req: Request) -> Response {
//!     Response::ok().body("Hello, World!")
//! }
//!
//! let config = ServerConfig::new("127.0.0.1:8080");
//! let server = TcpServer::new(config);
//! server.serve(handler).await?;
//! ```

use crate::body::{
    DEFAULT_STREAMING_THRESHOLD, H2IncomingBodyOwner, IncomingBodyOwner, IncomingBodyParts,
    StreamingBodyConfig,
};
use crate::connection::should_keep_alive;
use crate::expect::{
    CONTINUE_RESPONSE, ExpectHandler, ExpectResult, PreBodyValidator, PreBodyValidators,
};
use crate::http2;
use crate::parser::{BodyLength, ParseError, ParseLimits, ParseStatus, Parser, StatefulParser};
use crate::response::{ResponseWrite, ResponseWriter, WireResponse};
use asupersync::io::{AsyncRead, AsyncWrite, ReadBuf};
use asupersync::net::{OwnedReadHalf, OwnedWriteHalf, TcpListener, TcpStream};
use asupersync::runtime::{JoinError, Runtime, SpawnError, TaskHandle};
use asupersync::signal::{GracefulOutcome, ShutdownController, ShutdownReceiver};
use asupersync::stream::Stream;
use asupersync::time::{SleepError, timeout, timeout_at};
use asupersync::{Budget, Cx, Time};
use fastapi_core::app::App;
use fastapi_core::middleware::RemoteAddr;
use fastapi_core::{
    HttpVersion, Method, Request, RequestAuthority, RequestBodyStreamError, RequestContext,
    Response, StatusCode, StreamError,
};
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::Poll;
use std::time::{Duration, Instant};

/// Returns the current time as an asupersync Time value.
///
/// Anchored to asupersync's shared process epoch (`asupersync::time::wall_now`),
/// the same clock `asupersync::time::timeout` and `Sleep` compare deadlines
/// against. This module used to keep its own lazily-initialized start instant;
/// because `timeout` checks `now > deadline` against the runtime clock *before*
/// polling the inner future, a private epoch that started later than the
/// runtime's made every `timeout(current_time(), 50ms, accept)` in the accept
/// loops and every keep-alive read deadline expire on creation once process
/// uptime exceeded the interval. A server started a few seconds into its
/// process (after opening storage, for example) then accepted TCP connections
/// it never read: the request sat in the kernel backlog forever.
fn current_time() -> Time {
    asupersync::time::wall_now()
}

fn request_deadline_at(now: Time, request_timeout: Time) -> Time {
    Time::from_nanos(now.as_nanos().saturating_add(request_timeout.as_nanos()))
}

/// Apply both transport and handler policy without overflowing either conversion.
fn request_deadline_for_handler(
    now: Time,
    server_timeout: Time,
    handler_timeout_ms: Option<u64>,
) -> Time {
    let timeout = handler_timeout_ms.map_or(server_timeout, |millis| {
        Time::from_nanos(
            server_timeout
                .as_nanos()
                .min(millis.saturating_mul(1_000_000)),
        )
    });
    request_deadline_at(now, timeout)
}

fn request_cx_from_parent(parent: &Cx, _budget: Budget) -> Cx {
    // asupersync 0.3.4 moved ambient constructors behind test-internals; production
    // request contexts must inherit the runtime-bound server context, and no public
    // API attaches a budget to an inherited Cx. The request deadline is therefore
    // enforced at the call sites instead: the handler future races a
    // `timeout_at(deadline, ..)` sleep (so an over-budget or stuck handler is
    // dropped and answered with 504 at the deadline, not after it completes) and
    // the same deadline is published on `RequestContext::deadline` for middleware.
    // Dropping the raced future is how cancellation is delivered; this shared-state
    // clone must never be cancel-marked, or the connection itself would be poisoned.
    parent.clone()
}

fn request_timeout_response() -> Response {
    Response::with_status(StatusCode::GATEWAY_TIMEOUT).body(fastapi_core::ResponseBody::Bytes(
        b"Gateway Timeout: request processing exceeded time limit".to_vec(),
    ))
}

/// Default request timeout in seconds.
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;

/// Default maximum idle time while response output waits on its peer.
pub const DEFAULT_RESPONSE_WRITE_TIMEOUT_SECS: u64 = 30;

/// Default read buffer size in bytes.
pub const DEFAULT_READ_BUFFER_SIZE: usize = 8192;

/// Default maximum connections (0 = unlimited).
pub const DEFAULT_MAX_CONNECTIONS: usize = 0;

/// Default keep-alive timeout in seconds (time to wait for next request).
pub const DEFAULT_KEEP_ALIVE_TIMEOUT_SECS: u64 = 75;

/// Default max requests per connection (0 = unlimited).
pub const DEFAULT_MAX_REQUESTS_PER_CONNECTION: usize = 100;

/// Default drain timeout in seconds (time to wait for in-flight requests on shutdown).
pub const DEFAULT_DRAIN_TIMEOUT_SECS: u64 = 30;

/// Default time allowed for application shutdown hooks after connection cleanup.
pub const DEFAULT_SHUTDOWN_TIMEOUT_SECS: u64 = 5;

struct CatchUnwind<F>(Pin<Box<F>>);

impl<F: Future> CatchUnwind<F> {
    fn new(future: F) -> Self {
        Self(Box::pin(future))
    }
}

impl<F: Future> Future for CatchUnwind<F> {
    type Output = std::thread::Result<F::Output>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        let inner = self.0.as_mut();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| inner.poll(cx)));
        match result {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Server configuration for the HTTP/1.1 server.
///
/// Controls bind address, timeouts, connection limits, and HTTP parsing behavior.
/// All timeouts use sensible defaults suitable for production use.
///
/// # Defaults
///
/// | Setting | Default |
/// |---------|---------|
/// | `request_timeout` | 30s |
/// | `response_write_timeout` | 30s |
/// | `max_connections` | 0 (unlimited) |
/// | `read_buffer_size` | 8192 bytes |
/// | `body_streaming_threshold` | 65536 bytes |
/// | `tcp_nodelay` | `true` |
/// | `keep_alive_timeout` | 75s |
/// | `request_read_timeout` | 0 (disabled) |
/// | `http2_prior_knowledge` | `true` |
/// | `max_requests_per_connection` | 100 |
/// | `drain_timeout` | 30s |
/// | `shutdown_timeout` | 5s |
///
/// # Example
///
/// ```ignore
/// use fastapi_http::{ServerConfig, serve_with_config};
///
/// let config = ServerConfig::new("0.0.0.0:8000")
///     .with_request_timeout_secs(60)
///     .with_max_connections(1000)
///     .with_keep_alive_timeout_secs(120);
/// ```
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Address to bind to.
    pub bind_addr: String,
    /// Deadline for handlers, middleware, extraction and function-scoped
    /// dependency cleanup. Response streaming and request cleanup follow it.
    pub request_timeout: Time,
    /// Maximum time ready response output may wait without transport progress.
    /// Each successful write renews this idle timeout; it is not a total
    /// response deadline. Waiting for a streaming producer's next chunk does
    /// not count. HTTP/2 also bounds a ready chunk waiting for flow-control
    /// credit, resetting only that stream when the socket remains writable.
    /// A stalled socket closes the connection. Zero disables this timeout.
    pub response_write_timeout: Duration,
    /// Maximum connections (0 = unlimited).
    pub max_connections: usize,
    /// Read buffer size.
    pub read_buffer_size: usize,
    /// Known-length request bodies larger than this are delivered as a
    /// `Body::Stream` after header admission. Chunked HTTP/1 and unknown-length
    /// HTTP/2 bodies stream immediately. Set to `usize::MAX` to buffer all
    /// request bodies, or zero to stream every nonempty known-length body too.
    /// HTTP/1 wire limits and the decoded application body limit still apply.
    pub body_streaming_threshold: usize,
    /// HTTP parse limits.
    ///
    /// HTTP/2 applies the request-line limit to the encoded `:path`, including
    /// its query. Header counts include every received field, including pseudo
    /// fields; a field's line length is its name and value plus two bytes for
    /// `: `. Header-section sizes use the HTTP/2 field-list accounting of name
    /// and value lengths plus 32 bytes per field. The total request limit counts
    /// the initial field section, unpadded DATA, and the trailer field section.
    /// Independent connection limits still cap compressed sections at 128 KiB
    /// and decoded field lists at 64 KiB. A smaller configured limit rejects
    /// only the affected stream after its HPACK state has been synchronized.
    pub parse_limits: ParseLimits,
    /// Allowed hostnames for Host header validation (empty = allow all).
    pub allowed_hosts: Vec<String>,
    /// Whether to trust X-Forwarded-Host for host validation.
    pub trust_x_forwarded_host: bool,
    /// Enable TCP_NODELAY.
    pub tcp_nodelay: bool,
    /// Keep-alive timeout (time to wait for next request on a connection).
    /// Set to 0 to disable keep-alive timeout.
    pub keep_alive_timeout: Duration,
    /// The longest a request may take to arrive, from its first
    /// byte to its last. The keep-alive timeout bounds each read, so without
    /// this a client sending a byte just inside it can hold a connection for
    /// as long as its request is allowed to be large. A request still
    /// incomplete at the deadline closes the connection (with 408 for HTTP/1.1).
    /// HTTP/2 uses one deadline across HEADERS, CONTINUATION, and DATA;
    /// control frames cannot extend it. Idle
    /// time between requests does not count. Set to 0 to disable (the
    /// default).
    pub request_read_timeout: Duration,
    /// Whether a connection that opens with the HTTP/2 prior-knowledge
    /// preface (h2c) is served as HTTP/2 (the default). Both protocols honor
    /// keep-alive and request-read limits, and admit Host and pre-body
    /// validation before awaiting a request body. A
    /// server whose clients never use h2c can turn it off: the preface is
    /// then parsed as HTTP/1.1, and its `PRI` method gets 501 Not
    /// Implemented and a close.
    pub http2_prior_knowledge: bool,
    /// Maximum simultaneously admitted HTTP/2 streams on one connection.
    /// Must be nonzero; advertised to peers in SETTINGS. Defaults to 16.
    pub http2_max_concurrent_streams: u32,
    /// Maximum request-body bytes retained across all HTTP/2 streams on one
    /// connection. Buffered requests count until their finalization completes;
    /// streamed payload is released from this budget as the application takes
    /// each chunk. Each unread streamed upload is also limited by its receive
    /// window, so a stalled consumer cannot continually grow its queue.
    /// Defaults to 16 MiB. Zero permits only empty request bodies.
    pub http2_max_buffered_request_bytes: usize,
    /// Maximum requests per connection (0 = unlimited).
    pub max_requests_per_connection: usize,
    /// Grace period for in-flight connections on shutdown.
    /// Concurrent serving force-closes remaining connections after this
    /// interval, then gives request finalization up to one additional interval
    /// before joining every task. App shutdown hooks run after those joins.
    pub drain_timeout: Duration,
    /// Separate allowance for application shutdown hooks after all connections
    /// have been finalized and joined. Parent cancellation or deadline expiry
    /// does not consume this allowance. Zero skips hooks and releases their
    /// captured resources. Used by [`AppServeExt`], not raw [`TcpServer`] serving.
    pub shutdown_timeout: Duration,
    /// Pre-body validation hooks (run after parsing headers but before any body is read).
    ///
    /// This is used to gate `Expect: 100-continue` and to reject requests early based on
    /// headers alone (auth/content-type/content-length/etc).
    pub pre_body_validators: PreBodyValidators,
}

impl ServerConfig {
    /// Creates a new server configuration with the given bind address.
    #[must_use]
    pub fn new(bind_addr: impl Into<String>) -> Self {
        Self {
            bind_addr: bind_addr.into(),
            request_timeout: Time::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS),
            response_write_timeout: Duration::from_secs(DEFAULT_RESPONSE_WRITE_TIMEOUT_SECS),
            max_connections: DEFAULT_MAX_CONNECTIONS,
            read_buffer_size: DEFAULT_READ_BUFFER_SIZE,
            body_streaming_threshold: DEFAULT_STREAMING_THRESHOLD,
            parse_limits: ParseLimits::default(),
            allowed_hosts: Vec::new(),
            trust_x_forwarded_host: false,
            tcp_nodelay: true,
            keep_alive_timeout: Duration::from_secs(DEFAULT_KEEP_ALIVE_TIMEOUT_SECS),
            request_read_timeout: Duration::ZERO,
            http2_prior_knowledge: true,
            http2_max_concurrent_streams: 16,
            http2_max_buffered_request_bytes: 16 * 1024 * 1024,
            max_requests_per_connection: DEFAULT_MAX_REQUESTS_PER_CONNECTION,
            drain_timeout: Duration::from_secs(DEFAULT_DRAIN_TIMEOUT_SECS),
            shutdown_timeout: Duration::from_secs(DEFAULT_SHUTDOWN_TIMEOUT_SECS),
            pre_body_validators: PreBodyValidators::new(),
        }
    }

    /// Sets the request timeout.
    #[must_use]
    pub fn with_request_timeout(mut self, timeout: Time) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Sets the request timeout in seconds.
    #[must_use]
    pub fn with_request_timeout_secs(mut self, secs: u64) -> Self {
        self.request_timeout = Time::from_secs(secs);
        self
    }

    /// Sets the maximum idle time for response transport or flow-control waits.
    /// Zero disables this timeout. Pending response producers are not timed.
    #[must_use]
    pub fn with_response_write_timeout(mut self, timeout: Duration) -> Self {
        self.response_write_timeout = timeout;
        self
    }

    /// Sets the response output idle timeout in seconds.
    #[must_use]
    pub fn with_response_write_timeout_secs(mut self, secs: u64) -> Self {
        self.response_write_timeout = Duration::from_secs(secs);
        self
    }

    /// Sets the maximum number of connections.
    #[must_use]
    pub fn with_max_connections(mut self, max: usize) -> Self {
        self.max_connections = max;
        self
    }

    /// Sets the read buffer size.
    #[must_use]
    pub fn with_read_buffer_size(mut self, size: usize) -> Self {
        self.read_buffer_size = size;
        self
    }

    /// Select when request bodies are streamed; usize::MAX disables it.
    #[must_use]
    pub fn with_body_streaming_threshold(mut self, threshold: usize) -> Self {
        self.body_streaming_threshold = threshold;
        self
    }

    /// Sets the HTTP parse limits.
    #[must_use]
    pub fn with_parse_limits(mut self, limits: ParseLimits) -> Self {
        self.parse_limits = limits;
        self
    }

    /// Sets allowed hosts for Host header validation.
    ///
    /// An empty list means "allow any host".
    /// Patterns are normalized to lowercase for case-insensitive matching.
    #[must_use]
    pub fn with_allowed_hosts<I, S>(mut self, hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        // Pre-lowercase patterns to avoid allocation during matching
        self.allowed_hosts = hosts
            .into_iter()
            .map(|s| s.into().to_ascii_lowercase())
            .collect();
        self
    }

    /// Adds a single allowed host.
    ///
    /// The pattern is normalized to lowercase for case-insensitive matching.
    #[must_use]
    pub fn allow_host(mut self, host: impl Into<String>) -> Self {
        // Pre-lowercase pattern to avoid allocation during matching
        self.allowed_hosts.push(host.into().to_ascii_lowercase());
        self
    }

    /// Enables or disables trust of X-Forwarded-Host.
    #[must_use]
    pub fn with_trust_x_forwarded_host(mut self, trust: bool) -> Self {
        self.trust_x_forwarded_host = trust;
        self
    }

    /// Enables or disables TCP_NODELAY.
    #[must_use]
    pub fn with_tcp_nodelay(mut self, enabled: bool) -> Self {
        self.tcp_nodelay = enabled;
        self
    }

    /// Replace all configured pre-body validators.
    #[must_use]
    pub fn with_pre_body_validators(mut self, validators: PreBodyValidators) -> Self {
        self.pre_body_validators = validators;
        self
    }

    /// Add a pre-body validator.
    #[must_use]
    pub fn with_pre_body_validator<V: PreBodyValidator + 'static>(mut self, validator: V) -> Self {
        self.pre_body_validators.add(validator);
        self
    }

    /// Sets the keep-alive timeout.
    ///
    /// This is the time to wait for another request on a keep-alive connection
    /// before closing it. Set to Duration::ZERO to disable keep-alive timeout.
    #[must_use]
    pub fn with_keep_alive_timeout(mut self, timeout: Duration) -> Self {
        self.keep_alive_timeout = timeout;
        self
    }

    /// Sets the keep-alive timeout in seconds.
    #[must_use]
    pub fn with_keep_alive_timeout_secs(mut self, secs: u64) -> Self {
        self.keep_alive_timeout = Duration::from_secs(secs);
        self
    }

    /// Sets the longest a request may take to arrive; see
    /// [`ServerConfig::request_read_timeout`]. Zero disables it.
    #[must_use]
    pub fn with_request_read_timeout(mut self, timeout: Duration) -> Self {
        self.request_read_timeout = timeout;
        self
    }

    /// Serves or refuses HTTP/2 prior-knowledge (h2c) connections; see
    /// [`ServerConfig::http2_prior_knowledge`].
    #[must_use]
    pub fn with_http2_prior_knowledge(mut self, enabled: bool) -> Self {
        self.http2_prior_knowledge = enabled;
        self
    }

    /// Set the per-connection HTTP/2 stream admission limit.
    ///
    /// # Panics
    ///
    /// Panics if `limit` is zero.
    #[must_use]
    pub fn with_http2_max_concurrent_streams(mut self, limit: u32) -> Self {
        assert!(limit != 0, "HTTP/2 concurrency must be nonzero");
        self.http2_max_concurrent_streams = limit;
        self
    }

    /// Bound the combined request bodies retained by an HTTP/2 connection.
    #[must_use]
    pub fn with_http2_max_buffered_request_bytes(mut self, limit: usize) -> Self {
        self.http2_max_buffered_request_bytes = limit;
        self
    }

    /// Sets the maximum requests per connection.
    ///
    /// Set to 0 for unlimited requests per connection.
    #[must_use]
    pub fn with_max_requests_per_connection(mut self, max: usize) -> Self {
        self.max_requests_per_connection = max;
        self
    }

    /// Sets the drain timeout.
    ///
    /// Concurrent serving gives requests this long to finish, then closes
    /// overdue connections and allows one additional interval for cleanup.
    /// All connection tasks are joined before App shutdown hooks run.
    #[must_use]
    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// Sets the drain timeout in seconds.
    #[must_use]
    pub fn with_drain_timeout_secs(mut self, secs: u64) -> Self {
        self.drain_timeout = Duration::from_secs(secs);
        self
    }

    /// Bounds application shutdown hooks independently of connection draining.
    ///
    /// The allowance starts after connection tasks have joined, including after
    /// startup or listener failure. Expiry returns [`ServeError::ShutdownTimeout`]
    /// unless an earlier startup or serving error already describes the failure.
    /// A zero duration releases hooks without invoking them. Callbacks must yield
    /// cooperatively; a timeout cannot interrupt synchronous user code.
    #[must_use]
    pub fn with_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self::new("127.0.0.1:8080")
    }
}

/// HTTP server error.
#[derive(Debug)]
pub enum ServerError {
    /// IO error.
    Io(io::Error),
    /// Parse error.
    Parse(ParseError),
    /// HTTP/2 error.
    Http2(http2::Http2Error),
    /// Server was shut down.
    Shutdown,
    /// Connection limit reached.
    ConnectionLimitReached,
    /// Keep-alive timeout expired (idle connection).
    KeepAliveTimeout,
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "IO error: {e}"),
            Self::Parse(e) => write!(f, "Parse error: {e}"),
            Self::Http2(e) => write!(f, "HTTP/2 error: {e}"),
            Self::Shutdown => write!(f, "Server shutdown"),
            Self::ConnectionLimitReached => write!(f, "Connection limit reached"),
            Self::KeepAliveTimeout => write!(f, "Keep-alive timeout"),
        }
    }
}

impl std::error::Error for ServerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Parse(e) => Some(e),
            Self::Http2(e) => Some(e),
            _ => None,
        }
    }
}

// ============================================================================
// Host Header Validation
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostValidationErrorKind {
    Missing,
    Invalid,
    NotAllowed,
}

#[derive(Debug, Clone)]
struct HostValidationError {
    kind: HostValidationErrorKind,
    detail: String,
}

impl HostValidationError {
    fn missing() -> Self {
        Self {
            kind: HostValidationErrorKind::Missing,
            detail: "missing Host header".to_string(),
        }
    }

    fn invalid(detail: impl Into<String>) -> Self {
        Self {
            kind: HostValidationErrorKind::Invalid,
            detail: detail.into(),
        }
    }

    fn not_allowed(detail: impl Into<String>) -> Self {
        Self {
            kind: HostValidationErrorKind::NotAllowed,
            detail: detail.into(),
        }
    }

    fn response(&self) -> Response {
        let message = match self.kind {
            HostValidationErrorKind::Missing => "Bad Request: Host header required",
            HostValidationErrorKind::Invalid => "Bad Request: invalid Host header",
            HostValidationErrorKind::NotAllowed => "Bad Request: Host not allowed",
        };
        Response::with_status(StatusCode::BAD_REQUEST).body(fastapi_core::ResponseBody::Bytes(
            message.as_bytes().to_vec(),
        ))
    }
}

fn validate_host_header(
    request: &Request,
    config: &ServerConfig,
) -> Result<RequestAuthority, HostValidationError> {
    let raw = extract_effective_host(request, config)?;
    let parsed = RequestAuthority::parse(&raw)
        .ok_or_else(|| HostValidationError::invalid(format!("invalid host value: {raw}")))?;

    if !is_allowed_host(&parsed, &config.allowed_hosts) {
        return Err(HostValidationError::not_allowed(format!(
            "host not allowed: {}",
            parsed.host()
        )));
    }

    Ok(parsed)
}

fn admit_host_header(
    request: &mut Request,
    config: &ServerConfig,
) -> Result<(), HostValidationError> {
    let authority = validate_host_header(request, config)?;
    request.set_admitted_authority(authority);
    Ok(())
}

/// The longest a refused connection drains what its client is still sending.
const REFUSAL_LINGER: Duration = Duration::from_secs(2);
/// The most a refused connection drains. An honest client may have queued a
/// whole oversized upload before it reads the refusal.
const REFUSAL_LINGER_BYTES: usize = 16 * 1024 * 1024;

/// What admitting a request head before its body decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadAdmission {
    /// The head passed; any `100 Continue` it asked for has been sent.
    Admitted,
    /// A final response was written and the connection must close.
    Refused,
}

/// Admits a request whose line and headers have arrived but whose body has
/// not, as [`ServerConfig::pre_body_validators`] documents: Host validation,
/// the validators, then `Expect`. A refusal is a final response with
/// `connection: close`, sent before any body byte is read: a client waiting
/// for `100 Continue` never sends its body, and no handler runs.
///
/// The completed request is checked again (body-aware validators need its
/// body); only the `Expect` step is not repeated.
async fn admit_request_head(
    stream: &mut TcpStream,
    response_writer: &mut ResponseWriter,
    read_buffer: &mut [u8],
    head: &Request,
    config: &ServerConfig,
) -> Result<HeadAdmission, ServerError> {
    let refusal = if let Err(err) = validate_host_header(head, config) {
        Some(err.response())
    } else if let Err(response) = config.pre_body_validators.validate_all(head) {
        Some(response)
    } else {
        match ExpectHandler::check_expect(head) {
            ExpectResult::NoExpectation => None,
            ExpectResult::ExpectsContinue => {
                write_raw_response(stream, CONTINUE_RESPONSE, config.response_write_timeout)
                    .await?;
                None
            }
            ExpectResult::UnknownExpectation(value) => Some(ExpectHandler::expectation_failed(
                format!("Unsupported Expect value: {value}"),
            )),
        }
    };
    let Some(response) = refusal else {
        return Ok(HeadAdmission::Admitted);
    };
    let (write, _) =
        response_writer.write_for_connection(head.method(), head.version(), response, false);
    write_response_with_timeout(stream, write, config.response_write_timeout).await?;
    linger_after_refusal(stream, read_buffer, config).await;
    Ok(HeadAdmission::Refused)
}

/// The final response status for a request the parser refused, or `None`
/// for [`ParseError::Incomplete`], which only means more bytes are needed.
fn parse_refusal_status(error: &ParseError) -> Option<StatusCode> {
    match error {
        ParseError::TooLarge => Some(StatusCode::PAYLOAD_TOO_LARGE),
        ParseError::RequestLineTooLong => Some(StatusCode::URI_TOO_LONG),
        ParseError::HeaderLineTooLong
        | ParseError::TooManyHeaders
        | ParseError::HeadersTooLarge => Some(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE),
        // A method or transfer coding the server does not implement
        // (RFC 9110 section 9.1, RFC 9112 section 6.1).
        ParseError::InvalidMethod | ParseError::InvalidTransferEncoding => {
            Some(StatusCode::NOT_IMPLEMENTED)
        }
        ParseError::InvalidRequestLine
        | ParseError::InvalidHeader
        | ParseError::InvalidHeaderName
        | ParseError::InvalidHeaderBytes
        | ParseError::AmbiguousBodyLength => Some(StatusCode::BAD_REQUEST),
        ParseError::Incomplete => None,
    }
}

/// Answers a request the parser refused with its final status (see
/// [`parse_refusal_status`]) and `connection: close`, lingers like any
/// refusal, and returns the parse error. The write is best effort: the
/// connection closes either way, since its framing can no longer be trusted.
async fn refuse_unparseable(
    stream: &mut TcpStream,
    response_writer: &mut ResponseWriter,
    read_buffer: &mut [u8],
    config: &ServerConfig,
    error: ParseError,
) -> ServerError {
    if let Some(status) = parse_refusal_status(&error) {
        let response = Response::with_status(status)
            .header("connection", b"close".to_vec())
            .body(fastapi_core::ResponseBody::Bytes(
                status.canonical_reason().as_bytes().to_vec(),
            ));
        if write_response_with_timeout(
            stream,
            response_writer.write(response),
            config.response_write_timeout,
        )
        .await
        .is_ok()
        {
            linger_after_refusal(stream, read_buffer, config).await;
        }
    }
    ServerError::Parse(error)
}

/// After a refusal written before the request was fully read, stops writing
/// and discards what the client is still sending, for at most
/// [`REFUSAL_LINGER`] (or the keep-alive timeout, if shorter) and
/// [`REFUSAL_LINGER_BYTES`]. Closing with unread bytes makes the kernel reset
/// the connection, which can destroy the refusal before the client reads it.
async fn linger_after_refusal(stream: &mut TcpStream, buffer: &mut [u8], config: &ServerConfig) {
    if stream.shutdown(std::net::Shutdown::Write).is_err() {
        return;
    }
    let linger = if config.keep_alive_timeout.is_zero() {
        REFUSAL_LINGER
    } else {
        REFUSAL_LINGER.min(config.keep_alive_timeout)
    };
    let deadline = current_time()
        .as_nanos()
        .saturating_add(u64::try_from(linger.as_nanos()).unwrap_or(u64::MAX));
    let mut discarded = 0_usize;
    while discarded < REFUSAL_LINGER_BYTES {
        let now = current_time().as_nanos();
        if now >= deadline {
            return;
        }
        match read_with_timeout(stream, buffer, Duration::from_nanos(deadline - now)).await {
            Ok(0) | Err(_) => return,
            Ok(read) => discarded = discarded.saturating_add(read),
        }
    }
}

/// Answers a request that did not arrive within
/// [`ServerConfig::request_read_timeout`] with 408 and `connection: close`,
/// lingers like any refusal, and returns the timeout as the connection's
/// error.
async fn refuse_slow_request(
    stream: &mut TcpStream,
    response_writer: &mut ResponseWriter,
    read_buffer: &mut [u8],
    config: &ServerConfig,
) -> ServerError {
    let response = Response::with_status(StatusCode::REQUEST_TIMEOUT)
        .header("connection", b"close".to_vec())
        .body(fastapi_core::ResponseBody::Bytes(
            b"Request Timeout".to_vec(),
        ));
    if write_response_with_timeout(
        stream,
        response_writer.write(response),
        config.response_write_timeout,
    )
    .await
    .is_ok()
    {
        linger_after_refusal(stream, read_buffer, config).await;
    }
    ServerError::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        "request read deadline exceeded",
    ))
}

/// How long the next read of an HTTP/1.1 request may wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestReadWait {
    /// The request began more than [`ServerConfig::request_read_timeout`] ago.
    Expired,
    /// Wait at most `limit` (`None`: no limit). `deadline_bound` says the
    /// request deadline, not the keep-alive timeout, is what ends the wait.
    Wait {
        limit: Option<Duration>,
        deadline_bound: bool,
    },
}

/// The wait for the next read: the keep-alive timeout and, once the request
/// has begun (`request_started`, in [`current_time`] nanoseconds), no longer
/// than what remains of [`ServerConfig::request_read_timeout`]. A zero
/// duration turns either limit off.
fn request_read_wait(config: &ServerConfig, request_started: Option<u64>) -> RequestReadWait {
    request_read_wait_at(config, request_started, current_time())
}

fn request_read_wait_at(
    config: &ServerConfig,
    request_started: Option<u64>,
    now: Time,
) -> RequestReadWait {
    let remaining = match request_started {
        Some(started) if !config.request_read_timeout.is_zero() => {
            let elapsed = Duration::from_nanos(now.as_nanos().saturating_sub(started));
            match config.request_read_timeout.checked_sub(elapsed) {
                Some(remaining) if !remaining.is_zero() => Some(remaining),
                _ => return RequestReadWait::Expired,
            }
        }
        _ => None,
    };
    let keep_alive = (!config.keep_alive_timeout.is_zero()).then_some(config.keep_alive_timeout);
    // The request deadline is what ends this wait when it is no later than
    // the keep-alive timeout.
    let deadline_bound =
        remaining.is_some_and(|remaining| keep_alive.is_none_or(|k| remaining <= k));
    RequestReadWait::Wait {
        limit: keep_alive.into_iter().chain(remaining).min(),
        deadline_bound,
    }
}

/// Reads more of an HTTP/1.1 request into `read_buffer` and returns how many
/// bytes arrived (0 when the peer closed). Each read waits at most the
/// keep-alive timeout and, once the request has begun, no longer than what
/// remains of [`ServerConfig::request_read_timeout`] (see
/// [`request_read_wait`]).
///
/// `request_started` holds when the request's first byte arrived: callers set
/// it when the parser already holds bytes, this sets it when a read brings
/// the first ones, and callers clear it when a request completes. Empty lines
/// the parser discards before a request line count as its first bytes, so a
/// client cannot hold a connection open by sending only those. Waiting out
/// the keep-alive timeout is [`ServerError::KeepAliveTimeout`]; passing the
/// request deadline answers 408 first (see [`refuse_slow_request`]).
async fn read_request_bytes(
    stream: &mut TcpStream,
    response_writer: &mut ResponseWriter,
    read_buffer: &mut [u8],
    config: &ServerConfig,
    request_started: &mut Option<u64>,
) -> Result<usize, ServerError> {
    let (limit, deadline_bound) = match request_read_wait(config, *request_started) {
        RequestReadWait::Expired => {
            return Err(refuse_slow_request(stream, response_writer, read_buffer, config).await);
        }
        RequestReadWait::Wait {
            limit,
            deadline_bound,
        } => (limit, deadline_bound),
    };
    let read = match limit {
        None => read_into_buffer(stream, read_buffer).await,
        Some(wait) => read_with_timeout(stream, read_buffer, wait).await,
    };
    match read {
        Ok(read) => {
            if read > 0 && request_started.is_none() {
                *request_started = Some(current_time().as_nanos());
            }
            Ok(read)
        }
        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
            if deadline_bound {
                Err(refuse_slow_request(stream, response_writer, read_buffer, config).await)
            } else {
                Err(ServerError::KeepAliveTimeout)
            }
        }
        Err(e) => Err(ServerError::Io(e)),
    }
}

/// Whether a connection ended because a read timed out, either the
/// keep-alive timeout or the request read deadline.
fn is_read_timeout(error: &ServerError) -> bool {
    match error {
        ServerError::KeepAliveTimeout => true,
        ServerError::Io(error) => error.kind() == io::ErrorKind::TimedOut,
        _ => false,
    }
}

/// Bound all I/O needed to receive an HTTP/2 request, including control replies.
/// The same start time is retained until END_STREAM, so neither additional
/// frames nor a blocked ACK/WINDOW_UPDATE can renew a finite request deadline.
async fn h2_receive_io<T, E>(
    config: &ServerConfig,
    request_started: Option<u64>,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, ServerError>
where
    E: Into<ServerError>,
{
    let now = current_time();
    let (limit, deadline_bound) = match request_read_wait_at(config, request_started, now) {
        RequestReadWait::Expired => return Err(h2_receive_timeout(true)),
        RequestReadWait::Wait {
            limit,
            deadline_bound,
        } => (limit, deadline_bound),
    };
    match limit {
        Some(wait) => match timeout_at(now + wait, future).await {
            Ok(result) => result.map_err(Into::into),
            Err(_) => Err(h2_receive_timeout(deadline_bound)),
        },
        None => future.await.map_err(Into::into),
    }
}

fn h2_receive_timeout(deadline_bound: bool) -> ServerError {
    if deadline_bound {
        ServerError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "HTTP/2 request read deadline exceeded",
        ))
    } else {
        ServerError::KeepAliveTimeout
    }
}

/// Wait idle for the first byte, then bound the complete frame and all later
/// frames in the same request with an absolute first-byte deadline.
async fn read_h2_frame(
    framed: &mut http2::FramedH2,
    max_frame_size: u32,
    config: &ServerConfig,
    request_started: &mut Option<u64>,
) -> Result<http2::Frame, ServerError> {
    if request_started.is_none() {
        h2_receive_io(config, None, framed.wait_for_data()).await?;
        *request_started = Some(current_time().as_nanos());
    }
    h2_receive_io(config, *request_started, framed.read_frame(max_frame_size)).await
}

/// HTTP/2 uses one header decoder per connection, including for streams that
/// are refused while the advertised concurrency limit of one is in effect.
struct H2PeerStreams<'a> {
    config: &'a ServerConfig,
    server: Option<&'a TcpServer>,
    decoder: http2::HpackDecoder,
    flow_control: http2::H2FlowControl,
    // Response credit for the currently admitted stream, including updates during upload.
    send_window: i64,
    highest_opened: u32,
    /// Finish the admitted client request after a graceful peer GOAWAY.
    draining: bool,
    // Pending reads survive a response body becoming ready or completing.
    response_read_started: Option<u64>,
    // Keep the stream that was active at the first HEADERS through CONTINUATION.
    partial_headers: Option<(http2::Frame, Option<u32>)>,
    // Only refused streams for which the peer may still send a body.
    refused: Vec<u32>,
    // Small control replies wait behind the current frame or field section.
    controls: VecDeque<H2ControlReply>,
    pending_control_started: Option<u64>,
}

const H2_RECV_FRAME_SIZE: u32 = 16 * 1024;
const MAX_RECENT_REFUSALS: usize = 64;
const MAX_PENDING_H2_CONTROLS: usize = 64;
// One received DATA can require connection credit and a stream reset. Optional
// stream-credit scheduling must leave room for both immediate peer replies.
const H2_PEER_REPLY_HEADROOM: usize = 2;

struct H2ControlReply {
    frame_type: http2::FrameType,
    flags: u8,
    stream_id: u32,
    payload: [u8; 8],
    payload_len: usize,
    started: Option<u64>,
}

impl<'a> H2PeerStreams<'a> {
    fn new(config: &'a ServerConfig, server: Option<&'a TcpServer>) -> Self {
        Self {
            config,
            server,
            decoder: http2::HpackDecoder::new(),
            flow_control: http2::H2FlowControl::new(),
            send_window: 0,
            highest_opened: 0,
            draining: false,
            response_read_started: None,
            partial_headers: None,
            refused: Vec::new(),
            controls: VecDeque::new(),
            pending_control_started: None,
        }
    }

    fn open(&mut self, id: u32) -> Result<(), http2::Http2Error> {
        if id.is_multiple_of(2) || id <= self.highest_opened {
            return Err(http2::Http2Error::Protocol(
                "client stream IDs must be odd and strictly increasing",
            ));
        }
        self.highest_opened = id;
        Ok(())
    }

    fn admit(&mut self, id: u32) -> Result<(), http2::Http2Error> {
        self.open(id)?;
        self.send_window = i64::from(self.flow_control.peer_initial_window_size());
        Ok(())
    }

    /// A client's last-stream-id applies to server-initiated streams. A graceful
    /// GOAWAY leaves requests that the client initiated free to finish.
    fn receive_goaway(&mut self, frame: &http2::Frame) -> Result<bool, http2::Http2Error> {
        if frame.header.stream_id != 0 {
            return Err(http2::Http2Error::Protocol("GOAWAY stream id must be zero"));
        }
        validate_goaway_payload(&frame.payload)?;
        let graceful = frame.payload[4..8] == h2_error_code::NO_ERROR.to_be_bytes();
        self.draining |= graceful;
        Ok(graceful)
    }

    fn record_frame(&self, frame: &http2::Frame) {
        if let Some(server) = self.server {
            server.record_bytes_in((http2::FrameHeader::LEN + frame.payload.len()) as u64);
        }
    }

    fn record_frame_out(&self, payload_len: usize) {
        self.record_bytes_out(http2::FrameHeader::LEN + payload_len);
    }

    fn record_bytes_out(&self, bytes: usize) {
        if let Some(server) = self.server {
            server.record_bytes_out(bytes as u64);
        }
    }

    fn queue_control(
        &mut self,
        frame_type: http2::FrameType,
        flags: u8,
        stream_id: u32,
        payload: &[u8],
        started: Option<u64>,
    ) -> Result<(), http2::Http2Error> {
        if self.controls.len() == MAX_PENDING_H2_CONTROLS || payload.len() > 8 {
            return Err(http2::Http2Error::Protocol(
                "too many pending HTTP/2 control replies",
            ));
        }
        let mut bytes = [0; 8];
        bytes[..payload.len()].copy_from_slice(payload);
        self.controls.push_back(H2ControlReply {
            frame_type,
            flags,
            stream_id,
            payload: bytes,
            payload_len: payload.len(),
            started,
        });
        Ok(())
    }

    /// Queue one small reply only after the previous write unit is complete.
    fn queue_next_control(
        &mut self,
        framed: &mut http2::FramedH2,
    ) -> Result<bool, http2::Http2Error> {
        if framed.has_pending_write() {
            return Ok(true);
        }
        self.pending_control_started = None;
        let Some(reply) = self.controls.pop_front() else {
            return Ok(false);
        };
        framed.queue_frame(
            reply.frame_type,
            reply.flags,
            reply.stream_id,
            &reply.payload[..reply.payload_len],
        )?;
        self.pending_control_started = reply.started;
        Ok(true)
    }

    /// Repeated controls cannot renew the first-byte deadline of a partial
    /// input frame or of a reply held behind a blocked socket write.
    fn pending_io_started(&self) -> Option<u64> {
        self.response_read_started
            .into_iter()
            .chain(self.pending_control_started)
            .chain(self.controls.front().and_then(|reply| reply.started))
            .min()
    }

    /// After reset, finish retained wire bytes only after request resources
    /// have been finalized. No next response can overtake the remaining tail.
    async fn flush_pending_controls(
        &mut self,
        framed: &mut http2::FramedH2,
    ) -> Result<(), ServerError> {
        while self.queue_next_control(framed)? {
            let bytes = framed.pending_write_len();
            h2_receive_io(
                self.config,
                self.pending_io_started(),
                std::future::poll_fn(|task| framed.poll_flush_frame(task)),
            )
            .await?;
            self.record_bytes_out(bytes);
        }
        Ok(())
    }

    /// Return complete frames, combining contiguous header fragments in wire order.
    fn assemble(
        &mut self,
        mut frame: http2::Frame,
        active: Option<u32>,
    ) -> Result<Option<(http2::Frame, Option<u32>)>, http2::Http2Error> {
        const END_HEADERS: u8 = 0x4;
        if let Some((first, _)) = &mut self.partial_headers {
            if frame.header.frame_type() != http2::FrameType::Continuation
                || frame.header.stream_id != first.header.stream_id
            {
                return Err(http2::Http2Error::Protocol(
                    "expected CONTINUATION for header block",
                ));
            }
            if frame.payload.len() > MAX_HEADER_BLOCK_SIZE - first.payload.len() {
                return Err(http2::Http2Error::Protocol(
                    "header block exceeds maximum size",
                ));
            }
            first.payload.extend_from_slice(&frame.payload);
            if frame.header.flags & END_HEADERS != 0 {
                first.header.flags |= END_HEADERS;
                first.header.length = first.payload.len() as u32;
                return Ok(self.partial_headers.take());
            }
            return Ok(None);
        }
        if frame.header.frame_type() == http2::FrameType::Headers {
            let (end_stream, block) =
                extract_header_block_fragment(frame.header.flags, &frame.payload)?;
            frame.header.flags = (frame.header.flags & END_HEADERS) | u8::from(end_stream);
            frame.header.length = block.len() as u32;
            frame.payload = block;
            if frame.header.flags & END_HEADERS == 0 {
                self.partial_headers = Some((frame, active));
                return Ok(None);
            }
        }
        Ok(Some((frame, active)))
    }

    fn headers(&mut self, frame: &http2::Frame) -> Result<(bool, http2::HeaderList), ServerError> {
        let headers = self
            .decoder
            .decode(&frame.payload)
            .map_err(http2::Http2Error::from)?;
        Ok((frame.header.flags & 1 != 0, headers))
    }

    /// Decode and admit a complete request head before waiting for its body.
    /// A final refusal closes the connection because DATA may still be in flight.
    async fn receive_request_head(
        &mut self,
        framed: &mut http2::FramedH2,
        frame: &http2::Frame,
        peer_max_frame_size: &mut u32,
        body_limit: usize,
        started: Option<u64>,
    ) -> Result<Option<(H2RequestHead, bool)>, ServerError> {
        let stream_id = frame.header.stream_id;
        self.admit(stream_id)?;
        let (end_stream, fields) = self.headers(frame)?;
        let head_bytes = h2_request_head_size(&fields, &self.config.parse_limits)?;
        let body_limit = body_limit.min(self.config.parse_limits.max_request_size - head_bytes);
        let mut head = request_from_h2_headers(fields)?;
        let config = self.config;
        let admission = if let Some(length) = head.content_length.filter(|&n| n > body_limit) {
            Err(ExpectHandler::payload_too_large(format!(
                "Content-Length {length} exceeds maximum {body_limit}"
            )))
        } else {
            check_h2_body_length(head.content_length, 0, body_limit, end_stream)?;
            h2_head_expectation(&mut head.request, config)
        };
        match admission {
            Ok(expects_continue) => {
                if expects_continue && !end_stream {
                    // HPACK literal without indexing, static name index 8 (:status).
                    // END_HEADERS only: the final response uses this same stream.
                    const CONTINUE_BLOCK: &[u8] = b"\x08\x03100";
                    h2_receive_io(
                        config,
                        started,
                        framed.write_frame(
                            http2::FrameType::Headers,
                            0x4,
                            stream_id,
                            CONTINUE_BLOCK,
                        ),
                    )
                    .await?;
                    self.record_frame_out(CONTINUE_BLOCK.len());
                }
                Ok(Some((head, end_stream)))
            }
            Err(response) => {
                h2_receive_io(
                    config,
                    started,
                    write_h2_response(
                        framed,
                        WireResponse::new(head.request.method(), response),
                        stream_id,
                        peer_max_frame_size,
                        self,
                    ),
                )
                .await?;
                Ok(None)
            }
        }
    }

    /// Unlike a new request, an idle response can wait indefinitely for its peer.
    /// After its first byte, a frame and any continuations share one deadline.
    async fn response_frame(
        &mut self,
        framed: &mut http2::FramedH2,
        stream_id: u32,
    ) -> Result<(http2::Frame, Option<u64>), ServerError> {
        if self.response_read_started.is_none() {
            framed.wait_for_data().await?;
            self.response_read_started = Some(current_time().as_nanos());
        }
        loop {
            let frame = read_h2_frame(
                framed,
                H2_RECV_FRAME_SIZE,
                self.config,
                &mut self.response_read_started,
            )
            .await?;
            self.record_frame(&frame);
            if let Some((frame, _)) = self.assemble(frame, Some(stream_id))? {
                return Ok((frame, self.response_read_started.take()));
            }
            // Even an already-buffered run of continuations must yield to the producer.
            asupersync::runtime::yield_now().await;
        }
    }

    /// Consume frames belonging to refused streams at their wire position.
    /// No handler, body buffer, or stream-level credit is allocated for them.
    async fn consume_refused(
        &mut self,
        framed: &mut http2::FramedH2,
        frame: &http2::Frame,
        active: Option<u32>,
        started: Option<u64>,
    ) -> Result<bool, ServerError> {
        let consumed = self.consume_refused_frame(frame, active, started)?;
        if consumed {
            self.flush_pending_controls(framed).await?;
        }
        Ok(consumed)
    }

    /// Apply decoder and flow-control changes at their wire position even if
    /// the corresponding control reply must wait for outbound capacity.
    fn consume_refused_frame(
        &mut self,
        frame: &http2::Frame,
        active: Option<u32>,
        started: Option<u64>,
    ) -> Result<bool, ServerError> {
        let id = frame.header.stream_id;
        let kind = frame.header.frame_type();
        if let Some(pos) = self.refused.iter().position(|&refused| refused == id) {
            let done = match kind {
                http2::FrameType::Data => {
                    let (_, done) = extract_data_payload(frame.header.flags, &frame.payload)?;
                    let increment = self
                        .flow_control
                        .data_received_connection(frame.header.length);
                    if increment != 0 {
                        self.queue_control(
                            http2::FrameType::WindowUpdate,
                            0,
                            0,
                            &increment.to_be_bytes(),
                            started,
                        )?;
                    }
                    done
                }
                http2::FrameType::Headers => {
                    let (end_stream, _) = self.headers(frame)?;
                    if !end_stream {
                        return Err(
                            http2::Http2Error::Protocol("trailers must end the stream").into()
                        );
                    }
                    true
                }
                http2::FrameType::RstStream => {
                    validate_rst_stream_payload(id, &frame.payload)?;
                    true
                }
                _ => return Ok(false),
            };
            if done {
                self.refused.remove(pos);
            }
            return Ok(true);
        }

        if kind != http2::FrameType::Headers || active.is_none() || active == Some(id) {
            return Ok(false);
        }
        self.open(id)?;
        let (end_stream, _) = self.headers(frame)?;
        if !end_stream {
            // A peer that honors our reset owes no acknowledgement or END_STREAM.
            if self.refused.len() == MAX_RECENT_REFUSALS {
                self.refused.remove(0);
            }
            self.refused.push(id);
        }
        self.queue_control(
            http2::FrameType::RstStream,
            0,
            id,
            &h2_error_code::REFUSED_STREAM.to_be_bytes(),
            started,
        )?;
        Ok(true)
    }

    async fn next_request_frame(
        &mut self,
        framed: &mut http2::FramedH2,
        active: Option<u32>,
        started: &mut Option<u64>,
    ) -> Result<http2::Frame, ServerError> {
        self.flush_pending_controls(framed).await?;
        if let Some(first_byte) = self.response_read_started.take() {
            // The previous response finished while a new peer frame was incomplete.
            *started = Some(started.unwrap_or(first_byte).min(first_byte));
        }
        loop {
            let frame = read_h2_frame(framed, H2_RECV_FRAME_SIZE, self.config, started).await?;
            self.record_frame(&frame);
            let Some((frame, active_when_received)) = self.assemble(frame, active)? else {
                continue;
            };
            if frame.header.frame_type() == http2::FrameType::Goaway
                && self.receive_goaway(&frame)?
                && active.is_some()
            {
                // Keep the upload deadline and wait for its remaining DATA/trailers.
                continue;
            }
            if !self
                .consume_refused(framed, &frame, active_when_received, *started)
                .await?
            {
                return Ok(frame);
            }
            if active.is_none() {
                // Refused body bytes do not start the next admitted request's deadline.
                *started = None;
            }
        }
    }
}

fn check_h2_body_length(
    content_length: Option<usize>,
    received: usize,
    limit: usize,
    end_stream: bool,
) -> Result<(), http2::Http2Error> {
    if received > limit || content_length.is_some_and(|length| length > limit) {
        return Err(http2::Http2Error::Protocol(
            "request body exceeds configured limit",
        ));
    }
    if let Some(length) = content_length {
        if received > length {
            return Err(http2::Http2Error::Protocol(
                "request body exceeds content-length",
            ));
        }
        if end_stream && received != length {
            return Err(http2::Http2Error::Protocol(
                "request body is shorter than content-length",
            ));
        }
    }
    Ok(())
}

/// Whether the admitted peer is waiting for permission to send its body.
fn h2_head_expectation(request: &mut Request, config: &ServerConfig) -> Result<bool, Response> {
    admit_host_header(request, config).map_err(|error| error.response())?;
    config.pre_body_validators.validate_all(request)?;
    match ExpectHandler::check_expect(request) {
        ExpectResult::NoExpectation => Ok(false),
        ExpectResult::ExpectsContinue => Ok(true),
        ExpectResult::UnknownExpectation(value) => Err(ExpectHandler::expectation_failed(format!(
            "Unsupported Expect value: {value}"
        ))),
    }
}

fn extract_effective_host(
    request: &Request,
    config: &ServerConfig,
) -> Result<String, HostValidationError> {
    if request.headers().get_all("host").nth(1).is_some() {
        return Err(HostValidationError::invalid("multiple Host fields"));
    }
    let original_host = header_value(request, "host")?;
    if request.version() == HttpVersion::Http11 && original_host.is_none() {
        return Err(HostValidationError::missing());
    }
    if config.trust_x_forwarded_host
        && let Some(value) = header_value(request, "x-forwarded-host")?
    {
        // A proxy-selected authority can replace a valid original authority,
        // but cannot repair an invalid HTTP message (RFC 9112 section 3.2).
        if let Some(original) = original_host.as_deref()
            && RequestAuthority::parse(original).is_none()
        {
            return Err(HostValidationError::invalid("invalid original Host value"));
        }
        let forwarded = extract_first_list_value(&value)
            .ok_or_else(|| HostValidationError::invalid("empty X-Forwarded-Host value"))?;
        return Ok(forwarded.to_string());
    }

    match original_host {
        Some(value) => Ok(value),
        None => Err(HostValidationError::missing()),
    }
}

fn header_value(request: &Request, name: &str) -> Result<Option<String>, HostValidationError> {
    request
        .headers()
        .get(name)
        .map(|bytes| {
            std::str::from_utf8(bytes)
                .map(|s| s.trim_matches([' ', '\t']).to_string())
                .map_err(|_| {
                    HostValidationError::invalid(format!("invalid UTF-8 in {name} header"))
                })
        })
        .transpose()
}

fn extract_first_list_value(value: &str) -> Option<&str> {
    value.split(',').map(str::trim).find(|v| !v.is_empty())
}

fn is_allowed_host(host: &RequestAuthority, allowed_hosts: &[String]) -> bool {
    if allowed_hosts.is_empty() {
        return true;
    }

    allowed_hosts
        .iter()
        .any(|pattern| host_matches_pattern(host, pattern))
}

fn host_matches_pattern(host: &RequestAuthority, pattern: &str) -> bool {
    // Note: patterns are pre-lowercased at config time, so no allocation needed here
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    if pattern == "*" {
        return true;
    }
    if let Some(suffix) = pattern.strip_prefix("*.") {
        // suffix is already lowercase (pre-processed at config time)
        if host.host() == suffix {
            return false;
        }
        return host.host().len() > suffix.len() + 1
            && host.host().ends_with(suffix)
            && host.host().as_bytes()[host.host().len() - suffix.len() - 1] == b'.';
    }

    if let Some(parsed) = RequestAuthority::parse(pattern) {
        if parsed.host() != host.host() {
            return false;
        }
        if let Some(port) = parsed.port() {
            return host.port() == Some(port);
        }
        return true;
    }

    false
}

fn header_str<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .get(name)
        .and_then(|v| std::str::from_utf8(v).ok())
        .map(str::trim)
}

fn is_websocket_upgrade_request(req: &Request) -> bool {
    req.method() == Method::Get
        && crate::websocket::contains_header_token(req.headers().get_all("upgrade"), b"websocket")
        && crate::websocket::contains_header_token(req.headers().get_all("connection"), b"upgrade")
}

fn has_request_body_headers(req: &Request) -> bool {
    if req.headers().contains("transfer-encoding") {
        return true;
    }
    if let Some(v) = header_str(req, "content-length") {
        if v.is_empty() {
            return true;
        }
        match v.parse::<usize>() {
            Ok(0) => false,
            Ok(_) => true,
            Err(_) => true,
        }
    } else {
        false
    }
}

impl From<io::Error> for ServerError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<ParseError> for ServerError {
    fn from(e: ParseError) -> Self {
        Self::Parse(e)
    }
}

impl From<http2::Http2Error> for ServerError {
    fn from(e: http2::Http2Error) -> Self {
        Self::Http2(e)
    }
}

struct Http1StreamingBody {
    body_length: BodyLength,
    max_body_size: usize,
    max_wire_size: usize,
    buffered: Vec<u8>,
}

struct Http1ParsedRequest {
    request: Request,
    streaming: Option<Http1StreamingBody>,
}

fn parse_http1_request(
    parser: &mut StatefulParser,
    bytes: &[u8],
    threshold: usize,
    remote_addr: RemoteAddr,
) -> Result<Option<Http1ParsedRequest>, ParseError> {
    match parser.feed_for_streaming(bytes, threshold)? {
        ParseStatus::Complete { mut request, .. } => {
            request.insert_extension(remote_addr);
            Ok(Some(Http1ParsedRequest {
                request,
                streaming: None,
            }))
        }
        ParseStatus::Incomplete => {
            // Validators see the actual peer even when the client is waiting
            // for 100 Continue. Buffered and streaming handoffs retain it.
            if let Some(request) = parser.pending_head_mut() {
                request.insert_extension(remote_addr);
            }
            Ok(parser.take_streaming_head().map(|head| Http1ParsedRequest {
                request: head.request,
                streaming: Some(Http1StreamingBody {
                    body_length: head.body_length,
                    max_body_size: head.max_body_size,
                    max_wire_size: head.max_wire_size,
                    buffered: head.buffered,
                }),
            }))
        }
    }
}

/// Only the application body stream reads this half. The owner can revoke the
/// stream and recover the half without relying on application handle lifetimes.
struct Http1BodyReader {
    reader: OwnedReadHalf,
    last_read: Arc<AtomicU64>,
    metrics: Option<Arc<MetricsCounters>>,
}

impl AsyncRead for Http1BodyReader {
    fn poll_read(
        self: Pin<&mut Self>,
        task: &mut std::task::Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        let result = Pin::new(&mut this.reader).poll_read(task, buffer);
        let received = buffer.filled().len().saturating_sub(before);
        if received != 0 {
            this.last_read
                .store(current_time().as_nanos(), Ordering::Release);
            if let Some(metrics) = &this.metrics {
                metrics
                    .bytes_in
                    .fetch_add(received as u64, Ordering::Relaxed);
            }
        }
        result
    }
}

struct Http1IncomingBody {
    owner: IncomingBodyOwner<Http1BodyReader>,
    last_read: Arc<AtomicU64>,
    started: u64,
}

enum Http1ResponseIo {
    Whole(TcpStream),
    Split(OwnedWriteHalf),
}

impl AsyncWrite for Http1ResponseIo {
    fn poll_write(
        self: Pin<&mut Self>,
        task: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Whole(stream) => Pin::new(stream).poll_write(task, bytes),
            Self::Split(stream) => Pin::new(stream).poll_write(task, bytes),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, task: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Whole(stream) => Pin::new(stream).poll_flush(task),
            Self::Split(stream) => Pin::new(stream).poll_flush(task),
        }
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        task: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Whole(stream) => Pin::new(stream).poll_shutdown(task),
            Self::Split(stream) => Pin::new(stream).poll_shutdown(task),
        }
    }
}

impl Http1ResponseIo {
    fn reunite(
        self,
        parts: Option<IncomingBodyParts<Http1BodyReader>>,
    ) -> io::Result<(TcpStream, Vec<u8>, bool)> {
        match (self, parts) {
            (Self::Whole(stream), None) => Ok((stream, Vec::new(), true)),
            (Self::Split(write), Some(parts)) => {
                let complete = parts.complete && parts.error.is_none();
                let stream = parts
                    .reader
                    .reader
                    .reunite(write)
                    .map_err(|_| io::Error::other("HTTP/1 connection halves do not match"))?;
                Ok((stream, parts.unread, complete))
            }
            _ => Err(io::Error::other("HTTP/1 body ownership was not recovered")),
        }
    }
}

enum Http1DispatchError {
    HandlerTimeout,
    RequestReadTimeout,
    IdleReadTimeout,
    Body(RequestBodyStreamError),
}

enum Http1BodyWait {
    Complete,
    Pending(Option<Time>),
}

impl Http1DispatchError {
    /// A final refusal is only safe before any response bytes have escaped.
    fn refusal_response(&self) -> Option<Response> {
        match self {
            Self::RequestReadTimeout => {
                Some(Response::with_status(StatusCode::REQUEST_TIMEOUT).body(
                    fastapi_core::ResponseBody::Bytes(b"Request Timeout".to_vec()),
                ))
            }
            Self::Body(RequestBodyStreamError::TooLarge { .. }) => {
                Some(ExpectHandler::payload_too_large("Request body too large"))
            }
            Self::Body(RequestBodyStreamError::InvalidFraming(_)) => {
                Some(Response::with_status(StatusCode::BAD_REQUEST).body(
                    fastapi_core::ResponseBody::Bytes(b"Malformed request body".to_vec()),
                ))
            }
            _ => None,
        }
    }

    fn into_server_error(self) -> ServerError {
        match self {
            Self::HandlerTimeout | Self::RequestReadTimeout => ServerError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP/1 request deadline exceeded",
            )),
            Self::IdleReadTimeout => ServerError::KeepAliveTimeout,
            Self::Body(RequestBodyStreamError::TooLarge { .. }) => {
                ServerError::Parse(ParseError::TooLarge)
            }
            Self::Body(RequestBodyStreamError::ConnectionClosed) => {
                ServerError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before HTTP/1 request body completed",
                ))
            }
            Self::Body(RequestBodyStreamError::InvalidFraming(detail)) => {
                ServerError::Io(io::Error::new(io::ErrorKind::InvalidData, detail))
            }
            Self::Body(RequestBodyStreamError::Io(detail)) => {
                ServerError::Io(io::Error::other(detail))
            }
        }
    }
}

fn http1_body_wait(
    input: &Http1IncomingBody,
    config: &ServerConfig,
) -> Result<Http1BodyWait, Http1DispatchError> {
    if let Some(error) = input.owner.error() {
        return Err(Http1DispatchError::Body(error));
    }
    // A complete encoded body already in memory has met its arrival deadline,
    // even when the application consumes it more slowly. The decoder validates
    // terminal framing and trailers before considering a chunked body complete.
    if input.owner.is_complete() || input.owner.is_fully_buffered() {
        return Ok(Http1BodyWait::Complete);
    }
    let absolute = (!config.request_read_timeout.is_zero())
        .then(|| Time::from_nanos(input.started) + config.request_read_timeout);
    let idle = (!config.keep_alive_timeout.is_zero()).then(|| {
        Time::from_nanos(input.last_read.load(Ordering::Acquire)) + config.keep_alive_timeout
    });
    let deadline = match (absolute, idle) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if let Some(deadline) = deadline
        && current_time() >= deadline
    {
        return Err(if absolute == Some(deadline) {
            Http1DispatchError::RequestReadTimeout
        } else {
            Http1DispatchError::IdleReadTimeout
        });
    }
    Ok(Http1BodyWait::Pending(deadline))
}

/// Check input state at every output boundary, including a chunk terminator
/// produced in the same poll that application code swallowed an upload error.
struct Http1GuardedWriter<'a, W> {
    output: &'a mut W,
    input: Option<&'a Http1IncomingBody>,
    config: &'a ServerConfig,
    written: &'a mut usize,
}

impl<W> Http1GuardedWriter<'_, W> {
    fn check_input(&self) -> io::Result<()> {
        if let Some(input) = self.input
            && let Err(error) = http1_body_wait(input, self.config)
        {
            return Err(match error.into_server_error() {
                ServerError::Io(error) => error,
                error => io::Error::other(error.to_string()),
            });
        }
        Ok(())
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for Http1GuardedWriter<'_, W> {
    fn poll_write(
        self: Pin<&mut Self>,
        task: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if let Err(error) = this.check_input() {
            return Poll::Ready(Err(error));
        }
        let result = Pin::new(&mut *this.output).poll_write(task, bytes);
        if let Poll::Ready(Ok(count)) = result {
            *this.written = this.written.saturating_add(count);
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, task: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Err(error) = this.check_input() {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut *this.output).poll_flush(task)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        task: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().output).poll_shutdown(task)
    }
}

/// Monitor arrival independently of body polling. Read progress may move the
/// idle deadline, but never the request's absolute first-byte deadline.
async fn http1_body_failure(
    input: Option<&Http1IncomingBody>,
    config: &ServerConfig,
) -> Http1DispatchError {
    let Some(input) = input else {
        return std::future::pending().await;
    };
    loop {
        let deadline = match http1_body_wait(input, config) {
            Err(error) => return error,
            Ok(Http1BodyWait::Complete) => {
                if input.owner.is_complete() {
                    return std::future::pending().await;
                }
                // Arrival is complete but the application still owns buffered
                // bytes. Keep observing decoder errors without an arrival timer.
                std::future::poll_fn(|task| input.owner.poll_finished(task)).await;
                continue;
            }
            Ok(Http1BodyWait::Pending(deadline)) => deadline,
        };
        if let Some(deadline) = deadline {
            let _ = timeout_at(
                deadline,
                std::future::poll_fn(|task| input.owner.poll_finished(task)),
            )
            .await;
        } else {
            std::future::poll_fn(|task| input.owner.poll_finished(task)).await;
        }
    }
}

async fn with_http1_body<F: Future>(
    input: Option<&Http1IncomingBody>,
    config: &ServerConfig,
    operation: F,
) -> Result<F::Output, Http1DispatchError> {
    let mut operation = std::pin::pin!(operation);
    let mut failure = std::pin::pin!(http1_body_failure(input, config));
    std::future::poll_fn(|task| {
        // An already-expired arrival deadline must win before a response can
        // write success headers or its final chunk. Check again after work so
        // a body read failure cannot be hidden by simultaneously ready output.
        if let Poll::Ready(error) = failure.as_mut().poll(task) {
            return Poll::Ready(Err(error));
        }
        let ready = operation.as_mut().poll(task);
        if let Poll::Ready(error) = failure.as_mut().poll(task) {
            return Poll::Ready(Err(error));
        }
        ready.map(Ok)
    })
    .await
}

/// Own both directions throughout a request, including when a response stream
/// continues consuming its upload. No input pump or detached task is needed.
struct Http1RequestIo<'a> {
    method: Method,
    version: fastapi_core::HttpVersion,
    output: Http1ResponseIo,
    input: Option<Http1IncomingBody>,
    config: &'a ServerConfig,
    metrics: Option<Arc<MetricsCounters>>,
}

impl<'a> Http1RequestIo<'a> {
    fn new(
        stream: TcpStream,
        request: &mut Request,
        streaming: Option<Http1StreamingBody>,
        config: &'a ServerConfig,
        started: Option<u64>,
        metrics: Option<Arc<MetricsCounters>>,
    ) -> Self {
        let Some(streaming) = streaming else {
            return Self {
                method: request.method(),
                version: request.version(),
                output: Http1ResponseIo::Whole(stream),
                input: None,
                config,
                metrics,
            };
        };
        let (reader, writer) = stream.into_split();
        let last_read = Arc::new(AtomicU64::new(current_time().as_nanos()));
        let reader = Http1BodyReader {
            reader,
            last_read: Arc::clone(&last_read),
            metrics: metrics.clone(),
        };
        // Known lengths were checked before admission. For chunked uploads the
        // decoder applies independent decoded and encoded budgets progressively.
        let body_config = StreamingBodyConfig::new()
            .with_chunk_size(config.read_buffer_size)
            .with_max_size(streaming.max_body_size);
        let (owner, body) = match streaming.body_length {
            BodyLength::ContentLength(length) => {
                IncomingBodyOwner::content_length(streaming.buffered, reader, length, &body_config)
            }
            BodyLength::Chunked => IncomingBodyOwner::chunked_with_trailers(
                streaming.buffered,
                reader,
                &body_config,
                streaming.max_wire_size,
                &config.parse_limits,
                Some(request.prepare_trailers()),
            ),
            BodyLength::None | BodyLength::Conflicting => {
                unreachable!("parser only hands off admitted body framing")
            }
        };
        request.set_body(body);
        Self {
            method: request.method(),
            version: request.version(),
            output: Http1ResponseIo::Split(writer),
            input: Some(Http1IncomingBody {
                owner,
                last_read,
                started: started.unwrap_or_else(|| current_time().as_nanos()),
            }),
            config,
            metrics,
        }
    }

    async fn dispatch(
        &mut self,
        ctx: &RequestContext,
        handler: impl Future<Output = Response>,
    ) -> Result<Response, Http1DispatchError> {
        let deadline = ctx
            .deadline()
            .expect("HTTP/1 request context must have a handler deadline");
        with_http1_body(
            self.input.as_ref(),
            self.config,
            timeout_at(deadline, async {
                let response = handler.await;
                ctx.run_function_cleanups().await;
                response
            }),
        )
        .await?
        .map_err(|_| Http1DispatchError::HandlerTimeout)
    }

    async fn finish_response(
        mut self,
        ctx: &RequestContext,
        request: &mut Request,
        result: Result<Response, Http1DispatchError>,
        mut keep_alive: bool,
        state: Option<&ConnectionState>,
        writer: &mut ResponseWriter,
    ) -> Result<Option<(TcpStream, Vec<u8>)>, ServerError> {
        let successful = result.is_ok();
        let (response, mut terminal) = match result {
            Ok(response) => (Some(response), None),
            Err(Http1DispatchError::HandlerTimeout) => (Some(request_timeout_response()), None),
            Err(error) => (error.refusal_response(), Some(error.into_server_error())),
        };
        if terminal.as_ref().is_some_and(is_read_timeout)
            && let Some(metrics) = &self.metrics
        {
            metrics.total_timed_out.fetch_add(1, Ordering::Relaxed);
        }
        keep_alive &= successful
            && self
                .input
                .as_ref()
                .is_none_or(|input| input.owner.is_complete());
        // A timed-out or failed operation must not continue reading through an
        // escaped handle, nor let that old deadline suppress its final reply.
        let mut recovered = if successful {
            None
        } else {
            self.input.as_mut().and_then(|input| input.owner.finish())
        };
        if !successful {
            self.input = None;
        }
        let mut sent = false;
        let written = if let Some(response) = response {
            let (write, reusable) =
                writer.write_for_connection(self.method, self.version, response, keep_alive);
            keep_alive = reusable;
            if let ResponseWrite::Full(bytes) = &write
                && let Some(metrics) = &self.metrics
            {
                metrics
                    .bytes_out
                    .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            }
            let mut bytes_written = 0;
            let output = {
                let mut guarded = Http1GuardedWriter {
                    output: &mut self.output,
                    input: self.input.as_ref(),
                    config: self.config,
                    written: &mut bytes_written,
                };
                with_http1_body(
                    self.input.as_ref(),
                    self.config,
                    write_response_with_timeout(
                        &mut guarded,
                        write,
                        self.config.response_write_timeout,
                    ),
                )
                .await
            };
            match output {
                Ok(Ok(())) => {
                    sent = true;
                    if let Some(error) = terminal.take() {
                        Err(error)
                    } else if successful {
                        Ok(ResponseDelivery::Complete)
                    } else {
                        Ok(ResponseDelivery::Aborted)
                    }
                }
                Ok(Err(error)) => Err(ServerError::Io(error)),
                Err(
                    error @ (Http1DispatchError::RequestReadTimeout
                    | Http1DispatchError::Body(RequestBodyStreamError::TooLarge { .. })
                    | Http1DispatchError::Body(RequestBodyStreamError::InvalidFraming(_))),
                ) if bytes_written == 0 => {
                    // A body failure can race a ready handler or response stream.
                    // Revoke input before replacing an unwritten response with
                    // its 400, 408 or 413 refusal.
                    recovered = self.input.as_mut().and_then(|input| input.owner.finish());
                    self.input = None;
                    keep_alive = false;
                    if matches!(&error, Http1DispatchError::RequestReadTimeout)
                        && let Some(metrics) = &self.metrics
                    {
                        metrics.total_timed_out.fetch_add(1, Ordering::Relaxed);
                    }
                    let refusal = error
                        .refusal_response()
                        .expect("matched body failure has a final refusal")
                        .header("connection", b"close".to_vec());
                    match write_response_with_timeout(
                        &mut self.output,
                        writer.write_for_method(self.method, refusal),
                        self.config.response_write_timeout,
                    )
                    .await
                    {
                        Ok(()) => {
                            sent = true;
                            Err(error.into_server_error())
                        }
                        Err(error) => Err(ServerError::Io(error)),
                    }
                }
                Err(error) => Err(error.into_server_error()),
            }
        } else {
            Err(terminal
                .take()
                .expect("missing response has a transport error"))
        };
        if recovered.is_none() {
            recovered = self.input.as_mut().and_then(|input| input.owner.finish());
        }
        let incomplete = recovered.as_ref().is_some_and(|parts| !parts.complete);
        keep_alive &= !incomplete;
        drop(request.take_body());
        let finalized = finish_owned_request(state, ctx, request, written).await;
        if !keep_alive || finalized.is_err() {
            if sent && incomplete {
                // Preserve a final response when the client is still uploading;
                // a bounded read-side linger prevents an immediate TCP reset.
                if let Ok((mut stream, _, _)) = self.output.reunite(recovered) {
                    let mut discard = [0; 1024];
                    linger_after_refusal(&mut stream, &mut discard, self.config).await;
                }
            }
            finalized?;
            return Ok(None);
        }
        finalized?;
        let (stream, buffered, complete) = self.output.reunite(recovered)?;
        if complete {
            Ok(Some((stream, buffered)))
        } else {
            Ok(None)
        }
    }
}

/// Processes a connection with the given handler.
///
/// This is the unified connection handling logic used by all server modes.
/// It runs the parse-dispatch-write loop for HTTP/1.1 (and delegates to the
/// internal HTTP/2 handler when h2c prior-knowledge is detected).
///
/// The function is public so that embedders can build custom accept loops
/// while reusing the core per-connection logic.
pub async fn process_connection<H, Fut>(
    cx: &Cx,
    request_counter: &AtomicU64,
    stream: TcpStream,
    _peer_addr: SocketAddr,
    config: &ServerConfig,
    handler: H,
) -> Result<(), ServerError>
where
    H: Fn(RequestContext, &mut Request) -> Fut,
    Fut: Future<Output = Response>,
{
    process_connection_owned(cx, request_counter, stream, config, None, handler).await
}

async fn process_connection_owned<H, Fut>(
    cx: &Cx,
    request_counter: &AtomicU64,
    mut stream: TcpStream,
    config: &ServerConfig,
    state: Option<&ConnectionState>,
    handler: H,
) -> Result<(), ServerError>
where
    H: Fn(RequestContext, &mut Request) -> Fut,
    Fut: Future<Output = Response>,
{
    let remote_addr = RemoteAddr(stream.peer_addr()?.ip());
    let (proto, mut buffered, sniff_started) = sniff_protocol(&mut stream, config).await?;
    if proto == SniffedProtocol::Http2PriorKnowledge && config.http2_prior_knowledge {
        return process_connection_http2(
            cx,
            request_counter,
            stream,
            config,
            sniff_started,
            state,
            handler,
        )
        .await;
    }

    let mut parser = StatefulParser::new().with_limits(config.parse_limits.clone());
    let mut read_buffer = vec![0u8; config.read_buffer_size];
    let mut response_writer = ResponseWriter::new();
    let mut requests_on_connection: usize = 0;
    let max_requests = config.max_requests_per_connection;
    let mut head_admitted = false;
    let mut request_started = sniff_started;

    loop {
        // Check for cancellation
        if cx.is_cancel_requested() || state.is_some_and(ConnectionState::is_draining) {
            return Ok(());
        }

        // Try to parse a complete request from buffered data first. The
        // first pass feeds what protocol sniffing read: it can hold a whole
        // short request, which must be served, not dropped.
        let parse_result = match parse_http1_request(
            &mut parser,
            &std::mem::take(&mut buffered),
            config.body_streaming_threshold,
            remote_addr,
        ) {
            Ok(status) => status,
            Err(error) => {
                return Err(refuse_unparseable(
                    &mut stream,
                    &mut response_writer,
                    &mut read_buffer,
                    config,
                    error,
                )
                .await);
            }
        };

        let parsed = match parse_result {
            Some(parsed) => parsed,
            None => {
                if !head_admitted && let Some(head) = parser.pending_head() {
                    let admission = admit_request_head(
                        &mut stream,
                        &mut response_writer,
                        &mut read_buffer,
                        head,
                        config,
                    )
                    .await?;
                    if admission == HeadAdmission::Refused {
                        return Ok(());
                    }
                    head_admitted = true;
                }
                if parser.buffered_len() > 0 && request_started.is_none() {
                    request_started = Some(current_time().as_nanos());
                }
                let bytes_read = match read_request_bytes(
                    &mut stream,
                    &mut response_writer,
                    &mut read_buffer,
                    config,
                    &mut request_started,
                )
                .await
                {
                    Ok(read) => read,
                    Err(ServerError::KeepAliveTimeout) => {
                        cx.trace(&format!(
                            "Keep-alive timeout ({:?}) - closing idle connection",
                            config.keep_alive_timeout
                        ));
                        return Err(ServerError::KeepAliveTimeout);
                    }
                    Err(error) => return Err(error),
                };

                if bytes_read == 0 {
                    return Ok(());
                }

                match parse_http1_request(
                    &mut parser,
                    &read_buffer[..bytes_read],
                    config.body_streaming_threshold,
                    remote_addr,
                ) {
                    Ok(Some(parsed)) => parsed,
                    Ok(None) => continue,
                    Err(error) => {
                        return Err(refuse_unparseable(
                            &mut stream,
                            &mut response_writer,
                            &mut read_buffer,
                            config,
                            error,
                        )
                        .await);
                    }
                }
            }
        };
        let streamed = parsed.streaming.is_some();
        if streamed {
            if admit_request_head(
                &mut stream,
                &mut response_writer,
                &mut read_buffer,
                &parsed.request,
                config,
            )
            .await?
                == HeadAdmission::Refused
            {
                return Ok(());
            }
            head_admitted = true;
        }
        let mut request = parsed.request;
        let request_method = request.method();
        let head_was_admitted = std::mem::take(&mut head_admitted);
        let body_started = request_started.take();

        requests_on_connection += 1;

        // Generate unique request ID for this request with timeout budget
        let request_id = request_counter.fetch_add(1, Ordering::Relaxed);
        let deadline = request_deadline_at(cx.now(), config.request_timeout);
        let request_budget = Budget::new().with_deadline(deadline);
        let request_cx = request_cx_from_parent(cx, request_budget);
        let ctx = RequestContext::new(request_cx, request_id).with_deadline(deadline);

        // Validate Host header
        if let Err(err) = admit_host_header(&mut request, config) {
            ctx.trace(&format!("Rejecting request: {}", err.detail));
            let response = err.response().header("connection", b"close".to_vec());
            let response_write = response_writer.write_for_method(request_method, response);
            write_response_with_timeout(&mut stream, response_write, config.response_write_timeout)
                .await?;
            return Ok(());
        }

        // Run header-only validators before honoring Expect: 100-continue or reading any body bytes.
        if !streamed && let Err(response) = config.pre_body_validators.validate_all(&request) {
            let (response_write, _) = response_writer.write_for_connection(
                request_method,
                request.version(),
                response,
                false,
            );
            write_response_with_timeout(&mut stream, response_write, config.response_write_timeout)
                .await?;
            return Ok(());
        }

        // Handle Expect: 100-continue
        // RFC 7231 Section 5.1.1: If the server receives a request with Expect: 100-continue,
        // it should either send 100 Continue (to proceed) or a final status code (to reject).
        // A head admitted before its body already answered its expectation.
        let expectation = if head_was_admitted {
            ExpectResult::NoExpectation
        } else {
            ExpectHandler::check_expect(&request)
        };
        match expectation {
            ExpectResult::NoExpectation => {
                // No Expect header - proceed normally
            }
            ExpectResult::ExpectsContinue => {
                // Expect: 100-continue present
                // Send 100 Continue to tell client to proceed with body
                ctx.trace("Sending 100 Continue for Expect: 100-continue");
                write_raw_response(
                    &mut stream,
                    CONTINUE_RESPONSE,
                    config.response_write_timeout,
                )
                .await?;
            }
            ExpectResult::UnknownExpectation(value) => {
                // Unknown expectation - return 417 Expectation Failed
                ctx.trace(&format!("Rejecting unknown Expect value: {}", value));
                let response =
                    ExpectHandler::expectation_failed(format!("Unsupported Expect value: {value}"));
                let response_write = response_writer.write_for_method(request_method, response);
                write_response_with_timeout(
                    &mut stream,
                    response_write,
                    config.response_write_timeout,
                )
                .await?;
                return Ok(());
            }
        }

        let client_wants_keep_alive = should_keep_alive(&request);
        let at_max_requests = max_requests > 0 && requests_on_connection >= max_requests;
        let mut incoming = Http1RequestIo::new(
            stream,
            &mut request,
            parsed.streaming,
            config,
            body_started,
            None,
        );
        if let Some(state) = state {
            state.retain_request(&ctx);
        }
        let result = incoming
            .dispatch(&ctx, async { handler(ctx.clone(), &mut request).await })
            .await;
        let keep_alive = client_wants_keep_alive
            && !at_max_requests
            && !cx.is_cancel_requested()
            && !state.is_some_and(ConnectionState::is_draining);
        let Some((next_stream, next_buffered)) = incoming
            .finish_response(
                &ctx,
                &mut request,
                result,
                keep_alive,
                state,
                &mut response_writer,
            )
            .await?
        else {
            return Ok(());
        };
        stream = next_stream;
        buffered = next_buffered;
    }
}

/// Whether the response finished or only its HTTP/2 stream was reset.
enum ResponseDelivery {
    Complete,
    Aborted,
    PeerReset,
    SourceFailed(StreamError),
}

async fn finish_owned_request(
    state: Option<&ConnectionState>,
    ctx: &RequestContext,
    request: &mut Request,
    written: Result<ResponseDelivery, ServerError>,
) -> Result<(), ServerError> {
    if let Ok(ResponseDelivery::SourceFailed(error)) = &written {
        ctx.trace(&format!("HTTP/2 response body failed: {error}"));
    }
    if let Some(tasks) = App::take_background_tasks(request) {
        if matches!(written, Ok(ResponseDelivery::Complete)) {
            tasks.execute_all().await;
        } else {
            // Skipped jobs can still own dependency resources and run user code
            // in Drop. Dispose of every job before cleaning up those resources.
            tasks.discard_all();
        }
    }

    finish_retained_context(state, ctx).await;
    written.map(|_| ())
}

/// Finish dependency cleanup after the request and its abandoned work have
/// been dropped, or after successful response/background completion.
async fn finish_retained_context(state: Option<&ConnectionState>, ctx: &RequestContext) {
    if let Some(state) = state {
        state.begin_finalization(ctx.request_id());
    }
    let pending = ctx.function_cleanup_stack().len() + ctx.cleanup_stack().len();
    let completed = ctx.run_request_cleanups().await;
    if completed < pending {
        ctx.trace("Dependency cleanup callback panicked; remaining callbacks were attempted");
    }
    if let Some(state) = state {
        state.release_request(ctx.request_id());
    }
}

/// A request and its application work always have one connection-owned slot.
/// The future owns the request while it borrows it for handler dispatch; a
/// stream reset races that borrow and returns the request for finalization.
struct H2OwnedRequest(Option<Request>);

impl H2OwnedRequest {
    fn as_mut(&mut self) -> &mut Request {
        self.0.as_mut().expect("owned HTTP/2 request")
    }

    fn take(&mut self) -> Request {
        self.0.take().expect("owned HTTP/2 request")
    }
}

impl Drop for H2OwnedRequest {
    fn drop(&mut self) {
        if let Some(mut request) = self.0.take() {
            if let Some(tasks) = App::take_background_tasks(&mut request) {
                tasks.discard_all();
            }
            // A cancelled handler can already be unwinding. Request extensions
            // must not turn an isolated user destructor panic into a double panic.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(request)));
        }
    }
}

enum H2StreamWork<'a, F> {
    Receiving {
        request: Request,
        body: Vec<u8>,
    },
    Handling {
        future: Pin<Box<CatchUnwind<F>>>,
        cancel: ShutdownController,
    },
    Responding {
        request: Request,
        output: H2ResponseOutput,
    },
    Finalizing(Pin<Box<dyn Future<Output = Result<(), ServerError>> + Send + 'a>>),
}

fn discard_h2_work<F>(work: Option<H2StreamWork<'_, F>>) {
    match work {
        Some(H2StreamWork::Responding { request, output }) => {
            let request = H2OwnedRequest(Some(request));
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(output)));
            drop(request);
        }
        work => {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(work)));
        }
    }
}

struct H2ActiveStream<'a, F> {
    id: u32,
    method: Method,
    ctx: Option<RequestContext>,
    work: Option<H2StreamWork<'a, F>>,
    send_window: i64,
    receive_window: i64,
    received_since_update: u32,
    incoming: Option<H2IncomingBodyOwner>,
    /// Keep trailer publication independent of the request once its handler owns it.
    trailer_target: Option<Arc<std::sync::OnceLock<fastapi_core::Headers>>>,
    content_length: Option<usize>,
    /// Decoded initial field-list bytes charged against the total request limit.
    head_bytes: usize,
    /// Application body policy intersected with the request's remaining budget.
    body_limit: usize,
    received_bytes: usize,
    body_bytes: usize,
    read_started: u64,
    validate_completed_body: bool,
    remote_closed: bool,
    continue_pending: bool,
    wire_pending: bool,
    /// Starts only when nonempty response DATA lacks send credit. Receiving
    /// credit cannot renew it; this stream must actually write bytes.
    flow_blocked_at: Option<Time>,
    reset: bool,
}

struct H2ResponseOutput {
    headers: Option<Vec<u8>>,
    body: fastapi_core::ResponseBody,
    chunk: Option<Vec<u8>>,
    offset: usize,
    eof: bool,
}

impl H2ResponseOutput {
    fn new(response: WireResponse) -> Self {
        let WireResponse {
            status,
            mut headers,
            body,
        } = response;
        let body = body.unwrap_or(fastapi_core::ResponseBody::Empty);
        if matches!(body, fastapi_core::ResponseBody::Bytes(_))
            && !headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        {
            headers.push((
                "content-length".to_owned(),
                body.len().to_string().into_bytes(),
            ));
        }
        let mut block = Vec::new();
        http2::hpack_encode_literal_without_indexing(
            &mut block,
            b":status",
            status.as_u16().to_string().as_bytes(),
        );
        for (name, value) in headers {
            if !is_h2_forbidden_header_name(&name) {
                http2::hpack_encode_literal_without_indexing(
                    &mut block,
                    name.to_ascii_lowercase().as_bytes(),
                    &value,
                );
            }
        }
        let (body, chunk, eof) = match body {
            fastapi_core::ResponseBody::Empty => (fastapi_core::ResponseBody::Empty, None, true),
            fastapi_core::ResponseBody::Bytes(bytes) => {
                let chunk = (!bytes.is_empty()).then_some(bytes);
                (fastapi_core::ResponseBody::Empty, chunk, true)
            }
            body @ fastapi_core::ResponseBody::Stream(_) => (body, None, false),
        };
        Self {
            headers: Some(block),
            body,
            chunk,
            offset: 0,
            eof,
        }
    }

    fn ends_at_headers(&self) -> bool {
        self.eof && self.chunk.is_none()
    }

    fn poll_chunk(&mut self, task: &mut std::task::Context<'_>) -> Poll<Result<(), StreamError>> {
        if self.headers.is_some() || self.chunk.is_some() || self.eof {
            return Poll::Ready(Ok(()));
        }
        let fastapi_core::ResponseBody::Stream(stream) = &mut self.body else {
            self.eof = true;
            return Poll::Ready(Ok(()));
        };
        let polled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fastapi_core::poll_body_chunk(stream, task)
        }));
        let polled = match polled {
            Ok(polled) => polled,
            Err(payload) => {
                return Poll::Ready(Err(StreamError::Io(io::Error::other(format!(
                    "HTTP/2 response body panicked: {}",
                    panic_payload_message(payload.as_ref())
                )))));
            }
        };
        match polled {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(chunk))) => {
                self.chunk = Some(chunk);
                self.offset = 0;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Some(Err(error))) => Poll::Ready(Err(error)),
            Poll::Ready(None) => {
                self.eof = true;
                Poll::Ready(Ok(()))
            }
        }
    }
}

#[derive(Clone, Copy)]
enum H2WriteOwner {
    Control,
    WindowUpdate { stream: u32, increment: u32 },
    Continue(u32),
    Response { stream: u32, ends: bool },
}

/// One socket owner drives all request and response streams. Child futures
/// remain inside this future; no task can outlive the connection owner.
struct H2Multiplexer<'a, D, F> {
    cx: &'a Cx,
    counter: &'a AtomicU64,
    state: Option<&'a ConnectionState>,
    framed: Option<http2::FramedH2>,
    remote_addr: RemoteAddr,
    peer: H2PeerStreams<'a>,
    streams: Vec<H2ActiveStream<'a, F>>,
    dispatch: D,
    body_limit: usize,
    handler_timeout_ms: Option<u64>,
    overrides: Arc<fastapi_core::DependencyOverrides>,
    peer_max_frame_size: u32,
    receive_window: i64,
    buffered_request_bytes: usize,
    admitted: usize,
    last_admitted: u32,
    next_input: usize,
    next_output: usize,
    pending_output: Option<(H2WriteOwner, usize)>,
    write_progress_at: Option<Time>,
    last_activity: Time,
    timer_deadline: Option<Time>,
    timer: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    drain: Option<Pin<Box<dyn Future<Output = ()> + Send + 'a>>>,
    cancel: Pin<Box<dyn Future<Output = ()> + Send + 'a>>,
    aborting: bool,
    cleanup_deadline: Option<Time>,
    terminal_error: Option<ServerError>,
    goaway_queued: bool,
    refuse_header: bool,
}

impl<D, F> Drop for H2Multiplexer<'_, D, F> {
    fn drop(&mut self) {
        // The outer connection owner may force-drop us when no cleanup has
        // started yet. Release the socket and each child separately so one
        // application destructor cannot skip sibling drops before fallback cleanup.
        drop(self.framed.take());
        let mut streams = std::mem::take(&mut self.streams);
        for stream in &mut streams {
            drop(stream.incoming.take());
            discard_h2_work(stream.work.take());
        }
        if self.state.is_none() {
            // Without an outer ConnectionState there is no fallback owner.
            // Dropping finalizers above first restores any interrupted cleanup
            // to its stack; explicitly drain it to break retained-context cycles.
            for stream in streams {
                if let Some(ctx) = stream.ctx {
                    ctx.discard_cleanups();
                }
            }
        }
    }
}

impl<'a, D, F> H2Multiplexer<'a, D, F>
where
    D: Fn(RequestContext, Request, ShutdownReceiver, Time) -> F,
    F: Future<Output = (Request, Option<Response>)> + 'a,
{
    fn remember_closed(&mut self, id: u32) {
        if self.peer.refused.contains(&id) {
            return;
        }
        if self.peer.refused.len() == MAX_RECENT_REFUSALS {
            self.peer.refused.remove(0);
        }
        self.peer.refused.push(id);
    }

    fn reset_wire(&mut self, id: u32, code: u32, started: Option<u64>) -> Result<(), ServerError> {
        self.peer.queue_control(
            http2::FrameType::RstStream,
            0,
            id,
            &code.to_be_bytes(),
            started,
        )?;
        self.remember_closed(id);
        if let Some(stream) = self.streams.iter_mut().find(|stream| stream.id == id) {
            // Every locally generated reset closes receive admission at once,
            // including producer errors and handler panics whose finalizers
            // may remain pending. In-flight trailers still update shared HPACK.
            stream.reset = true;
            stream.continue_pending = false;
        }
        Ok(())
    }

    fn remove_stream(&mut self, index: usize) {
        let stream = self.streams.remove(index);
        self.buffered_request_bytes = self
            .buffered_request_bytes
            .saturating_sub(stream.body_bytes);
    }

    /// Revoke application input and reclaim queued memory before any request
    /// finalizer. A reader moved into external state cannot retain this stream.
    fn finish_input(&mut self, index: usize) {
        if self.streams[index].incoming.take().is_some() {
            self.buffered_request_bytes = self
                .buffered_request_bytes
                .saturating_sub(self.streams[index].body_bytes);
            self.streams[index].body_bytes = 0;
        }
    }

    fn context_finalizer(&self, ctx: RequestContext) -> H2StreamWork<'a, F> {
        let state = self.state;
        H2StreamWork::Finalizing(Box::pin(async move {
            finish_retained_context(state, &ctx).await;
            Ok(())
        }))
    }

    fn finalize(&mut self, index: usize, delivery: ResponseDelivery) {
        self.streams[index].flow_blocked_at = None;
        self.finish_input(index);
        let work = self.streams[index].work.take();
        let Some(H2StreamWork::Responding {
            mut request,
            output,
        }) = work
        else {
            return;
        };
        // Producer destructors run before background work or dependency cleanup.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(output)));
        if let Some(ctx) = self.streams[index].ctx.clone() {
            let state = self.state;
            let mut request = H2OwnedRequest(Some(request));
            self.streams[index].work = Some(H2StreamWork::Finalizing(Box::pin(async move {
                finish_owned_request(state, &ctx, request.as_mut(), Ok(delivery)).await
            })));
        } else {
            if let Some(tasks) = App::take_background_tasks(&mut request) {
                tasks.discard_all();
            }
            self.remove_stream(index);
        }
    }

    fn start_request(&mut self, index: usize) {
        let Some(H2StreamWork::Receiving {
            mut request, body, ..
        }) = self.streams[index].work.take()
        else {
            return;
        };
        if self.streams[index].validate_completed_body {
            request.set_body(fastapi_core::Body::Bytes(body));
        }
        let response = self.streams[index]
            .validate_completed_body
            .then(|| {
                self.peer
                    .config
                    .pre_body_validators
                    .validate_all(&request)
                    .err()
            })
            .flatten();
        if let Some(response) = response {
            self.streams[index].work = Some(H2StreamWork::Responding {
                request,
                output: H2ResponseOutput::new(WireResponse::new(
                    self.streams[index].method,
                    response,
                )),
            });
            return;
        }
        let deadline = request_deadline_for_handler(
            self.cx.now(),
            self.peer.config.request_timeout,
            self.handler_timeout_ms,
        );
        let ctx = RequestContext::with_overrides_and_body_limit(
            request_cx_from_parent(self.cx, Budget::new().with_deadline(deadline)),
            self.counter.fetch_add(1, Ordering::Relaxed),
            Arc::clone(&self.overrides),
            self.streams[index].body_limit,
        )
        .with_deadline(deadline);
        if let Some(state) = self.state {
            state.retain_request(&ctx);
        }
        let cancel = ShutdownController::new();
        let future = (self.dispatch)(ctx.clone(), request, cancel.subscribe(), deadline);
        self.streams[index].ctx = Some(ctx);
        self.streams[index].work = Some(H2StreamWork::Handling {
            future: Box::pin(CatchUnwind::new(future)),
            cancel,
        });
    }

    fn reset_stream(&mut self, index: usize) {
        self.streams[index].reset = true;
        self.streams[index].continue_pending = false;
        if let Some(incoming) = &self.streams[index].incoming {
            incoming.fail(RequestBodyStreamError::ConnectionClosed);
        }
        self.finish_input(index);
        match self.streams[index].work.as_ref() {
            Some(H2StreamWork::Handling { cancel, .. }) => cancel.shutdown(),
            Some(H2StreamWork::Responding { .. }) => {
                self.finalize(index, ResponseDelivery::PeerReset)
            }
            Some(H2StreamWork::Receiving { .. }) => self.remove_stream(index),
            Some(H2StreamWork::Finalizing(_)) | None => {}
        }
    }

    /// Stop every application owner before polling any retained finalizer.
    /// Wire tails are retained on stream reset, but the socket itself is
    /// released on connection abort before dependency cleanup begins.
    fn abort(&mut self, error: Option<ServerError>) {
        if self.aborting {
            return;
        }
        let forced = error.is_none();
        self.aborting = true;
        self.terminal_error = error;
        self.cleanup_deadline = Some(current_time() + self.peer.config.drain_timeout);
        drop(self.framed.take());
        self.pending_output = None;
        self.write_progress_at = None;
        self.peer.controls.clear();
        for index in (0..self.streams.len()).rev() {
            self.streams[index].flow_blocked_at = None;
            let preserve = matches!(self.streams[index].work, Some(H2StreamWork::Finalizing(_)))
                && (!forced
                    || self.streams[index].ctx.as_ref().is_some_and(|ctx| {
                        self.state
                            .is_some_and(|state| state.is_finalizing(ctx.request_id()))
                    }));
            if preserve {
                continue;
            }
            self.finish_input(index);
            discard_h2_work(self.streams[index].work.take());
            if let Some(ctx) = self.streams[index].ctx.clone() {
                self.streams[index].work = Some(self.context_finalizer(ctx));
            } else {
                self.remove_stream(index);
            }
        }
    }

    fn receive_data_credit(
        &mut self,
        id: u32,
        length: u32,
        started: Option<u64>,
    ) -> Result<bool, ServerError> {
        if i64::from(length) > self.receive_window {
            return Err(http2::Http2Error::Protocol("connection receive window exceeded").into());
        }
        self.receive_window -= i64::from(length);
        let increment = self.peer.flow_control.data_received_connection(length);
        if increment != 0 {
            self.peer.queue_control(
                http2::FrameType::WindowUpdate,
                0,
                0,
                &increment.to_be_bytes(),
                started,
            )?;
        }
        if let Some(index) = self
            .streams
            .iter()
            .position(|stream| stream.id == id && !stream.reset)
        {
            if i64::from(length) > self.streams[index].receive_window {
                self.reset_wire(id, h2_error_code::FLOW_CONTROL_ERROR, started)?;
                self.reset_stream(index);
                return Ok(false);
            }
            let stream = &mut self.streams[index];
            stream.receive_window -= i64::from(length);
            // Streamed payload returns credit only when its consumer takes a
            // chunk. Connection credit above is independent so an unread
            // upload cannot consume the receive capacity of its siblings.
            if stream.incoming.is_none() {
                self.release_stream_credit(index, length, started)?;
            }
        }
        Ok(true)
    }

    fn release_stream_credit(
        &mut self,
        index: usize,
        consumed: u32,
        started: Option<u64>,
    ) -> Result<bool, ServerError> {
        let stream = &mut self.streams[index];
        stream.received_since_update += consumed;
        if stream.reset || stream.remote_closed {
            return Ok(false);
        }
        let increment = self
            .peer
            .flow_control
            .stream_window_update(stream.received_since_update);
        if increment != 0
            && self.peer.controls.len() < MAX_PENDING_H2_CONTROLS - H2_PEER_REPLY_HEADROOM
        {
            stream.received_since_update = 0;
            self.peer.queue_control(
                http2::FrameType::WindowUpdate,
                0,
                stream.id,
                &increment.to_be_bytes(),
                started,
            )?;
            return Ok(true);
        }
        // Many independently gated consumers may release credit together.
        // Keep it on the stream until the bounded control queue has room.
        Ok(false)
    }

    fn reclaim_input(&mut self, task: &std::task::Context<'_>) -> Result<bool, ServerError> {
        let mut reclaimed = false;
        let count = self.streams.len();
        let start = self.next_input;
        for step in 0..count {
            let index = (start + step) % count;
            let released = self.streams[index]
                .incoming
                .as_ref()
                .map_or(0, |incoming| incoming.take_released(task));
            if released != 0 {
                self.streams[index].body_bytes -= released;
                self.buffered_request_bytes -= released;
                reclaimed = true;
            }
            // The stream receive window bounds each unreported release.
            // Retry previously deferred credit even without new consumption.
            if self.release_stream_credit(index, released as u32, None)? {
                self.next_input = (index + 1) % count;
                reclaimed = true;
            }
        }
        Ok(reclaimed)
    }

    fn receive_headers(
        &mut self,
        frame: &http2::Frame,
        started: u64,
        refused_at_start: bool,
    ) -> Result<(), ServerError> {
        let id = frame.header.stream_id;
        if let Some(index) = self.streams.iter().position(|stream| stream.id == id) {
            // Compression/framing failures are connection errors. Decode the
            // complete section first so a malformed message cannot desynchronize
            // the HPACK table shared by otherwise valid sibling streams.
            let (end_stream, fields) = self.peer.headers(frame)?;
            if self.streams[index].reset {
                self.streams[index].remote_closed |= end_stream;
                return Ok(());
            }
            let rejected_head = !self.streams[index].remote_closed
                && self.streams[index].ctx.is_none()
                && matches!(
                    self.streams[index].work,
                    Some(H2StreamWork::Responding { .. })
                );
            if self.streams[index].remote_closed
                || (!rejected_head
                    && self.streams[index].incoming.is_none()
                    && !matches!(
                        self.streams[index].work,
                        Some(H2StreamWork::Receiving { .. })
                    ))
            {
                // RFC 9113 §5.1: fields on a half-closed (remote) stream
                // cannot terminate unrelated work on the connection.
                self.reset_wire(id, h2_error_code::STREAM_CLOSED, Some(started))?;
                self.reset_stream(index);
                return Ok(());
            }
            let trailer_size = h2_field_section_size(&fields, &self.peer.config.parse_limits);
            let request_size = trailer_size.as_ref().ok().and_then(|&size| {
                self.streams[index]
                    .head_bytes
                    .checked_add(self.streams[index].received_bytes)?
                    .checked_add(size)
            });
            if trailer_size.is_err()
                || request_size
                    .is_none_or(|size| size > self.peer.config.parse_limits.max_request_size)
            {
                if let Some(incoming) = &self.streams[index].incoming {
                    incoming.fail(RequestBodyStreamError::InvalidFraming(
                        "HTTP/2 trailers exceed configured request limits".to_owned(),
                    ));
                }
                self.reset_wire(id, h2_error_code::ENHANCE_YOUR_CALM, Some(started))?;
                self.reset_stream(index);
                return Ok(());
            }
            let trailers = match decode_h2_request_trailers(end_stream, fields) {
                Ok(trailers) => trailers,
                Err(error) => {
                    if let Some(incoming) = &self.streams[index].incoming {
                        incoming.fail(RequestBodyStreamError::InvalidFraming(error.to_string()));
                    }
                    // Valid frames carrying invalid HTTP fields are a message
                    // error confined to this request stream.
                    self.reset_wire(id, h2_error_code::PROTOCOL_ERROR, Some(started))?;
                    self.reset_stream(index);
                    return Ok(());
                }
            };
            if rejected_head {
                self.streams[index].remote_closed = true;
                return Ok(());
            }
            if check_h2_body_length(
                self.streams[index].content_length,
                self.streams[index].received_bytes,
                self.streams[index].body_limit,
                true,
            )
            .is_err()
            {
                if let Some(incoming) = &self.streams[index].incoming {
                    incoming.fail(RequestBodyStreamError::InvalidFraming(
                        "HTTP/2 content-length does not match received payload".to_owned(),
                    ));
                }
                self.reset_wire(id, h2_error_code::PROTOCOL_ERROR, Some(started))?;
                self.reset_stream(index);
                return Ok(());
            }
            self.streams[index].remote_closed = true;
            // Publish only after the whole field section and final body length
            // pass validation, and before the consumer can observe body EOF.
            if let Some(target) = self.streams[index].trailer_target.take()
                && !trailers.is_empty()
            {
                let _ = target.set(trailers);
            }
            if let Some(incoming) = &self.streams[index].incoming {
                incoming.complete();
            } else {
                self.start_request(index);
            }
            return Ok(());
        }
        if let Some(index) = self.peer.refused.iter().position(|&stream| stream == id) {
            let (ends, _) = self.peer.headers(frame)?;
            // A locally reset stream may still have fields in flight. They
            // affect HPACK, but their message semantics cannot reopen it or
            // turn an already isolated refusal into a connection failure.
            if ends {
                self.peer.refused.remove(index);
            }
            return Ok(());
        }
        self.peer.open(id)?;
        // Decode even refused field sections at their original wire position.
        let (end_stream, fields) = self.peer.headers(frame)?;
        if refused_at_start
            || self.peer.draining
            || self.streams.len() >= self.peer.config.http2_max_concurrent_streams as usize
            || (self.peer.config.max_requests_per_connection != 0
                && self.admitted >= self.peer.config.max_requests_per_connection)
        {
            self.reset_wire(id, h2_error_code::REFUSED_STREAM, Some(started))?;
            return Ok(());
        }
        let Ok(head_bytes) = h2_request_head_size(&fields, &self.peer.config.parse_limits) else {
            // Limits are message policy, not a compression failure. Decode the
            // entire section before refusing so dynamic entries after an
            // oversized field remain usable by independent sibling streams.
            self.reset_wire(id, h2_error_code::ENHANCE_YOUR_CALM, Some(started))?;
            return Ok(());
        };
        let Ok(mut head) = request_from_h2_headers(fields) else {
            self.reset_wire(id, h2_error_code::PROTOCOL_ERROR, Some(started))?;
            return Ok(());
        };
        head.request.insert_extension(self.remote_addr);
        let body_limit = self
            .body_limit
            .min(self.peer.config.parse_limits.max_request_size - head_bytes);
        let rejection = if head
            .content_length
            .is_some_and(|length| length > body_limit)
        {
            Some(ExpectHandler::payload_too_large(format!(
                "request body exceeds maximum {}",
                body_limit
            )))
        } else {
            if check_h2_body_length(head.content_length, 0, body_limit, end_stream).is_err() {
                self.reset_wire(id, h2_error_code::PROTOCOL_ERROR, Some(started))?;
                return Ok(());
            }
            None
        };
        let (rejection, expects_continue) = match rejection {
            Some(response) => (Some(response), false),
            None => match h2_head_expectation(&mut head.request, self.peer.config) {
                Ok(expects) => (None, expects),
                Err(response) => (Some(response), false),
            },
        };
        let method = head.request.method();
        let streaming = rejection.is_none()
            && !end_stream
            && self.peer.config.body_streaming_threshold != usize::MAX
            && head
                .content_length
                .is_none_or(|length| length > self.peer.config.body_streaming_threshold);
        let trailer_target =
            (!end_stream && rejection.is_none()).then(|| head.request.prepare_trailers());
        let incoming = if streaming {
            let (owner, body) = H2IncomingBodyOwner::new(head.content_length);
            head.request.set_body(body);
            Some(owner)
        } else {
            None
        };
        let work = match rejection {
            Some(response) => H2StreamWork::Responding {
                request: head.request,
                output: H2ResponseOutput::new(WireResponse::new(method, response)),
            },
            None => H2StreamWork::Receiving {
                request: head.request,
                body: Vec::new(),
            },
        };
        let receiving = matches!(work, H2StreamWork::Receiving { .. });
        self.streams.push(H2ActiveStream {
            id,
            method,
            ctx: None,
            work: Some(work),
            send_window: i64::from(self.peer.flow_control.peer_initial_window_size()),
            receive_window: i64::from(http2::DEFAULT_INITIAL_WINDOW_SIZE),
            received_since_update: 0,
            incoming,
            trailer_target,
            content_length: head.content_length,
            head_bytes,
            body_limit,
            received_bytes: 0,
            body_bytes: 0,
            read_started: started,
            validate_completed_body: !end_stream && !streaming,
            remote_closed: end_stream,
            continue_pending: expects_continue && !end_stream,
            wire_pending: false,
            flow_blocked_at: None,
            reset: false,
        });
        self.admitted += 1;
        self.last_admitted = id;
        if receiving && (end_stream || streaming) {
            self.start_request(self.streams.len() - 1);
        }
        Ok(())
    }

    fn receive(
        &mut self,
        frame: http2::Frame,
        started: u64,
        refused_at_start: bool,
        received_at: Time,
    ) -> Result<(), ServerError> {
        // Arrival deadlines win over a simultaneously ready END_STREAM. Once
        // a valid body has arrived, remote_closed stops this deadline even if
        // its consumer has not taken the queued chunks yet.
        self.expire_uploads(received_at)?;
        let id = frame.header.stream_id;
        match frame.header.frame_type() {
            http2::FrameType::Headers => self.receive_headers(&frame, started, refused_at_start),
            http2::FrameType::Data => {
                if id == 0 {
                    return Err(http2::Http2Error::Protocol("DATA must not be on stream 0").into());
                }
                let (data, end_stream) = extract_data_payload(frame.header.flags, &frame.payload)?;
                if !self.receive_data_credit(id, frame.header.length, Some(started))? {
                    return Ok(());
                }
                let Some(index) = self.streams.iter().position(|stream| stream.id == id) else {
                    if id > self.peer.highest_opened {
                        return Err(http2::Http2Error::Protocol("DATA on an idle stream").into());
                    }
                    // DATA already in flight after a reset still consumes
                    // connection credit, but cannot allocate a request body.
                    if !self.peer.refused.contains(&id) {
                        self.reset_wire(id, h2_error_code::STREAM_CLOSED, Some(started))?;
                    }
                    return Ok(());
                };
                if self.streams[index].reset {
                    return Ok(());
                }
                let streaming = self.streams[index].incoming.is_some();
                if self.streams[index].remote_closed
                    || (!streaming
                        && !matches!(
                            self.streams[index].work,
                            Some(H2StreamWork::Receiving { .. })
                        ))
                {
                    // A head rejected before its upload completes never enters
                    // the application, even if DATA races the final response.
                    if !self.streams[index].remote_closed && self.streams[index].ctx.is_none() {
                        self.streams[index].remote_closed = end_stream;
                        return Ok(());
                    }
                    self.reset_wire(id, h2_error_code::STREAM_CLOSED, Some(started))?;
                    self.reset_stream(index);
                    return Ok(());
                }
                let received = self.streams[index].received_bytes.checked_add(data.len());
                let body_limit = self.streams[index].body_limit;
                if received.is_none_or(|length| length > body_limit) {
                    if let Some(incoming) = &self.streams[index].incoming {
                        incoming.fail(RequestBodyStreamError::TooLarge {
                            received: received.unwrap_or(usize::MAX),
                            max: body_limit,
                        });
                    }
                    self.reset_wire(id, h2_error_code::PROTOCOL_ERROR, Some(started))?;
                    self.reset_stream(index);
                    return Ok(());
                }
                let received = received.expect("checked request body length");
                if check_h2_body_length(
                    self.streams[index].content_length,
                    received,
                    body_limit,
                    end_stream,
                )
                .is_err()
                {
                    if let Some(incoming) = &self.streams[index].incoming {
                        incoming.fail(RequestBodyStreamError::InvalidFraming(
                            "HTTP/2 content-length does not match received payload".to_owned(),
                        ));
                    }
                    self.reset_wire(id, h2_error_code::PROTOCOL_ERROR, Some(started))?;
                    self.reset_stream(index);
                    return Ok(());
                }
                let next_total = self.buffered_request_bytes.checked_add(data.len());
                if next_total
                    .is_none_or(|total| total > self.peer.config.http2_max_buffered_request_bytes)
                {
                    // REFUSED_STREAM promises the peer can replay even a POST.
                    // A streamed handler or a custom head validator may already
                    // have performed application work before these bytes arrived.
                    let code = if self.streams[index].ctx.is_some()
                        || !self.peer.config.pre_body_validators.is_empty()
                    {
                        h2_error_code::CANCEL
                    } else {
                        h2_error_code::REFUSED_STREAM
                    };
                    self.reset_wire(id, code, Some(started))?;
                    self.reset_stream(index);
                    return Ok(());
                }
                if let Some(incoming) = &self.streams[index].incoming {
                    incoming.push(data);
                } else if let Some(H2StreamWork::Receiving { body, .. }) =
                    &mut self.streams[index].work
                {
                    body.extend_from_slice(data);
                }
                self.buffered_request_bytes = next_total.expect("checked request byte budget");
                self.streams[index].body_bytes += data.len();
                self.streams[index].received_bytes = received;
                if end_stream {
                    self.streams[index].remote_closed = true;
                    if let Some(incoming) = &self.streams[index].incoming {
                        incoming.complete();
                    } else {
                        self.start_request(index);
                    }
                }
                if streaming {
                    // The pad-length byte and padding never enter Body::Stream.
                    // Recycle them without requiring application consumption.
                    self.release_stream_credit(
                        index,
                        frame.header.length - data.len() as u32,
                        Some(started),
                    )?;
                }
                Ok(())
            }
            http2::FrameType::Settings => {
                if !validate_settings_frame(id, frame.header.flags, &frame.payload)? {
                    // Apply every INITIAL_WINDOW_SIZE occurrence in order,
                    // including its delta to every admitted stream.
                    if !frame.payload.len().is_multiple_of(6) {
                        return Err(http2::Http2Error::Protocol(
                            "SETTINGS length must be a multiple of 6",
                        )
                        .into());
                    }
                    for setting in frame.payload.as_chunks::<6>().0 {
                        let previous = self.peer.flow_control.peer_initial_window_size();
                        apply_peer_settings(
                            &mut self.peer.flow_control,
                            None,
                            &mut self.peer_max_frame_size,
                            setting,
                        )?;
                        let delta = i64::from(self.peer.flow_control.peer_initial_window_size())
                            - i64::from(previous);
                        if delta != 0 {
                            for stream in &mut self.streams {
                                if stream.reset
                                    || matches!(stream.work, Some(H2StreamWork::Finalizing(_)))
                                {
                                    continue;
                                }
                                let next = stream.send_window + delta;
                                if next > MAX_FLOW_CONTROL_WINDOW {
                                    return Err(http2::Http2Error::Protocol(
                                        "SETTINGS causes stream send-window overflow",
                                    )
                                    .into());
                                }
                                stream.send_window = next;
                            }
                        }
                    }
                    self.peer.queue_control(
                        http2::FrameType::Settings,
                        1,
                        0,
                        &[],
                        Some(started),
                    )?;
                }
                Ok(())
            }
            http2::FrameType::WindowUpdate => {
                if frame.payload.len() != 4 {
                    return Err(http2::Http2Error::Protocol(
                        "WINDOW_UPDATE payload must be 4 bytes",
                    )
                    .into());
                }
                if id != 0 && id > self.peer.highest_opened {
                    return Err(
                        http2::Http2Error::Protocol("WINDOW_UPDATE on an idle stream").into(),
                    );
                }
                let increment = u32::from_be_bytes(
                    frame.payload[..4]
                        .try_into()
                        .expect("validated window update"),
                ) & 0x7fff_ffff;
                if increment == 0 {
                    if id == 0 {
                        return Err(http2::Http2Error::Protocol(
                            "connection WINDOW_UPDATE increment must be nonzero",
                        )
                        .into());
                    }
                    self.reset_wire(id, h2_error_code::PROTOCOL_ERROR, Some(started))?;
                    if let Some(index) = self.streams.iter().position(|stream| stream.id == id) {
                        self.reset_stream(index);
                    }
                    return Ok(());
                }
                if id == 0 {
                    apply_send_conn_window_update(&mut self.peer.flow_control, increment)?;
                } else if let Some(index) = self.streams.iter().position(|stream| stream.id == id) {
                    if self.streams[index].reset
                        || matches!(self.streams[index].work, Some(H2StreamWork::Finalizing(_)))
                    {
                        return Ok(());
                    }
                    let next = self.streams[index].send_window + i64::from(increment);
                    if next > MAX_FLOW_CONTROL_WINDOW {
                        self.reset_wire(id, h2_error_code::FLOW_CONTROL_ERROR, Some(started))?;
                        self.reset_stream(index);
                        return Ok(());
                    }
                    self.streams[index].send_window = next;
                }
                Ok(())
            }
            http2::FrameType::RstStream => {
                validate_rst_stream_payload(id, &frame.payload)?;
                if id > self.peer.highest_opened {
                    return Err(http2::Http2Error::Protocol("RST_STREAM on an idle stream").into());
                }
                if let Some(index) = self.streams.iter().position(|stream| stream.id == id) {
                    self.remember_closed(id);
                    self.reset_stream(index);
                }
                Ok(())
            }
            http2::FrameType::Ping => {
                if id != 0 || frame.payload.len() != 8 {
                    return Err(http2::Http2Error::Protocol("invalid PING frame").into());
                }
                if frame.header.flags & 1 == 0 {
                    self.peer.queue_control(
                        http2::FrameType::Ping,
                        1,
                        0,
                        &frame.payload,
                        Some(started),
                    )?;
                }
                Ok(())
            }
            http2::FrameType::Goaway => {
                if !self.peer.receive_goaway(&frame)? {
                    return Err(
                        http2::Http2Error::Protocol("peer sent GOAWAY with an error").into(),
                    );
                }
                Ok(())
            }
            http2::FrameType::Priority => {
                validate_priority_payload(id, &frame.payload).map_err(Into::into)
            }
            http2::FrameType::Unknown => Ok(()),
            _ => Err(http2::Http2Error::Protocol("unexpected HTTP/2 frame").into()),
        }
    }

    fn poll_work(&mut self, task: &mut std::task::Context<'_>) -> Result<bool, ServerError> {
        enum Ready {
            Handler(std::thread::Result<(Request, Option<Response>)>),
            SourceError(StreamError),
            Finalized(Result<(), ServerError>),
            Chunk,
        }
        let mut progressed = false;
        let mut index = 0;
        while index < self.streams.len() {
            if matches!(
                self.streams[index].work,
                Some(H2StreamWork::Responding { .. })
            ) && self.streams[index]
                .flow_blocked_at
                .and_then(|progress| {
                    response_write_deadline(progress, self.peer.config.response_write_timeout)
                })
                .is_some_and(|deadline| current_time() >= deadline)
            {
                // Reset controls may await queue capacity. Do not poll an
                // expired producer or observe its EOF while its reset waits.
                index += 1;
                continue;
            }
            let wire_pending = self.streams[index].wire_pending;
            let ready = match self.streams[index].work.as_mut() {
                Some(H2StreamWork::Handling { future, .. }) => match future.as_mut().poll(task) {
                    Poll::Ready(result) => Some(Ready::Handler(result)),
                    Poll::Pending => None,
                },
                Some(H2StreamWork::Responding { output, .. })
                    if !wire_pending
                        && output.headers.is_none()
                        && output.chunk.is_none()
                        && !output.eof =>
                {
                    match output.poll_chunk(task) {
                        Poll::Ready(Ok(())) => Some(Ready::Chunk),
                        Poll::Ready(Err(error)) => Some(Ready::SourceError(error)),
                        Poll::Pending => None,
                    }
                }
                Some(H2StreamWork::Finalizing(future)) => match future.as_mut().poll(task) {
                    Poll::Ready(result) => Some(Ready::Finalized(result)),
                    Poll::Pending => None,
                },
                _ => None,
            };
            let Some(ready) = ready else {
                index += 1;
                continue;
            };
            progressed = true;
            match ready {
                Ready::Handler(result) => {
                    let old = self.streams[index].work.take();
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(old)));
                    match result {
                        Ok((request, response)) => {
                            let cancelled = self.streams[index].reset || response.is_none();
                            self.streams[index].work = Some(H2StreamWork::Responding {
                                request,
                                output: H2ResponseOutput::new(WireResponse::new(
                                    self.streams[index].method,
                                    response.unwrap_or_else(Response::ok),
                                )),
                            });
                            if cancelled {
                                self.finalize(index, ResponseDelivery::PeerReset);
                            }
                        }
                        Err(payload) => {
                            let ctx = self.streams[index].ctx.clone().expect("handler context");
                            ctx.trace(&format!(
                                "HTTP/2 handler panicked: {}",
                                panic_payload_message(payload.as_ref())
                            ));
                            self.finish_input(index);
                            self.streams[index].work = Some(self.context_finalizer(ctx));
                            self.reset_wire(
                                self.streams[index].id,
                                h2_error_code::INTERNAL_ERROR,
                                None,
                            )?;
                        }
                    }
                }
                Ready::SourceError(error) => {
                    let code = if matches!(error, StreamError::Cancelled) {
                        h2_error_code::CANCEL
                    } else {
                        h2_error_code::INTERNAL_ERROR
                    };
                    self.reset_wire(self.streams[index].id, code, None)?;
                    self.finalize(index, ResponseDelivery::SourceFailed(error));
                }
                Ready::Finalized(result) => {
                    self.remove_stream(index);
                    result?;
                    continue;
                }
                Ready::Chunk => {}
            }
            index += 1;
        }
        Ok(progressed)
    }

    fn finish_write(&mut self) -> Result<(), ServerError> {
        let Some((owner, bytes)) = self.pending_output.take() else {
            return Ok(());
        };
        self.peer.record_bytes_out(bytes);
        self.peer.pending_control_started = None;
        self.write_progress_at = None;
        match owner {
            H2WriteOwner::Control => {}
            H2WriteOwner::WindowUpdate {
                stream: 0,
                increment,
            } => {
                self.receive_window += i64::from(increment);
            }
            H2WriteOwner::WindowUpdate { stream, increment } => {
                if let Some(active) = self.streams.iter_mut().find(|active| active.id == stream) {
                    active.receive_window += i64::from(increment);
                }
            }
            H2WriteOwner::Continue(id) => {
                if let Some(stream) = self.streams.iter_mut().find(|stream| stream.id == id) {
                    stream.wire_pending = false;
                }
            }
            H2WriteOwner::Response { stream: id, ends } => {
                if let Some(index) = self.streams.iter().position(|stream| stream.id == id) {
                    self.streams[index].wire_pending = false;
                    self.streams[index].flow_blocked_at = None;
                    if ends && !self.streams[index].reset {
                        if !self.streams[index].remote_closed {
                            // RFC 9113 §8.1: the response is complete. Ask the
                            // client to stop its upload without invalidating
                            // the response it just received.
                            self.reset_wire(id, h2_error_code::NO_ERROR, None)?;
                        }
                        self.finalize(index, ResponseDelivery::Complete);
                    }
                }
            }
        }
        Ok(())
    }

    fn queue_output(&mut self) -> Result<bool, ServerError> {
        let Some(framed) = self.framed.as_mut() else {
            return Ok(false);
        };
        if self.pending_output.is_some() {
            return Ok(false);
        }
        // Admission is closed as soon as draining begins. Announce its
        // immutable cutoff at the next frame boundary, even when an admitted
        // stream is awaiting upload data, a handler, or response window credit.
        if self.peer.draining && !self.goaway_queued {
            let payload = goaway_payload(self.last_admitted, h2_error_code::NO_ERROR);
            framed.queue_frame(http2::FrameType::Goaway, 0, 0, &payload)?;
            self.pending_output = Some((H2WriteOwner::Control, framed.pending_write_len()));
            self.write_progress_at = Some(current_time());
            self.goaway_queued = true;
            return Ok(true);
        }
        if let Some(reply) = self.peer.controls.pop_front() {
            framed.queue_frame(
                reply.frame_type,
                reply.flags,
                reply.stream_id,
                &reply.payload[..reply.payload_len],
            )?;
            let owner = if reply.frame_type == http2::FrameType::WindowUpdate {
                H2WriteOwner::WindowUpdate {
                    stream: reply.stream_id,
                    increment: u32::from_be_bytes(
                        reply.payload[..4].try_into().expect("window reply"),
                    ),
                }
            } else {
                H2WriteOwner::Control
            };
            self.peer.pending_control_started = reply.started;
            self.pending_output = Some((owner, framed.pending_write_len()));
            self.write_progress_at = Some(current_time());
            return Ok(true);
        }
        let count = self.streams.len();
        for step in 0..count {
            let index = (self.next_output + step) % count;
            let stream = &mut self.streams[index];
            if stream.reset
                || stream.wire_pending
                || stream
                    .flow_blocked_at
                    .and_then(|progress| {
                        response_write_deadline(progress, self.peer.config.response_write_timeout)
                    })
                    .is_some_and(|deadline| current_time() >= deadline)
            {
                continue;
            }
            let owner = if stream.continue_pending {
                framed.queue_header_block(stream.id, false, b"\x08\x03100")?;
                stream.continue_pending = false;
                H2WriteOwner::Continue(stream.id)
            } else if let Some(H2StreamWork::Responding { output, .. }) = &mut stream.work {
                if let Some(headers) = output.headers.take() {
                    let ends = output.ends_at_headers();
                    framed.queue_header_block(stream.id, ends, &headers)?;
                    H2WriteOwner::Response {
                        stream: stream.id,
                        ends,
                    }
                } else if let Some(chunk) = &output.chunk {
                    let allowed = (chunk.len() - output.offset)
                        .min(usize::try_from(stream.send_window.max(0)).unwrap_or(0))
                        .min(
                            usize::try_from(self.peer.flow_control.send_conn_window().max(0))
                                .unwrap_or(0),
                        )
                        .min(self.peer_max_frame_size as usize)
                        // A large peer MAX_FRAME_SIZE must not turn one stream
                        // into an unbounded connection write or starve siblings.
                        .min(H2_RECV_FRAME_SIZE as usize);
                    if allowed == 0 {
                        continue;
                    }
                    let end = output.offset + allowed;
                    let ends = output.eof && end == chunk.len();
                    framed.queue_frame(
                        http2::FrameType::Data,
                        u8::from(ends),
                        stream.id,
                        &chunk[output.offset..end],
                    )?;
                    output.offset = end;
                    if end == chunk.len() {
                        output.chunk = None;
                        output.offset = 0;
                    }
                    stream.send_window -= allowed as i64;
                    self.peer
                        .flow_control
                        .consume_send_conn_window(allowed as u32);
                    H2WriteOwner::Response {
                        stream: stream.id,
                        ends,
                    }
                } else if output.eof {
                    framed.queue_frame(http2::FrameType::Data, 1, stream.id, &[])?;
                    H2WriteOwner::Response {
                        stream: stream.id,
                        ends: true,
                    }
                } else {
                    continue;
                }
            } else {
                continue;
            };
            stream.wire_pending = true;
            self.pending_output = Some((owner, framed.pending_write_len()));
            // Selection after WINDOW_UPDATE is not transport progress.
            // Preserve a credit-stall clock until bytes are written; an
            // entirely unwritten DATA frame can still expire locally.
            self.write_progress_at = Some(current_time());
            self.next_output = (index + 1) % count;
            return Ok(true);
        }
        Ok(false)
    }

    fn upload_deadline(&self, stream: &H2ActiveStream<'_, F>) -> Option<Time> {
        (!self.peer.config.request_read_timeout.is_zero())
            .then(|| Time::from_nanos(stream.read_started) + self.peer.config.request_read_timeout)
    }

    fn write_deadline(&self) -> Option<Time> {
        self.write_progress_at.and_then(|progress| {
            response_write_deadline(progress, self.peer.config.response_write_timeout)
        })
    }

    /// Only ready nonempty DATA waiting on peer credit has a stream timer.
    /// A pending SSE producer has no output to time out.
    fn refresh_flow_stalls(&mut self, now: Time) {
        let disabled = self.peer.config.response_write_timeout.is_zero();
        let connection_blocked = self.peer.flow_control.send_conn_window() <= 0;
        for stream in &mut self.streams {
            if disabled || stream.reset {
                stream.flow_blocked_at = None;
                continue;
            }
            let Some(H2StreamWork::Responding { output, .. }) = &stream.work else {
                stream.flow_blocked_at = None;
                continue;
            };
            if stream.wire_pending {
                continue;
            }
            if output.headers.is_none()
                && output
                    .chunk
                    .as_ref()
                    .is_some_and(|chunk| output.offset < chunk.len())
                && (connection_blocked || stream.send_window <= 0)
            {
                stream.flow_blocked_at.get_or_insert(now);
            }
            // Credit and frame selection do not clear an existing clock.
            // A discarded, expired frame may still be waiting for reset
            // capacity, with no remaining chunk and even an observed EOF.
        }
    }

    fn expire_response_output(&mut self, now: Time) -> Result<bool, ServerError> {
        if self
            .write_deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            // A stalled frame cannot be overtaken by resets or new responses.
            return Err(response_write_timeout_error().into());
        }
        let interval = self.peer.config.response_write_timeout;
        let expired: Vec<_> = self
            .streams
            .iter()
            .enumerate()
            .filter_map(|(index, stream)| {
                (!stream.reset
                    && stream
                        .flow_blocked_at
                        .and_then(|progress| response_write_deadline(progress, interval))
                        .is_some_and(|deadline| now >= deadline))
                .then_some(index)
            })
            .collect();
        if expired.is_empty() {
            return Ok(false);
        }
        let streams = &self.streams;
        self.peer.controls.retain(|reply| {
            reply.frame_type != http2::FrameType::WindowUpdate
                || !expired
                    .iter()
                    .any(|&index| streams[index].id == reply.stream_id)
        });
        let mut progressed = false;
        for index in expired.into_iter().rev() {
            let id = self.streams[index].id;
            if let Some((H2WriteOwner::Response { stream, .. }, bytes)) = self.pending_output
                && stream == id
            {
                let framed = self.framed.as_mut().expect("live H2 socket");
                if !framed.discard_unwritten_frame() {
                    return Err(response_write_timeout_error().into());
                }
                // Only DATA retains a credit-stall clock after selection.
                // Restore reserved flow credit for its entirely unsent bytes.
                let payload = bytes - http2::FrameHeader::LEN;
                apply_send_conn_window_update(&mut self.peer.flow_control, payload as u32)?;
                self.streams[index].send_window += payload as i64;
                self.streams[index].wire_pending = false;
                self.pending_output = None;
                self.write_progress_at = None;
                progressed = true;
            }
            // Expired cohorts drain through the bounded control queue, with
            // headroom for peer replies. Deferred streams retain their clocks
            // and cannot poll producers or select any further response output.
            if self.peer.controls.len() >= MAX_PENDING_H2_CONTROLS - H2_PEER_REPLY_HEADROOM {
                continue;
            }
            self.reset_wire(id, h2_error_code::CANCEL, None)?;
            self.reset_stream(index);
            progressed = true;
        }
        Ok(progressed)
    }

    fn io_deadline(&self) -> Option<Time> {
        let started = self.peer.pending_io_started()?;
        let config = self.peer.config;
        let limit = match (
            config.request_read_timeout.is_zero(),
            config.keep_alive_timeout.is_zero(),
        ) {
            (true, true) => return None,
            (true, false) => config.keep_alive_timeout,
            (false, true) => config.request_read_timeout,
            (false, false) => config.request_read_timeout.min(config.keep_alive_timeout),
        };
        Some(Time::from_nanos(started) + limit)
    }

    fn next_deadline(&self) -> Option<Time> {
        if self.aborting {
            return self.cleanup_deadline;
        }
        let upload = self
            .streams
            .iter()
            .filter_map(|stream| {
                (!stream.remote_closed
                    && !stream.reset
                    && (stream.incoming.is_some()
                        || matches!(stream.work, Some(H2StreamWork::Receiving { .. }))))
                .then(|| self.upload_deadline(stream))
                .flatten()
            })
            .min();
        let idle = (self.streams.is_empty()
            && self.peer.response_read_started.is_none()
            && !self.peer.config.keep_alive_timeout.is_zero())
        .then(|| self.last_activity + self.peer.config.keep_alive_timeout);
        // A full control queue already has socket work to drive it forward.
        // Preserve deferred expiry timestamps without repeatedly self-waking
        // at a deadline whose reset cannot yet fit into that queue.
        let reset_capacity =
            self.peer.controls.len() < MAX_PENDING_H2_CONTROLS - H2_PEER_REPLY_HEADROOM;
        let flow = self
            .streams
            .iter()
            .filter_map(|stream| {
                let selected = matches!(self.pending_output,
                Some((H2WriteOwner::Response { stream: id, .. }, _)) if id == stream.id);
                // Unwritten selected DATA can be discarded even before its reset
                // fits. Do not replace that stream's deadline with the newer
                // socket deadline merely because a control backlog developed.
                (!stream.reset && (reset_capacity || selected))
                    .then_some(stream.flow_blocked_at)
                    .flatten()
                    .and_then(|progress| {
                        response_write_deadline(progress, self.peer.config.response_write_timeout)
                    })
            })
            .min();
        upload
            .into_iter()
            .chain(self.io_deadline())
            .chain(self.write_deadline())
            .chain(flow)
            .chain(idle)
            .min()
    }

    fn poll_timer(&mut self, task: &mut std::task::Context<'_>) {
        let deadline = self.next_deadline();
        if deadline != self.timer_deadline {
            self.timer_deadline = deadline;
            self.timer = deadline.map(|deadline| {
                Box::pin(async move {
                    let _ = timeout_at(deadline, std::future::pending::<()>()).await;
                }) as Pin<Box<dyn Future<Output = ()> + Send>>
            });
        }
        if let Some(timer) = &mut self.timer
            && timer.as_mut().poll(task).is_ready()
        {
            self.timer = None;
            self.timer_deadline = None;
            task.waker().wake_by_ref();
        }
    }

    fn expire_uploads(&mut self, now: Time) -> Result<bool, ServerError> {
        let expired: Vec<_> = self
            .streams
            .iter()
            .enumerate()
            .filter_map(|(index, stream)| {
                (!stream.remote_closed
                    && !stream.reset
                    && (stream.incoming.is_some()
                        || matches!(stream.work, Some(H2StreamWork::Receiving { .. })))
                    && self
                        .upload_deadline(stream)
                        .is_some_and(|deadline| now >= deadline))
                .then_some(index)
            })
            .collect();
        if expired.is_empty() {
            return Ok(false);
        }
        // Queued (not partially written) credit for an expiring stream is
        // obsolete. Reclaim those control slots before queuing the cohort's
        // resets, so our own credit scheduling cannot crowd out cancellation.
        let streams = &self.streams;
        self.peer.controls.retain(|reply| {
            reply.frame_type != http2::FrameType::WindowUpdate
                || !expired
                    .iter()
                    .any(|&index| streams[index].id == reply.stream_id)
        });
        for index in expired.into_iter().rev() {
            let id = self.streams[index].id;
            self.reset_wire(id, h2_error_code::CANCEL, None)?;
            self.reset_stream(index);
        }
        Ok(true)
    }

    fn poll(&mut self, task: &mut std::task::Context<'_>) -> Poll<Result<(), ServerError>> {
        // Bound each turn even when socket I/O and application work are all
        // immediately ready. Every turn services input and every child once.
        for _ in 0..32 {
            if self.state.is_some_and(ConnectionState::is_aborting) {
                self.abort(None);
            }
            if self.aborting {
                if let Err(error) = self.poll_work(task) {
                    self.terminal_error.get_or_insert(error);
                }
                if self.streams.is_empty()
                    || self
                        .cleanup_deadline
                        .is_some_and(|deadline| current_time() >= deadline)
                {
                    return Poll::Ready(self.terminal_error.take().map_or(Ok(()), Err));
                }
                self.poll_timer(task);
                return Poll::Pending;
            }
            if !self.peer.draining {
                let cancelled = self.cancel.as_mut().poll(task).is_ready();
                let draining = self
                    .drain
                    .as_mut()
                    .is_some_and(|wait| wait.as_mut().poll(task).is_ready());
                self.peer.draining |= cancelled || draining;
            }
            let step = self.poll_step(task);
            match step {
                Ok(done) if done => return Poll::Ready(Ok(())),
                Ok(_) => {
                    self.poll_timer(task);
                    return Poll::Pending;
                }
                Err(error) => self.abort(Some(error)),
            }
        }
        task.waker().wake_by_ref();
        Poll::Pending
    }

    fn poll_step(&mut self, task: &mut std::task::Context<'_>) -> Result<bool, ServerError> {
        // Consumption may happen in a response producer or another owned
        // child. Reclaim before admitting the next frame so already-released
        // memory cannot cause a spurious aggregate-cap refusal.
        let mut progressed = self.expire_uploads(current_time())?;
        progressed |= self.expire_response_output(current_time())?;
        progressed |= self.reclaim_input(task)?;
        if self.pending_output.is_some() {
            let framed = self.framed.as_mut().expect("live H2 socket");
            let before = framed.pending_write_remaining();
            let result = framed.poll_flush_frame(task);
            if framed.pending_write_remaining() < before {
                self.write_progress_at = Some(current_time());
                if let Some((H2WriteOwner::Response { stream: id, .. }, _)) = self.pending_output
                    && let Some(stream) = self.streams.iter_mut().find(|stream| stream.id == id)
                {
                    stream.flow_blocked_at = None;
                }
            }
            match result {
                Poll::Ready(result) => {
                    result?;
                    self.finish_write()?;
                    progressed = true;
                }
                Poll::Pending => {}
            }
        }
        let framed = self.framed.as_mut().expect("live H2 socket");
        let incoming = framed.poll_read_frame(task, H2_RECV_FRAME_SIZE);
        if self.peer.response_read_started.is_none() && framed.has_buffered_read() {
            self.peer.response_read_started = Some(current_time().as_nanos());
        }
        if let Poll::Ready(result) = incoming {
            let frame = result?;
            self.last_activity = current_time();
            let started = *self
                .peer
                .response_read_started
                .get_or_insert(self.last_activity.as_nanos());
            if self
                .io_deadline()
                .is_some_and(|deadline| self.last_activity >= deadline)
            {
                return Err(h2_receive_timeout(true));
            }
            self.peer.record_frame(&frame);
            if frame.header.frame_type() == http2::FrameType::Headers
                && self.peer.partial_headers.is_none()
            {
                self.refuse_header = !self
                    .streams
                    .iter()
                    .any(|stream| stream.id == frame.header.stream_id)
                    && (self.peer.draining
                        || self.streams.len()
                            >= self.peer.config.http2_max_concurrent_streams as usize
                        || (self.peer.config.max_requests_per_connection != 0
                            && self.admitted >= self.peer.config.max_requests_per_connection));
            }
            if let Some((frame, _)) = self.peer.assemble(frame, None)? {
                self.peer.response_read_started = None;
                let refused_at_start = std::mem::take(&mut self.refuse_header);
                self.receive(frame, started, refused_at_start, self.last_activity)?;
            }
            progressed = true;
        }
        let now = current_time();
        if self.io_deadline().is_some_and(|deadline| now >= deadline) {
            return Err(h2_receive_timeout(true));
        }
        progressed |= self.expire_uploads(now)?;
        progressed |= self.expire_response_output(now)?;
        // A complete peer reset wins over simultaneously ready handler/body
        // output, while input and blocked writes cannot starve application work.
        progressed |= self.poll_work(task)?;
        self.refresh_flow_stalls(current_time());
        progressed |= self.reclaim_input(task)?;
        if self.peer.config.max_requests_per_connection != 0
            && self.admitted >= self.peer.config.max_requests_per_connection
        {
            self.peer.draining = true;
        }
        progressed |= self.queue_output()?;
        if self.peer.draining
            && self.streams.is_empty()
            && self.goaway_queued
            && self.pending_output.is_none()
            && self.peer.controls.is_empty()
        {
            return Ok(true);
        }
        if self.streams.is_empty()
            && self.peer.response_read_started.is_none()
            && !self.peer.config.keep_alive_timeout.is_zero()
            && now >= self.last_activity + self.peer.config.keep_alive_timeout
        {
            return Err(ServerError::KeepAliveTimeout);
        }
        if progressed {
            task.waker().wake_by_ref();
        }
        Ok(false)
    }
}

struct H2ConnectionConfig<'a> {
    config: &'a ServerConfig,
    preface_started: Option<u64>,
    state: Option<&'a ConnectionState>,
    server: Option<&'a TcpServer>,
    body_limit: usize,
    handler_timeout_ms: Option<u64>,
    overrides: Arc<fastapi_core::DependencyOverrides>,
}

async fn multiplex_http2<'a, D, F>(
    cx: &'a Cx,
    counter: &'a AtomicU64,
    stream: TcpStream,
    options: H2ConnectionConfig<'a>,
    dispatch: D,
) -> Result<(), ServerError>
where
    D: Fn(RequestContext, Request, ShutdownReceiver, Time) -> F,
    F: Future<Output = (Request, Option<Response>)> + 'a,
{
    let H2ConnectionConfig {
        config,
        preface_started,
        state,
        server,
        body_limit,
        handler_timeout_ms,
        overrides,
    } = options;
    if config.http2_max_concurrent_streams == 0 {
        return Err(ServerError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HTTP/2 concurrency must be nonzero",
        )));
    }
    let remote_addr = RemoteAddr(stream.peer_addr()?.ip());
    let mut framed = http2::FramedH2::new(stream, Vec::new());
    let mut peer = H2PeerStreams::new(config, server);
    let mut peer_max_frame_size = H2_RECV_FRAME_SIZE;
    let mut started = preface_started;
    let first = read_h2_frame(&mut framed, H2_RECV_FRAME_SIZE, config, &mut started).await?;
    peer.record_frame(&first);
    if first.header.frame_type() != http2::FrameType::Settings
        || first.header.stream_id != 0
        || first.header.flags & 1 != 0
    {
        return Err(http2::Http2Error::Protocol("expected client SETTINGS after preface").into());
    }
    apply_peer_settings(
        &mut peer.flow_control,
        None,
        &mut peer_max_frame_size,
        &first.payload,
    )?;
    let mut settings = [0; 6];
    settings[..2].copy_from_slice(&SETTINGS_MAX_CONCURRENT_STREAMS.to_be_bytes());
    settings[2..].copy_from_slice(&config.http2_max_concurrent_streams.to_be_bytes());
    // Initial SETTINGS use the same progress deadline as subsequent output.
    peer.queue_control(http2::FrameType::Settings, 0, 0, &settings, started)?;
    peer.queue_control(http2::FrameType::Settings, 1, 0, &[], started)?;
    let drain = server
        .map(|server| Arc::clone(&server.draining))
        .or_else(|| state.map(|state| Arc::clone(&state.draining)))
        .map(|controller| {
            let mut receiver = controller.subscribe();
            Box::pin(async move {
                receiver.wait().await;
            }) as Pin<Box<dyn Future<Output = ()> + Send>>
        });
    let mut connection = H2Multiplexer {
        cx,
        counter,
        state,
        framed: Some(framed),
        remote_addr,
        peer,
        streams: Vec::new(),
        dispatch,
        body_limit,
        handler_timeout_ms,
        overrides,
        peer_max_frame_size,
        receive_window: i64::from(http2::DEFAULT_INITIAL_WINDOW_SIZE),
        buffered_request_bytes: 0,
        admitted: 0,
        last_admitted: 0,
        next_input: 0,
        next_output: 0,
        pending_output: None,
        write_progress_at: None,
        last_activity: current_time(),
        timer_deadline: None,
        timer: None,
        drain,
        cancel: Box::pin(cx.cancelled()),
        aborting: false,
        cleanup_deadline: None,
        terminal_error: None,
        goaway_queued: false,
        refuse_header: false,
    };
    std::future::poll_fn(|task| connection.poll(task)).await
}

async fn process_connection_http2<H, Fut>(
    cx: &Cx,
    request_counter: &AtomicU64,
    stream: TcpStream,
    config: &ServerConfig,
    preface_started: Option<u64>,
    state: Option<&ConnectionState>,
    handler: H,
) -> Result<(), ServerError>
where
    H: Fn(RequestContext, &mut Request) -> Fut,
    Fut: Future<Output = Response>,
{
    let handler = &handler;
    multiplex_http2(
        cx,
        request_counter,
        stream,
        H2ConnectionConfig {
            config,
            preface_started,
            state,
            server: None,
            body_limit: config.parse_limits.max_request_size,
            handler_timeout_ms: None,
            overrides: Arc::new(fastapi_core::DependencyOverrides::new()),
        },
        move |ctx, request, mut cancelled, deadline| {
            let mut request = H2OwnedRequest(Some(request));
            async move {
                let response = {
                    let mut cancelled = std::pin::pin!(cancelled.wait());
                    until_stopped(
                        cancelled.as_mut(),
                        timeout_at(deadline, async {
                            let response = handler(ctx.clone(), request.as_mut()).await;
                            ctx.run_function_cleanups().await;
                            response
                        }),
                    )
                    .await
                    .map(|result| result.unwrap_or_else(|_| request_timeout_response()))
                };
                (request.take(), response)
            }
        },
    )
    .await
}

/// Poll the admitted stream's application work while continuing to service its
/// connection. Dropping this future on reset also drops the in-flight work.
/// Race application work against complete peer frames. Preserve a ready output
/// while finishing a selected control reply; a reset drops that output instead
/// of starting a response on the cancelled stream.
async fn h2_wait_for_work<F: Future>(
    framed: &mut http2::FramedH2,
    peer: &mut H2PeerStreams<'_>,
    stream_id: u32,
    peer_max_frame_size: &mut u32,
    work: F,
) -> Result<Option<F::Output>, ServerError> {
    enum Event<T> {
        Application(T),
        Peer(Result<(http2::Frame, Option<u64>), ServerError>, Option<T>),
    }
    let mut work = std::pin::pin!(work);
    loop {
        let event = {
            let mut incoming = std::pin::pin!(peer.response_frame(framed, stream_id));
            std::future::poll_fn(|cx| {
                let ready = match work.as_mut().poll(cx) {
                    Poll::Ready(value) => Some(value),
                    Poll::Pending => None,
                };
                // A complete reset already available on the connection wins
                // over simultaneously ready handler or body output.
                match incoming.as_mut().poll(cx) {
                    Poll::Ready(frame) => Poll::Ready(Event::Peer(frame, ready)),
                    Poll::Pending => match ready {
                        Some(value) => Poll::Ready(Event::Application(value)),
                        None => Poll::Pending,
                    },
                }
            })
            .await
        };
        let ((frame, started), mut ready) = match event {
            Event::Application(value) => return Ok(Some(value)),
            Event::Peer(result, ready) => (result?, ready),
        };
        let keep_stream = {
            let mut control = std::pin::pin!(handle_h2_active_frame(
                framed,
                peer,
                stream_id,
                peer_max_frame_size,
                &frame,
                started,
            ));
            std::future::poll_fn(|cx| {
                if let Poll::Ready(result) = control.as_mut().poll(cx) {
                    return Poll::Ready(result);
                }
                // A blocked ACK must not prevent application progress. Once
                // ready, hold the output without polling a completed future.
                if ready.is_none()
                    && let Poll::Ready(value) = work.as_mut().poll(cx)
                {
                    ready = Some(value);
                }
                Poll::Pending
            })
            .await?
        };
        if !keep_stream {
            return Ok(None);
        }
        if let Some(value) = ready {
            return Ok(Some(value));
        }
    }
}

async fn dispatch_h2_response(
    framed: &mut http2::FramedH2,
    peer: &mut H2PeerStreams<'_>,
    stream_id: u32,
    peer_max_frame_size: &mut u32,
    method: Method,
    ctx: &RequestContext,
    handler: impl Future<Output = Response>,
) -> Result<ResponseDelivery, ServerError> {
    let deadline = ctx
        .deadline()
        .expect("HTTP/2 request context must have a handler deadline");
    let Some(result) = h2_wait_for_work(
        framed,
        peer,
        stream_id,
        peer_max_frame_size,
        timeout_at(deadline, async {
            let response = handler.await;
            ctx.run_function_cleanups().await;
            response
        }),
    )
    .await?
    else {
        return Ok(ResponseDelivery::PeerReset);
    };
    let response = result.unwrap_or_else(|_| request_timeout_response());
    write_h2_response(
        framed,
        WireResponse::new(method, response),
        stream_id,
        peer_max_frame_size,
        peer,
    )
    .await
}

async fn write_h2_response(
    framed: &mut http2::FramedH2,
    response: WireResponse,
    stream_id: u32,
    peer_max_frame_size: &mut u32,
    peer: &mut H2PeerStreams<'_>,
) -> Result<ResponseDelivery, ServerError> {
    use std::future::poll_fn;

    const FLAG_END_STREAM: u8 = 0x1;

    let WireResponse {
        status,
        mut headers,
        body,
    } = response;
    let body = body.unwrap_or(fastapi_core::ResponseBody::Empty);

    let mut add_content_length = matches!(body, fastapi_core::ResponseBody::Bytes(_));
    for (name, _) in &headers {
        if name.eq_ignore_ascii_case("content-length") {
            add_content_length = false;
            break;
        }
    }

    if add_content_length {
        let len = body.len();
        headers.push(("content-length".to_string(), len.to_string().into_bytes()));
    }

    // Encode headers: :status + response headers (filtered for HTTP/2).
    let mut block: Vec<u8> = Vec::new();
    let status_bytes = status.as_u16().to_string().into_bytes();
    http2::hpack_encode_literal_without_indexing(&mut block, b":status", &status_bytes);

    for (name, value) in &headers {
        if is_h2_forbidden_header_name(name) {
            continue;
        }
        let n = name.to_ascii_lowercase();
        http2::hpack_encode_literal_without_indexing(&mut block, n.as_bytes(), value);
    }

    // Queue the complete field section before awaiting any part of it. A
    // reset can release response resources immediately without abandoning an
    // unfinished HEADERS/CONTINUATION sequence or interleaving control replies.
    drop(headers);
    let ends_at_headers = body.is_empty();
    framed.queue_header_block(stream_id, ends_at_headers, &block)?;
    drop(block);
    if !flush_h2_output(
        framed,
        peer,
        stream_id,
        peer_max_frame_size,
        ends_at_headers,
    )
    .await?
    {
        return Ok(ResponseDelivery::PeerReset);
    }

    // Write body with send-side flow control.
    match body {
        fastapi_core::ResponseBody::Empty => Ok(ResponseDelivery::Complete),
        fastapi_core::ResponseBody::Bytes(bytes) => {
            if bytes.is_empty() {
                return Ok(ResponseDelivery::Complete);
            }
            let mut remaining = bytes.as_slice();
            while !remaining.is_empty() {
                let max = usize::try_from(*peer_max_frame_size).unwrap_or(16 * 1024);
                let send_len = remaining.len().min(max);
                let Some(send_len) =
                    h2_fc_clamp_send(framed, peer, stream_id, send_len, peer_max_frame_size)
                        .await?
                else {
                    return Ok(ResponseDelivery::PeerReset);
                };

                let (chunk, r) = remaining.split_at(send_len);
                let flags = if r.is_empty() { FLAG_END_STREAM } else { 0 };
                if !write_h2_response_frame(
                    framed,
                    peer,
                    stream_id,
                    peer_max_frame_size,
                    http2::FrameType::Data,
                    flags,
                    chunk,
                )
                .await?
                {
                    return Ok(ResponseDelivery::PeerReset);
                }
                remaining = r;
            }
            Ok(ResponseDelivery::Complete)
        }
        fastapi_core::ResponseBody::Stream(mut s) => {
            loop {
                let Some(next) = h2_wait_for_work(
                    framed,
                    peer,
                    stream_id,
                    peer_max_frame_size,
                    poll_fn(|cx| fastapi_core::poll_body_chunk(&mut s, cx)),
                )
                .await?
                else {
                    return Ok(ResponseDelivery::PeerReset);
                };
                match next {
                    Some(Ok(chunk)) => {
                        let mut remaining = chunk.as_slice();
                        while !remaining.is_empty() {
                            let max = usize::try_from(*peer_max_frame_size).unwrap_or(16 * 1024);
                            let send_len = remaining.len().min(max);
                            let Some(send_len) = h2_fc_clamp_send(
                                framed,
                                peer,
                                stream_id,
                                send_len,
                                peer_max_frame_size,
                            )
                            .await?
                            else {
                                return Ok(ResponseDelivery::PeerReset);
                            };

                            let (c, r) = remaining.split_at(send_len);
                            if !write_h2_response_frame(
                                framed,
                                peer,
                                stream_id,
                                peer_max_frame_size,
                                http2::FrameType::Data,
                                0,
                                c,
                            )
                            .await?
                            {
                                return Ok(ResponseDelivery::PeerReset);
                            }
                            remaining = r;
                        }
                    }
                    Some(Err(error)) => {
                        // The body must release its dependencies before cleanup.
                        drop(s);
                        return reset_h2_after_stream_error(
                            framed,
                            peer,
                            stream_id,
                            peer_max_frame_size,
                            error,
                        )
                        .await;
                    }
                    None => {
                        if !write_h2_response_frame(
                            framed,
                            peer,
                            stream_id,
                            peer_max_frame_size,
                            http2::FrameType::Data,
                            FLAG_END_STREAM,
                            &[],
                        )
                        .await?
                        {
                            return Ok(ResponseDelivery::PeerReset);
                        }
                        break;
                    }
                }
            }
            Ok(ResponseDelivery::Complete)
        }
    }
}

/// A successful reset isolates a producer failure to its stream. A failed
/// reset write is a transport error and the connection cannot be reused.
async fn reset_h2_after_stream_error(
    framed: &mut http2::FramedH2,
    peer: &mut H2PeerStreams<'_>,
    stream_id: u32,
    peer_max_frame_size: &mut u32,
    error: StreamError,
) -> Result<ResponseDelivery, ServerError> {
    let code = if matches!(&error, StreamError::Cancelled) {
        h2_error_code::CANCEL
    } else {
        h2_error_code::INTERNAL_ERROR
    };
    let _ = write_h2_response_frame(
        framed,
        peer,
        stream_id,
        peer_max_frame_size,
        http2::FrameType::RstStream,
        0,
        &code.to_be_bytes(),
    )
    .await?;
    Ok(ResponseDelivery::SourceFailed(error))
}

/// Clamp `desired` bytes against the send-side flow control windows. If windows
/// are exhausted, reads frames from the peer (draining WINDOW_UPDATEs, handling
/// PING/SETTINGS) until enough window is available. Returns the number of bytes
/// that can be sent now (always > 0 on success).
async fn h2_fc_clamp_send(
    framed: &mut http2::FramedH2,
    peer: &mut H2PeerStreams<'_>,
    stream_id: u32,
    desired: usize,
    peer_max_frame_size: &mut u32,
) -> Result<Option<usize>, ServerError> {
    loop {
        let conn_avail = usize::try_from(peer.flow_control.send_conn_window().max(0)).unwrap_or(0);
        let stream_avail = usize::try_from(peer.send_window.max(0)).unwrap_or(0);
        let peer_max = usize::try_from(*peer_max_frame_size).unwrap_or(16 * 1024);
        let allowed = desired.min(conn_avail).min(stream_avail).min(peer_max);

        if allowed > 0 {
            let send = allowed;
            peer.flow_control
                .consume_send_conn_window(u32::try_from(send).unwrap_or(u32::MAX));
            peer.send_window -= i64::try_from(send).unwrap_or(i64::MAX);
            return Ok(Some(send));
        }

        let (frame, started) = peer.response_frame(framed, stream_id).await?;
        if !handle_h2_active_frame(
            framed,
            peer,
            stream_id,
            peer_max_frame_size,
            &frame,
            started,
        )
        .await?
        {
            return Ok(None);
        }
    }
}

/// Process a peer frame while a handler or its response body is pending. A reset of this
/// stream stops delivery without closing the connection.
async fn handle_h2_active_frame(
    framed: &mut http2::FramedH2,
    peer: &mut H2PeerStreams<'_>,
    stream_id: u32,
    peer_max_frame_size: &mut u32,
    frame: &http2::Frame,
    started: Option<u64>,
) -> Result<bool, ServerError> {
    if !handle_h2_active_frame_buffered(peer, stream_id, peer_max_frame_size, frame, started)? {
        return Ok(false);
    }
    flush_h2_output(framed, peer, stream_id, peer_max_frame_size, false).await
}

/// Process peer state immediately; outbound replies must follow any retained
/// response frame or complete field section already being written.
fn handle_h2_active_frame_buffered(
    peer: &mut H2PeerStreams<'_>,
    stream_id: u32,
    peer_max_frame_size: &mut u32,
    frame: &http2::Frame,
    started: Option<u64>,
) -> Result<bool, ServerError> {
    if peer.consume_refused_frame(frame, Some(stream_id), started)? {
        return Ok(true);
    }
    match frame.header.frame_type() {
        http2::FrameType::WindowUpdate => {
            apply_peer_window_update_for_send(
                &mut peer.flow_control,
                &mut peer.send_window,
                stream_id,
                frame.header.stream_id,
                &frame.payload,
            )?;
        }
        http2::FrameType::Ping => {
            if frame.header.stream_id != 0 || frame.payload.len() != 8 {
                return Err(ServerError::Http2(http2::Http2Error::Protocol(
                    "invalid PING frame",
                )));
            }
            if frame.header.flags & 0x1 == 0 {
                peer.queue_control(http2::FrameType::Ping, 0x1, 0, &frame.payload, started)?;
            }
        }
        http2::FrameType::Settings => {
            let is_ack = validate_settings_frame(
                frame.header.stream_id,
                frame.header.flags,
                &frame.payload,
            )?;
            if !is_ack {
                apply_peer_settings(
                    &mut peer.flow_control,
                    Some(&mut peer.send_window),
                    peer_max_frame_size,
                    &frame.payload,
                )?;
                // ACK the peer's SETTINGS.
                peer.queue_control(http2::FrameType::Settings, 0x1, 0, &[], started)?;
            }
        }
        http2::FrameType::Goaway => {
            if !peer.receive_goaway(frame)? {
                return Err(http2::Http2Error::Protocol("peer sent GOAWAY with an error").into());
            }
        }
        http2::FrameType::RstStream => {
            validate_rst_stream_payload(frame.header.stream_id, &frame.payload)?;
            if frame.header.stream_id == stream_id {
                return Ok(false);
            }
        }
        http2::FrameType::Priority => {
            validate_priority_payload(frame.header.stream_id, &frame.payload)?;
        }
        http2::FrameType::Unknown => {}
        _ => return Err(http2::Http2Error::Protocol("unexpected frame during response").into()),
    }
    Ok(true)
}

/// Receive control traffic while a response write is backpressured. A peer
/// reset leaves queued wire bytes with the connection, allowing response work
/// to drop and request cleanup to finish before any more socket capacity is
/// available. Deferred controls remain bounded and retain their deadlines.
async fn flush_h2_output(
    framed: &mut http2::FramedH2,
    peer: &mut H2PeerStreams<'_>,
    stream_id: u32,
    peer_max_frame_size: &mut u32,
    finishes_stream: bool,
) -> Result<bool, ServerError> {
    enum Event {
        Io(Option<http2::Frame>),
        ReadStarted,
    }
    while peer.queue_next_control(framed)? {
        if peer.response_read_started.is_none() && framed.has_buffered_read() {
            peer.response_read_started = Some(current_time().as_nanos());
        }
        let started = peer.pending_io_started();
        let config = peer.config;
        let next = std::future::poll_fn(|task| {
            let pending_bytes = framed.pending_write_len();
            let event = framed.poll_flush_or_read(task, H2_RECV_FRAME_SIZE);
            if pending_bytes != 0 && !framed.has_pending_write() {
                peer.record_bytes_out(pending_bytes);
                peer.pending_control_started = None;
            }
            let began_read = peer.response_read_started.is_none() && framed.has_buffered_read();
            if began_read {
                peer.response_read_started = Some(current_time().as_nanos());
            }
            if let Poll::Ready(result) = event {
                return Poll::Ready(result.map(Event::Io));
            }
            if began_read {
                // Re-enter with a timeout future that registers a wakeup for
                // the original first byte, including a dribbled frame header.
                return Poll::Ready(Ok(Event::ReadStarted));
            }
            Poll::Pending
        });
        let event = if started.is_some() {
            h2_receive_io(config, started, next).await?
        } else {
            next.await?
        };
        let frame = match event {
            Event::Io(None) if finishes_stream => {
                // Do not keep treating this stream as active while flushing an
                // unrelated ACK: a next request after END_STREAM is legitimate.
                return Ok(true);
            }
            Event::Io(None) | Event::ReadStarted => continue,
            Event::Io(Some(frame)) => frame,
        };
        if peer.response_read_started.is_none() {
            peer.response_read_started = Some(current_time().as_nanos());
        }
        peer.record_frame(&frame);
        if let Some((frame, _)) = peer.assemble(frame, Some(stream_id))? {
            let received_at = peer.response_read_started.take();
            if !handle_h2_active_frame_buffered(
                peer,
                stream_id,
                peer_max_frame_size,
                &frame,
                received_at,
            )? {
                return Ok(false);
            }
        }
        asupersync::runtime::yield_now().await;
    }
    Ok(true)
}

async fn write_h2_response_frame(
    framed: &mut http2::FramedH2,
    peer: &mut H2PeerStreams<'_>,
    stream_id: u32,
    peer_max_frame_size: &mut u32,
    frame_type: http2::FrameType,
    flags: u8,
    payload: &[u8],
) -> Result<bool, ServerError> {
    framed.queue_frame(frame_type, flags, stream_id, payload)?;
    let finishes_stream = (frame_type == http2::FrameType::Data && flags & 0x1 != 0)
        || frame_type == http2::FrameType::RstStream;
    flush_h2_output(
        framed,
        peer,
        stream_id,
        peer_max_frame_size,
        finishes_stream,
    )
    .await
}

/// TCP server with asupersync integration.
///
/// Concurrent connections run as tasks in the supplied context's region,
/// inheriting its budget and capabilities. Each connection owns its request
/// work through response delivery, cleanup, and task retirement.
pub struct TcpServer {
    config: ServerConfig,
    request_counter: Arc<AtomicU64>,
    /// Current number of active connections (wrapped in Arc for concurrent feature).
    connection_counter: Arc<AtomicU64>,
    /// Whether the server is draining (shutting down gracefully).
    draining: Arc<ShutdownController>,
    /// Handles to spawned connection tasks for graceful shutdown.
    connection_handles: Mutex<Vec<TaskHandle<()>>>,
    /// Forces owned connection tasks to stop after their graceful drain budget.
    connection_abort: Arc<ConnectionAbort>,
    /// The current request retained by an owned App connection task for finalization.
    connection_state: Option<Arc<ConnectionState>>,
    /// Shutdown controller for coordinated graceful shutdown.
    shutdown_controller: Arc<ShutdownController>,
    /// Connection pool metrics counters.
    metrics_counters: Arc<MetricsCounters>,
}

#[derive(Default)]
struct ConnectionState {
    requests: Mutex<std::collections::BTreeMap<u64, RetainedRequest>>,
    abort: ShutdownController,
    draining: Arc<ShutdownController>,
}

struct RetainedRequest {
    context: RequestContext,
    finalizing: bool,
}

impl ConnectionState {
    fn new(draining: Arc<ShutdownController>) -> Self {
        Self {
            draining,
            ..Self::default()
        }
    }

    fn retain_request(&self, ctx: &RequestContext) {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(ctx.request_id())
            .or_insert_with(|| RetainedRequest {
                context: ctx.clone(),
                finalizing: false,
            });
    }

    fn begin_finalization(&self, request_id: u64) {
        if let Some(request) = self
            .requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&request_id)
        {
            request.finalizing = true;
        }
    }

    fn release_request(&self, request_id: u64) {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&request_id);
    }

    fn is_finalizing(&self, request_id: u64) -> bool {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&request_id)
            .is_some_and(|request| request.finalizing)
    }

    fn has_finalizers(&self) -> bool {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .any(|request| request.finalizing)
    }

    fn take_requests(&self) -> Vec<RequestContext> {
        std::mem::take(
            &mut *self
                .requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_values()
        .map(|request| request.context)
        .collect()
    }

    fn is_aborting(&self) -> bool {
        self.abort.is_shutting_down()
    }

    fn is_draining(&self) -> bool {
        self.draining.is_shutting_down()
    }
}

/// Each connection owns its shutdown waiter so completed tasks do not leave
/// wakers registered in a server-wide controller until the server stops.
#[derive(Default)]
struct ConnectionAbort {
    shutdown: AtomicBool,
    connections: Mutex<Vec<Weak<ConnectionState>>>,
}

impl ConnectionAbort {
    fn register(&self, state: &Arc<ConnectionState>) {
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        connections.retain(|connection| connection.strong_count() != 0);
        if self.shutdown.load(Ordering::Acquire) {
            state.abort.shutdown();
        } else {
            connections.push(Arc::downgrade(state));
        }
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        let connections = std::mem::take(
            &mut *self
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for state in connections.into_iter().filter_map(|state| state.upgrade()) {
            state.abort.shutdown();
        }
    }
}

/// Cancelling the accept future must also stop the connection tasks it owns.
struct ConnectionAbortGuard {
    abort: Arc<ConnectionAbort>,
    draining: Arc<ShutdownController>,
}

impl Drop for ConnectionAbortGuard {
    fn drop(&mut self) {
        self.draining.shutdown();
        self.abort.shutdown();
    }
}

/// Keep the same stop waiter registered across accepts and in-flight work.
/// An already-signaled drain wins over another ready connection.
async fn until_stopped<S: Future, F: Future>(
    mut stop: Pin<&mut S>,
    operation: F,
) -> Option<F::Output> {
    let mut operation = std::pin::pin!(operation);
    std::future::poll_fn(|task| {
        if stop.as_mut().poll(task).is_ready() {
            return Poll::Ready(None);
        }
        operation.as_mut().poll(task).map(Some)
    })
    .await
}

/// Keep yielding through teardown even when the ambient task is cancelled.
/// Sleep completes immediately on cancellation. A timeout's deadline stays armed.
async fn wait_during_drain(interval: Duration) {
    if interval.is_zero() {
        asupersync::runtime::yield_now().await;
    } else {
        let _ = timeout(current_time(), interval, std::future::pending::<()>()).await;
    }
}

/// A forced connection close drops I/O and handler futures before finalizing
/// their retained requests. Cleanup gets a separate bounded grace period;
/// callbacks that do not complete within it are dropped with the connection.
async fn run_connection_task<F>(
    cx: &Cx,
    state: &ConnectionState,
    mut abort: ShutdownReceiver,
    cleanup_budget: Duration,
    connection: F,
) -> Result<(), ServerError>
where
    F: Future<Output = Result<(), ServerError>>,
{
    let mut connection = Box::pin(CatchUnwind::new(connection));
    let mut aborted = Box::pin(abort.wait());
    let mut outcome = std::future::poll_fn(|task| {
        if aborted.as_mut().poll(task).is_ready() {
            return Poll::Ready(None);
        }
        connection.as_mut().poll(task).map(Some)
    })
    .await;
    let cleanup_deadline = current_time() + cleanup_budget;

    // A callback already running in finish_owned_request must retain its future:
    // its cleanup stack may have transferred callbacks into that future.
    if outcome.is_none() && state.has_finalizers() {
        outcome = timeout_at(cleanup_deadline, connection.as_mut()).await.ok();
    }
    // User-owned handler or body futures can panic in Drop as well as poll.
    // Retained resources must still be finalized before the task reports it.
    if let Err(payload) =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(connection)))
    {
        outcome = Some(Err(payload));
    }

    // Poll every request's remaining cleanup within the same budget. A stalled
    // callback on one HTTP/2 stream must not prevent siblings from finalizing.
    let retained = state.take_requests();
    let mut cleanups: Vec<_> = retained
        .iter()
        .map(|ctx| Some(Box::pin(ctx.run_request_cleanups())))
        .collect();
    let cleanup = std::future::poll_fn(|task| {
        let mut pending = false;
        for cleanup in &mut cleanups {
            if let Some(future) = cleanup {
                if future.as_mut().poll(task).is_ready() {
                    *cleanup = None;
                } else {
                    pending = true;
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    });
    let cleanup_timed_out = timeout_at(cleanup_deadline, cleanup).await.is_err();
    // Interrupted cleanup futures return pending callbacks to their stacks.
    // Drop those futures before explicitly breaking any retained-context cycle.
    drop(cleanups);
    if cleanup_timed_out {
        for ctx in &retained {
            ctx.discard_cleanups();
        }
        cx.trace("Connection cleanup exceeded its shutdown cleanup budget");
    }

    match outcome {
        Some(Ok(result)) => result,
        Some(Err(payload)) => std::panic::resume_unwind(payload),
        None => Ok(()),
    }
}

struct ConnectionSlotGuard {
    counter: Arc<AtomicU64>,
}

impl ConnectionSlotGuard {
    fn new(counter: Arc<AtomicU64>) -> Self {
        Self { counter }
    }
}

impl Drop for ConnectionSlotGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

impl std::fmt::Debug for TcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TcpServer")
            .field("config", &self.config)
            .field("request_counter", &self.request_counter)
            .field("connection_counter", &self.connection_counter)
            .field("draining", &self.draining)
            .field(
                "connection_handles",
                &self.connection_handles.lock().map_or(0, |h| h.len()),
            )
            .field("shutdown_controller", &self.shutdown_controller)
            .field("metrics_counters", &self.metrics_counters)
            .finish()
    }
}

impl TcpServer {
    /// Creates a new TCP server with the given configuration.
    #[must_use]
    pub fn new(config: ServerConfig) -> Self {
        Self {
            config,
            request_counter: Arc::new(AtomicU64::new(0)),
            connection_counter: Arc::new(AtomicU64::new(0)),
            draining: Arc::new(ShutdownController::new()),
            connection_handles: Mutex::new(Vec::new()),
            connection_abort: Arc::new(ConnectionAbort::default()),
            connection_state: None,
            shutdown_controller: Arc::new(ShutdownController::new()),
            metrics_counters: Arc::new(MetricsCounters::new()),
        }
    }

    fn clone_for_connection_task(&self) -> Self {
        Self {
            config: self.config.clone(),
            request_counter: Arc::clone(&self.request_counter),
            connection_counter: Arc::clone(&self.connection_counter),
            draining: Arc::clone(&self.draining),
            connection_handles: Mutex::new(Vec::new()),
            connection_abort: Arc::clone(&self.connection_abort),
            connection_state: None,
            shutdown_controller: Arc::clone(&self.shutdown_controller),
            metrics_counters: Arc::clone(&self.metrics_counters),
        }
    }

    /// Returns the server configuration.
    #[must_use]
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// Generates a unique request ID.
    fn next_request_id(&self) -> u64 {
        self.request_counter.fetch_add(1, Ordering::Relaxed)
    }

    /// Returns the current number of active connections.
    #[must_use]
    pub fn current_connections(&self) -> u64 {
        self.connection_counter.load(Ordering::Relaxed)
    }

    /// Returns a snapshot of the server's connection pool metrics.
    #[must_use]
    pub fn metrics(&self) -> ServerMetrics {
        ServerMetrics {
            active_connections: self.connection_counter.load(Ordering::Relaxed),
            total_accepted: self.metrics_counters.total_accepted.load(Ordering::Relaxed),
            total_rejected: self.metrics_counters.total_rejected.load(Ordering::Relaxed),
            total_timed_out: self
                .metrics_counters
                .total_timed_out
                .load(Ordering::Relaxed),
            total_requests: self.request_counter.load(Ordering::Relaxed),
            bytes_in: self.metrics_counters.bytes_in.load(Ordering::Relaxed),
            bytes_out: self.metrics_counters.bytes_out.load(Ordering::Relaxed),
        }
    }

    /// Records bytes read from a client.
    fn record_bytes_in(&self, n: u64) {
        self.metrics_counters
            .bytes_in
            .fetch_add(n, Ordering::Relaxed);
    }

    /// Records bytes written to a client.
    fn record_bytes_out(&self, n: u64) {
        self.metrics_counters
            .bytes_out
            .fetch_add(n, Ordering::Relaxed);
    }

    /// Attempts to acquire a connection slot.
    ///
    /// Returns true if a slot was acquired, false if the connection limit
    /// has been reached. If max_connections is 0 (unlimited), always returns true.
    fn try_acquire_connection(&self) -> bool {
        let max = self.config.max_connections;
        if max == 0 {
            // Unlimited connections
            self.connection_counter.fetch_add(1, Ordering::Relaxed);
            self.metrics_counters
                .total_accepted
                .fetch_add(1, Ordering::Relaxed);
            return true;
        }

        // Try to increment if under limit
        let mut current = self.connection_counter.load(Ordering::Relaxed);
        loop {
            if current >= max as u64 {
                self.metrics_counters
                    .total_rejected
                    .fetch_add(1, Ordering::Relaxed);
                return false;
            }
            match self.connection_counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.metrics_counters
                        .total_accepted
                        .fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Releases a manually acquired connection slot.
    #[cfg(test)]
    fn release_connection(&self) {
        self.connection_counter.fetch_sub(1, Ordering::Relaxed);
    }

    /// Returns true if the server is draining (shutting down gracefully).
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.draining.is_shutting_down()
    }

    /// Starts the drain process for graceful shutdown.
    ///
    /// This sets the draining flag, which causes the server to:
    /// - Stop accepting new connections
    /// - Return 503 to new connection attempts
    /// - Allow in-flight requests to complete
    pub fn start_drain(&self) {
        self.draining.shutdown();
    }

    /// A private drain, public shutdown or parent cancellation can all wake an idle listener.
    async fn wait_for_stop(&self, cx: &Cx) {
        let mut drain = self.draining.subscribe();
        let mut shutdown = self.subscribe_shutdown();
        let mut drain = std::pin::pin!(drain.wait());
        let mut shutdown = std::pin::pin!(shutdown.wait());
        let mut cancel = std::pin::pin!(cx.cancelled());
        std::future::poll_fn(|task| {
            if drain.as_mut().poll(task).is_ready()
                || shutdown.as_mut().poll(task).is_ready()
                || cancel.as_mut().poll(task).is_ready()
            {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        if self.shutdown_controller.is_shutting_down() {
            self.start_drain();
        }
    }

    /// Waits for all in-flight connections to drain, with a timeout.
    ///
    /// Returns `true` if all connections drained successfully,
    /// `false` if the timeout was reached with connections still active.
    ///
    /// # Arguments
    ///
    /// * `timeout` - Maximum time to wait for connections to drain
    /// * `poll_interval` - How often to check connection count (default 10ms)
    pub async fn wait_for_drain(&self, timeout: Duration, poll_interval: Option<Duration>) -> bool {
        let start = Instant::now();
        let poll_interval = poll_interval.unwrap_or(Duration::from_millis(10));
        while self.current_connections() > 0 {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return false;
            }
            // Cooperate with the connection tasks that release the slots,
            // including when both run on the same executor thread.
            wait_during_drain(poll_interval.min(remaining)).await;
        }
        true
    }

    /// Initiates graceful shutdown and waits for connections to drain.
    ///
    /// This is a convenience method that combines `start_drain()` and
    /// `wait_for_drain()` using the configured drain timeout.
    ///
    /// Returns the number of connections still active after the wait completes
    /// (0 if all drained within the timeout).
    pub async fn drain(&self) -> u64 {
        self.start_drain();
        let drained = self.wait_for_drain(self.config.drain_timeout, None).await;
        if drained {
            0
        } else {
            self.current_connections()
        }
    }

    /// Returns a reference to the server's shutdown controller.
    ///
    /// This can be used to coordinate shutdown from external code,
    /// such as signal handlers or health check endpoints.
    #[must_use]
    pub fn shutdown_controller(&self) -> &Arc<ShutdownController> {
        &self.shutdown_controller
    }

    /// Returns a receiver for shutdown notifications.
    ///
    /// Use this to receive shutdown signals in other parts of your application.
    /// Multiple receivers can be created and they will all be notified.
    #[must_use]
    pub fn subscribe_shutdown(&self) -> ShutdownReceiver {
        self.shutdown_controller.subscribe()
    }

    /// Initiates server shutdown.
    ///
    /// This triggers the shutdown process:
    /// 1. Sets the draining flag to stop accepting new connections
    /// 2. Notifies all shutdown receivers
    /// 3. The server's accept loop will exit and drain connections
    ///
    /// This method is safe to call multiple times - subsequent calls are no-ops.
    pub fn shutdown(&self) {
        self.start_drain();
        self.shutdown_controller.shutdown();
    }

    /// Checks if shutdown has been initiated.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.shutdown_controller.is_shutting_down() || self.is_draining()
    }

    /// Runs the server with graceful shutdown support.
    ///
    /// The server will run until either:
    /// - The provided shutdown receiver signals shutdown
    /// - The server Cx is cancelled
    /// - An unrecoverable error occurs
    ///
    /// When shutdown is signaled, the server will:
    /// 1. Stop accepting new connections
    /// 2. Allow the active request to finish within the configured drain timeout
    /// 3. Force-close remaining work and finalize retained dependencies within a second drain timeout
    ///
    /// # Example
    ///
    /// ```ignore
    /// use asupersync::signal::ShutdownController;
    /// use fastapi_http::{TcpServer, ServerConfig};
    ///
    /// let controller = ShutdownController::new();
    /// let server = TcpServer::new(ServerConfig::new("127.0.0.1:8080"));
    ///
    /// // Get a shutdown receiver
    /// let shutdown = controller.subscribe();
    ///
    /// // In another task, you can trigger shutdown:
    /// // controller.shutdown();
    ///
    /// server.serve_with_shutdown(&cx, shutdown, handler).await?;
    /// ```
    pub async fn serve_with_shutdown<H, Fut>(
        &self,
        cx: &Cx,
        mut shutdown: ShutdownReceiver,
        handler: H,
    ) -> Result<GracefulOutcome<()>, ServerError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let bind_addr = self.config.bind_addr.clone();
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;

        cx.trace(&format!(
            "Server listening on {local_addr} (with graceful shutdown)"
        ));

        self.accept_loop_with_shutdown(cx, listener, handler, &mut shutdown)
            .await
    }

    /// Runs the server on a caller-supplied listener with graceful shutdown.
    ///
    /// This has the same active-request drain and bounded dependency cleanup
    /// behavior as [`Self::serve_with_shutdown`], while letting callers bind the
    /// listener and inspect its local address before serving begins.
    pub async fn serve_on_with_shutdown<H, Fut>(
        &self,
        cx: &Cx,
        listener: TcpListener,
        mut shutdown: ShutdownReceiver,
        handler: H,
    ) -> Result<GracefulOutcome<()>, ServerError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.accept_loop_with_shutdown(cx, listener, handler, &mut shutdown)
            .await
    }

    /// Accept loop that checks for shutdown signals.
    async fn accept_loop_with_shutdown<H, Fut>(
        &self,
        cx: &Cx,
        listener: TcpListener,
        handler: H,
        shutdown: &mut ShutdownReceiver,
    ) -> Result<GracefulOutcome<()>, ServerError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let mut server_stop = std::pin::pin!(self.wait_for_stop(cx));
        let stop = async {
            let _ = until_stopped(server_stop.as_mut(), shutdown.wait()).await;
            self.start_drain();
        };
        self.accept_generic_until(cx, listener, &handler, stop)
            .await?;
        Ok(GracefulOutcome::ShutdownSignaled)
    }

    async fn accept_generic_until<H, Fut, S>(
        &self,
        cx: &Cx,
        listener: TcpListener,
        handler: &H,
        stop: S,
    ) -> Result<(), ServerError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync,
        Fut: Future<Output = Response> + Send,
        S: Future,
    {
        self.accept_inline_until(cx, listener, stop, |state, stream, _| async move {
            process_connection_owned(
                cx,
                &self.request_counter,
                stream,
                &self.config,
                Some(&state),
                handler,
            )
            .await
        })
        .await
    }

    async fn accept_inline_until<S, H, Fut>(
        &self,
        cx: &Cx,
        listener: TcpListener,
        stop: S,
        handle: H,
    ) -> Result<(), ServerError>
    where
        S: Future,
        H: Fn(Arc<ConnectionState>, TcpStream, SocketAddr) -> Fut,
        Fut: Future<Output = Result<(), ServerError>>,
    {
        let mut stop = std::pin::pin!(stop);
        loop {
            let (mut stream, peer_addr) =
                match until_stopped(stop.as_mut(), listener.accept()).await {
                    None => break,
                    Some(Ok(conn)) => conn,
                    Some(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Some(Err(e)) => {
                        cx.trace(&format!("Accept error: {e}"));
                        if is_fatal_accept_error(&e) {
                            return Err(ServerError::Io(e));
                        }
                        continue;
                    }
                };

            // Check connection limit before processing
            if !self.try_acquire_connection() {
                cx.trace(&format!(
                    "Connection limit reached ({}), rejecting {peer_addr}",
                    self.config.max_connections
                ));

                let response = Response::with_status(StatusCode::SERVICE_UNAVAILABLE)
                    .header("connection", b"close".to_vec())
                    .body(fastapi_core::ResponseBody::Bytes(
                        b"503 Service Unavailable: connection limit reached".to_vec(),
                    ));
                let mut writer = crate::response::ResponseWriter::new();
                let response_bytes = writer.write(response);
                if until_stopped(
                    stop.as_mut(),
                    write_response_with_timeout(
                        &mut stream,
                        response_bytes,
                        self.config.response_write_timeout,
                    ),
                )
                .await
                .is_none()
                {
                    break;
                }
                continue;
            }

            // Configure the connection
            if self.config.tcp_nodelay {
                let _ = stream.set_nodelay(true);
            }

            cx.trace(&format!(
                "Accepted connection from {peer_addr} ({}/{})",
                self.current_connections(),
                if self.config.max_connections == 0 {
                    "∞".to_string()
                } else {
                    self.config.max_connections.to_string()
                }
            ));

            let _slot = ConnectionSlotGuard::new(Arc::clone(&self.connection_counter));
            let state = Arc::new(ConnectionState::new(Arc::clone(&self.draining)));
            let connection = handle(Arc::clone(&state), stream, peer_addr);
            let mut owned = std::pin::pin!(run_connection_task(
                cx,
                &state,
                state.abort.subscribe(),
                self.config.drain_timeout,
                connection
            ));
            let result = match until_stopped(stop.as_mut(), owned.as_mut()).await {
                Some(result) => result,
                None => {
                    // Allow the current response to finish, then force-close
                    // and finalize resources with the separate cleanup budget.
                    let result =
                        match timeout(current_time(), self.config.drain_timeout, owned.as_mut())
                            .await
                        {
                            Ok(result) => result,
                            Err(_) => {
                                state.abort.shutdown();
                                owned.await
                            }
                        };
                    if let Err(e) = result {
                        cx.trace(&format!(
                            "Connection error during drain from {peer_addr}: {e}"
                        ));
                    }
                    break;
                }
            };
            if let Err(e) = result {
                cx.trace(&format!("Connection error from {peer_addr}: {e}"));
            }
        }
        Ok(())
    }

    fn inline_stop_result(cx: &Cx) -> Result<(), ServerError> {
        // Plain serve methods historically distinguish parent cancellation from a drain.
        if cx.is_cancel_requested() {
            Ok(())
        } else {
            Err(ServerError::Shutdown)
        }
    }

    /// Runs the server, accepting connections and handling requests.
    ///
    /// This method will run until the server Cx is cancelled or an
    /// unrecoverable error occurs.
    ///
    /// # Arguments
    ///
    /// * `cx` - The capability context for the server region
    /// * `handler` - The request handler function
    ///
    /// # Errors
    ///
    /// Returns an error if binding fails or an unrecoverable IO error occurs.
    pub async fn serve<H, Fut>(&self, cx: &Cx, handler: H) -> Result<(), ServerError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let bind_addr = self.config.bind_addr.clone();
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;

        cx.trace(&format!("Server listening on {local_addr}"));

        self.accept_loop(cx, listener, handler).await
    }

    /// Runs the server on a specific listener.
    ///
    /// This is useful when you already have a bound listener.
    pub async fn serve_on<H, Fut>(
        &self,
        cx: &Cx,
        listener: TcpListener,
        handler: H,
    ) -> Result<(), ServerError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.accept_loop(cx, listener, handler).await
    }

    /// Runs the server with a Handler trait object.
    ///
    /// This is the recommended way to serve an application that implements
    /// the `Handler` trait (like `App`).
    ///
    /// # Example
    ///
    /// ```ignore
    /// use fastapi_http::TcpServer;
    /// use fastapi_core::{App, Handler};
    /// use std::sync::Arc;
    ///
    /// let app = App::builder()
    ///     .get("/", handler_fn)
    ///     .build();
    ///
    /// let server = TcpServer::new(ServerConfig::new("127.0.0.1:8080"));
    /// let cx = Cx::for_testing();
    /// server.serve_handler(&cx, Arc::new(app)).await?;
    /// ```
    pub async fn serve_handler(
        &self,
        cx: &Cx,
        handler: Arc<dyn fastapi_core::Handler>,
    ) -> Result<(), ServerError> {
        let bind_addr = self.config.bind_addr.clone();
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;

        cx.trace(&format!("Server listening on {local_addr}"));

        self.accept_loop_handler(cx, listener, handler).await
    }

    /// Runs the server for a concrete [`App`].
    ///
    /// This enables protocol-aware features that require connection ownership,
    /// such as WebSocket upgrades.
    pub async fn serve_app(&self, cx: &Cx, app: Arc<App>) -> Result<(), ServerError> {
        let bind_addr = self.config.bind_addr.clone();
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;

        cx.trace(&format!("Server listening on {local_addr}"));
        self.accept_loop_app(cx, listener, app).await
    }

    /// Runs the server for a concrete [`App`] with concurrent connection handling.
    ///
    /// This keeps the same app-aware request path as [`Self::serve_app`], but each accepted
    /// connection is spawned on the current asupersync runtime instead of being handled inline by
    /// the accept loop. On shutdown, connections receive the configured drain grace period,
    /// then are force-closed and finalized within a second bounded cleanup period. Every
    /// connection task is joined before this method returns.
    ///
    /// Connection tasks inherit the supplied context's region, budget, and
    /// capabilities. The context must support runtime task admission.
    pub async fn serve_app_concurrent(&self, cx: &Cx, app: Arc<App>) -> Result<(), ServerError> {
        let bind_addr = self.config.bind_addr.clone();
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;

        cx.trace(&format!(
            "Server listening on {local_addr} (concurrent app mode)"
        ));
        self.accept_loop_app_concurrent(cx, listener, app).await
    }

    /// Runs the server on a specific listener with a Handler trait object.
    pub async fn serve_on_handler(
        &self,
        cx: &Cx,
        listener: TcpListener,
        handler: Arc<dyn fastapi_core::Handler>,
    ) -> Result<(), ServerError> {
        self.accept_loop_handler(cx, listener, handler).await
    }

    /// Runs the server on a specific listener for a concrete [`App`].
    ///
    /// This enables protocol-aware features that require connection ownership,
    /// such as WebSocket upgrades, while allowing callers (tests/embedders) to
    /// control the bind step and observe the selected local address.
    pub async fn serve_on_app(
        &self,
        cx: &Cx,
        listener: TcpListener,
        app: Arc<App>,
    ) -> Result<(), ServerError> {
        self.accept_loop_app(cx, listener, app).await
    }

    /// Runs the server on a specific listener for a concrete [`App`] with concurrent connection
    /// handling.
    ///
    /// Connection tasks inherit the supplied context's region, budget, and
    /// capabilities. The context must support runtime task admission.
    pub async fn serve_on_app_concurrent(
        &self,
        cx: &Cx,
        listener: TcpListener,
        app: Arc<App>,
    ) -> Result<(), ServerError> {
        self.accept_loop_app_concurrent(cx, listener, app).await
    }

    async fn accept_loop_app(
        &self,
        cx: &Cx,
        listener: TcpListener,
        app: Arc<App>,
    ) -> Result<(), ServerError> {
        let app = app.as_ref();
        self.accept_inline_until(
            cx,
            listener,
            self.wait_for_stop(cx),
            |state, stream, peer| {
                let mut server = self.clone_for_connection_task();
                server.connection_state = Some(state);
                async move { server.handle_connection_app(cx, stream, peer, app).await }
            },
        )
        .await?;
        Self::inline_stop_result(cx)
    }

    async fn accept_loop_app_concurrent(
        &self,
        cx: &Cx,
        listener: TcpListener,
        app: Arc<App>,
    ) -> Result<(), ServerError> {
        self.serve_connection_tasks(
            cx,
            |task| listener.poll_accept(task),
            |stream, peer| self.spawn_connection_app_task(cx, stream, peer, Arc::clone(&app)),
        )
        .await
    }

    /// Accept loop for Handler trait objects.
    async fn accept_loop_handler(
        &self,
        cx: &Cx,
        listener: TcpListener,
        handler: Arc<dyn fastapi_core::Handler>,
    ) -> Result<(), ServerError> {
        let handler = handler.as_ref();
        self.accept_inline_until(
            cx,
            listener,
            self.wait_for_stop(cx),
            |state, stream, peer| {
                let mut server = self.clone_for_connection_task();
                server.connection_state = Some(state);
                async move {
                    server
                        .handle_connection_handler(cx, stream, peer, handler)
                        .await
                }
            },
        )
        .await?;
        Self::inline_stop_result(cx)
    }

    /// Serves HTTP requests with concurrent connection handling using [`Cx::spawn`].
    ///
    /// Each accepted connection receives its admitted task context, inheriting
    /// the supplied context's region, budget, and capabilities. Task handles are
    /// retained through graceful draining, forced close, and bounded request
    /// cleanup. All connection tasks retire before this returns, including after
    /// fatal accept errors or parent cancellation.
    ///
    /// # Arguments
    ///
    /// * `cx` - The asupersync context for cancellation and tracing
    /// * `handler` - The request handler
    ///
    /// The supplied context must support runtime task admission.
    #[allow(clippy::too_many_lines)]
    pub async fn serve_concurrent<H, Fut>(&self, cx: &Cx, handler: H) -> Result<(), ServerError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let bind_addr = self.config.bind_addr.clone();
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;

        cx.trace(&format!(
            "Server listening on {local_addr} (concurrent mode)"
        ));

        let handler = Arc::new(handler);

        self.accept_loop_concurrent(cx, listener, handler).await
    }

    /// Serves concurrent requests on a caller-supplied listener.
    ///
    /// This lets embedders choose the bind address, including an OS-assigned
    /// port, while retaining the server's connection ownership and shutdown.
    ///
    /// Connection tasks inherit the supplied context's region, budget, and
    /// capabilities. The context must support runtime task admission.
    pub async fn serve_on_concurrent<H, Fut>(
        &self,
        cx: &Cx,
        listener: TcpListener,
        handler: H,
    ) -> Result<(), ServerError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.accept_loop_concurrent(cx, listener, Arc::new(handler))
            .await
    }

    /// Accept loop that spawns connection handlers in the supplied context's region.
    async fn accept_loop_concurrent<H, Fut>(
        &self,
        cx: &Cx,
        listener: TcpListener,
        handler: Arc<H>,
    ) -> Result<(), ServerError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.accept_loop_concurrent_with(cx, |task| listener.poll_accept(task), handler)
            .await
    }

    /// Keep task ownership independent of the listener's source of accept errors.
    /// Tests can inject a terminal accept error while real connection tasks run.
    async fn accept_loop_concurrent_with<H, Fut, A>(
        &self,
        cx: &Cx,
        accept: A,
        handler: Arc<H>,
    ) -> Result<(), ServerError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
        A: FnMut(&mut std::task::Context<'_>) -> Poll<io::Result<(TcpStream, SocketAddr)>>,
    {
        self.serve_connection_tasks(cx, accept, |stream, peer| {
            self.spawn_connection_task(cx, stream, peer, Arc::clone(&handler))
        })
        .await
    }

    async fn serve_connection_tasks<A, S>(
        &self,
        cx: &Cx,
        mut accept: A,
        spawn: S,
    ) -> Result<(), ServerError>
    where
        A: FnMut(&mut std::task::Context<'_>) -> Poll<io::Result<(TcpStream, SocketAddr)>>,
        S: Fn(TcpStream, SocketAddr) -> Result<TaskHandle<()>, SpawnError>,
    {
        let _owned_connections = ConnectionAbortGuard {
            abort: Arc::clone(&self.connection_abort),
            draining: Arc::clone(&self.draining),
        };
        let mut stop = std::pin::pin!(self.wait_for_stop(cx));
        let result = loop {
            self.cleanup_completed_handles(cx).await;
            let has_handles = !self
                .connection_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty();
            let accept = std::future::poll_fn(&mut accept);
            let accepted = if has_handles {
                // Reap completed tasks even if another connection never arrives.
                match until_stopped(
                    stop.as_mut(),
                    timeout(current_time(), Duration::from_millis(50), accept),
                )
                .await
                {
                    Some(Ok(conn)) => Some(conn),
                    Some(Err(_)) => continue,
                    None => None,
                }
            } else {
                until_stopped(stop.as_mut(), accept).await
            };
            let (mut stream, peer_addr) = match accepted {
                None => break Ok(()),
                Some(Ok(conn)) => conn,
                Some(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Some(Err(e)) => {
                    cx.trace(&format!("Accept error: {e}"));
                    if is_fatal_accept_error(&e) {
                        break Err(ServerError::Io(e));
                    }
                    continue;
                }
            };

            // Check connection limit before processing
            if !self.try_acquire_connection() {
                cx.trace(&format!(
                    "Connection limit reached ({}), rejecting {peer_addr}",
                    self.config.max_connections
                ));

                let response = Response::with_status(StatusCode::SERVICE_UNAVAILABLE)
                    .header("connection", b"close".to_vec())
                    .body(fastapi_core::ResponseBody::Bytes(
                        b"503 Service Unavailable: connection limit reached".to_vec(),
                    ));
                let mut writer = crate::response::ResponseWriter::new();
                let response_bytes = writer.write(response);
                if until_stopped(
                    stop.as_mut(),
                    write_response_with_timeout(
                        &mut stream,
                        response_bytes,
                        self.config.response_write_timeout,
                    ),
                )
                .await
                .is_none()
                {
                    break Ok(());
                }
                continue;
            }

            // Configure the connection
            if self.config.tcp_nodelay {
                let _ = stream.set_nodelay(true);
            }

            cx.trace(&format!(
                "Accepted connection from {peer_addr} ({}/{})",
                self.current_connections(),
                if self.config.max_connections == 0 {
                    "∞".to_string()
                } else {
                    self.config.max_connections.to_string()
                }
            ));

            match spawn(stream, peer_addr) {
                Ok(handle) => {
                    // Store handle for draining
                    self.connection_handles
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(handle);
                }
                Err(e) => {
                    cx.trace(&format!("Failed to spawn connection task: {e:?}"));
                }
            }
        };
        self.start_drain();
        self.drain_owned_connection_tasks(cx).await;
        result
    }

    /// Spawns a connection handler task using the caller's runtime authority.
    ///
    /// The factory receives the scheduler-admitted task context. Parent task
    /// cancellation stops acceptance and drains these owned tasks; region
    /// cancellation also reaches them through asupersync's region tree.
    fn spawn_connection_task<H, Fut>(
        &self,
        cx: &Cx,
        stream: TcpStream,
        peer_addr: SocketAddr,
        handler: Arc<H>,
    ) -> Result<TaskHandle<()>, SpawnError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let config = self.config.clone();
        let request_counter = Arc::clone(&self.request_counter);
        let connection_counter = Arc::clone(&self.connection_counter);
        let connection_slot = ConnectionSlotGuard::new(connection_counter);
        let state = Arc::new(ConnectionState::new(Arc::clone(&self.draining)));
        self.connection_abort.register(&state);
        let abort = state.abort.subscribe();
        let cleanup_budget = self.config.drain_timeout;

        cx.spawn(move |connection_cx| async move {
            let _connection_slot = connection_slot;
            let connection = process_connection_owned(
                &connection_cx,
                &request_counter,
                stream,
                &config,
                Some(&state),
                |ctx, req| handler(ctx, req),
            );
            let result =
                run_connection_task(&connection_cx, &state, abort, cleanup_budget, connection)
                    .await;

            if let Err(e) = result {
                // Current default: print to stderr. A structured sink can be wired via fastapi-core::logging.
                eprintln!("Connection error from {peer_addr}: {e}");
            }
        })
    }

    fn spawn_connection_app_task(
        &self,
        cx: &Cx,
        stream: TcpStream,
        peer_addr: SocketAddr,
        app: Arc<App>,
    ) -> Result<TaskHandle<()>, SpawnError> {
        let mut server = self.clone_for_connection_task();
        let state = Arc::new(ConnectionState::new(Arc::clone(&self.draining)));
        server.connection_state = Some(Arc::clone(&state));
        self.connection_abort.register(&state);
        let abort = state.abort.subscribe();
        let cleanup_budget = self.config.drain_timeout;
        let connection_counter = Arc::clone(&self.connection_counter);
        let connection_slot = ConnectionSlotGuard::new(connection_counter);

        cx.spawn(move |connection_cx| async move {
            let _connection_slot = connection_slot;
            let connection =
                server.handle_connection_app(&connection_cx, stream, peer_addr, app.as_ref());
            let result =
                run_connection_task(&connection_cx, &state, abort, cleanup_budget, connection)
                    .await;

            if let Err(e) = result {
                eprintln!("Connection error from {peer_addr}: {e}");
            }
        })
    }

    fn take_finished_connection_handles(&self) -> Vec<TaskHandle<()>> {
        if let Ok(mut handles) = self.connection_handles.lock() {
            let mut finished = Vec::new();
            let mut idx = 0;
            while idx < handles.len() {
                if handles[idx].is_finished() {
                    finished.push(handles.swap_remove(idx));
                } else {
                    idx += 1;
                }
            }
            finished
        } else {
            Vec::new()
        }
    }

    /// Removes completed task handles from the tracking vector and reports any panics.
    async fn cleanup_completed_handles(&self, cx: &Cx) {
        for handle in self.take_finished_connection_handles() {
            Self::join_connection_task(cx, handle).await;
        }
    }

    /// Observe retirement even when the server's own context is cancelled.
    /// Admission and terminal publication alone do not establish that the
    /// scheduler has retired a connection and released its task resources.
    async fn join_connection_task(cx: &Cx, mut handle: TaskHandle<()>) {
        if let Err(error) = std::future::poll_fn(|task| handle.poll_join(task)).await {
            let message = format!("Connection task failed: {error}");
            cx.trace(&message);
            if matches!(error, JoinError::Panicked(_)) {
                eprintln!("{message}");
            }
        }
    }

    /// Drains all connection tasks during shutdown.
    async fn drain_connection_tasks(&self, cx: &Cx) {
        let drain_timeout = self.config.drain_timeout;
        let start = Instant::now();

        cx.trace(&format!(
            "Draining {} connection tasks (timeout: {:?})",
            self.connection_handles.lock().map_or(0, |h| h.len()),
            drain_timeout
        ));

        // Wait for all tasks to complete or timeout
        while start.elapsed() < drain_timeout {
            self.cleanup_completed_handles(cx).await;

            let remaining = self
                .connection_handles
                .lock()
                .map_or(0, |h| h.iter().filter(|t| !t.is_finished()).count());

            if remaining == 0 {
                self.cleanup_completed_handles(cx).await;
                cx.trace("All connection tasks drained successfully");
                return;
            }

            // Let other tasks progress without spinning throughout the drain budget.
            let remaining = drain_timeout.saturating_sub(start.elapsed());
            wait_during_drain(Duration::from_millis(10).min(remaining)).await;
        }

        self.cleanup_completed_handles(cx).await;
        cx.trace(&format!(
            "Drain timeout reached with {} tasks still running",
            self.connection_handles
                .lock()
                .map_or(0, |h| h.iter().filter(|t| !t.is_finished()).count())
        ));
    }

    /// Concurrent serving owns tasks through force-close and bounded finalization;
    /// shutdown completes only after every connection task has retired.
    async fn drain_owned_connection_tasks(&self, cx: &Cx) {
        self.drain_connection_tasks(cx).await;
        self.connection_abort.shutdown();
        let handles = std::mem::take(
            &mut *self
                .connection_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for handle in handles {
            Self::join_connection_task(cx, handle).await;
        }
    }

    fn retain_request(&self, ctx: &RequestContext) {
        if let Some(state) = &self.connection_state {
            state.retain_request(ctx);
        }
    }

    async fn finish_retained_request(
        &self,
        ctx: &RequestContext,
        request: &mut Request,
        written: Result<(), ServerError>,
    ) -> Result<(), ServerError> {
        finish_owned_request(
            self.connection_state.as_deref(),
            ctx,
            request,
            written.map(|()| ResponseDelivery::Complete),
        )
        .await
    }

    async fn handle_connection_app(
        &self,
        cx: &Cx,
        mut stream: TcpStream,
        peer_addr: SocketAddr,
        app: &App,
    ) -> Result<(), ServerError> {
        let remote_addr = RemoteAddr(stream.peer_addr()?.ip());
        let (proto, mut buffered, sniff_started) =
            sniff_protocol(&mut stream, &self.config).await?;
        if !buffered.is_empty() {
            self.record_bytes_in(buffered.len() as u64);
        }

        if proto == SniffedProtocol::Http2PriorKnowledge && self.config.http2_prior_knowledge {
            return self
                .handle_connection_app_http2(cx, stream, peer_addr, sniff_started, app)
                .await;
        }

        // Enforce the application limit while parsing, before buffering a body
        // or sending 100 Continue. The transport's total request limit remains
        // independent and also accounts for headers and chunk framing.
        let mut parser = StatefulParser::new()
            .with_limits(self.config.parse_limits.clone())
            .with_body_config(
                crate::body::BodyConfig::new().with_max_size(app.config().max_body_size),
            );
        let mut read_buffer = vec![0u8; self.config.read_buffer_size];
        let mut response_writer = ResponseWriter::new();
        let mut requests_on_connection: usize = 0;
        let max_requests = self.config.max_requests_per_connection;
        let mut head_admitted = false;
        let mut request_started = sniff_started;

        loop {
            if cx.is_cancel_requested() || self.is_draining() {
                return Ok(());
            }

            // The first pass feeds what protocol sniffing read (see
            // process_connection).
            let parse_result = match parse_http1_request(
                &mut parser,
                &std::mem::take(&mut buffered),
                self.config.body_streaming_threshold,
                remote_addr,
            ) {
                Ok(status) => status,
                Err(error) => {
                    return Err(refuse_unparseable(
                        &mut stream,
                        &mut response_writer,
                        &mut read_buffer,
                        &self.config,
                        error,
                    )
                    .await);
                }
            };
            let parsed = match parse_result {
                Some(parsed) => parsed,
                None => {
                    if !head_admitted && let Some(head) = parser.pending_head() {
                        let admission = admit_request_head(
                            &mut stream,
                            &mut response_writer,
                            &mut read_buffer,
                            head,
                            &self.config,
                        )
                        .await?;
                        if admission == HeadAdmission::Refused {
                            return Ok(());
                        }
                        head_admitted = true;
                    }
                    if parser.buffered_len() > 0 && request_started.is_none() {
                        request_started = Some(current_time().as_nanos());
                    }
                    let bytes_read = match read_request_bytes(
                        &mut stream,
                        &mut response_writer,
                        &mut read_buffer,
                        &self.config,
                        &mut request_started,
                    )
                    .await
                    {
                        Ok(read) => read,
                        Err(error) => {
                            if is_read_timeout(&error) {
                                self.metrics_counters
                                    .total_timed_out
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            return Err(error);
                        }
                    };

                    if bytes_read == 0 {
                        return Ok(());
                    }

                    self.record_bytes_in(bytes_read as u64);

                    match parse_http1_request(
                        &mut parser,
                        &read_buffer[..bytes_read],
                        self.config.body_streaming_threshold,
                        remote_addr,
                    ) {
                        Ok(Some(parsed)) => parsed,
                        Ok(None) => continue,
                        Err(error) => {
                            return Err(refuse_unparseable(
                                &mut stream,
                                &mut response_writer,
                                &mut read_buffer,
                                &self.config,
                                error,
                            )
                            .await);
                        }
                    }
                }
            };
            let streamed = parsed.streaming.is_some();
            if streamed {
                if admit_request_head(
                    &mut stream,
                    &mut response_writer,
                    &mut read_buffer,
                    &parsed.request,
                    &self.config,
                )
                .await?
                    == HeadAdmission::Refused
                {
                    return Ok(());
                }
                head_admitted = true;
            }
            let mut request = parsed.request;
            let request_method = request.method();
            let head_was_admitted = std::mem::take(&mut head_admitted);
            let body_started = request_started.take();

            requests_on_connection += 1;

            let request_id = self.request_counter.fetch_add(1, Ordering::Relaxed);

            // Per-request budget for HTTP requests.
            let deadline = request_deadline_for_handler(
                cx.now(),
                self.config.request_timeout,
                Some(app.config().request_timeout_ms),
            );
            let request_budget = Budget::new().with_deadline(deadline);
            let request_cx = request_cx_from_parent(cx, request_budget);
            let overrides = app.dependency_overrides();
            let ctx = RequestContext::with_overrides_and_body_limit(
                request_cx,
                request_id,
                overrides,
                app.config().max_body_size,
            )
            .with_deadline(deadline);
            self.retain_request(&ctx);

            // Validate Host header
            if let Err(err) = admit_host_header(&mut request, &self.config) {
                ctx.trace(&format!(
                    "Rejecting request from {peer_addr}: {}",
                    err.detail
                ));
                let response = err.response().header("connection", b"close".to_vec());
                let response_write = response_writer.write_for_method(request_method, response);
                write_response_with_timeout(
                    &mut stream,
                    response_write,
                    self.config.response_write_timeout,
                )
                .await?;
                return Ok(());
            }

            // Header-only validators before any body reads / 100-continue.
            if !streamed
                && let Err(response) = self.config.pre_body_validators.validate_all(&request)
            {
                let (response_write, _) = response_writer.write_for_connection(
                    request_method,
                    request.version(),
                    response,
                    false,
                );
                write_response_with_timeout(
                    &mut stream,
                    response_write,
                    self.config.response_write_timeout,
                )
                .await?;
                return Ok(());
            }

            // WebSocket upgrade: only attempt when request looks like a WS handshake.
            //
            // NOTE: This consumes the connection: after a successful 101 upgrade, we hand the
            // TcpStream to the websocket handler and stop HTTP keep-alive processing.
            if is_websocket_upgrade_request(&request)
                && app.websocket_route_count() > 0
                && app.has_websocket_route(request.path())
            {
                // WebSocket handshake must not have a request body.
                if has_request_body_headers(&request) {
                    let response = Response::with_status(StatusCode::BAD_REQUEST)
                        .header("connection", b"close".to_vec())
                        .body(fastapi_core::ResponseBody::Bytes(
                            b"Bad Request: websocket handshake must not include a body".to_vec(),
                        ));
                    let response_write = response_writer.write_for_method(request_method, response);
                    write_response_with_timeout(
                        &mut stream,
                        response_write,
                        self.config.response_write_timeout,
                    )
                    .await?;
                    if streamed {
                        linger_after_refusal(&mut stream, &mut read_buffer, &self.config).await;
                    }
                    return Ok(());
                }

                let Some(key) = crate::websocket::single_handshake_field(
                    request.headers().get_all("sec-websocket-key"),
                ) else {
                    let response = Response::with_status(StatusCode::BAD_REQUEST)
                        .header("connection", b"close".to_vec())
                        .body(fastapi_core::ResponseBody::Bytes(
                            b"Bad Request: expected a single Sec-WebSocket-Key".to_vec(),
                        ));
                    let response_write = response_writer.write_for_method(request_method, response);
                    write_response_with_timeout(
                        &mut stream,
                        response_write,
                        self.config.response_write_timeout,
                    )
                    .await?;
                    return Ok(());
                };
                let accept = match fastapi_core::websocket_accept_from_key(key) {
                    Ok(v) => v,
                    Err(_) => {
                        let response = Response::with_status(StatusCode::BAD_REQUEST)
                            .header("connection", b"close".to_vec())
                            .body(fastapi_core::ResponseBody::Bytes(
                                b"Bad Request: invalid Sec-WebSocket-Key".to_vec(),
                            ));
                        let response_write =
                            response_writer.write_for_method(request_method, response);
                        write_response_with_timeout(
                            &mut stream,
                            response_write,
                            self.config.response_write_timeout,
                        )
                        .await?;
                        return Ok(());
                    }
                };

                if crate::websocket::single_handshake_field(
                    request.headers().get_all("sec-websocket-version"),
                ) != Some("13")
                {
                    let response = Response::with_status(StatusCode::BAD_REQUEST)
                        .header("sec-websocket-version", b"13".to_vec())
                        .header("connection", b"close".to_vec())
                        .body(fastapi_core::ResponseBody::Bytes(
                            b"Bad Request: unsupported Sec-WebSocket-Version".to_vec(),
                        ));
                    let response_write = response_writer.write_for_method(request_method, response);
                    write_response_with_timeout(
                        &mut stream,
                        response_write,
                        self.config.response_write_timeout,
                    )
                    .await?;
                    return Ok(());
                }

                // Authentication, rate limits, and other application middleware
                // must decide whether to admit the HTTP handshake before 101 is
                // written. Keep their resources on this request for the session.
                let request_version = request.version();
                let response = match timeout_at(deadline, async {
                    let response = app
                        .handle_websocket_upgrade(&ctx, &mut request, &accept)
                        .await;
                    ctx.run_function_cleanups().await;
                    response
                })
                .await
                {
                    Ok(response) => response,
                    Err(_elapsed) => {
                        // Writing the timeout response successfully must not
                        // count abandoned admission work as a successful request.
                        if let Some(tasks) = App::take_background_tasks(&mut request) {
                            tasks.discard_all();
                        }
                        request_timeout_response()
                    }
                };
                let accepted = response.status() == StatusCode::SWITCHING_PROTOCOLS;
                let response_write = if accepted {
                    // Protocol fields belong to the transport. Preserve cookies
                    // and custom middleware headers while emitting one valid handshake.
                    let handshake = response
                        .remove_header("upgrade")
                        .remove_header("connection")
                        .remove_header("sec-websocket-accept")
                        .header("upgrade", b"websocket".to_vec())
                        .header("connection", b"Upgrade".to_vec())
                        .header("sec-websocket-accept", accept.into_bytes());
                    response_writer.write_for_method(request_method, handshake)
                } else {
                    response_writer
                        .write_for_connection(request_method, request_version, response, false)
                        .0
                };
                if let ResponseWrite::Full(ref bytes) = response_write {
                    self.record_bytes_out(bytes.len() as u64);
                }
                let written = write_response_with_timeout(
                    &mut stream,
                    response_write,
                    self.config.response_write_timeout,
                )
                .await
                .map_err(ServerError::Io);
                if !accepted || written.is_err() {
                    return self
                        .finish_retained_request(&ctx, &mut request, written)
                        .await;
                }

                // Hand off any already-read bytes to the websocket layer.
                let buffered = parser.take_buffered();

                // The deadline bounded admission, not the long-lived session.
                // Preserve middleware's dependency cache and cleanup callbacks.
                let ws_ctx = ctx.without_deadline();
                self.retain_request(&ws_ctx);

                let ws = fastapi_core::WebSocket::new(stream, buffered);
                let _ = app.handle_websocket(&ws_ctx, &mut request, ws).await;
                self.finish_retained_request(&ws_ctx, &mut request, Ok(()))
                    .await?;
                return Ok(());
            }

            // Handle Expect: 100-continue, unless the head was admitted
            // before its body and already answered it.
            let expectation = if head_was_admitted {
                ExpectResult::NoExpectation
            } else {
                ExpectHandler::check_expect(&request)
            };
            match expectation {
                ExpectResult::NoExpectation => {}
                ExpectResult::ExpectsContinue => {
                    ctx.trace("Sending 100 Continue for Expect: 100-continue");
                    write_raw_response(
                        &mut stream,
                        CONTINUE_RESPONSE,
                        self.config.response_write_timeout,
                    )
                    .await?;
                }
                ExpectResult::UnknownExpectation(value) => {
                    ctx.trace(&format!("Rejecting unknown Expect value: {}", value));
                    let response = ExpectHandler::expectation_failed(format!(
                        "Unsupported Expect value: {value}"
                    ));
                    let response_write = response_writer.write_for_method(request_method, response);
                    write_response_with_timeout(
                        &mut stream,
                        response_write,
                        self.config.response_write_timeout,
                    )
                    .await?;
                    return Ok(());
                }
            }

            let client_wants_keep_alive = should_keep_alive(&request);
            let mut incoming = Http1RequestIo::new(
                stream,
                &mut request,
                parsed.streaming,
                &self.config,
                body_started,
                Some(Arc::clone(&self.metrics_counters)),
            );
            let result = incoming
                .dispatch(&ctx, async { app.handle(&ctx, &mut request).await })
                .await;
            let keep_alive = client_wants_keep_alive
                && (max_requests == 0 || requests_on_connection < max_requests)
                && !cx.is_cancel_requested()
                && !self.is_draining();
            let Some((next_stream, next_buffered)) = incoming
                .finish_response(
                    &ctx,
                    &mut request,
                    result,
                    keep_alive,
                    self.connection_state.as_deref(),
                    &mut response_writer,
                )
                .await?
            else {
                return Ok(());
            };
            stream = next_stream;
            buffered = next_buffered;
        }
    }

    async fn handle_connection_app_http2(
        &self,
        cx: &Cx,
        stream: TcpStream,
        _peer_addr: SocketAddr,
        preface_started: Option<u64>,
        app: &App,
    ) -> Result<(), ServerError> {
        self.handle_connection_handler_http2(cx, stream, preface_started, app)
            .await
    }

    async fn handle_connection_handler_http2(
        &self,
        cx: &Cx,
        stream: TcpStream,
        preface_started: Option<u64>,
        handler: &dyn fastapi_core::Handler,
    ) -> Result<(), ServerError> {
        let server_limit = self.config.parse_limits.max_request_size;
        let body_limit = handler
            .max_body_size()
            .unwrap_or(server_limit)
            .min(server_limit);
        multiplex_http2(
            cx,
            &self.request_counter,
            stream,
            H2ConnectionConfig {
                config: &self.config,
                preface_started,
                state: self.connection_state.as_deref(),
                server: Some(self),
                body_limit,
                handler_timeout_ms: handler.request_timeout_ms(),
                overrides: handler
                    .dependency_overrides()
                    .unwrap_or_else(|| Arc::new(fastapi_core::DependencyOverrides::new())),
            },
            move |ctx, request, mut cancelled, deadline| {
                let mut request = H2OwnedRequest(Some(request));
                async move {
                    let response = {
                        let mut cancelled = std::pin::pin!(cancelled.wait());
                        until_stopped(
                            cancelled.as_mut(),
                            timeout_at(deadline, async {
                                let response = handler.call(&ctx, request.as_mut()).await;
                                ctx.run_function_cleanups().await;
                                response
                            }),
                        )
                        .await
                        .map(|result| result.unwrap_or_else(|_| request_timeout_response()))
                    };
                    (request.take(), response)
                }
            },
        )
        .await
    }

    /// Handles a single connection using the Handler trait.
    ///
    /// This is a specialized version for trait objects where we cannot use a closure
    /// due to lifetime constraints of BoxFuture.
    async fn handle_connection_handler(
        &self,
        cx: &Cx,
        mut stream: TcpStream,
        _peer_addr: SocketAddr,
        handler: &dyn fastapi_core::Handler,
    ) -> Result<(), ServerError> {
        let remote_addr = RemoteAddr(stream.peer_addr()?.ip());
        let (proto, mut buffered, sniff_started) =
            sniff_protocol(&mut stream, &self.config).await?;
        if !buffered.is_empty() {
            self.record_bytes_in(buffered.len() as u64);
        }
        if proto == SniffedProtocol::Http2PriorKnowledge && self.config.http2_prior_knowledge {
            return self
                .handle_connection_handler_http2(cx, stream, sniff_started, handler)
                .await;
        }

        let mut parser = StatefulParser::new()
            .with_limits(self.config.parse_limits.clone())
            .with_body_config(
                crate::body::BodyConfig::new().with_max_size(
                    handler
                        .max_body_size()
                        .unwrap_or(fastapi_core::DEFAULT_MAX_BODY_SIZE),
                ),
            );
        let mut read_buffer = vec![0u8; self.config.read_buffer_size];
        let mut response_writer = ResponseWriter::new();
        let mut requests_on_connection: usize = 0;
        let max_requests = self.config.max_requests_per_connection;
        let mut head_admitted = false;
        let mut request_started = sniff_started;

        loop {
            // Check for cancellation
            if cx.is_cancel_requested() || self.is_draining() {
                return Ok(());
            }

            // Parse request from connection. The first pass feeds what
            // protocol sniffing read (see process_connection).
            let parse_result = match parse_http1_request(
                &mut parser,
                &std::mem::take(&mut buffered),
                self.config.body_streaming_threshold,
                remote_addr,
            ) {
                Ok(status) => status,
                Err(error) => {
                    return Err(refuse_unparseable(
                        &mut stream,
                        &mut response_writer,
                        &mut read_buffer,
                        &self.config,
                        error,
                    )
                    .await);
                }
            };

            let parsed = match parse_result {
                Some(parsed) => parsed,
                None => {
                    if !head_admitted && let Some(head) = parser.pending_head() {
                        let admission = admit_request_head(
                            &mut stream,
                            &mut response_writer,
                            &mut read_buffer,
                            head,
                            &self.config,
                        )
                        .await?;
                        if admission == HeadAdmission::Refused {
                            return Ok(());
                        }
                        head_admitted = true;
                    }
                    if parser.buffered_len() > 0 && request_started.is_none() {
                        request_started = Some(current_time().as_nanos());
                    }
                    let bytes_read = match read_request_bytes(
                        &mut stream,
                        &mut response_writer,
                        &mut read_buffer,
                        &self.config,
                        &mut request_started,
                    )
                    .await
                    {
                        Ok(read) => read,
                        Err(error) => {
                            if is_read_timeout(&error) {
                                self.metrics_counters
                                    .total_timed_out
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            return Err(error);
                        }
                    };

                    if bytes_read == 0 {
                        return Ok(());
                    }

                    self.record_bytes_in(bytes_read as u64);

                    match parse_http1_request(
                        &mut parser,
                        &read_buffer[..bytes_read],
                        self.config.body_streaming_threshold,
                        remote_addr,
                    ) {
                        Ok(Some(parsed)) => parsed,
                        Ok(None) => continue,
                        Err(error) => {
                            return Err(refuse_unparseable(
                                &mut stream,
                                &mut response_writer,
                                &mut read_buffer,
                                &self.config,
                                error,
                            )
                            .await);
                        }
                    }
                }
            };
            let streamed = parsed.streaming.is_some();
            if streamed {
                if admit_request_head(
                    &mut stream,
                    &mut response_writer,
                    &mut read_buffer,
                    &parsed.request,
                    &self.config,
                )
                .await?
                    == HeadAdmission::Refused
                {
                    return Ok(());
                }
                head_admitted = true;
            }
            let mut request = parsed.request;
            let request_method = request.method();
            let head_was_admitted = std::mem::take(&mut head_admitted);
            let body_started = request_started.take();

            requests_on_connection += 1;

            // Create request context
            let request_id = self.request_counter.fetch_add(1, Ordering::Relaxed);
            let deadline = request_deadline_for_handler(
                cx.now(),
                self.config.request_timeout,
                handler.request_timeout_ms(),
            );
            let request_budget = Budget::new().with_deadline(deadline);
            let request_cx = request_cx_from_parent(cx, request_budget);
            let ctx = RequestContext::with_overrides_and_body_limit(
                request_cx,
                request_id,
                handler.dependency_overrides().unwrap_or_default(),
                handler
                    .max_body_size()
                    .unwrap_or(fastapi_core::DEFAULT_MAX_BODY_SIZE),
            )
            .with_deadline(deadline);

            // Validate Host header
            if let Err(err) = admit_host_header(&mut request, &self.config) {
                let response = err.response().header("connection", b"close".to_vec());
                let response_write = response_writer.write_for_method(request_method, response);
                write_response_with_timeout(
                    &mut stream,
                    response_write,
                    self.config.response_write_timeout,
                )
                .await?;
                return Ok(());
            }

            // Run header-only validators before reading any body bytes.
            if !streamed
                && let Err(response) = self.config.pre_body_validators.validate_all(&request)
            {
                let (response_write, _) = response_writer.write_for_connection(
                    request_method,
                    request.version(),
                    response,
                    false,
                );
                write_response_with_timeout(
                    &mut stream,
                    response_write,
                    self.config.response_write_timeout,
                )
                .await?;
                return Ok(());
            }

            // Handle Expect: 100-continue, unless the head was admitted
            // before its body and already answered it.
            let expectation = if head_was_admitted {
                ExpectResult::NoExpectation
            } else {
                ExpectHandler::check_expect(&request)
            };
            match expectation {
                ExpectResult::NoExpectation => {}
                ExpectResult::ExpectsContinue => {
                    write_raw_response(
                        &mut stream,
                        CONTINUE_RESPONSE,
                        self.config.response_write_timeout,
                    )
                    .await?;
                }
                ExpectResult::UnknownExpectation(_) => {
                    let response =
                        ExpectHandler::expectation_failed("Unsupported Expect value".to_string());
                    let response_write = response_writer.write_for_method(request_method, response);
                    write_response_with_timeout(
                        &mut stream,
                        response_write,
                        self.config.response_write_timeout,
                    )
                    .await?;
                    return Ok(());
                }
            }

            // Determine keep-alive behavior
            let client_wants_keep_alive = should_keep_alive(&request);
            let mut incoming = Http1RequestIo::new(
                stream,
                &mut request,
                parsed.streaming,
                &self.config,
                body_started,
                Some(Arc::clone(&self.metrics_counters)),
            );
            self.retain_request(&ctx);
            let result = incoming
                .dispatch(&ctx, async { handler.call(&ctx, &mut request).await })
                .await;
            let keep_alive = client_wants_keep_alive
                && (max_requests == 0 || requests_on_connection < max_requests)
                && !cx.is_cancel_requested()
                && !self.is_draining();
            let Some((next_stream, next_buffered)) = incoming
                .finish_response(
                    &ctx,
                    &mut request,
                    result,
                    keep_alive,
                    self.connection_state.as_deref(),
                    &mut response_writer,
                )
                .await?
            else {
                return Ok(());
            };
            stream = next_stream;
            buffered = next_buffered;
        }
    }

    /// The main accept loop.
    async fn accept_loop<H, Fut>(
        &self,
        cx: &Cx,
        listener: TcpListener,
        handler: H,
    ) -> Result<(), ServerError>
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.accept_generic_until(cx, listener, &handler, self.wait_for_stop(cx))
            .await?;
        Self::inline_stop_result(cx)
    }
}

/// Snapshot of server metrics at a point in time.
///
/// Returned by [`TcpServer::metrics()`]. All counters are monotonically
/// increasing except `active_connections` which reflects the current gauge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerMetrics {
    /// Current number of active (in-flight) connections.
    pub active_connections: u64,
    /// Total connections accepted since server start.
    pub total_accepted: u64,
    /// Total connections rejected due to connection limit.
    pub total_rejected: u64,
    /// Total requests that timed out.
    pub total_timed_out: u64,
    /// Total requests served since server start.
    pub total_requests: u64,
    /// Total bytes read from clients.
    pub bytes_in: u64,
    /// Total bytes written to clients.
    pub bytes_out: u64,
}

/// Atomic counters backing [`ServerMetrics`].
///
/// These live inside `TcpServer` and are updated as connections are
/// accepted, rejected, or timed out.
#[derive(Debug)]
struct MetricsCounters {
    total_accepted: AtomicU64,
    total_rejected: AtomicU64,
    total_timed_out: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
}

impl MetricsCounters {
    fn new() -> Self {
        Self {
            total_accepted: AtomicU64::new(0),
            total_rejected: AtomicU64::new(0),
            total_timed_out: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
        }
    }
}

impl Default for TcpServer {
    fn default() -> Self {
        Self::new(ServerConfig::default())
    }
}

/// Returns true if the accept error is fatal (should stop the server).
fn is_fatal_accept_error(e: &io::Error) -> bool {
    // These errors indicate the listener itself is broken.
    matches!(
        e.kind(),
        io::ErrorKind::NotConnected | io::ErrorKind::InvalidInput
    )
}

/// Reads data from a TCP stream into a buffer.
///
/// Returns the number of bytes read, or 0 if the connection was closed.
///
/// This is a thin wrapper around [`AsyncRead::poll_read`] exposed for use in
/// custom connection handlers that need low-level stream I/O.
pub async fn read_into_buffer(stream: &mut TcpStream, buffer: &mut [u8]) -> io::Result<usize> {
    use std::future::poll_fn;

    poll_fn(|cx| {
        let mut read_buf = ReadBuf::new(buffer);
        match Pin::new(&mut *stream).poll_read(cx, &mut read_buf) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(read_buf.filled().len())),
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

/// Reads data from a TCP stream with a timeout.
///
/// Uses asupersync's timer system for proper async timeout handling.
/// The timeout is implemented using asupersync's `timeout` future wrapper,
/// which properly integrates with the async runtime's timer driver.
///
/// # Arguments
///
/// * `stream` - The TCP stream to read from
/// * `buffer` - The buffer to read into
/// * `timeout_duration` - Maximum time to wait for data
///
/// # Returns
///
/// * `Ok(n)` - Number of bytes read (0 means connection closed)
/// * `Err(TimedOut)` - Timeout expired with no data
/// * `Err(other)` - IO error from the underlying stream
async fn read_with_timeout(
    stream: &mut TcpStream,
    buffer: &mut [u8],
    timeout_duration: Duration,
) -> io::Result<usize> {
    // Get current time for the timeout calculation
    let now = current_time();

    // Create the read future - we need to box it for Unpin
    let read_future = Box::pin(read_into_buffer(stream, buffer));

    // Wrap with asupersync timeout
    match timeout(now, timeout_duration, read_future).await {
        Ok(result) => result,
        Err(_elapsed) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "keep-alive timeout expired",
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SniffedProtocol {
    Http1,
    Http2PriorKnowledge,
}

/// Sniff whether the connection is HTTP/2 prior-knowledge (h2c preface).
///
/// Returns the inferred protocol, the bytes already read from the stream, and
/// when the first of them arrived (in [`current_time`] nanoseconds), which
/// the HTTP/1.1 loop takes as the start of its first request. Reads wait as
/// [`request_read_wait`] says, so bytes that trickle in still have to arrive
/// by [`ServerConfig::request_read_timeout`]: past it, this returns
/// [`SniffedProtocol::Http1`] with what arrived, and the HTTP/1.1 loop
/// refuses it (408, or 501 once the preface's `PRI` request line is whole).
/// Waiting out the keep-alive timeout is an error.
async fn sniff_protocol(
    stream: &mut TcpStream,
    config: &ServerConfig,
) -> io::Result<(SniffedProtocol, Vec<u8>, Option<u64>)> {
    let mut buffered: Vec<u8> = Vec::new();
    let mut first_byte_at = None;
    let preface = http2::PREFACE;

    while buffered.len() < preface.len() {
        let (limit, deadline_bound) = match request_read_wait(config, first_byte_at) {
            RequestReadWait::Expired => {
                return Ok((SniffedProtocol::Http1, buffered, first_byte_at));
            }
            RequestReadWait::Wait {
                limit,
                deadline_bound,
            } => (limit, deadline_bound),
        };
        let mut tmp = vec![0u8; preface.len() - buffered.len()];
        let read = match limit {
            None => read_into_buffer(stream, &mut tmp).await,
            Some(wait) => read_with_timeout(stream, &mut tmp, wait).await,
        };
        let n = match read {
            Ok(n) => n,
            Err(e) if deadline_bound && e.kind() == io::ErrorKind::TimedOut => {
                return Ok((SniffedProtocol::Http1, buffered, first_byte_at));
            }
            Err(e) => return Err(e),
        };
        if n == 0 {
            // EOF before any meaningful determination; treat as HTTP/1 with whatever we saw.
            return Ok((SniffedProtocol::Http1, buffered, first_byte_at));
        }

        if first_byte_at.is_none() {
            first_byte_at = Some(current_time().as_nanos());
        }
        buffered.extend_from_slice(&tmp[..n]);
        if !preface.starts_with(&buffered) {
            return Ok((SniffedProtocol::Http1, buffered, first_byte_at));
        }
    }

    Ok((
        SniffedProtocol::Http2PriorKnowledge,
        buffered,
        first_byte_at,
    ))
}

const SETTINGS_HEADER_TABLE_SIZE: u16 = 0x1;
const SETTINGS_ENABLE_PUSH: u16 = 0x2;
const SETTINGS_MAX_CONCURRENT_STREAMS: u16 = 0x3;
const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 0x4;
const SETTINGS_MAX_FRAME_SIZE: u16 = 0x5;
const SETTINGS_MAX_HEADER_LIST_SIZE: u16 = 0x6;

#[cfg(test)]
fn apply_http2_settings(max_frame_size: &mut u32, payload: &[u8]) -> Result<(), http2::Http2Error> {
    apply_peer_settings(
        &mut http2::H2FlowControl::new(),
        None,
        max_frame_size,
        payload,
    )
}

fn apply_peer_settings(
    flow_control: &mut http2::H2FlowControl,
    mut stream_send_window: Option<&mut i64>,
    max_frame_size: &mut u32,
    payload: &[u8],
) -> Result<(), http2::Http2Error> {
    // SETTINGS payload is a sequence of (u16 id, u32 value) pairs.
    if !payload.len().is_multiple_of(6) {
        return Err(http2::Http2Error::Protocol(
            "SETTINGS length must be a multiple of 6",
        ));
    }

    for chunk in payload.as_chunks::<6>().0 {
        let id = u16::from_be_bytes([chunk[0], chunk[1]]);
        let value = u32::from_be_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
        match id {
            SETTINGS_HEADER_TABLE_SIZE => {
                // Peer settings constrain our response encoder, not our request
                // decoder. The literal-only encoder uses no dynamic table and
                // already respects every peer limit, including zero.
            }
            SETTINGS_MAX_CONCURRENT_STREAMS => {
                // Informational until the server supports multiplexed streams.
            }
            SETTINGS_INITIAL_WINDOW_SIZE => {
                // SETTINGS_INITIAL_WINDOW_SIZE (RFC 7540 §6.5.2)
                // Must not exceed 2^31 - 1.
                if value > 0x7FFF_FFFF {
                    return Err(http2::Http2Error::Protocol(
                        "SETTINGS_INITIAL_WINDOW_SIZE exceeds maximum",
                    ));
                }
                if let Some(window) = stream_send_window.as_deref_mut() {
                    let delta =
                        i64::from(value) - i64::from(flow_control.peer_initial_window_size());
                    let updated = *window + delta;
                    if updated > MAX_FLOW_CONTROL_WINDOW {
                        return Err(http2::Http2Error::Protocol(
                            "SETTINGS_INITIAL_WINDOW_SIZE change causes stream window to exceed 2^31-1",
                        ));
                    }
                    *window = updated;
                }
                flow_control.set_peer_initial_window_size(value);
            }
            SETTINGS_MAX_FRAME_SIZE => {
                // SETTINGS_MAX_FRAME_SIZE (RFC 7540: 16384..=16777215)
                if !(16_384..=16_777_215).contains(&value) {
                    return Err(http2::Http2Error::Protocol(
                        "invalid SETTINGS_MAX_FRAME_SIZE",
                    ));
                }
                *max_frame_size = value;
            }
            SETTINGS_ENABLE_PUSH if value > 1 => {
                return Err(http2::Http2Error::Protocol(
                    "SETTINGS_ENABLE_PUSH must be 0 or 1",
                ));
            }
            SETTINGS_ENABLE_PUSH => {
                // SETTINGS_ENABLE_PUSH (RFC 7540 §6.5.2): must be 0 or 1.
                // We don't implement server push, so just validate.
            }
            SETTINGS_MAX_HEADER_LIST_SIZE => {
                // Advisory maximum for response headers received by the peer.
                // It must not relax or reduce our inbound decoded-header limit.
            }
            _ => {
                // Ignore unknown/unsupported settings (RFC 7540 §6.5.2).
            }
        }
    }
    Ok(())
}

fn validate_settings_frame(
    stream_id: u32,
    flags: u8,
    payload: &[u8],
) -> Result<bool, http2::Http2Error> {
    const FLAG_ACK: u8 = 0x1;
    if stream_id != 0 {
        return Err(http2::Http2Error::Protocol("SETTINGS must be on stream 0"));
    }

    let is_ack = (flags & FLAG_ACK) != 0;
    if is_ack && !payload.is_empty() {
        return Err(http2::Http2Error::Protocol(
            "SETTINGS ACK frame must have empty payload",
        ));
    }

    Ok(is_ack)
}

fn validate_window_update_payload(payload: &[u8]) -> Result<(), http2::Http2Error> {
    if payload.len() != 4 {
        return Err(http2::Http2Error::Protocol(
            "WINDOW_UPDATE payload must be 4 bytes",
        ));
    }

    let raw = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let increment = raw & 0x7FFF_FFFF;
    if increment == 0 {
        return Err(http2::Http2Error::Protocol(
            "WINDOW_UPDATE increment must be non-zero",
        ));
    }

    Ok(())
}

fn handle_h2_idle_frame(frame: &http2::Frame) -> Result<(), http2::Http2Error> {
    match frame.header.frame_type() {
        http2::FrameType::RstStream => {
            validate_rst_stream_payload(frame.header.stream_id, &frame.payload)
        }
        http2::FrameType::Priority => {
            validate_priority_payload(frame.header.stream_id, &frame.payload)
        }
        http2::FrameType::Data => Err(http2::Http2Error::Protocol(
            "unexpected DATA frame outside active request stream",
        )),
        http2::FrameType::Continuation => Err(http2::Http2Error::Protocol(
            "unexpected CONTINUATION frame outside header block",
        )),
        http2::FrameType::Unknown => Ok(()),
        _ => Ok(()),
    }
}

/// Maximum flow-control window size (2^31 - 1) per RFC 7540 §6.9.1.
const MAX_FLOW_CONTROL_WINDOW: i64 = 0x7FFF_FFFF;

/// Server SETTINGS payload advertising SETTINGS_MAX_CONCURRENT_STREAMS = 1.
/// The server processes streams serially, so advertising this informs clients
/// to avoid opening multiple concurrent streams on one connection.
const SERVER_SETTINGS_PAYLOAD: &[u8] = &[
    0x00, 0x03, // SETTINGS_MAX_CONCURRENT_STREAMS
    0x00, 0x00, 0x00, 0x01, // value = 1
];

/// Maximum accumulated header block size across HEADERS + CONTINUATION frames.
/// Prevents CONTINUATION bomb attacks where an attacker sends unlimited
/// CONTINUATION frames to exhaust server memory before HPACK decoding.
/// Set to 128 KiB — generous enough for legitimate requests while limiting
/// memory exposure (the HPACK decoder enforces its own `max_header_list_size`
/// on the decoded output, defaulting to 64 KiB).
const MAX_HEADER_BLOCK_SIZE: usize = 128 * 1024;

/// Apply a connection-level WINDOW_UPDATE from the peer with overflow detection.
/// Returns `Err(FLOW_CONTROL_ERROR)` if the window would exceed 2^31-1.
fn apply_send_conn_window_update(
    fc: &mut http2::H2FlowControl,
    increment: u32,
) -> Result<(), http2::Http2Error> {
    let new_window = fc.send_conn_window() + i64::from(increment);
    if new_window > MAX_FLOW_CONTROL_WINDOW {
        return Err(http2::Http2Error::Protocol(
            "WINDOW_UPDATE causes flow-control window to exceed 2^31-1",
        ));
    }
    fc.peer_window_update_connection(increment);
    Ok(())
}

fn apply_peer_window_update_for_send(
    flow_control: &mut http2::H2FlowControl,
    stream_send_window: &mut i64,
    current_stream_id: u32,
    frame_stream_id: u32,
    payload: &[u8],
) -> Result<(), http2::Http2Error> {
    validate_window_update_payload(payload)?;

    let increment =
        u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & 0x7FFF_FFFF;
    if frame_stream_id == 0 {
        apply_send_conn_window_update(flow_control, increment)?;
    } else if frame_stream_id == current_stream_id {
        let new_window = *stream_send_window + i64::from(increment);
        if new_window > MAX_FLOW_CONTROL_WINDOW {
            return Err(http2::Http2Error::Protocol(
                "WINDOW_UPDATE causes flow-control window to exceed 2^31-1",
            ));
        }
        *stream_send_window = new_window;
    }

    Ok(())
}

/// Build the 4-byte WINDOW_UPDATE payload for a given increment.
fn window_update_payload(increment: u32) -> [u8; 4] {
    (increment & 0x7FFF_FFFF).to_be_bytes()
}

/// Send WINDOW_UPDATE frames for both connection and stream levels after
/// receiving DATA. Returns early on zero increments.
async fn send_window_updates(
    framed: &mut http2::FramedH2,
    conn_increment: u32,
    stream_id: u32,
    stream_increment: u32,
) -> Result<(), http2::Http2Error> {
    if conn_increment > 0 {
        let payload = window_update_payload(conn_increment);
        framed
            .write_frame(http2::FrameType::WindowUpdate, 0, 0, &payload)
            .await?;
    }
    if stream_increment > 0 {
        let payload = window_update_payload(stream_increment);
        framed
            .write_frame(http2::FrameType::WindowUpdate, 0, stream_id, &payload)
            .await?;
    }
    Ok(())
}

/// HTTP/2 error codes (RFC 7540 §7).
#[allow(dead_code)]
mod h2_error_code {
    pub const NO_ERROR: u32 = 0x0;
    pub const PROTOCOL_ERROR: u32 = 0x1;
    pub const INTERNAL_ERROR: u32 = 0x2;
    pub const FLOW_CONTROL_ERROR: u32 = 0x3;
    pub const SETTINGS_TIMEOUT: u32 = 0x4;
    pub const STREAM_CLOSED: u32 = 0x5;
    pub const FRAME_SIZE_ERROR: u32 = 0x6;
    pub const REFUSED_STREAM: u32 = 0x7;
    pub const CANCEL: u32 = 0x8;
    pub const ENHANCE_YOUR_CALM: u32 = 0xb;
}

/// Validate an incoming GOAWAY frame: payload must be at least 8 bytes (RFC 7540 §6.8).
fn validate_goaway_payload(payload: &[u8]) -> Result<(), http2::Http2Error> {
    if payload.len() < 8 {
        return Err(http2::Http2Error::Protocol(
            "GOAWAY payload must be at least 8 bytes",
        ));
    }
    Ok(())
}

/// Build the GOAWAY frame payload: last-stream-id (4 bytes) + error-code (4 bytes).
fn goaway_payload(last_stream_id: u32, error_code: u32) -> [u8; 8] {
    let mut buf = [0u8; 8];
    buf[..4].copy_from_slice(&(last_stream_id & 0x7FFF_FFFF).to_be_bytes());
    buf[4..].copy_from_slice(&error_code.to_be_bytes());
    buf
}

/// Send a GOAWAY frame on the connection. GOAWAY is always sent on stream 0.
async fn send_goaway(
    framed: &mut http2::FramedH2,
    last_stream_id: u32,
    error_code: u32,
) -> Result<(), http2::Http2Error> {
    let payload = goaway_payload(last_stream_id, error_code);
    framed
        .write_frame(http2::FrameType::Goaway, 0, 0, &payload)
        .await
}

fn validate_rst_stream_payload(stream_id: u32, payload: &[u8]) -> Result<(), http2::Http2Error> {
    if stream_id == 0 {
        return Err(http2::Http2Error::Protocol(
            "RST_STREAM must not be on stream 0",
        ));
    }
    if payload.len() != 4 {
        return Err(http2::Http2Error::Protocol(
            "RST_STREAM payload must be 4 bytes",
        ));
    }
    Ok(())
}

fn validate_priority_payload(stream_id: u32, payload: &[u8]) -> Result<(), http2::Http2Error> {
    if stream_id == 0 {
        return Err(http2::Http2Error::Protocol(
            "PRIORITY must not be on stream 0",
        ));
    }

    if payload.len() != 5 {
        return Err(http2::Http2Error::Protocol(
            "PRIORITY payload must be 5 bytes",
        ));
    }

    let dependency_raw = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let dependency_stream_id = dependency_raw & 0x7FFF_FFFF;
    if dependency_stream_id == stream_id {
        return Err(http2::Http2Error::Protocol(
            "PRIORITY stream dependency must not reference itself",
        ));
    }

    Ok(())
}

fn extract_header_block_fragment(
    flags: u8,
    payload: &[u8],
) -> Result<(bool, Vec<u8>), http2::Http2Error> {
    const FLAG_END_STREAM: u8 = 0x1;
    const FLAG_PADDED: u8 = 0x8;
    const FLAG_PRIORITY: u8 = 0x20;

    let end_stream = (flags & FLAG_END_STREAM) != 0;
    let mut idx = 0usize;

    let pad_len = if (flags & FLAG_PADDED) != 0 {
        if payload.is_empty() {
            return Err(http2::Http2Error::Protocol(
                "HEADERS PADDED set with empty payload",
            ));
        }
        let v = payload[0] as usize;
        idx += 1;
        v
    } else {
        0
    };

    if (flags & FLAG_PRIORITY) != 0 {
        // 5 bytes priority fields: dep(4) + weight(1)
        if payload.len().saturating_sub(idx) < 5 {
            return Err(http2::Http2Error::Protocol(
                "HEADERS PRIORITY set but too short",
            ));
        }
        idx += 5;
    }

    if payload.len() < idx {
        return Err(http2::Http2Error::Protocol("invalid HEADERS payload"));
    }
    let frag = &payload[idx..];
    if frag.len() < pad_len {
        return Err(http2::Http2Error::Protocol(
            "invalid HEADERS padding length",
        ));
    }
    let end = frag.len() - pad_len;
    Ok((end_stream, frag[..end].to_vec()))
}

fn extract_data_payload(flags: u8, payload: &[u8]) -> Result<(&[u8], bool), http2::Http2Error> {
    const FLAG_END_STREAM: u8 = 0x1;
    const FLAG_PADDED: u8 = 0x8;

    let end_stream = (flags & FLAG_END_STREAM) != 0;
    if (flags & FLAG_PADDED) == 0 {
        return Ok((payload, end_stream));
    }
    if payload.is_empty() {
        return Err(http2::Http2Error::Protocol(
            "DATA PADDED set with empty payload",
        ));
    }
    let pad_len = payload[0] as usize;
    let data = &payload[1..];
    if data.len() < pad_len {
        return Err(http2::Http2Error::Protocol("invalid DATA padding length"));
    }
    Ok((&data[..data.len() - pad_len], end_stream))
}

/// A decoded request head whose framing metadata has been validated before
/// duplicate fields are combined for the application.
#[derive(Debug)]
struct H2RequestHead {
    request: Request,
    content_length: Option<usize>,
}

/// Apply local HTTP field policy after the complete section has updated HPACK.
/// The decoder's independent hard limit bounds temporary allocation, including
/// indexed fields and Huffman expansion, before these stream-local checks run.
/// Initial fields and trailers each have their own count/section limit, as in
/// HTTP/1; their combined size is charged to the total request budget separately.
fn h2_field_section_size(
    fields: &http2::HeaderList,
    limits: &ParseLimits,
) -> Result<usize, ParseError> {
    if fields.len() > limits.max_header_count {
        return Err(ParseError::TooManyHeaders);
    }
    let mut total = 0usize;
    for (name, value) in fields {
        let bytes = name
            .len()
            .checked_add(value.len())
            .ok_or(ParseError::HeaderLineTooLong)?;
        if bytes
            .checked_add(2)
            .is_none_or(|line| line > limits.max_header_line_len)
        {
            return Err(ParseError::HeaderLineTooLong);
        }
        total = total
            .checked_add(bytes)
            .and_then(|size| size.checked_add(32))
            .filter(|&size| size <= limits.max_headers_size)
            .ok_or(ParseError::HeadersTooLarge)?;
    }
    Ok(total)
}

fn h2_request_head_size(
    fields: &http2::HeaderList,
    limits: &ParseLimits,
) -> Result<usize, ParseError> {
    let bytes = h2_field_section_size(fields, limits)?;
    if fields
        .iter()
        .any(|(name, value)| name == b":path" && value.len() > limits.max_request_line_len)
    {
        return Err(ParseError::RequestLineTooLong);
    }
    if bytes > limits.max_request_size {
        return Err(ParseError::TooLarge);
    }
    Ok(bytes)
}

/// Validate decoded trailers independently of HPACK. Message errors reset one
/// stream; decoding errors remain fatal to the shared compression context.
fn decode_h2_request_trailers(
    end_stream: bool,
    fields: http2::HeaderList,
) -> Result<fastapi_core::Headers, http2::Http2Error> {
    if !end_stream {
        return Err(http2::Http2Error::Protocol("trailers must end the stream"));
    }
    let mut trailers = fastapi_core::Headers::default();
    for (name, value) in fields {
        // Pseudo-fields contain ':' and fail regular field-name validation.
        let name = h2_regular_field_name(name)?;
        validate_h2_field_value(&value)?;
        // These fields govern framing, routing, authentication, or how
        // the request is processed before its content has been received.
        if is_h2_forbidden_header_name(&name)
            || matches!(
                name.as_str(),
                "content-length"
                    | "host"
                    | "trailer"
                    | "expect"
                    | "max-forwards"
                    | "authorization"
                    | "proxy-authorization"
                    | "cookie"
                    | "range"
                    | "if-match"
                    | "if-none-match"
                    | "if-modified-since"
                    | "if-unmodified-since"
                    | "if-range"
                    | "content-encoding"
                    | "content-type"
                    | "content-range"
            )
        {
            return Err(http2::Http2Error::Protocol(
                "field is forbidden in request trailers",
            ));
        }
        trailers.append(name, value);
    }
    Ok(trailers)
}

fn request_from_h2_headers(headers: http2::HeaderList) -> Result<H2RequestHead, http2::Http2Error> {
    let mut method: Option<fastapi_core::Method> = None;
    let mut path: Option<String> = None;
    let mut scheme: Option<String> = None;
    let mut authority: Option<Vec<u8>> = None;
    let mut host: Option<Vec<u8>> = None;
    let mut content_length = None;
    let mut saw_regular_headers = false;

    let mut req_headers: Vec<(String, Vec<u8>)> = Vec::new();

    for (name, value) in headers {
        validate_h2_field_value(&value)?;
        if name.starts_with(b":") {
            if saw_regular_headers {
                return Err(http2::Http2Error::Protocol(
                    "pseudo-headers must appear before regular headers",
                ));
            }
            match name.as_slice() {
                b":method" => {
                    if method.is_some() {
                        return Err(http2::Http2Error::Protocol(
                            "duplicate :method pseudo-header",
                        ));
                    }
                    if value == b"CONNECT" {
                        // The server does not implement CONNECT tunnels or
                        // negotiate the extended CONNECT protocol. Reject a
                        // valid CONNECT explicitly instead of requiring :path.
                        return Err(http2::Http2Error::Protocol(
                            "CONNECT tunneling is not supported",
                        ));
                    }
                    method = Some(fastapi_core::Method::from_bytes(&value).ok_or(
                        http2::Http2Error::Protocol("invalid or unsupported :method"),
                    )?);
                }
                b":path" => {
                    if path.is_some() {
                        return Err(http2::Http2Error::Protocol("duplicate :path pseudo-header"));
                    }
                    let s = std::str::from_utf8(&value)
                        .map_err(|_| http2::Http2Error::Protocol("non-utf8 :path"))?;
                    path = Some(s.to_string());
                }
                b":authority" => {
                    if authority.is_some() {
                        return Err(http2::Http2Error::Protocol(
                            "duplicate :authority pseudo-header",
                        ));
                    }
                    authority = Some(value);
                }
                b":scheme" => {
                    if scheme.is_some() {
                        return Err(http2::Http2Error::Protocol(
                            "duplicate :scheme pseudo-header",
                        ));
                    }
                    if !value.first().is_some_and(u8::is_ascii_alphabetic)
                        || !value.iter().all(|byte| {
                            byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')
                        })
                    {
                        return Err(http2::Http2Error::Protocol("invalid :scheme"));
                    }
                    // URI schemes are case-insensitive and need not be http(s).
                    scheme = Some(String::from_utf8(value).expect("ASCII URI scheme"));
                }
                _ => return Err(http2::Http2Error::Protocol("unknown pseudo-header")),
            }
            continue;
        }

        saw_regular_headers = true;
        let name = h2_regular_field_name(name)?;
        if is_h2_forbidden_header_name(&name) && name != "te" {
            return Err(http2::Http2Error::Protocol(
                "connection-specific header is forbidden in HTTP/2",
            ));
        }
        match name.as_str() {
            "host" => {
                if host.replace(value).is_some() {
                    return Err(http2::Http2Error::Protocol("duplicate Host header"));
                }
            }
            "content-length" => {
                for length in value.split(|byte| *byte == b',') {
                    let length = length.trim_ascii();
                    if length.is_empty() || !length.iter().all(u8::is_ascii_digit) {
                        return Err(http2::Http2Error::Protocol("invalid content-length"));
                    }
                    let length = length
                        .iter()
                        .try_fold(0usize, |total, digit| {
                            total
                                .checked_mul(10)?
                                .checked_add(usize::from(digit - b'0'))
                        })
                        .ok_or(http2::Http2Error::Protocol("content-length overflow"))?;
                    if content_length.is_some_and(|previous| previous != length) {
                        return Err(http2::Http2Error::Protocol(
                            "conflicting content-length values",
                        ));
                    }
                    content_length = Some(length);
                }
            }
            "te" => {
                if !value
                    .split(|byte| *byte == b',')
                    .all(|coding| coding.trim_ascii().eq_ignore_ascii_case(b"trailers"))
                {
                    return Err(http2::Http2Error::Protocol(
                        "HTTP/2 TE must contain only trailers",
                    ));
                }
                req_headers.push((name, value));
            }
            _ => req_headers.push((name, value)),
        }
    }

    let method = method.ok_or(http2::Http2Error::Protocol("missing :method"))?;
    let scheme = scheme.ok_or(http2::Http2Error::Protocol("missing :scheme"))?;
    let raw_path = path.ok_or(http2::Http2Error::Protocol("missing :path"))?;
    let is_http = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    if raw_path == "*" {
        if method != Method::Options {
            return Err(http2::Http2Error::Protocol(
                "asterisk :path requires OPTIONS",
            ));
        }
    } else if (!raw_path.starts_with('/') && (is_http || !raw_path.is_empty()))
        || !valid_h2_uri_component(raw_path.as_bytes(), b"/:@?")
    {
        return Err(http2::Http2Error::Protocol("invalid :path"));
    }

    let authority_key = authority
        .as_deref()
        .map(|value| {
            normalized_h2_authority(value, &scheme, !is_http)
                .ok_or(http2::Http2Error::Protocol("invalid :authority"))
        })
        .transpose()?;
    let host_key = host
        .as_deref()
        .map(|value| {
            normalized_h2_authority(value, &scheme, false)
                .ok_or(http2::Http2Error::Protocol("invalid Host header"))
        })
        .transpose()?;
    if let (Some(authority_key), Some(host_key)) = (authority_key, host_key)
        && authority_key != host_key
    {
        return Err(http2::Http2Error::Protocol("Host and :authority disagree"));
    }
    // Routing must see the same once-decoded path as HTTP/1. Keep the original
    // target separately for redirects and consumers that need its exact bytes.
    let mut req = Request::from_target(method, raw_path)
        .map_err(|_| http2::Http2Error::Protocol("invalid UTF-8 in decoded :path"))?;
    req.set_version(fastapi_core::HttpVersion::Http2);

    // :authority is authoritative even when an equivalent Host was supplied.
    // Host-only requests are valid when translated from HTTP/1.x.
    if let Some(auth) = authority.or(host) {
        req.headers_mut().insert("host", auth);
    }
    if let Some(length) = content_length {
        req.headers_mut()
            .insert("content-length", length.to_string().into_bytes());
    }

    for (n, v) in req_headers {
        // Preserve the existing scalar view, including RFC 9113's Cookie join,
        // while retaining raw occurrence boundaries for typed list extraction.
        let separator = if n == "cookie" { b"; " } else { b", " };
        req.headers_mut().append_with_separator(n, v, separator);
    }

    Ok(H2RequestHead {
        request: req,
        content_length,
    })
}

fn h2_regular_field_name(name: Vec<u8>) -> Result<String, http2::Http2Error> {
    if name.is_empty() || !name.iter().copied().all(is_h2_field_name_byte) {
        return Err(http2::Http2Error::Protocol("invalid HTTP/2 header name"));
    }
    Ok(String::from_utf8(name).expect("lowercase ASCII header name"))
}

fn is_h2_field_name_byte(byte: u8) -> bool {
    matches!(byte,
        b'a'..=b'z' | b'0'..=b'9' | b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' |
        b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
    )
}

fn validate_h2_field_value(value: &[u8]) -> Result<(), http2::Http2Error> {
    // RFC 9113 section 8.2.1 additionally disallows edge whitespace. Empty
    // ordinary fields, internal HTAB, and opaque obs-text bytes remain valid.
    if value
        .first()
        .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        || value
            .last()
            .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        || value
            .iter()
            .any(|byte| *byte == 0x7f || (*byte < 0x20 && *byte != b'\t'))
    {
        return Err(http2::Http2Error::Protocol("invalid HTTP/2 header value"));
    }
    Ok(())
}

fn is_uri_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

fn is_uri_sub_delim(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'='
    )
}

/// Validate RFC 3986 characters without decoding path/query octets.
fn valid_h2_uri_component(mut value: &[u8], extra: &[u8]) -> bool {
    while let Some((&byte, rest)) = value.split_first() {
        if byte == b'%' {
            if rest.len() < 2 || !rest[..2].iter().all(u8::is_ascii_hexdigit) {
                return false;
            }
            value = &rest[2..];
        } else if is_uri_unreserved(byte) || is_uri_sub_delim(byte) || extra.contains(&byte) {
            value = rest;
        } else {
            return false;
        }
    }
    true
}

/// Normalize only for comparing Host with :authority. URI syntax is broader
/// than DNS host policy; admission still validates the chosen authority.
fn normalized_h2_authority(value: &[u8], scheme: &str, allow_userinfo: bool) -> Option<String> {
    let value = std::str::from_utf8(value).ok()?;
    let (userinfo, host_port) = match value.split_once('@') {
        Some((userinfo, host_port)) => {
            if !allow_userinfo || !valid_h2_uri_component(userinfo.as_bytes(), b":") {
                return None;
            }
            (Some(userinfo), host_port)
        }
        None => (None, value),
    };
    let (host, port) = if let Some(literal) = host_port.strip_prefix('[') {
        let (address, tail) = literal.split_once(']')?;
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':')?)
        };
        let address = if let Ok(ip) = address.parse::<std::net::Ipv6Addr>() {
            ip.to_string()
        } else {
            let future = address
                .strip_prefix('v')
                .or_else(|| address.strip_prefix('V'))?;
            let (version, address) = future.split_once('.')?;
            if version.is_empty()
                || !version.bytes().all(|byte| byte.is_ascii_hexdigit())
                || address.is_empty()
                || !address
                    .bytes()
                    .all(|byte| is_uri_unreserved(byte) || is_uri_sub_delim(byte) || byte == b':')
            {
                return None;
            }
            format!(
                "v{}.{}",
                version.to_ascii_lowercase(),
                address.to_ascii_lowercase()
            )
        };
        (format!("[{address}]"), port)
    } else {
        let (host, port) = host_port
            .split_once(':')
            .map_or((host_port, None), |(host, port)| (host, Some(port)));
        if !valid_h2_uri_component(host.as_bytes(), b"") {
            return None;
        }
        // Normalize percent encodings of unreserved bytes as well as host case.
        let mut normalized = String::with_capacity(host.len());
        let mut bytes = host.as_bytes();
        while let Some((&byte, rest)) = bytes.split_first() {
            if byte == b'%' {
                let hex = std::str::from_utf8(&rest[..2]).ok()?;
                let decoded = u8::from_str_radix(hex, 16).ok()?;
                if is_uri_unreserved(decoded) {
                    normalized.push(char::from(decoded.to_ascii_lowercase()));
                } else {
                    normalized.push('%');
                    normalized.push_str(&hex.to_ascii_uppercase());
                }
                bytes = &rest[2..];
            } else {
                normalized.push(char::from(byte.to_ascii_lowercase()));
                bytes = rest;
            }
        }
        (normalized, port)
    };
    if host.is_empty()
        && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
    {
        return None;
    }
    let port = match port {
        Some(port) if !port.bytes().all(|byte| byte.is_ascii_digit()) => return None,
        Some("") | None => None,
        Some(port) => {
            let port = port.trim_start_matches('0');
            let port = if port.is_empty() { "0" } else { port };
            if (scheme.eq_ignore_ascii_case("http") && port == "80")
                || (scheme.eq_ignore_ascii_case("https") && port == "443")
            {
                None
            } else {
                Some(port)
            }
        }
    };
    let mut normalized = userinfo.map_or_else(String::new, |userinfo| format!("{userinfo}@"));
    normalized.push_str(&host);
    if let Some(port) = port {
        normalized.push(':');
        normalized.push_str(port);
    }
    Some(normalized)
}

fn is_h2_forbidden_header_name(name: &str) -> bool {
    // RFC 7540: connection-specific headers are not permitted in HTTP/2.
    // We conservatively drop common hop-by-hop headers here.
    name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("keep-alive")
        || name.eq_ignore_ascii_case("proxy-connection")
        || name.eq_ignore_ascii_case("transfer-encoding")
        || name.eq_ignore_ascii_case("upgrade")
        || name.eq_ignore_ascii_case("te")
}

fn response_write_deadline(progress: Time, interval: Duration) -> Option<Time> {
    (!interval.is_zero()).then(|| {
        Time::from_nanos(
            progress
                .as_nanos()
                .saturating_add(u64::try_from(interval.as_nanos()).unwrap_or(u64::MAX)),
        )
    })
}

fn response_write_timeout_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "response output idle timeout exceeded",
    )
}

/// Only pending transport writes carry an idle timer. Producer polling happens
/// outside this wrapper, so a quiet event stream cannot consume its write budget.
struct ResponseTimeoutWriter<'a, W> {
    inner: &'a mut W,
    interval: Duration,
    deadline: Option<Time>,
    timer: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl<'a, W> ResponseTimeoutWriter<'a, W> {
    fn new(inner: &'a mut W, interval: Duration) -> Self {
        Self {
            inner,
            interval,
            deadline: None,
            timer: None,
        }
    }

    fn expired(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| current_time() >= deadline)
    }

    fn progress(&mut self) {
        self.deadline = None;
        self.timer = None;
    }

    fn poll_timeout(&mut self, task: &mut std::task::Context<'_>) -> bool {
        if self.interval.is_zero() {
            return false;
        }
        if self.deadline.is_none() {
            let deadline = response_write_deadline(current_time(), self.interval)
                .expect("nonzero write timeout");
            self.deadline = Some(deadline);
            self.timer = Some(Box::pin(async move {
                let _ = timeout_at(deadline, std::future::pending::<()>()).await;
            }));
        }
        self.expired()
            || self
                .timer
                .as_mut()
                .is_some_and(|timer| timer.as_mut().poll(task).is_ready())
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ResponseTimeoutWriter<'_, W> {
    fn poll_write(
        self: Pin<&mut Self>,
        task: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.expired() {
            return Poll::Ready(Err(response_write_timeout_error()));
        }
        match Pin::new(&mut *this.inner).poll_write(task, bytes) {
            Poll::Pending if this.poll_timeout(task) => {
                Poll::Ready(Err(response_write_timeout_error()))
            }
            Poll::Ready(Ok(count)) if count != 0 => {
                this.progress();
                Poll::Ready(Ok(count))
            }
            result => result,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, task: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.expired() {
            return Poll::Ready(Err(response_write_timeout_error()));
        }
        match Pin::new(&mut *this.inner).poll_flush(task) {
            Poll::Pending if this.poll_timeout(task) => {
                Poll::Ready(Err(response_write_timeout_error()))
            }
            Poll::Ready(Ok(())) => {
                this.progress();
                Poll::Ready(Ok(()))
            }
            result => result,
        }
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        task: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.expired() {
            return Poll::Ready(Err(response_write_timeout_error()));
        }
        match Pin::new(&mut *this.inner).poll_shutdown(task) {
            Poll::Pending if this.poll_timeout(task) => {
                Poll::Ready(Err(response_write_timeout_error()))
            }
            Poll::Ready(Ok(())) => {
                this.progress();
                Poll::Ready(Ok(()))
            }
            result => result,
        }
    }
}

async fn write_response_with_timeout<W: AsyncWrite + Unpin>(
    stream: &mut W,
    response: ResponseWrite,
    interval: Duration,
) -> io::Result<()> {
    write_response(&mut ResponseTimeoutWriter::new(stream, interval), response).await
}

/// Writes already-encoded bytes, including 100 Continue, with the same idle
/// timeout as complete application responses.
async fn write_raw_response(
    stream: &mut TcpStream,
    bytes: &[u8],
    interval: Duration,
) -> io::Result<()> {
    let mut writer = ResponseTimeoutWriter::new(stream, interval);
    write_all(&mut writer, bytes).await?;
    std::future::poll_fn(|cx| Pin::new(&mut writer).poll_flush(cx)).await?;
    Ok(())
}

/// Writes a response to a TCP stream.
///
/// Handles both full (buffered) and streaming (chunked) responses.
/// Flushes the stream after all data has been written.
pub async fn write_response<W: AsyncWrite + Unpin>(
    stream: &mut W,
    response: ResponseWrite,
) -> io::Result<()> {
    use std::future::poll_fn;

    match response {
        ResponseWrite::Full(bytes) => {
            write_all(stream, &bytes).await?;
        }
        ResponseWrite::Stream(mut encoder) => {
            // Write chunks as they become available
            loop {
                let chunk = poll_fn(|cx| Pin::new(&mut encoder).poll_next(cx)).await;
                match chunk {
                    Some(Ok(bytes)) => {
                        write_all(stream, &bytes).await?;
                    }
                    Some(Err(error)) => return Err(error.into_io_error()),
                    None => break,
                }
            }
        }
    }

    // Flush the stream
    poll_fn(|cx| Pin::new(&mut *stream).poll_flush(cx)).await?;

    Ok(())
}

/// Writes all bytes to a stream, looping until the entire buffer is consumed.
pub async fn write_all<W: AsyncWrite + Unpin>(stream: &mut W, mut buf: &[u8]) -> io::Result<()> {
    use std::future::poll_fn;

    while !buf.is_empty() {
        let n = poll_fn(|cx| Pin::new(&mut *stream).poll_write(cx, buf)).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        buf = &buf[n..];
    }
    Ok(())
}

// Connection header handling moved to crate::connection module

// ============================================================================
// Synchronous Server (for compatibility)
// ============================================================================

/// Synchronous HTTP server for request/response conversion.
///
/// This is a simpler, non-async server that just provides parsing and
/// serialization utilities. It's useful for testing or when you don't
/// need full async TCP handling.
pub struct Server {
    parser: Parser,
}

impl Server {
    /// Create a new server.
    #[must_use]
    pub fn new() -> Self {
        Self {
            parser: Parser::new(),
        }
    }

    /// Parse a request from bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if the request is malformed.
    pub fn parse_request(&self, bytes: &[u8]) -> Result<Request, ParseError> {
        self.parser.parse(bytes)
    }

    /// Parse one complete request and return the offset of the next message.
    ///
    /// # Errors
    ///
    /// Returns an error for an incomplete, malformed or oversized request.
    pub fn parse_request_with_consumed(
        &self,
        bytes: &[u8],
    ) -> Result<(Request, usize), ParseError> {
        self.parser.parse_with_consumed(bytes)
    }

    /// Write a response to bytes.
    #[must_use]
    pub fn write_response(&self, response: Response) -> ResponseWrite {
        let mut writer = ResponseWriter::new();
        writer.write(response)
    }
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    fn http1_input_fixture(
        bytes: Vec<u8>,
        body_length: BodyLength,
        max: usize,
    ) -> (
        Http1IncomingBody,
        fastapi_core::Body,
        OwnedWriteHalf,
        std::net::TcpStream,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let (reader, writer) = TcpStream::try_from(server).unwrap().into_split();
        let last_read = Arc::new(AtomicU64::new(current_time().as_nanos()));
        let reader = Http1BodyReader {
            reader,
            last_read: Arc::clone(&last_read),
            metrics: None,
        };
        let config = StreamingBodyConfig::new().with_max_size(max);
        let (owner, body) = match body_length {
            BodyLength::ContentLength(length) => {
                IncomingBodyOwner::content_length(bytes, reader, length, &config)
            }
            BodyLength::Chunked => IncomingBodyOwner::chunked(
                bytes,
                reader,
                &config,
                usize::MAX,
                &ParseLimits::default(),
            ),
            _ => panic!("fixture requires body framing"),
        };
        (
            Http1IncomingBody {
                owner,
                last_read,
                started: 0,
            },
            body,
            writer,
            client,
        )
    }

    #[test]
    fn expired_upload_deadline_wins_before_ready_response_work() {
        let (input, _body, _write, _client) =
            http1_input_fixture(vec![b'a'], BodyLength::ContentLength(2), 2);
        let config = ServerConfig::new("127.0.0.1:0")
            .with_keep_alive_timeout(Duration::ZERO)
            .with_request_read_timeout(Duration::from_nanos(1));
        let polled = AtomicBool::new(false);
        let mut operation = std::pin::pin!(with_http1_body(Some(&input), &config, async {
            polled.store(true, Ordering::SeqCst);
        }));
        let mut task = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(matches!(
            operation.as_mut().poll(&mut task),
            Poll::Ready(Err(Http1DispatchError::RequestReadTimeout))
        ));
        assert!(!polled.load(Ordering::SeqCst));
    }

    #[test]
    fn complete_initial_upload_buffer_has_no_application_consumption_deadline() {
        let (input, _body, _write, _client) =
            http1_input_fixture(b"ab".to_vec(), BodyLength::ContentLength(2), 2);
        assert!(
            !input.owner.is_complete(),
            "application has not consumed the buffer"
        );
        let config = ServerConfig::new("127.0.0.1:0")
            .with_keep_alive_timeout(Duration::ZERO)
            .with_request_read_timeout(Duration::from_nanos(1));
        let mut operation = std::pin::pin!(with_http1_body(Some(&input), &config, async { 7 }));
        let mut task = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(matches!(
            operation.as_mut().poll(&mut task),
            Poll::Ready(Ok(7))
        ));
    }

    #[test]
    fn buffered_chunked_failure_wins_before_handler_invocation() {
        for wire in [b"G\r\n".as_slice(), b"2\r\n".as_slice()] {
            let (input, _body, _write, _client) =
                http1_input_fixture(wire.to_vec(), BodyLength::Chunked, 1);
            assert!(input.owner.error().is_some());
            let config = ServerConfig::new("127.0.0.1:0");
            let called = AtomicBool::new(false);
            let mut operation = std::pin::pin!(with_http1_body(Some(&input), &config, async {
                called.store(true, Ordering::SeqCst);
                Response::ok()
            }));
            let mut task = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(matches!(
                operation.as_mut().poll(&mut task),
                Poll::Ready(Err(Http1DispatchError::Body(
                    RequestBodyStreamError::InvalidFraming(_)
                        | RequestBodyStreamError::TooLarge { .. }
                )))
            ));
            assert!(!called.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn complete_chunked_buffer_has_no_application_consumption_deadline() {
        let (input, _body, _write, _client) = http1_input_fixture(
            b"1\r\na\r\n0\r\nX-Checksum: yes\r\n\r\n".to_vec(),
            BodyLength::Chunked,
            1,
        );
        assert!(!input.owner.is_complete());
        let config = ServerConfig::new("127.0.0.1:0")
            .with_keep_alive_timeout(Duration::ZERO)
            .with_request_read_timeout(Duration::from_nanos(1));
        let mut operation = std::pin::pin!(with_http1_body(Some(&input), &config, async { 7 }));
        let mut task = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(matches!(
            operation.as_mut().poll(&mut task),
            Poll::Ready(Ok(7))
        ));
    }

    #[test]
    fn late_upload_failure_replaces_an_unwritten_response_with_refusal() {
        use std::io::Read;

        for (body_length, buffered, max_body_size, expires, status) in [
            (BodyLength::ContentLength(2), b"a".as_slice(), 2, true, 408),
            (BodyLength::Chunked, b"G\r\n".as_slice(), 4, false, 400),
            (
                BodyLength::Chunked,
                b"2\r\nab\r\n0\r\n\r\n".as_slice(),
                1,
                false,
                413,
            ),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let (server, _) = listener.accept().unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let config = ServerConfig::new("127.0.0.1:0")
                .with_keep_alive_timeout(Duration::ZERO)
                .with_request_read_timeout(if expires {
                    Duration::from_nanos(1)
                } else {
                    Duration::ZERO
                });
            let mut request = Request::new(Method::Post, "/");
            let incoming = Http1RequestIo::new(
                TcpStream::try_from(server).unwrap(),
                &mut request,
                Some(Http1StreamingBody {
                    body_length,
                    max_body_size,
                    max_wire_size: usize::MAX,
                    buffered: buffered.to_vec(),
                }),
                &config,
                Some(0),
                None,
            );
            if !expires {
                let (mut body, _) = request.take_body().into_stream().unwrap();
                assert!(matches!(
                    block_on(std::future::poll_fn(|task| body.as_mut().poll_next(task))),
                    Some(Err(_))
                ));
                drop(body);
            }
            let ctx = RequestContext::new(Cx::for_testing(), 1);
            let mut writer = ResponseWriter::new();
            let result = block_on(incoming.finish_response(
                &ctx,
                &mut request,
                Ok(Response::ok().body(fastapi_core::ResponseBody::Bytes(
                    b"must not escape".to_vec(),
                ))),
                true,
                None,
                &mut writer,
            ));
            assert!(result.is_err());
            let mut bytes = Vec::new();
            client.read_to_end(&mut bytes).unwrap();
            assert!(bytes.starts_with(format!("HTTP/1.1 {status}").as_bytes()));
            assert!(!String::from_utf8_lossy(&bytes).contains("must not escape"));
        }
    }

    #[test]
    fn upload_error_swallowed_as_eof_cannot_write_a_response_terminator() {
        struct SwallowError(fastapi_core::RequestBodyStream);
        impl Stream for SwallowError {
            type Item = Vec<u8>;

            fn poll_next(
                mut self: Pin<&mut Self>,
                task: &mut std::task::Context<'_>,
            ) -> Poll<Option<Vec<u8>>> {
                match self.0.as_mut().poll_next(task) {
                    Poll::Ready(Some(Ok(bytes))) => Poll::Ready(Some(bytes)),
                    Poll::Ready(None | Some(Err(_))) => Poll::Ready(None),
                    Poll::Pending => Poll::Pending,
                }
            }
        }
        // An immediate decoder failure makes this race deterministic: the
        // response encoder observes it and produces EOF within the same poll.
        let (input, body, _write, _client) =
            http1_input_fixture(vec![b'a'], BodyLength::ContentLength(1), 0);
        let response = Response::ok().body(fastapi_core::ResponseBody::stream(SwallowError(
            body.into_stream().unwrap().0,
        )));
        let mut encoder = ResponseWriter::new();
        let write = encoder.write(response);
        let config = ServerConfig::new("127.0.0.1:0");
        let mut wire = Vec::new();
        let mut bytes_written = 0;
        {
            let mut guarded = Http1GuardedWriter {
                output: &mut wire,
                input: Some(&input),
                config: &config,
                written: &mut bytes_written,
            };
            let mut operation = std::pin::pin!(write_response(&mut guarded, write));
            let mut task = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(matches!(
                operation.as_mut().poll(&mut task),
                Poll::Ready(Err(_))
            ));
        }
        assert!(wire.starts_with(b"HTTP/1.1 200"));
        assert!(!wire.ends_with(b"0\r\n\r\n"));
        assert!(matches!(
            input.owner.error(),
            Some(RequestBodyStreamError::TooLarge { .. })
        ));
    }

    fn block_on<F: Future>(f: F) -> F::Output {
        let rt = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("test runtime must build");
        rt.block_on(f)
    }

    #[test]
    fn connection_cleanup_polls_siblings_when_one_request_cleanup_stalls() {
        block_on(async {
            let cx = Cx::current().expect("runtime context");
            let state = ConnectionState::default();
            let first = RequestContext::new(cx.clone(), 1);
            let second = RequestContext::new(cx.clone(), 2);
            let started = Arc::new(AtomicBool::new(false));
            let completed = Arc::new(AtomicBool::new(false));
            let first_started = Arc::clone(&started);
            let resource = Arc::new(());
            let abandoned_resource = Arc::downgrade(&resource);
            let retained_first = first.clone();
            first.function_cleanup_stack().push(Box::new(move || {
                Box::pin(async move {
                    // Cancellation requeues this future on its own context.
                    // The final owner must explicitly break that cycle.
                    let _retained = (retained_first, resource);
                    first_started.store(true, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                })
            }));
            let second_completed = Arc::clone(&completed);
            second.cleanup_stack().push(Box::new(move || {
                Box::pin(async move {
                    second_completed.store(true, Ordering::SeqCst);
                })
            }));
            state.retain_request(&first);
            state.retain_request(&second);
            let abort = state.abort.subscribe();
            state.abort.shutdown();
            run_connection_task(
                &cx,
                &state,
                abort,
                Duration::from_millis(50),
                std::future::pending::<Result<(), ServerError>>(),
            )
            .await
            .unwrap();
            assert!(started.load(Ordering::SeqCst));
            assert!(completed.load(Ordering::SeqCst));
            assert!(abandoned_resource.upgrade().is_none());
            assert!(first.function_cleanup_stack().is_empty());
            assert!(state.take_requests().is_empty());
        });
    }

    #[test]
    fn multiplexed_body_panic_becomes_a_stream_source_error() {
        struct PanickingBody;

        impl Stream for PanickingBody {
            type Item = Vec<u8>;

            fn poll_next(
                self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                panic!("intentional HTTP/2 body poll panic");
            }
        }

        let mut output = H2ResponseOutput::new(WireResponse::new(
            Method::Get,
            Response::ok().body(fastapi_core::ResponseBody::stream(PanickingBody)),
        ));
        let _ = output.headers.take();
        let mut task = std::task::Context::from_waker(std::task::Waker::noop());
        let Poll::Ready(Err(StreamError::Io(error))) = output.poll_chunk(&mut task) else {
            panic!("a producer panic must be an isolated stream error");
        };
        assert!(
            error
                .to_string()
                .contains("intentional HTTP/2 body poll panic")
        );
    }

    #[test]
    fn server_config_builder() {
        let config = ServerConfig::new("0.0.0.0:3000")
            .with_request_timeout_secs(60)
            .with_max_connections(1000)
            .with_tcp_nodelay(false)
            .with_allowed_hosts(["example.com", "api.example.com"])
            .with_trust_x_forwarded_host(true);

        assert_eq!(config.bind_addr, "0.0.0.0:3000");
        assert_eq!(config.request_timeout, Time::from_secs(60));
        assert_eq!(config.max_connections, 1000);
        assert!(!config.tcp_nodelay);
        assert_eq!(config.allowed_hosts.len(), 2);
        assert!(config.trust_x_forwarded_host);
    }

    #[test]
    fn handler_deadlines_apply_both_limits_without_overflow() {
        let now = Time::from_secs(10);
        let server_timeout = Time::from_secs(30);
        assert_eq!(
            request_deadline_for_handler(now, server_timeout, None),
            Time::from_secs(40),
        );
        assert_eq!(
            request_deadline_for_handler(now, server_timeout, Some(5_000)),
            Time::from_secs(15),
        );
        assert_eq!(
            request_deadline_for_handler(now, server_timeout, Some(60_000)),
            Time::from_secs(40),
        );
        assert_eq!(
            request_deadline_for_handler(now, server_timeout, Some(u64::MAX)),
            Time::from_secs(40),
        );
        assert_eq!(
            request_deadline_for_handler(now, server_timeout, Some(0)),
            now,
        );
        assert_eq!(
            request_deadline_for_handler(Time::from_nanos(u64::MAX - 1), server_timeout, Some(300),),
            Time::from_nanos(u64::MAX),
        );
    }

    #[test]
    fn server_config_defaults() {
        let config = ServerConfig::default();
        assert_eq!(config.bind_addr, "127.0.0.1:8080");
        assert_eq!(
            config.request_timeout,
            Time::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS)
        );
        assert_eq!(config.max_connections, DEFAULT_MAX_CONNECTIONS);
        assert!(config.tcp_nodelay);
        assert!(config.allowed_hosts.is_empty());
        assert!(!config.trust_x_forwarded_host);
    }

    #[test]
    fn tcp_server_creates_request_ids() {
        let server = TcpServer::default();
        let id1 = server.next_request_id();
        let id2 = server.next_request_id();
        let id3 = server.next_request_id();

        assert_eq!(id1, 0);
        assert_eq!(id2, 1);
        assert_eq!(id3, 2);
    }

    #[test]
    fn server_error_display() {
        let io_err = ServerError::Io(io::Error::new(io::ErrorKind::AddrInUse, "address in use"));
        assert!(io_err.to_string().contains("IO error"));

        let shutdown_err = ServerError::Shutdown;
        assert_eq!(shutdown_err.to_string(), "Server shutdown");

        let limit_err = ServerError::ConnectionLimitReached;
        assert_eq!(limit_err.to_string(), "Connection limit reached");
    }

    #[test]
    fn sync_server_parses_request() {
        let server = Server::new();
        let request = b"GET /hello HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let result = server.parse_request(request);
        assert!(result.is_ok());
    }

    #[test]
    fn window_update_payload_validation_accepts_non_zero_increment() {
        let payload = 1u32.to_be_bytes();
        assert!(validate_window_update_payload(&payload).is_ok());
    }

    #[test]
    fn window_update_payload_validation_rejects_bad_length() {
        let err = validate_window_update_payload(&[0, 0, 0]).unwrap_err();
        assert!(
            err.to_string()
                .contains("WINDOW_UPDATE payload must be 4 bytes")
        );
    }

    #[test]
    fn window_update_payload_validation_rejects_zero_increment() {
        let payload = 0u32.to_be_bytes();
        let err = validate_window_update_payload(&payload).unwrap_err();
        assert!(
            err.to_string()
                .contains("WINDOW_UPDATE increment must be non-zero")
        );
    }

    #[test]
    fn settings_frame_validation_accepts_non_ack_payload() {
        let payload = [0u8; 6];
        let is_ack = validate_settings_frame(0, 0, &payload).unwrap();
        assert!(!is_ack);
    }

    #[test]
    fn settings_frame_validation_accepts_empty_ack_payload() {
        let is_ack = validate_settings_frame(0, 0x1, &[]).unwrap();
        assert!(is_ack);
    }

    #[test]
    fn settings_frame_validation_rejects_non_zero_stream() {
        let err = validate_settings_frame(1, 0, &[]).unwrap_err();
        assert!(err.to_string().contains("SETTINGS must be on stream 0"));
    }

    #[test]
    fn settings_frame_validation_rejects_non_empty_ack_payload() {
        let err = validate_settings_frame(0, 0x1, &[0, 0, 0, 0, 0, 0]).unwrap_err();
        assert!(
            err.to_string()
                .contains("SETTINGS ACK frame must have empty payload")
        );
    }

    #[test]
    fn settings_enable_push_accepts_zero() {
        // SETTINGS_ENABLE_PUSH (id=0x2), value=0.
        let payload = [0x00, 0x02, 0x00, 0x00, 0x00, 0x00];
        let mut max_frame_size = 16384u32;
        assert!(apply_http2_settings(&mut max_frame_size, &payload).is_ok());
    }

    #[test]
    fn settings_enable_push_accepts_one() {
        let payload = [0x00, 0x02, 0x00, 0x00, 0x00, 0x01];
        let mut max_frame_size = 16384u32;
        assert!(apply_http2_settings(&mut max_frame_size, &payload).is_ok());
    }

    #[test]
    fn settings_enable_push_rejects_invalid_value() {
        let payload = [0x00, 0x02, 0x00, 0x00, 0x00, 0x02];
        let mut max_frame_size = 16384u32;
        let err = apply_http2_settings(&mut max_frame_size, &payload).unwrap_err();
        assert!(
            err.to_string()
                .contains("SETTINGS_ENABLE_PUSH must be 0 or 1")
        );
    }

    #[test]
    fn settings_max_concurrent_streams_is_informational() {
        let payload = [0x00, 0x03, 0xFF, 0xFF, 0xFF, 0xFF];
        let mut max_frame_size = 16_384u32;
        let mut flow_control = http2::H2FlowControl::new();
        flow_control.set_initial_window_size(12_345);
        flow_control.set_peer_initial_window_size(23_456);

        apply_peer_settings(&mut flow_control, None, &mut max_frame_size, &payload)
            .expect("SETTINGS_MAX_CONCURRENT_STREAMS is informational");

        assert_eq!(flow_control.initial_window_size(), 12_345);
        assert_eq!(flow_control.peer_initial_window_size(), 23_456);
        assert_eq!(max_frame_size, 16_384);
    }

    #[test]
    fn settings_initial_window_size_updates_peer_send_window_only() {
        let payload = [0x00, 0x04, 0x00, 0x01, 0x11, 0x70]; // id=4, value=70000
        let mut max_frame_size = 16_384u32;
        let mut flow_control = http2::H2FlowControl::new();
        flow_control.set_initial_window_size(12_345);

        apply_peer_settings(&mut flow_control, None, &mut max_frame_size, &payload)
            .expect("valid SETTINGS_INITIAL_WINDOW_SIZE should apply");

        assert_eq!(
            flow_control.initial_window_size(),
            12_345,
            "peer settings must not alter the server receive threshold"
        );
        assert_eq!(flow_control.peer_initial_window_size(), 70_000);
    }

    #[test]
    fn settings_initial_window_size_rejects_value_above_maximum() {
        let payload = [0x00, 0x04, 0x80, 0x00, 0x00, 0x00];
        let mut max_frame_size = 16_384u32;
        let mut flow_control = http2::H2FlowControl::new();

        let err = apply_peer_settings(&mut flow_control, None, &mut max_frame_size, &payload)
            .expect_err("SETTINGS_INITIAL_WINDOW_SIZE above 2^31 - 1 must fail");

        assert!(
            err.to_string()
                .contains("SETTINGS_INITIAL_WINDOW_SIZE exceeds maximum")
        );
        assert_eq!(
            flow_control.peer_initial_window_size(),
            http2::DEFAULT_INITIAL_WINDOW_SIZE
        );
    }

    #[test]
    fn rst_stream_payload_validation_accepts_valid_payload() {
        let payload = 8u32.to_be_bytes();
        assert!(validate_rst_stream_payload(1, &payload).is_ok());
    }

    #[test]
    fn rst_stream_payload_validation_rejects_stream_zero() {
        let payload = 8u32.to_be_bytes();
        let err = validate_rst_stream_payload(0, &payload).unwrap_err();
        assert!(
            err.to_string()
                .contains("RST_STREAM must not be on stream 0")
        );
    }

    #[test]
    fn rst_stream_payload_validation_rejects_bad_length() {
        let err = validate_rst_stream_payload(1, &[0, 0, 0]).unwrap_err();
        assert!(
            err.to_string()
                .contains("RST_STREAM payload must be 4 bytes")
        );
    }

    #[test]
    fn priority_payload_validation_accepts_valid_priority() {
        let payload = [0, 0, 0, 0, 16];
        assert!(validate_priority_payload(1, &payload).is_ok());
    }

    #[test]
    fn priority_payload_validation_rejects_stream_zero() {
        let payload = [0, 0, 0, 0, 16];
        let err = validate_priority_payload(0, &payload).unwrap_err();
        assert!(err.to_string().contains("PRIORITY must not be on stream 0"));
    }

    #[test]
    fn priority_payload_validation_rejects_bad_length() {
        let err = validate_priority_payload(1, &[0, 0, 0, 0]).unwrap_err();
        assert!(err.to_string().contains("PRIORITY payload must be 5 bytes"));
    }

    #[test]
    fn priority_payload_validation_rejects_self_dependency() {
        let payload = 1u32.to_be_bytes();
        let mut with_weight = [0u8; 5];
        with_weight[..4].copy_from_slice(&payload);
        with_weight[4] = 16;
        let err = validate_priority_payload(1, &with_weight).unwrap_err();
        assert!(
            err.to_string()
                .contains("PRIORITY stream dependency must not reference itself")
        );
    }

    #[test]
    fn goaway_payload_validation_accepts_valid_payload() {
        let payload = goaway_payload(0, 0);
        assert!(validate_goaway_payload(&payload).is_ok());
    }

    #[test]
    fn goaway_payload_validation_accepts_payload_with_debug_data() {
        let mut payload = Vec::from(goaway_payload(1, 0).as_slice());
        payload.extend_from_slice(b"debug info");
        assert!(validate_goaway_payload(&payload).is_ok());
    }

    #[test]
    fn goaway_payload_validation_rejects_short_payload() {
        let err = validate_goaway_payload(&[0, 0, 0]).unwrap_err();
        assert!(
            err.to_string()
                .contains("GOAWAY payload must be at least 8 bytes")
        );
    }

    #[test]
    fn goaway_payload_validation_rejects_empty() {
        let err = validate_goaway_payload(&[]).unwrap_err();
        assert!(
            err.to_string()
                .contains("GOAWAY payload must be at least 8 bytes")
        );
    }

    fn h2_test_frame(
        frame_type: http2::FrameType,
        stream_id: u32,
        payload: Vec<u8>,
    ) -> http2::Frame {
        http2::Frame {
            header: http2::FrameHeader {
                length: payload.len() as u32,
                frame_type: frame_type as u8,
                flags: 0,
                stream_id,
            },
            payload,
        }
    }

    type H2TestFuture = Pin<Box<dyn Future<Output = (Request, Option<Response>)> + Send>>;
    type H2TestDispatch = fn(RequestContext, Request, ShutdownReceiver, Time) -> H2TestFuture;

    fn h2_pending_dispatch(
        _ctx: RequestContext,
        request: Request,
        _cancel: ShutdownReceiver,
        _deadline: Time,
    ) -> H2TestFuture {
        Box::pin(async move {
            std::future::pending::<()>().await;
            (request, None)
        })
    }

    /// Exercise the actual connection state machine with observed arrival
    /// times, without requiring socket scheduling to hit a deadline boundary.
    fn h2_input_fixture<'a>(
        cx: &'a Cx,
        counter: &'a AtomicU64,
        config: &'a ServerConfig,
    ) -> (
        H2Multiplexer<'a, H2TestDispatch, H2TestFuture>,
        fastapi_core::RequestBodyStream,
    ) {
        let (incoming, body) = H2IncomingBodyOwner::new(None);
        let (reader, _) = body.into_stream().unwrap();
        let ctx = RequestContext::new(cx.clone(), 1);
        let cancel = ShutdownController::new();
        let request = Request::new(Method::Post, "/upload");
        let future = h2_pending_dispatch(
            ctx.clone(),
            request,
            cancel.subscribe(),
            Time::from_secs(30),
        );
        let mut peer = H2PeerStreams::new(config, None);
        peer.open(1).unwrap();
        let connection = H2Multiplexer {
            cx,
            counter,
            state: None,
            framed: None,
            remote_addr: RemoteAddr(std::net::Ipv4Addr::LOCALHOST.into()),
            peer,
            streams: vec![H2ActiveStream {
                id: 1,
                method: Method::Post,
                ctx: Some(ctx),
                work: Some(H2StreamWork::Handling {
                    future: Box::pin(CatchUnwind::new(future)),
                    cancel,
                }),
                send_window: i64::from(http2::DEFAULT_INITIAL_WINDOW_SIZE),
                receive_window: i64::from(http2::DEFAULT_INITIAL_WINDOW_SIZE),
                received_since_update: 0,
                incoming: Some(incoming),
                trailer_target: None,
                content_length: None,
                head_bytes: 0,
                body_limit: 1024,
                received_bytes: 0,
                body_bytes: 0,
                read_started: Time::from_secs(10).as_nanos(),
                validate_completed_body: false,
                remote_closed: false,
                continue_pending: false,
                wire_pending: false,
                flow_blocked_at: None,
                reset: false,
            }],
            dispatch: h2_pending_dispatch as H2TestDispatch,
            body_limit: 1024,
            handler_timeout_ms: None,
            overrides: Arc::new(fastapi_core::DependencyOverrides::new()),
            peer_max_frame_size: H2_RECV_FRAME_SIZE,
            receive_window: i64::from(http2::DEFAULT_INITIAL_WINDOW_SIZE),
            buffered_request_bytes: 0,
            admitted: 1,
            last_admitted: 1,
            next_input: 0,
            next_output: 0,
            pending_output: None,
            write_progress_at: None,
            last_activity: Time::from_secs(10),
            timer_deadline: None,
            timer: None,
            drain: None,
            cancel: Box::pin(std::future::pending()),
            aborting: false,
            cleanup_deadline: None,
            terminal_error: None,
            goaway_queued: false,
            refuse_header: false,
        };
        (connection, reader)
    }

    #[test]
    fn h2_consumed_credit_waits_for_control_capacity_without_losing_updates() {
        let cx = Cx::for_testing();
        let counter = AtomicU64::new(2);
        let config = ServerConfig::default().with_http2_max_concurrent_streams(128);
        let (mut connection, _reader) = h2_input_fixture(&cx, &counter, &config);
        let (mut second, _second_reader) = h2_input_fixture(&cx, &counter, &config);
        let mut sibling = second.streams.pop().unwrap();
        sibling.id = 3;
        sibling.ctx = Some(RequestContext::new(cx.clone(), 3));
        connection.streams.push(sibling);
        for _ in 0..MAX_PENDING_H2_CONTROLS {
            connection
                .peer
                .queue_control(http2::FrameType::Ping, 1, 0, b"pending!", None)
                .unwrap();
        }
        assert!(!connection.release_stream_credit(0, 32_768, None).unwrap());
        assert!(!connection.release_stream_credit(1, 32_768, None).unwrap());
        assert_eq!(connection.streams[0].received_since_update, 32_768);
        assert_eq!(connection.peer.controls.len(), MAX_PENDING_H2_CONTROLS);
        for _ in 0..=H2_PEER_REPLY_HEADROOM {
            connection.peer.controls.pop_front();
        }
        let task = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(connection.reclaim_input(&task).unwrap());
        assert_eq!(connection.streams[0].received_since_update, 0);
        assert_eq!(
            connection.peer.controls.len(),
            MAX_PENDING_H2_CONTROLS - H2_PEER_REPLY_HEADROOM
        );
        let reply = connection.peer.controls.back().unwrap();
        assert_eq!(reply.frame_type, http2::FrameType::WindowUpdate);
        assert_eq!(reply.stream_id, 1);
        assert_eq!(&reply.payload[..4], &32_768_u32.to_be_bytes());
        assert!(!connection.reclaim_input(&task).unwrap());
        // Fresh consumption on the first stream cannot overtake an already
        // waiting sibling when the next control slot becomes available.
        assert!(!connection.release_stream_credit(0, 32_768, None).unwrap());
        connection.peer.controls.pop_front();
        assert!(connection.reclaim_input(&task).unwrap());
        let reply = connection.peer.controls.back().unwrap();
        assert_eq!(reply.stream_id, 3);
        assert_eq!(connection.streams[0].received_since_update, 32_768);
        assert_eq!(connection.streams[1].received_since_update, 0);
    }

    #[test]
    fn h2_expired_unwritten_data_with_full_controls_cannot_resume_or_emit_success() {
        struct PollProbe(Arc<AtomicU64>);
        impl asupersync::stream::Stream for PollProbe {
            type Item = Vec<u8>;
            fn poll_next(
                self: Pin<&mut Self>,
                _task: &mut std::task::Context<'_>,
            ) -> Poll<Option<Vec<u8>>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Poll::Pending
            }
        }
        let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let _client = std::net::TcpStream::connect_timeout(
                &listener.local_addr().unwrap(),
                Duration::from_secs(5),
            )
            .unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let cx = Cx::current().unwrap();
            let counter = AtomicU64::new(2);
            let config = ServerConfig::default()
                .with_keep_alive_timeout(Duration::ZERO)
                .with_request_read_timeout(Duration::ZERO)
                .with_response_write_timeout(Duration::from_nanos(1));
            let (mut connection, _reader) = h2_input_fixture(&cx, &counter, &config);
            let polls = Arc::new(AtomicU64::new(0));
            let cleaned = Arc::new(AtomicU64::new(0));
            let cleanup = Arc::clone(&cleaned);
            connection.streams[0]
                .ctx
                .as_ref()
                .unwrap()
                .cleanup_stack()
                .push(Box::new(move || {
                    Box::pin(async move {
                        cleanup.fetch_add(1, Ordering::SeqCst);
                    })
                }));
            // A previously credit-blocked chunk was selected after credit
            // arrived. No byte was sent, and selection consumed the chunk.
            connection.streams[0].work = Some(H2StreamWork::Responding {
                request: Request::new(Method::Get, "/output"),
                output: H2ResponseOutput {
                    headers: None,
                    body: fastapi_core::ResponseBody::stream(PollProbe(Arc::clone(&polls))),
                    chunk: None,
                    offset: 0,
                    eof: false,
                },
            });
            connection.streams[0].wire_pending = true;
            connection.streams[0].flow_blocked_at = Some(Time::from_nanos(0));
            connection.streams[0].send_window -= 4;
            connection.peer.flow_control.consume_send_conn_window(4);
            let mut framed = http2::FramedH2::new(socket, Vec::new());
            framed
                .queue_frame(http2::FrameType::Data, 0, 1, b"last")
                .unwrap();
            connection.pending_output = Some((
                H2WriteOwner::Response {
                    stream: 1,
                    ends: false,
                },
                framed.pending_write_len(),
            ));
            connection.framed = Some(framed);
            // Keep the shared socket deadline ahead of this observation so
            // the exact stream-local expiry boundary is exercised.
            connection.write_progress_at = Some(current_time() + Duration::from_secs(1));
            for _ in 0..MAX_PENDING_H2_CONTROLS - H2_PEER_REPLY_HEADROOM {
                connection
                    .peer
                    .queue_control(http2::FrameType::Ping, 1, 0, b"backlog!", None)
                    .unwrap();
            }
            assert_eq!(connection.next_deadline(), Some(Time::from_nanos(1)));
            assert!(connection.expire_response_output(current_time()).unwrap());
            assert!(connection.pending_output.is_none());
            assert!(!connection.framed.as_ref().unwrap().has_pending_write());
            assert_eq!(connection.peer.flow_control.send_conn_window(), 65_535);
            assert_eq!(connection.streams[0].send_window, 65_535);
            assert!(
                !connection.streams[0].reset,
                "reset awaits control capacity"
            );
            connection.refresh_flow_stalls(current_time());
            assert_eq!(
                connection.streams[0].flow_blocked_at,
                Some(Time::from_nanos(0))
            );
            assert_eq!(
                connection.next_deadline(),
                None,
                "deferred reset cannot spin its timer"
            );
            let mut task = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(!connection.poll_work(&mut task).unwrap());
            assert_eq!(
                polls.load(Ordering::SeqCst),
                0,
                "expired producer cannot resume"
            );
            connection.peer.controls.clear();
            if let Some(H2StreamWork::Responding { output, .. }) = &mut connection.streams[0].work {
                output.eof = true;
            }
            assert!(
                !connection.queue_output().unwrap(),
                "discarded DATA cannot become END_STREAM"
            );
            assert!(connection.expire_response_output(current_time()).unwrap());
            assert!(connection.streams[0].reset);
            assert_eq!(connection.streams[0].flow_blocked_at, None);
            let reset = connection.peer.controls.front().unwrap();
            assert_eq!(
                (reset.frame_type, reset.stream_id),
                (http2::FrameType::RstStream, 1)
            );
            assert_eq!(&reset.payload[..4], &h2_error_code::CANCEL.to_be_bytes());
            timeout_at(
                current_time() + Duration::from_secs(1),
                std::future::poll_fn(|task| {
                    connection.poll_work(task).unwrap();
                    if connection.streams.is_empty() {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }),
            )
            .await
            .expect("bounded stream cleanup");
            assert_eq!(cleaned.load(Ordering::SeqCst), 1);

            // A connection abort can overtake another expired flow wait
            // whose reset was deferred. Its finalizer must still be polled.
            let (mut interrupted, _reader) = h2_input_fixture(&cx, &counter, &config);
            let cleanup = Arc::clone(&cleaned);
            interrupted.streams[0]
                .ctx
                .as_ref()
                .unwrap()
                .cleanup_stack()
                .push(Box::new(move || {
                    Box::pin(async move {
                        cleanup.fetch_add(1, Ordering::SeqCst);
                    })
                }));
            let mut output = H2ResponseOutput::new(WireResponse::new(
                Method::Get,
                Response::ok().body(fastapi_core::ResponseBody::Bytes(vec![1])),
            ));
            output.headers = None;
            interrupted.streams[0].work = Some(H2StreamWork::Responding {
                request: Request::new(Method::Get, "/interrupted"),
                output,
            });
            interrupted.streams[0].flow_blocked_at = Some(Time::from_nanos(0));
            interrupted.abort(Some(response_write_timeout_error().into()));
            assert_eq!(interrupted.streams[0].flow_blocked_at, None);
            timeout_at(
                current_time() + Duration::from_secs(1),
                std::future::poll_fn(|task| {
                    interrupted.poll_work(task).unwrap();
                    if interrupted.streams.is_empty() {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }),
            )
            .await
            .expect("abort must poll an expired stream's finalizer");
            assert_eq!(cleaned.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn h2_consumed_credit_preserves_peer_reply_and_deadline_capacity() {
        for case in ["ping", "data_limit", "deadline"] {
            let cx = Cx::for_testing();
            let counter = AtomicU64::new(2);
            let config = ServerConfig::default()
                .with_http2_max_concurrent_streams(128)
                .with_request_read_timeout(Duration::from_secs(1));
            let (mut connection, _reader) = h2_input_fixture(&cx, &counter, &config);
            for id in (3..128).step_by(2) {
                let (mut other, reader) = h2_input_fixture(&cx, &counter, &config);
                let mut stream = other.streams.pop().unwrap();
                stream.id = id;
                stream.ctx = Some(RequestContext::new(cx.clone(), u64::from(id)));
                connection.peer.open(id).unwrap();
                connection.streams.push(stream);
                drop(reader);
            }
            // Sixty-four consumers have each released a half-window. Their
            // application payload is no longer retained, but none of the
            // resulting stream-credit frames has reached the wire yet.
            connection.body_limit = 32_768;
            for stream in &mut connection.streams {
                stream.body_limit = 32_768;
                stream.received_since_update = 32_768;
                stream.received_bytes = 32_768;
                stream.receive_window -= 32_768;
            }
            let task = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(connection.reclaim_input(&task).unwrap());
            assert_eq!(
                connection.peer.controls.len(),
                MAX_PENDING_H2_CONTROLS - H2_PEER_REPLY_HEADROOM
            );
            let now = Time::from_secs(10);
            match case {
                "ping" => {
                    connection
                        .receive(
                            h2_test_frame(http2::FrameType::Ping, 0, b"capacity".to_vec()),
                            now.as_nanos(),
                            false,
                            now,
                        )
                        .unwrap();
                    assert_eq!(connection.peer.controls.len(), MAX_PENDING_H2_CONTROLS - 1);
                    assert_eq!(
                        connection.peer.controls.back().unwrap().frame_type,
                        http2::FrameType::Ping
                    );
                }
                "data_limit" => {
                    // The next legal-size DATA both earns connection credit
                    // and exceeds its stream's total application body limit.
                    assert_eq!(
                        connection
                            .peer
                            .flow_control
                            .data_received_connection(16_384),
                        0
                    );
                    connection.receive_window -= 16_384;
                    connection
                        .receive(
                            h2_test_frame(http2::FrameType::Data, 127, vec![b'x'; 16_384]),
                            now.as_nanos(),
                            false,
                            now,
                        )
                        .unwrap();
                    assert_eq!(connection.peer.controls.len(), MAX_PENDING_H2_CONTROLS);
                    assert!(
                        connection
                            .peer
                            .controls
                            .iter()
                            .any(|reply| reply.frame_type == http2::FrameType::WindowUpdate
                                && reply.stream_id == 0)
                    );
                    let reset = connection.peer.controls.back().unwrap();
                    assert_eq!(
                        (reset.frame_type, reset.stream_id),
                        (http2::FrameType::RstStream, 127)
                    );
                }
                "deadline" => {
                    assert!(connection.expire_uploads(Time::from_secs(11)).unwrap());
                    assert_eq!(connection.peer.controls.len(), MAX_PENDING_H2_CONTROLS);
                    assert!(
                        connection
                            .peer
                            .controls
                            .iter()
                            .all(|reply| reply.frame_type == http2::FrameType::RstStream)
                    );
                    assert!(
                        connection
                            .streams
                            .iter()
                            .all(|stream| stream.reset && stream.incoming.is_none())
                    );
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn h2_late_final_data_and_trailers_cannot_erase_upload_deadlines() {
        for trailers in [false, true] {
            for late in [false, true] {
                let cx = Cx::for_testing();
                let counter = AtomicU64::new(2);
                let config =
                    ServerConfig::default().with_request_read_timeout(Duration::from_secs(1));
                let (mut connection, mut reader) = h2_input_fixture(&cx, &counter, &config);
                let mut frame = if trailers {
                    h2_test_frame(http2::FrameType::Headers, 1, Vec::new())
                } else {
                    h2_test_frame(http2::FrameType::Data, 1, b"ok".to_vec())
                };
                frame.header.flags = if trailers { 5 } else { 1 };
                let arrival = if late {
                    Time::from_secs(11)
                } else {
                    Time::from_secs(10) + Duration::from_millis(999)
                };
                connection
                    .receive(frame, arrival.as_nanos(), false, arrival)
                    .unwrap();
                let mut task = std::task::Context::from_waker(std::task::Waker::noop());
                assert_eq!(connection.streams[0].reset, late);
                if late {
                    assert!(connection.peer.controls.iter().any(|reply| {
                        reply.frame_type == http2::FrameType::RstStream && reply.stream_id == 1
                    }));
                    assert!(matches!(
                        reader.as_mut().poll_next(&mut task),
                        Poll::Ready(Some(Err(RequestBodyStreamError::ConnectionClosed)))
                    ));
                } else {
                    assert!(connection.streams[0].remote_closed);
                    assert!(!connection.expire_uploads(Time::from_secs(60)).unwrap());
                    if !trailers {
                        assert!(matches!(
                            reader.as_mut().poll_next(&mut task),
                            Poll::Ready(Some(Ok(bytes))) if bytes == b"ok"
                        ));
                    }
                    assert!(matches!(
                        reader.as_mut().poll_next(&mut task),
                        Poll::Ready(None)
                    ));
                }
            }
        }
    }

    #[test]
    fn h2_producer_errors_and_handler_panics_close_input_before_pending_cleanup() {
        for handler_panic in [false, true] {
            let cx = Cx::for_testing();
            let counter = AtomicU64::new(2);
            let config = ServerConfig::default().with_request_read_timeout(Duration::from_secs(1));
            let (mut connection, mut reader) = h2_input_fixture(&cx, &counter, &config);
            connection.streams[0]
                .ctx
                .as_ref()
                .unwrap()
                .cleanup_stack()
                .push(Box::new(|| Box::pin(std::future::pending())));
            discard_h2_work(connection.streams[0].work.take());
            connection.streams[0].work = Some(if handler_panic {
                let future: H2TestFuture = Box::pin(async {
                    panic!("scripted handler panic during upload");
                });
                H2StreamWork::Handling {
                    future: Box::pin(CatchUnwind::new(future)),
                    cancel: ShutdownController::new(),
                }
            } else {
                let producer = asupersync::stream::iter(std::iter::once_with(|| -> Vec<u8> {
                    panic!("scripted producer failure during upload");
                }));
                let mut output = H2ResponseOutput::new(WireResponse::new(
                    Method::Post,
                    Response::ok().body(fastapi_core::ResponseBody::stream(producer)),
                ));
                output.headers = None;
                H2StreamWork::Responding {
                    request: Request::new(Method::Post, "/upload"),
                    output,
                }
            });
            let mut task = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(connection.poll_work(&mut task).unwrap());
            assert!(connection.streams[0].reset);
            assert!(matches!(
                connection.streams[0].work,
                Some(H2StreamWork::Finalizing(_))
            ));
            assert!(matches!(
                reader.as_mut().poll_next(&mut task),
                Poll::Ready(Some(Err(_)))
            ));
            let now = Time::from_secs(10);
            connection
                .receive(
                    h2_test_frame(http2::FrameType::Data, 1, b"late".to_vec()),
                    now.as_nanos(),
                    false,
                    now,
                )
                .unwrap();
            let mut trailers = h2_test_frame(
                http2::FrameType::Headers,
                1,
                b"\x40\x07x-proof\x03yes".to_vec(),
            );
            trailers.header.flags = 5;
            connection
                .receive(trailers, now.as_nanos(), false, now)
                .unwrap();
            assert_eq!(
                connection.peer.decoder.decode(&[0xbe]).unwrap(),
                vec![(b"x-proof".to_vec(), b"yes".to_vec())]
            );
            assert!(matches!(
                connection.streams[0].work,
                Some(H2StreamWork::Finalizing(_))
            ));
            assert_eq!(connection.buffered_request_bytes, 0);
        }
    }

    #[test]
    fn blocked_h2_control_replies_are_bounded_and_keep_the_oldest_deadline() {
        let config = ServerConfig::new("127.0.0.1:0");
        let mut peer = H2PeerStreams::new(&config, None);
        peer.admit(1).unwrap();
        let mut max_frame = H2_RECV_FRAME_SIZE;
        for index in 0..MAX_PENDING_H2_CONTROLS {
            let ping = h2_test_frame(
                http2::FrameType::Ping,
                0,
                (index as u64).to_be_bytes().to_vec(),
            );
            assert!(
                handle_h2_active_frame_buffered(
                    &mut peer,
                    1,
                    &mut max_frame,
                    &ping,
                    Some(1_000 + index as u64),
                )
                .unwrap()
            );
        }
        assert_eq!(peer.controls.len(), MAX_PENDING_H2_CONTROLS);
        assert_eq!(peer.pending_io_started(), Some(1_000));
        let ping = h2_test_frame(http2::FrameType::Ping, 0, b"overflow".to_vec());
        let error =
            handle_h2_active_frame_buffered(&mut peer, 1, &mut max_frame, &ping, Some(2_000))
                .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("too many pending HTTP/2 control replies")
        );
        assert_eq!(peer.controls.len(), MAX_PENDING_H2_CONTROLS);

        // A reset requires no outbound queue slot and must still stop the
        // producer when all allowed control replies are waiting for the socket.
        let reset = h2_test_frame(http2::FrameType::RstStream, 1, 8_u32.to_be_bytes().to_vec());
        assert!(
            !handle_h2_active_frame_buffered(&mut peer, 1, &mut max_frame, &reset, Some(2_001),)
                .unwrap()
        );
        peer.response_read_started = Some(500);
        assert_eq!(peer.pending_io_started(), Some(500));
    }

    #[test]
    fn blocked_h2_replies_do_not_delay_settings_or_hpack_state_updates() {
        let config = ServerConfig::new("127.0.0.1:0");
        let mut peer = H2PeerStreams::new(&config, None);
        peer.admit(1).unwrap();
        let mut max_frame = H2_RECV_FRAME_SIZE;
        let settings = h2_test_frame(http2::FrameType::Settings, 0, vec![0, 4, 0, 0, 0, 0]);
        assert!(
            handle_h2_active_frame_buffered(&mut peer, 1, &mut max_frame, &settings, Some(100),)
                .unwrap()
        );
        assert_eq!(peer.flow_control.peer_initial_window_size(), 0);
        assert_eq!(peer.send_window, 0);

        let mut refused = h2_test_frame(
            http2::FrameType::Headers,
            3,
            b"\x40\x07x-proof\x08retained".to_vec(),
        );
        refused.header.flags = 0x5;
        assert!(
            handle_h2_active_frame_buffered(&mut peer, 1, &mut max_frame, &refused, Some(101),)
                .unwrap()
        );
        assert_eq!(peer.highest_opened, 3);
        assert_eq!(
            peer.decoder.decode(&[0xbe]).unwrap(),
            vec![(b"x-proof".to_vec(), b"retained".to_vec())],
        );
        assert_eq!(peer.controls.len(), 2);
        assert_eq!(peer.controls[0].frame_type, http2::FrameType::Settings);
        assert_eq!(peer.controls[1].frame_type, http2::FrameType::RstStream);
    }

    #[test]
    fn final_h2_write_leaves_the_next_request_for_idle_dispatch() {
        let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
            let addr = listener.local_addr().unwrap();
            let _client = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))
                .expect("connect");
            let (socket, _) = listener.accept().await.expect("accept");
            let request = [0x82, 0x86, 0x84, 0x01, 1, b'x'];
            let mut buffered = vec![0, 0, request.len() as u8, 1, 5, 0, 0, 0, 3];
            buffered.extend_from_slice(&request);
            let mut framed = http2::FramedH2::new(socket, buffered);
            let config = ServerConfig::new("127.0.0.1:0");
            let mut peer = H2PeerStreams::new(&config, None);
            peer.admit(1).unwrap();
            peer.queue_control(http2::FrameType::Ping, 1, 0, b"finished", None)
                .unwrap();
            let mut max_frame = H2_RECV_FRAME_SIZE;
            let result = write_h2_response(
                &mut framed,
                WireResponse::new(Method::Get, Response::ok()),
                1,
                &mut max_frame,
                &mut peer,
            )
            .await
            .unwrap();
            assert!(matches!(result, ResponseDelivery::Complete));
            assert_eq!(peer.highest_opened, 1);
            assert_eq!(
                peer.controls.len(),
                1,
                "final response does not wait for unrelated replies"
            );

            let frame = peer
                .next_request_frame(&mut framed, None, &mut None)
                .await
                .unwrap();
            assert_eq!(frame.header.frame_type(), http2::FrameType::Headers);
            assert_eq!(frame.header.stream_id, 3);
            assert!(peer.controls.is_empty());
            assert!(
                peer.receive_request_head(&mut framed, &frame, &mut max_frame, 1_024, None,)
                    .await
                    .unwrap()
                    .is_some()
            );
            assert_eq!(peer.highest_opened, 3);
        });
    }

    #[test]
    fn buffered_h2_controls_precede_ready_work_without_repolling_it() {
        use std::io::Read;
        use std::sync::atomic::AtomicUsize;

        struct ReadyOutput(Arc<AtomicUsize>);

        impl Drop for ReadyOutput {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        runtime.block_on(async {
            for reset in [true, false] {
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
                let addr = listener.local_addr().expect("address");
                let mut client =
                    std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))
                        .expect("connect");
                client
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("timeout");
                let (socket, _) = listener.accept().await.expect("accepted socket");
                let buffered = if reset {
                    vec![0, 0, 4, 3, 0, 0, 0, 0, 1, 0, 0, 0, 8]
                } else {
                    vec![
                        0, 0, 8, 6, 0, 0, 0, 0, 0, b'r', b'e', b'a', b'd', b'y', b'!', b'!', b'!',
                    ]
                };
                // Constructor-owned read-ahead makes the complete peer frame
                // and application output ready in the same poll.
                let mut framed = http2::FramedH2::new(socket, buffered);
                let config = ServerConfig::new("127.0.0.1:0");
                let mut peer = H2PeerStreams::new(&config, None);
                peer.admit(1).expect("stream admission");
                let mut max_frame = 16 * 1024;
                let drops = Arc::new(AtomicUsize::new(0));
                let polls = Arc::new(AtomicUsize::new(0));
                let polled = Arc::clone(&polls);
                let mut output = Some(ReadyOutput(Arc::clone(&drops)));
                let work = std::future::poll_fn(move |_| {
                    assert_eq!(
                        polled.fetch_add(1, Ordering::SeqCst),
                        0,
                        "completed work must not be polled again"
                    );
                    Poll::Ready(output.take().expect("work output"))
                });
                let result = h2_wait_for_work(&mut framed, &mut peer, 1, &mut max_frame, work)
                    .await
                    .expect("peer control");
                assert!(polls.load(Ordering::SeqCst) <= 1);
                if reset {
                    assert!(
                        result.is_none(),
                        "buffered RST_STREAM must discard ready output"
                    );
                    assert_eq!(drops.load(Ordering::SeqCst), 1);
                } else {
                    assert!(result.is_some(), "PING must preserve ready output");
                    assert_eq!(polls.load(Ordering::SeqCst), 1);
                    assert_eq!(drops.load(Ordering::SeqCst), 0);
                    let mut ack = [0; 17];
                    client.read_exact(&mut ack).expect("PING acknowledgement");
                    assert_eq!(
                        ack,
                        [
                            0, 0, 8, 6, 1, 0, 0, 0, 0, b'r', b'e', b'a', b'd', b'y', b'!', b'!',
                            b'!'
                        ]
                    );
                    drop(result);
                    assert_eq!(drops.load(Ordering::SeqCst), 1);
                }
            }
        });
    }

    #[test]
    fn h2_idle_frame_rejects_data_outside_request_stream() {
        let frame = h2_test_frame(http2::FrameType::Data, 1, Vec::new());
        let err = handle_h2_idle_frame(&frame).unwrap_err();
        assert!(
            err.to_string()
                .contains("unexpected DATA frame outside active request stream")
        );
    }

    #[test]
    fn h2_idle_frame_rejects_continuation_outside_header_block() {
        let frame = h2_test_frame(http2::FrameType::Continuation, 1, Vec::new());
        let err = handle_h2_idle_frame(&frame).unwrap_err();
        assert!(
            err.to_string()
                .contains("unexpected CONTINUATION frame outside header block")
        );
    }

    #[test]
    fn h2_idle_frame_validates_rst_stream_payload() {
        let invalid = h2_test_frame(http2::FrameType::RstStream, 0, 8u32.to_be_bytes().to_vec());
        let err = handle_h2_idle_frame(&invalid).unwrap_err();
        assert!(
            err.to_string()
                .contains("RST_STREAM must not be on stream 0")
        );

        let valid = h2_test_frame(http2::FrameType::RstStream, 3, 8u32.to_be_bytes().to_vec());
        assert!(handle_h2_idle_frame(&valid).is_ok());
    }

    #[test]
    fn h2_idle_frame_validates_priority_payload() {
        let invalid = h2_test_frame(http2::FrameType::Priority, 0, vec![0, 0, 0, 0, 16]);
        let err = handle_h2_idle_frame(&invalid).unwrap_err();
        assert!(err.to_string().contains("PRIORITY must not be on stream 0"));

        let valid = h2_test_frame(http2::FrameType::Priority, 1, vec![0, 0, 0, 0, 16]);
        assert!(handle_h2_idle_frame(&valid).is_ok());
    }

    #[test]
    fn max_header_block_size_is_128k() {
        assert_eq!(MAX_HEADER_BLOCK_SIZE, 128 * 1024);
    }

    #[test]
    fn server_settings_payload_advertises_max_concurrent_streams() {
        // SETTINGS_MAX_CONCURRENT_STREAMS (0x3) = 1
        assert_eq!(SERVER_SETTINGS_PAYLOAD.len(), 6);
        assert_eq!(SERVER_SETTINGS_PAYLOAD[0..2], [0x00, 0x03]);
        assert_eq!(
            u32::from_be_bytes([
                SERVER_SETTINGS_PAYLOAD[2],
                SERVER_SETTINGS_PAYLOAD[3],
                SERVER_SETTINGS_PAYLOAD[4],
                SERVER_SETTINGS_PAYLOAD[5],
            ]),
            1
        );
    }

    #[test]
    fn h2_send_window_update_ignores_other_streams() {
        let mut flow_control = http2::H2FlowControl::new();
        let mut stream_window = 123i64;
        let payload = 7u32.to_be_bytes();

        apply_peer_window_update_for_send(&mut flow_control, &mut stream_window, 3, 5, &payload)
            .expect("window update on different stream should be ignored");

        assert_eq!(stream_window, 123);
    }

    #[test]
    fn h2_send_window_update_applies_connection_and_current_stream() {
        let mut flow_control = http2::H2FlowControl::new();
        let mut stream_window = 10i64;

        let conn_before = flow_control.send_conn_window();
        let conn_payload = 11u32.to_be_bytes();
        apply_peer_window_update_for_send(
            &mut flow_control,
            &mut stream_window,
            9,
            0,
            &conn_payload,
        )
        .expect("connection window update should be applied");
        assert_eq!(flow_control.send_conn_window(), conn_before + 11);
        assert_eq!(stream_window, 10);

        let stream_payload = 13u32.to_be_bytes();
        apply_peer_window_update_for_send(
            &mut flow_control,
            &mut stream_window,
            9,
            9,
            &stream_payload,
        )
        .expect("stream window update should be applied to current stream");
        assert_eq!(stream_window, 23);
    }

    #[test]
    fn h2_send_settings_updates_current_stream_window_delta() {
        let mut flow_control = http2::H2FlowControl::new();
        let mut stream_window = 50i64;
        let mut peer_max_frame_size = 16_384u32;

        let payload = [0x00, 0x04, 0x00, 0x01, 0x11, 0x70]; // id=4, value=70000
        apply_peer_settings(
            &mut flow_control,
            Some(&mut stream_window),
            &mut peer_max_frame_size,
            &payload,
        )
        .expect("valid SETTINGS_INITIAL_WINDOW_SIZE should apply");

        assert_eq!(flow_control.peer_initial_window_size(), 70_000);
        assert_eq!(stream_window, 4_515); // 50 + (70000 - 65535)
        assert_eq!(peer_max_frame_size, 16_384);
    }

    #[test]
    fn h2_send_settings_rejects_invalid_payload_len() {
        let mut flow_control = http2::H2FlowControl::new();
        let mut stream_window = 0i64;
        let mut peer_max_frame_size = 16_384u32;
        let err = apply_peer_settings(
            &mut flow_control,
            Some(&mut stream_window),
            &mut peer_max_frame_size,
            &[0, 1, 2],
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("SETTINGS length must be a multiple of 6")
        );
    }

    #[test]
    fn h2_send_settings_rejects_initial_window_too_large() {
        let mut flow_control = http2::H2FlowControl::new();
        let mut stream_window = 0i64;
        let mut peer_max_frame_size = 16_384u32;
        let payload = [0x00, 0x04, 0x80, 0x00, 0x00, 0x00]; // id=4, value=2^31
        let err = apply_peer_settings(
            &mut flow_control,
            Some(&mut stream_window),
            &mut peer_max_frame_size,
            &payload,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("SETTINGS_INITIAL_WINDOW_SIZE exceeds maximum")
        );
    }

    #[test]
    fn h2_send_settings_window_delta_overflow_is_flow_control_error() {
        let mut flow_control = http2::H2FlowControl::new();
        let mut peer_max_frame_size = 16_384u32;
        // Start with a stream window near the maximum.
        let mut stream_window: i64 = 0x7FFF_FFFF - 10;
        // Increase INITIAL_WINDOW_SIZE by more than 10 from default (65535).
        // Delta = new - old = 0x7FFF_FFFF - 65535 = 2147418112
        // New stream_window = (2^31-1 - 10) + 2147418112 > 2^31-1
        let new_initial: u32 = 0x7FFF_FFFF;
        let payload = [
            0x00,
            0x04,
            new_initial.to_be_bytes()[0],
            new_initial.to_be_bytes()[1],
            new_initial.to_be_bytes()[2],
            new_initial.to_be_bytes()[3],
        ];
        let err = apply_peer_settings(
            &mut flow_control,
            Some(&mut stream_window),
            &mut peer_max_frame_size,
            &payload,
        )
        .unwrap_err();
        assert!(err.to_string().contains("stream window to exceed 2^31-1"));
    }

    #[test]
    fn h2_send_settings_updates_peer_max_frame_size() {
        let mut flow_control = http2::H2FlowControl::new();
        let mut stream_window = 0i64;
        let mut peer_max_frame_size = 65_535u32;
        let payload = [0x00, 0x05, 0x00, 0x00, 0x40, 0x00]; // id=5, value=16384

        apply_peer_settings(
            &mut flow_control,
            Some(&mut stream_window),
            &mut peer_max_frame_size,
            &payload,
        )
        .expect("valid SETTINGS_MAX_FRAME_SIZE should apply");

        assert_eq!(peer_max_frame_size, 16_384);
    }

    #[test]
    fn h2_send_settings_rejects_invalid_max_frame_size() {
        let mut flow_control = http2::H2FlowControl::new();
        let mut stream_window = 0i64;
        let mut peer_max_frame_size = 16_384u32;
        let payload = [0x00, 0x05, 0x00, 0x00, 0x3F, 0xFF]; // id=5, value=16383

        let err = apply_peer_settings(
            &mut flow_control,
            Some(&mut stream_window),
            &mut peer_max_frame_size,
            &payload,
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid SETTINGS_MAX_FRAME_SIZE"));
    }

    #[test]
    fn request_from_h2_headers_rejects_unknown_pseudo_header() {
        let headers: http2::HeaderList = vec![
            (b":method".to_vec(), b"GET".to_vec()),
            (b":path".to_vec(), b"/".to_vec()),
            (b":weird".to_vec(), b"value".to_vec()),
        ];
        let err = request_from_h2_headers(headers).unwrap_err();
        assert!(err.to_string().contains("unknown pseudo-header"));
    }

    #[test]
    fn request_from_h2_headers_rejects_pseudo_after_regular_header() {
        let headers: http2::HeaderList = vec![
            (b":method".to_vec(), b"GET".to_vec()),
            (b":path".to_vec(), b"/".to_vec()),
            (b"x-test".to_vec(), b"ok".to_vec()),
            (b":authority".to_vec(), b"example.com".to_vec()),
        ];
        let err = request_from_h2_headers(headers).unwrap_err();
        assert!(
            err.to_string()
                .contains("pseudo-headers must appear before regular headers")
        );
    }

    fn h2_request_head(method: &[u8], path: &[u8]) -> http2::HeaderList {
        vec![
            (b":method".to_vec(), method.to_vec()),
            (b":scheme".to_vec(), b"http".to_vec()),
            (b":path".to_vec(), path.to_vec()),
            (b":authority".to_vec(), b"example.com".to_vec()),
        ]
    }

    #[test]
    fn h2_request_requires_unique_method_scheme_and_path() {
        for name in [b":method".as_slice(), b":scheme", b":path"] {
            let mut headers = h2_request_head(b"GET", b"/");
            headers.retain(|(field, _)| field != name);
            assert!(
                request_from_h2_headers(headers)
                    .unwrap_err()
                    .to_string()
                    .contains("missing")
            );
        }
        for index in 0..4 {
            let mut headers = h2_request_head(b"GET", b"/");
            headers.push(headers[index].clone());
            assert!(
                request_from_h2_headers(headers)
                    .unwrap_err()
                    .to_string()
                    .contains("duplicate")
            );
        }
        let connect = vec![
            (b":method".to_vec(), b"CONNECT".to_vec()),
            (b":authority".to_vec(), b"example.com:443".to_vec()),
        ];
        assert!(
            request_from_h2_headers(connect)
                .unwrap_err()
                .to_string()
                .contains("CONNECT tunneling is not supported")
        );
    }

    #[test]
    fn h2_request_rejects_invalid_field_names_and_values() {
        let invalid_names: &[&[u8]] = &[
            b"",
            b"Host",
            b"x-UPPER",
            b"bad name",
            b"bad:name",
            b"bad@name",
            b"bad\tname",
            b"bad\x00name",
            b"bad\x7fname",
            b"bad\xffname",
        ];
        for name in invalid_names {
            let mut headers = h2_request_head(b"GET", b"/");
            headers.push((name.to_vec(), b"ok".to_vec()));
            assert!(
                request_from_h2_headers(headers).is_err(),
                "accepted name {name:?}"
            );
        }
        let invalid_values: &[&[u8]] = &[
            b" leading",
            b"trailing ",
            b"\tleading",
            b"trailing\t",
            b"has\x00nul",
            b"has\rreturn",
            b"has\nnewline",
            b"has\x01control",
            b"has\x7fdelete",
        ];
        for value in invalid_values {
            let mut headers = h2_request_head(b"GET", b"/");
            headers.push((b"x-field".to_vec(), value.to_vec()));
            assert!(
                request_from_h2_headers(headers).is_err(),
                "accepted value {value:?}"
            );
        }

        let mut headers = h2_request_head(b"GET", b"/");
        headers.push((b"x!#$%&'*+-.^_`|~".to_vec(), Vec::new()));
        headers.push((
            b"x-field".to_vec(),
            b"internal\twhitespace \x80\xff".to_vec(),
        ));
        let head = request_from_h2_headers(headers).expect("valid field bytes");
        assert_eq!(
            head.request.headers().get("x-field"),
            Some(b"internal\twhitespace \x80\xff".as_slice())
        );
    }

    #[test]
    fn h2_request_rejects_connection_headers_but_accepts_te_trailers() {
        for name in [
            "connection",
            "keep-alive",
            "proxy-connection",
            "transfer-encoding",
            "upgrade",
        ] {
            let mut headers = h2_request_head(b"GET", b"/");
            headers.push((name.as_bytes().to_vec(), b"value".to_vec()));
            assert!(request_from_h2_headers(headers).is_err(), "accepted {name}");
        }
        for value in ["", "chunked", "gzip, trailers", "trailers;q=1", "trailers,"] {
            let mut headers = h2_request_head(b"GET", b"/");
            headers.push((b"te".to_vec(), value.as_bytes().to_vec()));
            assert!(
                request_from_h2_headers(headers).is_err(),
                "accepted TE {value}"
            );
        }
        for value in ["trailers", "Trailers", "trailers,\tTRAILERS"] {
            let mut headers = h2_request_head(b"GET", b"/");
            headers.push((b"te".to_vec(), value.as_bytes().to_vec()));
            assert!(
                request_from_h2_headers(headers).is_ok(),
                "rejected TE {value}"
            );
        }
    }

    #[test]
    fn h2_request_validates_target_then_decodes_routing_path_once() {
        for scheme in ["", "1http", "http:", "http/", "h ttp", "h\u{e9}tp"] {
            let mut headers = h2_request_head(b"GET", b"/");
            headers[1].1 = scheme.as_bytes().to_vec();
            assert!(
                request_from_h2_headers(headers).is_err(),
                "accepted scheme {scheme}"
            );
        }
        for scheme in ["http", "HTTPS", "git+ssh", "example.v1-transport"] {
            let mut headers = h2_request_head(b"GET", b"/");
            headers[1].1 = scheme.as_bytes().to_vec();
            assert!(
                request_from_h2_headers(headers).is_ok(),
                "rejected scheme {scheme}"
            );
        }
        for path in [
            b"".as_slice(),
            b"relative",
            b"http://example.com/",
            b"*",
            b"/path#fragment",
            b"/a b",
            b"/bad%",
            b"/bad%2x",
            b"/bad%C0%AF",
            b"/bad%FF",
            b"/raw\xff",
            b"/back\\slash",
        ] {
            assert!(
                request_from_h2_headers(h2_request_head(b"GET", path)).is_err(),
                "accepted path {path:?}"
            );
        }
        let options =
            request_from_h2_headers(h2_request_head(b"OPTIONS", b"*")).expect("asterisk OPTIONS");
        assert_eq!(options.request.path(), "*");
        let mut non_http = h2_request_head(b"GET", b"");
        non_http[1].1 = b"custom".to_vec();
        non_http.pop();
        assert!(
            request_from_h2_headers(non_http).is_ok(),
            "non-HTTP schemes may have no authority or path"
        );
        let head = request_from_h2_headers(h2_request_head(
            b"GET",
            b"/a%2Fb:part@site?tag=a&tag=b&next=%2F%3F",
        ))
        .expect("encoded URI");
        assert_eq!(head.request.path(), "/a/b:part@site");
        assert_eq!(head.request.query(), Some("tag=a&tag=b&next=%2F%3F"));
        assert_eq!(
            head.request.raw_target(),
            Some("/a%2Fb:part@site?tag=a&tag=b&next=%2F%3F")
        );
    }

    #[test]
    fn h2_request_validates_authority_and_preserves_its_precedence() {
        for authority in [
            "",
            "user@example.com",
            "example.com/path",
            "example.com?query",
            "example.com#fragment",
            "example.com:bad",
            ":80",
            "[::1",
            "::1",
            "[]",
            "[127.0.0.1]",
            "[::1]:bad",
            "example%zz.com",
        ] {
            let mut headers = h2_request_head(b"GET", b"/");
            headers[3].1 = authority.as_bytes().to_vec();
            assert!(
                request_from_h2_headers(headers).is_err(),
                "accepted authority {authority}"
            );
        }
        for (scheme, authority, host) in [
            ("http", "Example.COM", "example.com:80"),
            ("https", "Example.COM:443", "example.com"),
            ("http", "[2001:db8::1]:80", "[2001:0db8:0:0:0:0:0:1]"),
            ("http", "example.com:008080", "EXAMPLE.COM:8080"),
            ("http", "%65xample.com", "example.com"),
        ] {
            let mut headers = h2_request_head(b"GET", b"/");
            headers[1].1 = scheme.as_bytes().to_vec();
            headers[3].1 = authority.as_bytes().to_vec();
            headers.push((b"host".to_vec(), host.as_bytes().to_vec()));
            let head = request_from_h2_headers(headers).expect("equivalent authority and Host");
            assert_eq!(
                head.request.headers().get("host"),
                Some(authority.as_bytes()),
                "Host must never overwrite :authority"
            );
        }
        for host in [
            "other.example.com",
            "example.com:443",
            "example.com, other.example.com",
            "user@example.com",
        ] {
            let mut headers = h2_request_head(b"GET", b"/");
            headers.push((b"host".to_vec(), host.as_bytes().to_vec()));
            assert!(
                request_from_h2_headers(headers).is_err(),
                "accepted conflicting Host {host}"
            );
        }
        let mut translated = h2_request_head(b"GET", b"/");
        translated.pop();
        translated.push((b"host".to_vec(), b"example.com".to_vec()));
        assert!(
            request_from_h2_headers(translated.clone()).is_ok(),
            "translated requests may use Host alone"
        );
        translated.push((b"host".to_vec(), b"example.com".to_vec()));
        assert!(
            request_from_h2_headers(translated)
                .unwrap_err()
                .to_string()
                .contains("duplicate Host")
        );
    }

    #[test]
    fn h2_authority_syntax_does_not_apply_dns_admission_policy() {
        // These are valid RFC 3986 authorities. The separate server host policy
        // can still reject hosts it cannot resolve or admit.
        for authority in [
            "example.com.",
            "service_name",
            "example.com:",
            "example.com:0",
            "example.com:65536",
            "[v1.future:address]",
        ] {
            let mut headers = h2_request_head(b"GET", b"/");
            headers[3].1 = authority.as_bytes().to_vec();
            assert!(
                request_from_h2_headers(headers).is_ok(),
                "rejected URI syntax {authority}"
            );
        }
    }

    #[test]
    fn h2_request_canonicalizes_consistent_content_lengths() {
        for (values, expected) in [
            (vec![], None),
            (vec!["0"], Some(0)),
            (vec!["0042"], Some(42)),
            (vec!["42", "042"], Some(42)),
            (vec!["42,\t0042", "42"], Some(42)),
        ] {
            let mut headers = h2_request_head(b"POST", b"/");
            for value in values {
                headers.push((b"content-length".to_vec(), value.as_bytes().to_vec()));
            }
            let head = request_from_h2_headers(headers).expect("consistent content-length");
            assert_eq!(head.content_length, expected);
            assert_eq!(
                head.request
                    .headers()
                    .get("content-length")
                    .map(|value| std::str::from_utf8(value).unwrap().to_string()),
                expected.map(|length| length.to_string())
            );
        }
        let mut headers = h2_request_head(b"POST", b"/");
        headers.push((
            b"content-length".to_vec(),
            usize::MAX.to_string().into_bytes(),
        ));
        assert_eq!(
            request_from_h2_headers(headers).unwrap().content_length,
            Some(usize::MAX)
        );
    }

    #[test]
    fn h2_request_rejects_ambiguous_or_invalid_content_lengths() {
        for value in [
            "",
            "-1",
            "+1",
            "0x10",
            "1.0",
            "4 2",
            "4\t2",
            ",42",
            "42,",
            "42,,42",
            "42,43",
            "184467440737095516160",
        ] {
            let mut headers = h2_request_head(b"POST", b"/");
            headers.push((b"content-length".to_vec(), value.as_bytes().to_vec()));
            assert!(
                request_from_h2_headers(headers).is_err(),
                "accepted content-length {value:?}"
            );
        }
        let mut headers = h2_request_head(b"POST", b"/");
        headers.push((b"content-length".to_vec(), b"42".to_vec()));
        headers.push((b"content-length".to_vec(), b"43".to_vec()));
        assert!(
            request_from_h2_headers(headers)
                .unwrap_err()
                .to_string()
                .contains("conflicting content-length")
        );
    }

    #[test]
    fn h2_request_preserves_repeated_cookies_and_regular_fields_in_order() {
        let mut headers = h2_request_head(b"GET", b"/");
        headers.extend([
            (b"cookie".to_vec(), b"session=first".to_vec()),
            (b"accept".to_vec(), b"application/json".to_vec()),
            (b"cookie".to_vec(), b"csrf=second".to_vec()),
            (b"accept".to_vec(), b"text/plain".to_vec()),
        ]);
        let head = request_from_h2_headers(headers).expect("repeated fields");
        assert_eq!(
            head.request.headers().get("cookie"),
            Some(b"session=first; csrf=second".as_slice())
        );
        assert_eq!(
            head.request.headers().get("accept"),
            Some(b"application/json, text/plain".as_slice())
        );
        assert_eq!(
            head.request.headers().get_all("cookie").collect::<Vec<_>>(),
            vec![b"session=first".as_slice(), b"csrf=second"]
        );
        assert_eq!(
            head.request.headers().get_all("accept").collect::<Vec<_>>(),
            vec![b"application/json".as_slice(), b"text/plain"]
        );
    }

    #[test]
    fn repeated_header_extraction_matches_http1_and_http2_occurrences() {
        use fastapi_core::{FromRequest, HeaderName, HeaderValues, HeaderValuesExtractError};

        #[derive(Debug)]
        struct Tags;
        impl HeaderName for Tags {
            const NAME: &'static str = "x-tag";
        }

        fn requests(values: &[&[u8]]) -> [Request; 2] {
            let mut wire = b"GET / HTTP/1.1\r\nHost: example.com\r\n".to_vec();
            let mut headers = h2_request_head(b"GET", b"/");
            for value in values {
                wire.extend_from_slice(b"X-Tag: ");
                wire.extend_from_slice(value);
                wire.extend_from_slice(b"\r\n");
                headers.push((b"x-tag".to_vec(), value.to_vec()));
            }
            wire.extend_from_slice(b"\r\n");
            [
                crate::parser::Parser::new().parse(&wire).unwrap(),
                request_from_h2_headers(headers).unwrap().request,
            ]
        }

        let ctx = RequestContext::new(Cx::for_testing(), 1);
        for mut request in requests(&[b"first, second", b"", b"last"]) {
            let values = block_on(HeaderValues::<String, Tags>::from_request(
                &ctx,
                &mut request,
            ))
            .unwrap();
            assert_eq!(values.values, ["first, second", "", "last"]);
        }
        for mut request in requests(&[b"7", b"8", b"9"]) {
            let values =
                block_on(HeaderValues::<u32, Tags>::from_request(&ctx, &mut request)).unwrap();
            assert_eq!(values.values, [7, 8, 9]);
        }
        for mut request in requests(&[b"7", b"bad, value"]) {
            let error =
                block_on(HeaderValues::<u32, Tags>::from_request(&ctx, &mut request)).unwrap_err();
            assert!(
                matches!(error, HeaderValuesExtractError::ParseError { index: 1, value, .. } if value == "bad, value")
            );
        }
        for mut request in requests(&[b"valid", &[0xff]]) {
            let error = block_on(HeaderValues::<String, Tags>::from_request(
                &ctx,
                &mut request,
            ))
            .unwrap_err();
            assert!(
                matches!(error, HeaderValuesExtractError::InvalidUtf8 { index: 1, value, .. } if value == [0xff])
            );
        }
    }

    // ========================================================================
    // Host header validation tests
    // ========================================================================

    #[test]
    fn host_validation_missing_host_rejected() {
        let config = ServerConfig::default();
        let request = Request::new(fastapi_core::Method::Get, "/");
        let err = validate_host_header(&request, &config).unwrap_err();
        assert_eq!(err.kind, HostValidationErrorKind::Missing);
        assert_eq!(err.response().status().as_u16(), 400);
    }

    #[test]
    fn host_validation_allows_configured_host() {
        let config = ServerConfig::default().with_allowed_hosts(["example.com"]);
        let mut request = Request::new(fastapi_core::Method::Get, "/");
        request
            .headers_mut()
            .insert("Host".to_string(), b"example.com".to_vec());
        assert!(validate_host_header(&request, &config).is_ok());
    }

    #[test]
    fn host_validation_rejects_disallowed_host() {
        let config = ServerConfig::default().with_allowed_hosts(["example.com"]);
        let mut request = Request::new(fastapi_core::Method::Get, "/");
        request
            .headers_mut()
            .insert("Host".to_string(), b"evil.com".to_vec());
        let err = validate_host_header(&request, &config).unwrap_err();
        assert_eq!(err.kind, HostValidationErrorKind::NotAllowed);
    }

    #[test]
    fn host_validation_wildcard_allows_subdomains_only() {
        let config = ServerConfig::default().with_allowed_hosts(["*.example.com"]);
        let mut request = Request::new(fastapi_core::Method::Get, "/");
        request
            .headers_mut()
            .insert("Host".to_string(), b"api.example.com".to_vec());
        assert!(validate_host_header(&request, &config).is_ok());

        let mut request = Request::new(fastapi_core::Method::Get, "/");
        request
            .headers_mut()
            .insert("Host".to_string(), b"example.com".to_vec());
        let err = validate_host_header(&request, &config).unwrap_err();
        assert_eq!(err.kind, HostValidationErrorKind::NotAllowed);
    }

    #[test]
    fn host_validation_uses_x_forwarded_host_when_trusted() {
        let config = ServerConfig::default()
            .with_allowed_hosts(["example.com"])
            .with_trust_x_forwarded_host(true);
        let mut request = Request::new(fastapi_core::Method::Get, "/");
        request
            .headers_mut()
            .insert("Host".to_string(), b"internal.local".to_vec());
        request
            .headers_mut()
            .insert("X-Forwarded-Host".to_string(), b"example.com".to_vec());
        assert!(validate_host_header(&request, &config).is_ok());
    }

    #[test]
    fn host_validation_rejects_invalid_host_value() {
        let config = ServerConfig::default();
        let mut request = Request::new(fastapi_core::Method::Get, "/");
        request
            .headers_mut()
            .insert("Host".to_string(), b"bad host".to_vec());
        let err = validate_host_header(&request, &config).unwrap_err();
        assert_eq!(err.kind, HostValidationErrorKind::Invalid);
    }

    #[test]
    fn host_validation_rejects_invalid_supplied_ports() {
        let config = ServerConfig::default();
        for host in [
            "example.com:",
            "example.com:bad",
            "example.com:0",
            "example.com:65536",
            "[::1]:bad",
            "[::1]:65536",
        ] {
            let mut request = Request::new(Method::Get, "/");
            request
                .headers_mut()
                .insert("Host", host.as_bytes().to_vec());
            let err = validate_host_header(&request, &config)
                .expect_err("invalid port must not become an absent port");
            assert_eq!(err.kind, HostValidationErrorKind::Invalid, "{host}");
            assert_eq!(err.response().status(), StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn h2_request_preserves_encoded_target_for_redirects() {
        let head = request_from_h2_headers(vec![
            (b":method".to_vec(), b"GET".to_vec()),
            (b":scheme".to_vec(), b"http".to_vec()),
            (b":path".to_vec(), b"/a%3Fpart?tag=a&tag=b".to_vec()),
            (b":authority".to_vec(), b"[::1]:8080".to_vec()),
        ])
        .expect("valid HTTP/2 headers");
        let request = head.request;
        assert_eq!(request.path(), "/a?part");
        assert_eq!(request.query(), Some("tag=a&tag=b"));
        assert_eq!(request.raw_target(), Some("/a%3Fpart?tag=a&tag=b"));
    }

    // One real TCP connection exercises parser -> host admission -> App
    // middleware -> ResponseWriter, and the server thread is joined afterwards.
    fn redirect_over_tcp(config: ServerConfig, https_port: u16, request: &[u8]) -> String {
        redirect_with_middleware_over_tcp(
            config,
            fastapi_core::middleware::HttpsRedirectMiddleware::new().https_port(https_port),
            request,
        )
    }

    fn redirect_with_middleware_over_tcp(
        config: ServerConfig,
        middleware: fastapi_core::middleware::HttpsRedirectMiddleware,
        request: &[u8],
    ) -> String {
        use std::io::{Read as _, Write as _};

        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let server_thread = std::thread::spawn(move || {
            let reactor = asupersync::runtime::reactor::create_reactor().expect("test reactor");
            let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
                .with_reactor(reactor)
                .build()
                .expect("test runtime");
            runtime.block_on(async move {
                let cx = Cx::current().expect("runtime caller context");
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("test listener");
                addr_tx
                    .send(listener.local_addr().expect("listener address"))
                    .expect("send address");
                let (stream, peer) = listener.accept().await.expect("test connection");
                let app = App::builder()
                    .middleware(middleware)
                    .get("/", |_ctx: &RequestContext, _req: &mut Request| async {
                        Response::ok()
                    })
                    .get(
                        "/{rest:path}",
                        |_ctx: &RequestContext, _req: &mut Request| async { Response::ok() },
                    )
                    .build();
                TcpServer::new(config)
                    .handle_connection_app(&cx, stream, peer, &app)
                    .await
            })
        });
        let addr = addr_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server address");
        let mut stream = std::net::TcpStream::connect(addr).expect("client connects");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("client read deadline");
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .expect("client write deadline");
        stream.write_all(request).expect("client writes request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("client reads response");
        server_thread
            .join()
            .expect("server thread joins")
            .expect("connection completes");
        response
    }

    fn response_location(response: &str) -> Option<&str> {
        response.split("\r\n").find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("location").then(|| value.trim())
        })
    }

    #[test]
    fn https_redirect_tcp_preserves_encoded_target_and_valid_authorities() {
        for (host, port, location) in [
            (
                "example.com:8080",
                443,
                "https://example.com/a%3Fpart%23frag%2Fend?tag=a&tag=b&next=x%26y",
            ),
            (
                "127.0.0.1:8080",
                8443,
                "https://127.0.0.1:8443/a%3Fpart%23frag%2Fend?tag=a&tag=b&next=x%26y",
            ),
            (
                "[2001:db8::1]:8080",
                443,
                "https://[2001:db8::1]/a%3Fpart%23frag%2Fend?tag=a&tag=b&next=x%26y",
            ),
            (
                "[::1]:8080",
                8443,
                "https://[::1]:8443/a%3Fpart%23frag%2Fend?tag=a&tag=b&next=x%26y",
            ),
        ] {
            let request = format!(
                "GET /a%3Fpart%23frag%2Fend?tag=a&tag=b&next=x%26y HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
            );
            let response = redirect_over_tcp(ServerConfig::default(), port, request.as_bytes());
            assert!(response.starts_with("HTTP/1.1 301"), "{response}");
            assert_eq!(response_location(&response), Some(location), "{host}");
        }
    }

    #[test]
    fn https_redirect_tcp_uses_only_admitted_forwarded_authority() {
        let config = ServerConfig::default()
            .with_allowed_hosts(["good.example"])
            .with_trust_x_forwarded_host(true);
        let response = redirect_over_tcp(config, 443, b"GET /path?x=1 HTTP/1.1\r\nHost: evil.example\r\nX-Forwarded-Host: good.example\r\nConnection: close\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 301"), "{response}");
        assert_eq!(
            response_location(&response),
            Some("https://good.example/path?x=1")
        );

        let config = ServerConfig::default().with_allowed_hosts(["good.example"]);
        let response = redirect_over_tcp(config, 443, b"GET /%40evil.example/ HTTP/1.1\r\nHost: good.example\r\nX-Forwarded-Host: evil.example\r\nForwarded: host=evil.example;proto=http\r\nConnection: close\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 301"), "{response}");
        assert_eq!(
            response_location(&response),
            Some("https://good.example/%40evil.example/")
        );
    }

    #[test]
    fn https_redirect_tcp_authenticates_scheme_headers() {
        for (trusted_proxy, headers, secure) in [
            (false, "X-Forwarded-Proto: https\r\n", false),
            (
                false,
                "Forwarded: proto=https\r\nX-Forwarded-Ssl: on\r\nFront-End-Https: on\r\n",
                false,
            ),
            (
                true,
                "X-Forwarded-Proto: https\r\nForwarded: proto=http\r\n",
                true,
            ),
            (
                true,
                "Forwarded: proto=https\r\nX-Forwarded-Ssl: on\r\nFront-End-Https: on\r\n",
                false,
            ),
            (
                true,
                "X-Forwarded-Proto: http\r\nForwarded: proto=https\r\n",
                false,
            ),
            (true, "X-Forwarded-Proto: https, http\r\n", false),
            (
                true,
                "X-Forwarded-Proto: http\r\nX-Forwarded-Proto: https\r\n",
                false,
            ),
        ] {
            let mut middleware = fastapi_core::middleware::HttpsRedirectMiddleware::new();
            if trusted_proxy {
                middleware = middleware.trust_loopback_proxy();
            }
            let request = format!(
                "GET / HTTP/1.1\r\nHost: example.com\r\n{headers}Connection: close\r\n\r\n"
            );
            let response = redirect_with_middleware_over_tcp(
                ServerConfig::default(),
                middleware,
                request.as_bytes(),
            );
            let expected_status = if secure {
                "HTTP/1.1 200"
            } else {
                "HTTP/1.1 301"
            };
            assert!(response.starts_with(expected_status), "{response}");
            assert_eq!(
                response_location(&response),
                if secure {
                    None
                } else {
                    Some("https://example.com/")
                }
            );
            let has_hsts = response.lines().any(|line| {
                line.split_once(':')
                    .is_some_and(|(name, _)| name.eq_ignore_ascii_case("strict-transport-security"))
            });
            assert_eq!(has_hsts, secure, "{response}");
        }
    }

    #[test]
    fn https_redirect_tcp_rejects_bad_authorities_and_non_origin_targets() {
        for host in [
            "good.example@evil.example",
            "good.example:bad",
            "good.example:0",
            "good.example:65536",
            "[::1]:bad",
            "[::1",
        ] {
            let request =
                format!("GET /path HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
            let response = redirect_over_tcp(ServerConfig::default(), 443, request.as_bytes());
            assert!(response.starts_with("HTTP/1.1 400"), "{host}: {response}");
            assert_eq!(response_location(&response), None, "{host}");
        }
        for target in [
            "@evil.example/",
            "http://evil.example/",
            "%2F@evil.example/",
            "/path#fragment",
            "/bad%GG",
        ] {
            let request =
                format!("GET {target} HTTP/1.1\r\nHost: good.example\r\nConnection: close\r\n\r\n");
            let response = redirect_over_tcp(ServerConfig::default(), 443, request.as_bytes());
            assert!(response.starts_with("HTTP/1.1 400"), "{target}: {response}");
            assert_eq!(response_location(&response), None, "{target}");
        }
    }

    // ========================================================================
    // WebSocket upgrade request detection tests
    // ========================================================================

    #[test]
    fn websocket_upgrade_detection_accepts_token_lists_case_insensitive() {
        let mut request = Request::new(fastapi_core::Method::Get, "/ws");
        request
            .headers_mut()
            .insert("Upgrade".to_string(), b"h2c, WebSocket".to_vec());
        request
            .headers_mut()
            .insert("Connection".to_string(), b"keep-alive, UPGRADE".to_vec());

        assert!(is_websocket_upgrade_request(&request));
    }

    #[test]
    fn websocket_upgrade_detection_rejects_missing_connection_upgrade_token() {
        let mut request = Request::new(fastapi_core::Method::Get, "/ws");
        request
            .headers_mut()
            .insert("Upgrade".to_string(), b"websocket".to_vec());
        request
            .headers_mut()
            .insert("Connection".to_string(), b"keep-alive".to_vec());

        assert!(!is_websocket_upgrade_request(&request));
    }

    #[test]
    fn websocket_upgrade_detection_rejects_non_get_method() {
        let mut request = Request::new(fastapi_core::Method::Post, "/ws");
        request
            .headers_mut()
            .insert("Upgrade".to_string(), b"websocket".to_vec());
        request
            .headers_mut()
            .insert("Connection".to_string(), b"upgrade".to_vec());

        assert!(!is_websocket_upgrade_request(&request));
    }

    // ========================================================================
    // Keep-alive detection tests
    // ========================================================================

    #[test]
    fn keep_alive_default_http11() {
        // HTTP/1.1 defaults to keep-alive
        let mut request = Request::new(fastapi_core::Method::Get, "/path".to_string());
        request
            .headers_mut()
            .insert("Host".to_string(), b"example.com".to_vec());
        assert!(should_keep_alive(&request));
    }

    #[test]
    fn keep_alive_explicit_keep_alive() {
        let mut request = Request::new(fastapi_core::Method::Get, "/path".to_string());
        request
            .headers_mut()
            .insert("Connection".to_string(), b"keep-alive".to_vec());
        assert!(should_keep_alive(&request));
    }

    #[test]
    fn keep_alive_connection_close() {
        let mut request = Request::new(fastapi_core::Method::Get, "/path".to_string());
        request
            .headers_mut()
            .insert("Connection".to_string(), b"close".to_vec());
        assert!(!should_keep_alive(&request));
    }

    #[test]
    fn keep_alive_connection_close_case_insensitive() {
        let mut request = Request::new(fastapi_core::Method::Get, "/path".to_string());
        request
            .headers_mut()
            .insert("Connection".to_string(), b"CLOSE".to_vec());
        assert!(!should_keep_alive(&request));
    }

    #[test]
    fn keep_alive_multiple_values() {
        let mut request = Request::new(fastapi_core::Method::Get, "/path".to_string());
        request
            .headers_mut()
            .insert("Connection".to_string(), b"keep-alive, upgrade".to_vec());
        assert!(should_keep_alive(&request));
    }

    // ========================================================================
    // Timeout behavior tests
    // ========================================================================

    #[test]
    fn timeout_budget_created_relative_to_current_time() {
        let config = ServerConfig::new("127.0.0.1:8080").with_request_timeout_secs(45);
        let budget = Budget::new().with_deadline(request_deadline_at(
            Time::from_secs(90),
            config.request_timeout,
        ));
        assert_eq!(budget.deadline, Some(Time::from_secs(135)));
    }

    /// The server clock must share asupersync's process epoch: with a private
    /// epoch the two drifted apart by the process uptime at first use, and
    /// every `timeout(current_time(), ..)` was born already expired.
    #[test]
    fn current_time_shares_asupersync_process_epoch() {
        // Claim the shared epoch, then let real time pass before the first
        // server clock read, exactly like a server that starts late.
        let _ = asupersync::time::wall_now();
        std::thread::sleep(Duration::from_millis(120));
        let server_now = current_time();
        let runtime_now = asupersync::time::wall_now();
        let skew = runtime_now.as_nanos().abs_diff(server_now.as_nanos());
        assert!(
            skew < Duration::from_millis(50).as_nanos() as u64,
            "server clock must not lag the runtime clock: skew {skew} ns"
        );
    }

    #[test]
    fn timeout_duration_conversion_from_time() {
        let timeout = Time::from_secs(30);
        let duration = Duration::from_nanos(timeout.as_nanos());
        assert_eq!(duration, Duration::from_secs(30));
    }

    #[test]
    fn timeout_duration_conversion_from_time_millis() {
        let timeout = Time::from_millis(1500);
        let duration = Duration::from_nanos(timeout.as_nanos());
        assert_eq!(duration, Duration::from_millis(1500));
    }

    #[test]
    fn gateway_timeout_response_has_correct_status() {
        let response = Response::with_status(StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(response.status().as_u16(), 504);
    }

    #[test]
    fn gateway_timeout_response_with_body() {
        let response = Response::with_status(StatusCode::GATEWAY_TIMEOUT).body(
            fastapi_core::ResponseBody::Bytes(b"Request timed out".to_vec()),
        );
        assert_eq!(response.status().as_u16(), 504);
        // Verify body is set (not empty)
        assert!(response.body_ref().len() > 0);
    }

    #[test]
    fn elapsed_time_check_logic() {
        // Test the timeout check logic in isolation
        let start = Instant::now();
        let timeout_duration = Duration::from_millis(10);

        // Immediately after start, should not be timed out
        assert!(start.elapsed() <= timeout_duration);

        // Wait a bit longer than the timeout
        std::thread::sleep(Duration::from_millis(20));

        // Now should be timed out
        assert!(start.elapsed() > timeout_duration);
    }

    // ========================================================================
    // Connection limit tests
    // ========================================================================

    #[test]
    fn connection_counter_starts_at_zero() {
        let server = TcpServer::default();
        assert_eq!(server.current_connections(), 0);
    }

    #[test]
    fn try_acquire_connection_unlimited() {
        // With max_connections = 0 (unlimited), should always succeed
        let server = TcpServer::default();
        assert_eq!(server.config().max_connections, 0);

        // Acquire several connections
        for _ in 0..100 {
            assert!(server.try_acquire_connection());
        }
        assert_eq!(server.current_connections(), 100);

        // Release them all
        for _ in 0..100 {
            server.release_connection();
        }
        assert_eq!(server.current_connections(), 0);
    }

    #[test]
    fn try_acquire_connection_with_limit() {
        let config = ServerConfig::new("127.0.0.1:8080").with_max_connections(5);
        let server = TcpServer::new(config);

        // Acquire up to the limit
        for i in 0..5 {
            assert!(
                server.try_acquire_connection(),
                "Should acquire connection {i}"
            );
        }
        assert_eq!(server.current_connections(), 5);

        // Next one should fail
        assert!(!server.try_acquire_connection());
        assert_eq!(server.current_connections(), 5);

        // Release one
        server.release_connection();
        assert_eq!(server.current_connections(), 4);

        // Now we can acquire one more
        assert!(server.try_acquire_connection());
        assert_eq!(server.current_connections(), 5);
    }

    #[test]
    fn try_acquire_connection_single_connection_limit() {
        let config = ServerConfig::new("127.0.0.1:8080").with_max_connections(1);
        let server = TcpServer::new(config);

        // First acquire succeeds
        assert!(server.try_acquire_connection());
        assert_eq!(server.current_connections(), 1);

        // Second fails
        assert!(!server.try_acquire_connection());
        assert_eq!(server.current_connections(), 1);

        // After release, can acquire again
        server.release_connection();
        assert!(server.try_acquire_connection());
    }

    #[test]
    fn app_connection_task_clone_shares_counters_but_not_handle_registry() {
        let server = TcpServer::new(ServerConfig::new("127.0.0.1:0").with_max_connections(4));

        assert!(server.try_acquire_connection());
        let task_server = server.clone_for_connection_task();

        assert_eq!(task_server.current_connections(), 1);
        assert_eq!(server.current_connections(), 1);
        assert_eq!(task_server.metrics().total_accepted, 1);
        assert_eq!(
            task_server
                .connection_handles
                .lock()
                .expect("task handle registry should not be poisoned")
                .len(),
            0
        );

        task_server.release_connection();
        assert_eq!(server.current_connections(), 0);
    }

    #[test]
    fn service_unavailable_response_has_correct_status() {
        let response = Response::with_status(StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.status().as_u16(), 503);
    }

    #[test]
    fn service_unavailable_response_with_body() {
        let response = Response::with_status(StatusCode::SERVICE_UNAVAILABLE)
            .header("connection", b"close".to_vec())
            .body(fastapi_core::ResponseBody::Bytes(
                b"503 Service Unavailable: connection limit reached".to_vec(),
            ));
        assert_eq!(response.status().as_u16(), 503);
        assert!(response.body_ref().len() > 0);
    }

    #[test]
    fn config_max_connections_default_is_zero() {
        let config = ServerConfig::default();
        assert_eq!(config.max_connections, 0);
    }

    #[test]
    fn config_max_connections_can_be_set() {
        let config = ServerConfig::new("127.0.0.1:8080").with_max_connections(100);
        assert_eq!(config.max_connections, 100);
    }

    // ========================================================================
    // Keep-alive configuration tests
    // ========================================================================

    #[test]
    fn config_keep_alive_timeout_default() {
        let config = ServerConfig::default();
        assert_eq!(
            config.keep_alive_timeout,
            Duration::from_secs(DEFAULT_KEEP_ALIVE_TIMEOUT_SECS)
        );
    }

    #[test]
    fn config_keep_alive_timeout_can_be_set() {
        let config =
            ServerConfig::new("127.0.0.1:8080").with_keep_alive_timeout(Duration::from_secs(120));
        assert_eq!(config.keep_alive_timeout, Duration::from_secs(120));
    }

    #[test]
    fn config_keep_alive_timeout_can_be_set_secs() {
        let config = ServerConfig::new("127.0.0.1:8080").with_keep_alive_timeout_secs(90);
        assert_eq!(config.keep_alive_timeout, Duration::from_secs(90));
    }

    #[test]
    fn config_request_read_timeout_is_off_by_default_and_can_be_set() {
        assert!(ServerConfig::default().request_read_timeout.is_zero());
        let config =
            ServerConfig::new("127.0.0.1:8080").with_request_read_timeout(Duration::from_secs(10));
        assert_eq!(config.request_read_timeout, Duration::from_secs(10));
    }

    #[test]
    fn config_http2_prior_knowledge_is_on_by_default_and_can_be_turned_off() {
        assert!(ServerConfig::default().http2_prior_knowledge);
        let config = ServerConfig::new("127.0.0.1:8080").with_http2_prior_knowledge(false);
        assert!(!config.http2_prior_knowledge);
    }

    #[test]
    fn read_timeouts_are_recognized_and_other_errors_are_not() {
        assert!(is_read_timeout(&ServerError::KeepAliveTimeout));
        assert!(is_read_timeout(&ServerError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "request read deadline exceeded",
        ))));
        assert!(!is_read_timeout(&ServerError::Io(io::Error::other(
            "reset"
        ))));
        assert!(!is_read_timeout(&ServerError::Shutdown));
    }

    #[test]
    fn config_max_requests_per_connection_default() {
        let config = ServerConfig::default();
        assert_eq!(
            config.max_requests_per_connection,
            DEFAULT_MAX_REQUESTS_PER_CONNECTION
        );
    }

    #[test]
    fn config_max_requests_per_connection_can_be_set() {
        let config = ServerConfig::new("127.0.0.1:8080").with_max_requests_per_connection(50);
        assert_eq!(config.max_requests_per_connection, 50);
    }

    #[test]
    fn config_max_requests_per_connection_unlimited() {
        let config = ServerConfig::new("127.0.0.1:8080").with_max_requests_per_connection(0);
        assert_eq!(config.max_requests_per_connection, 0);
    }

    #[test]
    fn response_with_keep_alive_header() {
        let response = Response::ok().header("connection", b"keep-alive".to_vec());
        let headers = response.headers();
        let connection_header = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("connection"));
        assert!(connection_header.is_some());
        assert_eq!(connection_header.unwrap().1, b"keep-alive");
    }

    #[test]
    fn response_with_close_header() {
        let response = Response::ok().header("connection", b"close".to_vec());
        let headers = response.headers();
        let connection_header = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("connection"));
        assert!(connection_header.is_some());
        assert_eq!(connection_header.unwrap().1, b"close");
    }

    // ========================================================================
    // Connection draining tests
    // ========================================================================

    #[test]
    fn config_drain_timeout_default() {
        let config = ServerConfig::default();
        assert_eq!(
            config.drain_timeout,
            Duration::from_secs(DEFAULT_DRAIN_TIMEOUT_SECS)
        );
    }

    #[test]
    fn config_drain_timeout_can_be_set() {
        let config =
            ServerConfig::new("127.0.0.1:8080").with_drain_timeout(Duration::from_secs(60));
        assert_eq!(config.drain_timeout, Duration::from_secs(60));
    }

    #[test]
    fn config_drain_timeout_can_be_set_secs() {
        let config = ServerConfig::new("127.0.0.1:8080").with_drain_timeout_secs(45);
        assert_eq!(config.drain_timeout, Duration::from_secs(45));
    }

    #[test]
    fn server_not_draining_initially() {
        let server = TcpServer::default();
        assert!(!server.is_draining());
    }

    #[test]
    fn server_start_drain_sets_flag() {
        let server = TcpServer::default();
        assert!(!server.is_draining());
        server.start_drain();
        assert!(server.is_draining());
    }

    #[test]
    fn server_start_drain_idempotent() {
        let server = TcpServer::default();
        server.start_drain();
        assert!(server.is_draining());
        server.start_drain();
        assert!(server.is_draining());
    }

    #[test]
    fn wait_for_drain_returns_true_when_no_connections() {
        block_on(async {
            let server = TcpServer::default();
            assert_eq!(server.current_connections(), 0);
            let result = server
                .wait_for_drain(Duration::from_millis(100), Some(Duration::from_millis(1)))
                .await;
            assert!(result);
        });
    }

    #[test]
    fn drain_yields_to_a_connection_on_the_same_executor() {
        for cancelled in [false, true] {
            block_on(async {
                if cancelled {
                    Cx::current()
                        .expect("runtime Cx")
                        .cancel_fast(asupersync::types::CancelKind::User);
                }
                let server = TcpServer::default();
                assert!(server.try_acquire_connection());
                let mut drain = std::pin::pin!(
                    server.wait_for_drain(Duration::from_secs(1), Some(Duration::from_millis(1)))
                );
                // Only release after the waiting task has registered its first pending poll.
                let mut released = false;
                let drained = std::future::poll_fn(|task| {
                    let poll = drain.as_mut().poll(task);
                    if poll.is_pending() && !released {
                        server.release_connection();
                        released = true;
                        task.waker().wake_by_ref();
                    }
                    poll
                })
                .await;
                assert!(released && drained);
            });
        }
    }

    #[test]
    fn wait_for_drain_timeout_with_connections() {
        block_on(async {
            let server = TcpServer::default();
            // Simulate active connections
            server.try_acquire_connection();
            server.try_acquire_connection();
            assert_eq!(server.current_connections(), 2);

            // Wait should timeout since connections won't drain on their own
            let result = server
                .wait_for_drain(Duration::from_millis(50), Some(Duration::from_millis(5)))
                .await;
            assert!(!result);
            assert_eq!(server.current_connections(), 2);
        });
    }

    #[test]
    fn drain_returns_zero_when_no_connections() {
        block_on(async {
            let server = TcpServer::new(
                ServerConfig::new("127.0.0.1:8080").with_drain_timeout(Duration::from_millis(100)),
            );
            assert_eq!(server.current_connections(), 0);
            let remaining = server.drain().await;
            assert_eq!(remaining, 0);
            assert!(server.is_draining());
        });
    }

    #[test]
    fn drain_returns_count_when_connections_remain() {
        block_on(async {
            let server = TcpServer::new(
                ServerConfig::new("127.0.0.1:8080").with_drain_timeout(Duration::from_millis(50)),
            );
            // Simulate active connections that won't drain
            server.try_acquire_connection();
            server.try_acquire_connection();
            server.try_acquire_connection();

            let remaining = server.drain().await;
            assert_eq!(remaining, 3);
            assert!(server.is_draining());
        });
    }

    #[test]
    fn cleanup_completed_handles_prunes_finished_runtime_tasks() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant as StdInstant};

        let runtime = asupersync::runtime::RuntimeBuilder::new()
            .worker_threads(2)
            .build()
            .expect("runtime build");
        let cx = runtime.request_cx_with_budget(Budget::INFINITE);
        let server = TcpServer::default();
        let (tx, rx) = mpsc::sync_channel(1);

        let join = cx
            .spawn(move |_| async move {
                tx.send(()).expect("completion signal should send");
            })
            .expect("admit task");

        server
            .connection_handles
            .lock()
            .expect("connection handle mutex should not be poisoned")
            .push(join);

        rx.recv_timeout(Duration::from_secs(5))
            .expect("spawned runtime task should complete");

        // Generous deadline so the test does not flake on heavily-loaded CI
        // runners (e.g. macos-latest with the full workspace test suite
        // running in parallel) where the runtime may take longer to mark the
        // TaskHandle finished after the task body returns and retires.
        let deadline = StdInstant::now() + Duration::from_secs(5);
        loop {
            if server
                .connection_handles
                .lock()
                .expect("connection handle mutex should not be poisoned")[0]
                .is_finished()
            {
                break;
            }
            assert!(
                StdInstant::now() < deadline,
                "TaskHandle should report completion after task retirement"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        block_on(async {
            server.cleanup_completed_handles(&Cx::for_testing()).await;
        });

        let remaining = server
            .connection_handles
            .lock()
            .expect("connection handle mutex should not be poisoned")
            .len();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn cleanup_completed_handles_reaps_panicked_runtime_tasks_without_panicking() {
        use std::time::{Duration, Instant as StdInstant};

        let runtime = asupersync::runtime::RuntimeBuilder::new()
            .worker_threads(2)
            .build()
            .expect("runtime build");
        let cx = runtime.request_cx_with_budget(Budget::INFINITE);
        let server = TcpServer::default();

        let join = cx
            .spawn(|_| async move {
                panic!("intentional panic to verify cleanup panics are observed");
            })
            .expect("admit task");

        server
            .connection_handles
            .lock()
            .expect("connection handle mutex should not be poisoned")
            .push(join);

        let deadline = StdInstant::now() + Duration::from_secs(1);
        loop {
            let finished = server
                .connection_handles
                .lock()
                .expect("connection handle mutex should not be poisoned")[0]
                .is_finished();
            if finished {
                break;
            }
            assert!(
                StdInstant::now() < deadline,
                "panicking task should finish promptly"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        block_on(async {
            server.cleanup_completed_handles(&Cx::for_testing()).await;
        });

        let remaining = server
            .connection_handles
            .lock()
            .expect("connection handle mutex should not be poisoned")
            .len();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn connection_tasks_use_admitted_context_and_inherit_the_explicit_parent() {
        use asupersync::cx::{ChildRegionSpec, cap};
        use asupersync::types::CapabilityBudget;

        let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let root = Cx::current().expect("runtime context");
            let budget = root
                .budget_for_timeout(Duration::from_secs(60))
                .with_poll_quota(1_000_000)
                .with_cost_quota(1_000_000)
                .with_priority(7);
            let mut spec = ChildRegionSpec::inherit().with_budget(budget);
            spec.capability_budget = Some(
                CapabilityBudget::new()
                    .with_memory_bytes(16 * 1024 * 1024)
                    .with_io_bytes(1024 * 1024),
            );
            let region = root.open_child_region(spec).await.expect("child region");
            let parent = {
                let _restriction = region
                    .cx()
                    .restrict::<cap::CapSet<true, true, false, true, false>>()
                    .set_current_restricted();
                Cx::current().expect("restricted parent")
            };
            assert_ne!(parent.region_id(), root.region_id());
            assert!(!parent.capabilities().entropy);

            for app_mode in [false, true] {
                let server = TcpServer::default();
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
                let mut client = TcpStream::connect(listener.local_addr().expect("address"))
                    .await
                    .expect("client");
                let (stream, peer) = listener.accept().await.expect("accepted stream");
                write_all(
                    &mut client,
                    b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("request");
                let (observed, observation) = std::sync::mpsc::sync_channel(1);
                let handler = move |ctx: RequestContext, _: &mut Request| {
                    let observed = observed.clone();
                    async move {
                        observed
                            .send((ctx.cx().clone(), Cx::current().expect("admitted task")))
                            .expect("context observation");
                        Response::ok()
                    }
                };
                assert!(server.try_acquire_connection());
                let mut task = if app_mode {
                    let app = App::builder()
                        .get("/", move |ctx, req| handler(ctx.clone(), req))
                        .build();
                    server.spawn_connection_app_task(&parent, stream, peer, Arc::new(app))
                } else {
                    server.spawn_connection_task(&parent, stream, peer, Arc::new(handler))
                }
                .expect("connection admission");
                timeout(
                    current_time(),
                    Duration::from_secs(3),
                    std::future::poll_fn(|cx| task.poll_join(cx)),
                )
                .await
                .expect("connection retirement deadline")
                .expect("connection outcome");
                let (request_cx, admitted_cx) = observation.try_recv().expect("handler ran");
                assert_eq!(request_cx.task_id(), task.task_id());
                assert_eq!(request_cx.task_id(), admitted_cx.task_id());
                assert_ne!(request_cx.task_id(), parent.task_id());
                assert_eq!(request_cx.region_id(), parent.region_id());
                assert_eq!(request_cx.capabilities(), parent.capabilities());
                assert_eq!(admitted_cx.capabilities(), parent.capabilities());
                assert_eq!(request_cx.capability_budget(), parent.capability_budget());
                let inherited = request_cx.budget();
                assert_eq!(inherited.meet(parent.budget()), inherited);
                assert_eq!(inherited.deadline, parent.budget().deadline);
                assert!(task.is_finished());
                assert_eq!(server.current_connections(), 0);
            }
            region.close().await.expect("close child region");
        });
    }

    #[test]
    fn connection_join_waits_for_retirement_when_its_observer_is_cancelled() {
        let runtime = asupersync::runtime::RuntimeBuilder::new()
            .worker_threads(2)
            .build()
            .expect("runtime");
        let parent = runtime.request_cx_with_budget(Budget::INFINITE);
        let release = ShutdownController::new();
        let mut released = release.subscribe();
        let completed = Arc::new(AtomicBool::new(false));
        let child_completed = Arc::clone(&completed);
        let (started, waiting) = std::sync::mpsc::sync_channel(1);
        let task = parent
            .spawn(move |_| async move {
                started.send(()).expect("task started");
                released.wait().await;
                child_completed.store(true, Ordering::SeqCst);
            })
            .expect("task admission");
        waiting
            .recv_timeout(Duration::from_secs(3))
            .expect("task reached its wait");
        let observer = Cx::for_testing();
        observer.cancel_fast(asupersync::types::CancelKind::User);
        let mut joined = std::pin::pin!(TcpServer::join_connection_task(&observer, task));
        let mut poll = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(joined.as_mut().poll(&mut poll).is_pending());
        assert!(!completed.load(Ordering::SeqCst));
        release.shutdown();
        block_on(joined);
        assert!(completed.load(Ordering::SeqCst));
    }

    #[test]
    fn connection_admission_does_not_replace_missing_parent_authority() {
        let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        runtime.block_on(async {
            for app_mode in [false, true] {
                let server = TcpServer::default();
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
                let client = TcpStream::connect(listener.local_addr().expect("address"))
                    .await
                    .expect("client");
                let (stream, peer) = listener.accept().await.expect("accepted stream");
                assert!(server.try_acquire_connection());
                let detached = Cx::for_testing();
                let result = if app_mode {
                    server.spawn_connection_app_task(
                        &detached,
                        stream,
                        peer,
                        Arc::new(App::builder().build()),
                    )
                } else {
                    server.spawn_connection_task(
                        &detached,
                        stream,
                        peer,
                        Arc::new(|_: RequestContext, _: &mut Request| async { Response::ok() }),
                    )
                };
                assert!(matches!(result, Err(SpawnError::RuntimeUnavailable)));
                assert_eq!(server.current_connections(), 0);
                drop(client);
            }
        });
    }

    #[test]
    fn connection_slot_guard_releases_counter_when_task_panics() {
        use std::time::{Duration, Instant as StdInstant};

        let runtime = asupersync::runtime::RuntimeBuilder::new()
            .worker_threads(2)
            .build()
            .expect("runtime build");
        let handle = runtime.handle();
        let counter = Arc::new(AtomicU64::new(1));

        let panic_task = handle.spawn({
            let counter = Arc::clone(&counter);
            async move {
                let _connection_slot = ConnectionSlotGuard::new(counter);
                panic!("intentional panic to verify connection slot cleanup");
            }
        });

        let deadline = StdInstant::now() + Duration::from_secs(1);
        while !panic_task.is_finished() {
            assert!(
                StdInstant::now() < deadline,
                "panicing task should finish promptly"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(
            counter.load(Ordering::Relaxed),
            0,
            "connection slot must be released even when the task unwinds"
        );
    }

    #[test]
    fn connection_slot_guard_releases_counter_when_future_drops_before_poll() {
        let counter = Arc::new(AtomicU64::new(1));
        let connection_slot = ConnectionSlotGuard::new(Arc::clone(&counter));

        let future = async move {
            let _connection_slot = connection_slot;
        };

        drop(future);

        assert_eq!(
            counter.load(Ordering::Relaxed),
            0,
            "connection slot must be released even if the spawned future is dropped before polling"
        );
    }

    #[test]
    fn serve_concurrent_shutdown_wakes_idle_accept_loop() {
        let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
        let serving = Arc::clone(&server);
        let (parked_tx, parked_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
            let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
                .with_reactor(reactor)
                .build()
                .expect("runtime");
            let result = runtime.block_on(async {
                let cx = Cx::current().expect("runtime Cx");
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind listener");
                let mut serve =
                    std::pin::pin!(
                        serving.serve_on_concurrent(&cx, listener, |_, _| async { Response::ok() })
                    );
                let mut parked_tx = Some(parked_tx);
                std::future::poll_fn(|task| {
                    let poll = serve.as_mut().poll(task);
                    if poll.is_pending()
                        && let Some(tx) = parked_tx.take()
                    {
                        tx.send(()).expect("accept parked");
                    }
                    poll
                })
                .await
            });
            done_tx.send(result).expect("serving result");
        });
        parked_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("accept was never polled");
        server.shutdown_controller().shutdown();
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("signal must wake a parked accept")
            .expect("shutdown");
        thread.join().expect("server thread");
    }

    #[test]
    fn plain_server_can_serve_again_after_parent_cancellation() {
        let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let server = TcpServer::default();
            let cancelled = Cx::for_testing();
            cancelled.cancel_fast(asupersync::types::CancelKind::User);
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
            server
                .serve_on(&cancelled, listener, |_, _| async { Response::ok() })
                .await
                .expect("parent cancellation");
            assert!(!server.is_draining());

            let fresh = Cx::current().expect("runtime Cx");
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
            let mut serving =
                std::pin::pin!(server.serve_on(&fresh, listener, |_, _| async { Response::ok() }));
            std::future::poll_fn(|task| {
                assert!(serving.as_mut().poll(task).is_pending());
                Poll::Ready(())
            })
            .await;
            server.start_drain();
            assert!(matches!(serving.await, Err(ServerError::Shutdown)));
        });
    }

    #[test]
    fn server_shutdown_error_display() {
        let err = ServerError::Shutdown;
        assert_eq!(err.to_string(), "Server shutdown");
    }

    // ========================================================================
    // Graceful shutdown controller tests
    // ========================================================================

    #[test]
    fn server_has_shutdown_controller() {
        let server = TcpServer::default();
        let controller = server.shutdown_controller();
        assert!(!controller.is_shutting_down());
    }

    #[test]
    fn server_subscribe_shutdown_returns_receiver() {
        let server = TcpServer::default();
        let receiver = server.subscribe_shutdown();
        assert!(!receiver.is_shutting_down());
    }

    #[test]
    fn server_shutdown_sets_draining_and_controller() {
        let server = TcpServer::default();
        assert!(!server.is_shutting_down());
        assert!(!server.is_draining());
        assert!(!server.shutdown_controller().is_shutting_down());

        server.shutdown();

        assert!(server.is_shutting_down());
        assert!(server.is_draining());
        assert!(server.shutdown_controller().is_shutting_down());
    }

    #[test]
    fn server_shutdown_notifies_receivers() {
        let server = TcpServer::default();
        let receiver1 = server.subscribe_shutdown();
        let receiver2 = server.subscribe_shutdown();

        assert!(!receiver1.is_shutting_down());
        assert!(!receiver2.is_shutting_down());

        server.shutdown();

        assert!(receiver1.is_shutting_down());
        assert!(receiver2.is_shutting_down());
    }

    #[test]
    fn server_shutdown_is_idempotent() {
        let server = TcpServer::default();
        let receiver = server.subscribe_shutdown();

        server.shutdown();
        server.shutdown();
        server.shutdown();

        assert!(server.is_shutting_down());
        assert!(receiver.is_shutting_down());
    }

    // ========================================================================
    // Keep-alive timeout tests
    // ========================================================================

    #[test]
    fn keep_alive_timeout_error_display() {
        let err = ServerError::KeepAliveTimeout;
        assert_eq!(err.to_string(), "Keep-alive timeout");
    }

    #[test]
    fn keep_alive_timeout_zero_disables_timeout() {
        let config = ServerConfig::new("127.0.0.1:8080").with_keep_alive_timeout(Duration::ZERO);
        assert!(config.keep_alive_timeout.is_zero());
    }

    #[test]
    fn keep_alive_timeout_default_is_non_zero() {
        let config = ServerConfig::default();
        assert!(!config.keep_alive_timeout.is_zero());
        assert_eq!(
            config.keep_alive_timeout,
            Duration::from_secs(DEFAULT_KEEP_ALIVE_TIMEOUT_SECS)
        );
    }

    #[test]
    fn timed_out_io_error_kind() {
        let err = io::Error::new(io::ErrorKind::TimedOut, "test timeout");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn instant_deadline_calculation() {
        let timeout = Duration::from_millis(100);
        let deadline = Instant::now() + timeout;

        // Deadline should be in the future
        assert!(deadline > Instant::now());

        // After waiting, deadline should be in the past
        std::thread::sleep(Duration::from_millis(150));
        assert!(Instant::now() >= deadline);
    }

    #[test]
    fn server_metrics_initial_state() {
        let server = TcpServer::default();
        let m = server.metrics();
        assert_eq!(m.active_connections, 0);
        assert_eq!(m.total_accepted, 0);
        assert_eq!(m.total_rejected, 0);
        assert_eq!(m.total_timed_out, 0);
        assert_eq!(m.total_requests, 0);
        assert_eq!(m.bytes_in, 0);
        assert_eq!(m.bytes_out, 0);
    }

    #[test]
    fn server_metrics_after_acquire_release() {
        let server = TcpServer::new(ServerConfig::new("127.0.0.1:0").with_max_connections(10));
        assert!(server.try_acquire_connection());
        assert!(server.try_acquire_connection());

        let m = server.metrics();
        assert_eq!(m.active_connections, 2);
        assert_eq!(m.total_accepted, 2);
        assert_eq!(m.total_rejected, 0);

        server.release_connection();
        let m = server.metrics();
        assert_eq!(m.active_connections, 1);
        assert_eq!(m.total_accepted, 2); // monotonic
    }

    #[test]
    fn server_metrics_rejection_counted() {
        let server = TcpServer::new(ServerConfig::new("127.0.0.1:0").with_max_connections(1));
        assert!(server.try_acquire_connection());
        assert!(!server.try_acquire_connection()); // rejected

        let m = server.metrics();
        assert_eq!(m.total_accepted, 1);
        assert_eq!(m.total_rejected, 1);
        assert_eq!(m.active_connections, 1);
    }

    #[test]
    fn server_metrics_bytes_tracking() {
        let server = TcpServer::default();
        server.record_bytes_in(1024);
        server.record_bytes_in(512);
        server.record_bytes_out(2048);

        let m = server.metrics();
        assert_eq!(m.bytes_in, 1536);
        assert_eq!(m.bytes_out, 2048);
    }

    #[test]
    fn server_metrics_unlimited_connections_accepted() {
        let server = TcpServer::new(ServerConfig::new("127.0.0.1:0").with_max_connections(0));
        for _ in 0..100 {
            assert!(server.try_acquire_connection());
        }
        let m = server.metrics();
        assert_eq!(m.total_accepted, 100);
        assert_eq!(m.total_rejected, 0);
        assert_eq!(m.active_connections, 100);
    }

    #[test]
    fn server_metrics_clone_eq() {
        let server = TcpServer::default();
        server.record_bytes_in(42);
        let m1 = server.metrics();
        let m2 = m1.clone();
        assert_eq!(m1, m2);
    }
}

// ============================================================================
// App Serve Extension
// ============================================================================

/// Extension trait to add serve capability to [`App`].
///
/// This trait provides the `serve()` method that wires an App to the HTTP server,
/// enabling it to handle incoming HTTP requests.
///
/// # Example
///
/// ```ignore
/// use fastapi::prelude::*;
/// use fastapi_http::AppServeExt;
///
/// let app = App::builder()
///     .get("/", |_, _| async { Response::ok().body_text("Hello!") })
///     .build();
///
/// // Run the server
/// app.serve("0.0.0.0:8080").await?;
/// ```
pub trait AppServeExt {
    /// Starts the HTTP server and begins accepting connections.
    ///
    /// This method:
    /// 1. Runs all registered startup hooks
    /// 2. Binds to the specified address
    /// 3. Accepts connections and routes requests to handlers
    /// 4. Runs shutdown hooks within the configured cleanup allowance
    ///
    /// # Arguments
    ///
    /// * `addr` - The address to bind to (e.g., "0.0.0.0:8080" or "127.0.0.1:3000")
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - A startup hook fails with `abort: true`
    /// - Binding to the address fails
    /// - An unrecoverable IO error occurs
    /// - Application shutdown hooks exceed their separate time allowance
    ///
    /// # Example
    ///
    /// ```ignore
    /// use fastapi::prelude::*;
    /// use fastapi_http::AppServeExt;
    ///
    /// fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     let app = App::builder()
    ///         .get("/health", |_, _| async { Response::ok() })
    ///         .build();
    ///
    ///     let rt = asupersync::runtime::RuntimeBuilder::current_thread().build()?;
    ///     rt.block_on(async {
    ///         app.serve("0.0.0.0:8080").await?;
    ///         Ok::<(), fastapi_http::ServeError>(())
    ///     })?;
    ///
    ///     Ok(())
    /// }
    /// ```
    fn serve(self, addr: impl Into<String>) -> impl Future<Output = Result<(), ServeError>> + Send;

    /// Starts the HTTP server with custom configuration.
    ///
    /// This method allows fine-grained control over server behavior including
    /// timeouts, connection limits, and keep-alive settings.
    ///
    /// # Arguments
    ///
    /// * `config` - Server configuration options
    ///
    /// # Example
    ///
    /// ```ignore
    /// use fastapi::prelude::*;
    /// use fastapi_http::{AppServeExt, ServerConfig};
    ///
    /// let config = ServerConfig::new("0.0.0.0:8080")
    ///     .with_request_timeout_secs(60)
    ///     .with_max_connections(1000)
    ///     .with_keep_alive_timeout_secs(120);
    ///
    /// app.serve_with_config(config).await?;
    /// ```
    fn serve_with_config(
        self,
        config: ServerConfig,
    ) -> impl Future<Output = Result<(), ServeError>> + Send;

    /// Serve until the caller's shutdown future resolves or the ambient context
    /// is cancelled or reaches its deadline, then drain active connections and
    /// run the application's shutdown hooks. A stop during startup drops the
    /// pending startup hook and skips listener binding. Registered shutdown hooks
    /// also run after interrupted startup or bind errors, bounded by
    /// [`ServerConfig::shutdown_timeout`] independently of the caller's deadline.
    ///
    /// Await the serving future to completion so asynchronous cleanup can finish.
    fn serve_with_shutdown(
        self,
        config: ServerConfig,
        shutdown: impl Future<Output = ()> + Send,
    ) -> impl Future<Output = Result<(), ServeError>> + Send
    where
        Self: Sized + Into<App>,
    {
        let listener = TcpListener::bind(config.bind_addr.clone());
        serve_application(self.into(), config, listener, shutdown)
    }

    /// Serve a listener supplied by the caller, including one bound to port
    /// zero. The listener determines the address. Other settings, application
    /// hooks and graceful shutdown work as in [`Self::serve_with_shutdown`].
    fn serve_on_with_shutdown(
        self,
        listener: TcpListener,
        config: ServerConfig,
        shutdown: impl Future<Output = ()> + Send,
    ) -> impl Future<Output = Result<(), ServeError>> + Send
    where
        Self: Sized + Into<App>,
    {
        serve_application(
            self.into(),
            config,
            std::future::ready(Ok(listener)),
            shutdown,
        )
    }
}

/// Error returned when starting or running the server fails.
#[derive(Debug)]
pub enum ServeError {
    /// A startup hook failed with abort.
    Startup(fastapi_core::StartupHookError),
    /// Server error during operation.
    Server(ServerError),
    /// Application shutdown hooks exceeded their separate time allowance.
    ShutdownTimeout,
}

impl std::fmt::Display for ServeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Startup(e) => write!(f, "startup hook failed: {}", e.message),
            Self::Server(e) => write!(f, "server error: {e}"),
            Self::ShutdownTimeout => {
                write!(f, "application shutdown hooks exceeded their time limit")
            }
        }
    }
}

impl std::error::Error for ServeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Startup(_) | Self::ShutdownTimeout => None,
            Self::Server(e) => Some(e),
        }
    }
}

impl From<ServerError> for ServeError {
    fn from(e: ServerError) -> Self {
        Self::Server(e)
    }
}

impl AppServeExt for App {
    fn serve(self, addr: impl Into<String>) -> impl Future<Output = Result<(), ServeError>> + Send {
        let config = ServerConfig::new(addr);
        self.serve_with_config(config)
    }

    fn serve_with_config(
        self,
        config: ServerConfig,
    ) -> impl Future<Output = Result<(), ServeError>> + Send {
        self.serve_with_shutdown(config, std::future::pending())
    }
}

/// One retained stop future is shared by startup, listener binding and serving.
/// Once it completes, callers leave that stage without polling it again.
async fn wait_for_application_stop(
    cx: &Cx,
    shutdown: impl Future<Output = ()>,
) -> Result<(), SleepError> {
    let mut shutdown = std::pin::pin!(shutdown);
    let mut owner = std::pin::pin!(fastapi_core::shutdown::wait_for_cancellation_or_deadline(
        cx
    ));
    std::future::poll_fn(|task| {
        if shutdown.as_mut().poll(task).is_ready() {
            Poll::Ready(Ok(()))
        } else {
            owner.as_mut().poll(task)
        }
    })
    .await
}

fn application_timer_error(error: SleepError) -> ServeError {
    ServeError::Server(ServerError::Io(io::Error::other(format!(
        "application lifecycle timer failed: {error}"
    ))))
}

async fn serve_application(
    app: App,
    config: ServerConfig,
    listener: impl Future<Output = io::Result<TcpListener>> + Send,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<(), ServeError> {
    // Validate runtime and cleanup capabilities before startup acquires resources.
    let cx = Cx::current()
        .filter(|_| Runtime::current_handle().is_some())
        .ok_or_else(|| {
            ServeError::Server(ServerError::Io(io::Error::other(
                "fastapi App::serve must run inside an asupersync runtime",
            )))
        })?;
    if !config.shutdown_timeout.is_zero() && cx.timer_driver().is_none() {
        return Err(application_timer_error(SleepError::TimerUnavailable));
    }
    let app = Arc::new(app);
    let cleanup_timeout = config.shutdown_timeout;
    let mut stop_error = None;
    let result = {
        let mut stopped = Box::pin(async {
            stop_error = wait_for_application_stop(&cx, shutdown).await.err();
        });
        let result = async {
            match until_stopped(stopped.as_mut(), app.run_startup_hooks()).await {
                Some(fastapi_core::StartupOutcome::Success) => {}
                Some(fastapi_core::StartupOutcome::PartialSuccess { warnings }) => {
                    eprintln!("Warning: {warnings} startup hook(s) had non-fatal errors");
                }
                Some(fastapi_core::StartupOutcome::Aborted(error)) => {
                    return Err(ServeError::Startup(error));
                }
                None => return Ok(()),
            }

            let Some(listener) = until_stopped(stopped.as_mut(), listener).await else {
                return Ok(());
            };
            let listener = listener.map_err(ServerError::Io)?;
            let local_addr = listener.local_addr().map_err(ServerError::Io)?;
            println!("🚀 Server starting on http://{local_addr}");

            let server = TcpServer::new(config);
            let mut serving =
                std::pin::pin!(server.serve_on_app_concurrent(&cx, listener, Arc::clone(&app)));
            let result = match until_stopped(stopped.as_mut(), serving.as_mut()).await {
                Some(result) => result,
                None => {
                    // The native owner must finish draining and joining every
                    // connection before application resources can be released.
                    server.shutdown();
                    serving.await
                }
            };
            result.map_err(ServeError::from)
        }
        .await;
        drop(stopped);
        result
    };
    let result = result.and(stop_error.map_or(Ok(()), |error| Err(application_timer_error(error))));
    let cleanup = match app.run_shutdown_hooks_bounded(&cx, cleanup_timeout).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(ServeError::ShutdownTimeout),
        Err(error) => {
            // No later owner exists for a consumed App::serve invocation.
            // Release retained callbacks even when the caller lacks a timer.
            app.discard_shutdown_hooks();
            Err(application_timer_error(error))
        }
    };
    if let Err(error) = &cleanup {
        cx.trace(&format!("Application cleanup failed: {error}"));
    }
    // A cleanup failure cannot obscure the original startup/bind/serve error.
    result.and(cleanup)
}

/// Convenience function to serve an App on the given address.
///
/// This is equivalent to calling `app.serve(addr)` but can be more
/// ergonomic in some contexts.
///
/// # Example
///
/// ```ignore
/// use fastapi::prelude::*;
/// use fastapi_http::serve;
///
/// let app = App::builder()
///     .get("/", |_, _| async { Response::ok() })
///     .build();
///
/// serve(app, "0.0.0.0:8080").await?;
/// ```
pub async fn serve(app: App, addr: impl Into<String>) -> Result<(), ServeError> {
    app.serve(addr).await
}

/// Convenience function to serve an App with custom configuration.
///
/// # Example
///
/// ```ignore
/// use fastapi::prelude::*;
/// use fastapi_http::{serve_with_config, ServerConfig};
///
/// let app = App::builder()
///     .get("/", |_, _| async { Response::ok() })
///     .build();
///
/// let config = ServerConfig::new("0.0.0.0:8080")
///     .with_max_connections(500);
///
/// serve_with_config(app, config).await?;
/// ```
pub async fn serve_with_config(app: App, config: ServerConfig) -> Result<(), ServeError> {
    app.serve_with_config(config).await
}

#[cfg(test)]
mod app_lifecycle_tests {
    use super::*;
    use asupersync::runtime::RuntimeBuilder;
    use asupersync::time::{TimerDriverHandle, VirtualClock};
    use fastapi_core::StartupHookError;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    type Events = Arc<Mutex<Vec<&'static str>>>;

    struct LifecycleDrop(Events, &'static str);

    impl Drop for LifecycleDrop {
        fn drop(&mut self) {
            self.0.lock().expect("events").push(self.1);
        }
    }

    fn lifecycle_runtime() -> (Runtime, Arc<VirtualClock>, TimerDriverHandle) {
        let clock = Arc::new(VirtualClock::starting_at(Time::from_secs(100)));
        let timers = TimerDriverHandle::with_virtual_clock(Arc::clone(&clock));
        let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
        let runtime = RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .with_timer_driver(timers.clone())
            .build()
            .expect("runtime");
        (runtime, clock, timers)
    }

    fn advance_lifecycle_clock(
        clock: &VirtualClock,
        timers: &TimerDriverHandle,
        duration: Duration,
    ) {
        clock.advance_to(timers.now() + duration);
        let _ = timers.process_timers();
    }

    #[test]
    fn serving_without_a_runtime_does_not_run_resource_hooks() {
        let calls = Arc::new(AtomicUsize::new(0));
        let startup_calls = Arc::clone(&calls);
        let shutdown_calls = Arc::clone(&calls);
        let app = App::builder()
            .on_startup(move || {
                startup_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .on_shutdown(move || {
                shutdown_calls.fetch_add(1, Ordering::SeqCst);
            })
            .build();

        let mut serving = std::pin::pin!(app.serve("127.0.0.1:0"));
        let mut task = Context::from_waker(Waker::noop());
        let Poll::Ready(Err(ServeError::Server(ServerError::Io(error)))) =
            serving.as_mut().poll(&mut task)
        else {
            panic!("serving without a runtime must fail before startup");
        };
        assert!(error.to_string().contains("asupersync runtime"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn application_cleanup_capability_is_validated_before_resource_acquisition() {
        let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
        let calls = Arc::new(AtomicUsize::new(0));
        let startup = Arc::clone(&calls);
        let shutdown = Arc::clone(&calls);
        let app = App::builder()
            .on_startup(move || {
                startup.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .on_shutdown(move || {
                shutdown.fetch_add(1, Ordering::SeqCst);
            })
            .build();
        runtime.block_on(async {
            let _ambient = Cx::set_current(Some(Cx::for_testing()));
            let result = app.serve("invalid-address").await;
            assert!(
                matches!(result, Err(ServeError::Server(ServerError::Io(error)))
                if error.to_string().contains("application lifecycle timer"))
            );
        });
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn parent_stop_interrupts_startup_but_preserves_the_cleanup_allowance() {
        for cancel in [false, true] {
            let (runtime, clock, timers) = lifecycle_runtime();
            let budget = if cancel {
                Budget::INFINITE
            } else {
                Budget::new().with_deadline(Time::from_secs(101))
            };
            let cx = runtime.request_cx_with_budget(budget);
            let events = Events::default();
            let startup = Arc::clone(&events);
            let cleanup = Arc::clone(&events);
            let ready = Arc::new(AtomicBool::new(false));
            let released = Arc::clone(&ready);
            let app = App::builder()
                .on_startup_async(move || async move {
                    let _resource = LifecycleDrop(Arc::clone(&startup), "startup dropped");
                    startup.lock().expect("events").push("startup");
                    std::future::pending().await
                })
                .on_startup(|| panic!("cancelled startup must not acquire later resources"))
                .on_shutdown_async(move || async move {
                    cleanup.lock().expect("events").push("cleanup started");
                    std::future::poll_fn(|_| {
                        if released.load(Ordering::SeqCst) {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    })
                    .await;
                    cleanup.lock().expect("events").push("cleanup done");
                })
                .build();

            runtime.block_on(async {
                let _ambient = Cx::set_current(Some(cx.clone()));
                let config = ServerConfig::new("invalid-address")
                    .with_shutdown_timeout(Duration::from_secs(5));
                let mut serving = std::pin::pin!(app.serve_with_config(config));
                let mut task = Context::from_waker(Waker::noop());
                assert!(serving.as_mut().poll(&mut task).is_pending());
                if cancel {
                    cx.set_cancel_requested(true);
                } else {
                    advance_lifecycle_clock(&clock, &timers, Duration::from_secs(1));
                }
                assert!(serving.as_mut().poll(&mut task).is_pending());
                assert_eq!(
                    *events.lock().expect("events"),
                    ["startup", "startup dropped", "cleanup started"]
                );
                advance_lifecycle_clock(&clock, &timers, Duration::from_secs(4));
                assert!(serving.as_mut().poll(&mut task).is_pending());
                ready.store(true, Ordering::SeqCst);
                assert!(matches!(
                    serving.as_mut().poll(&mut task),
                    Poll::Ready(Ok(()))
                ));
                assert_eq!(events.lock().expect("events").last(), Some(&"cleanup done"));
            });
        }
    }

    #[test]
    fn cancellation_during_listener_binding_releases_it_before_shutdown_hooks() {
        let (runtime, _, _) = lifecycle_runtime();
        let cx = runtime.request_cx_with_budget(Budget::INFINITE);
        let events = Events::default();
        let binding = Arc::clone(&events);
        let cleanup = Arc::clone(&events);
        let cancel = cx.clone();
        let listener = async move {
            let _resource = LifecycleDrop(Arc::clone(&binding), "binding dropped");
            binding.lock().expect("events").push("binding");
            cancel.set_cancel_requested(true);
            std::future::pending::<io::Result<TcpListener>>().await
        };
        let app = App::builder()
            .on_shutdown(move || cleanup.lock().expect("events").push("cleanup"))
            .build();
        runtime.block_on(async {
            let _ambient = Cx::set_current(Some(cx));
            let mut serving = std::pin::pin!(serve_application(
                app,
                ServerConfig::default(),
                listener,
                std::future::pending(),
            ));
            let mut task = Context::from_waker(Waker::noop());
            assert!(serving.as_mut().poll(&mut task).is_pending());
            assert!(matches!(
                serving.as_mut().poll(&mut task),
                Poll::Ready(Ok(()))
            ));
        });
        assert_eq!(
            *events.lock().expect("events"),
            ["binding", "binding dropped", "cleanup"]
        );
    }

    #[test]
    fn application_cleanup_timeout_releases_pending_and_unstarted_hooks() {
        let (runtime, clock, timers) = lifecycle_runtime();
        let events = Events::default();
        let unstarted = LifecycleDrop(Arc::clone(&events), "unstarted dropped");
        let pending = Arc::clone(&events);
        let first = Arc::clone(&events);
        let app = App::builder()
            .on_shutdown(move || {
                let _resource = unstarted;
                panic!("unstarted shutdown hook must be discarded after expiry");
            })
            .on_shutdown_async(move || async move {
                let _resource = LifecycleDrop(Arc::clone(&pending), "pending dropped");
                pending.lock().expect("events").push("pending");
                std::future::pending::<()>().await;
            })
            .on_shutdown(move || first.lock().expect("events").push("first"))
            .build();
        let stop_polls = AtomicUsize::new(0);
        runtime.block_on(async {
            let stopped = std::future::poll_fn(|_| {
                assert_eq!(stop_polls.fetch_add(1, Ordering::SeqCst), 0);
                Poll::Ready(())
            });
            let config = ServerConfig::new("invalid-address")
                .with_shutdown_timeout(Duration::from_millis(500));
            let mut serving = std::pin::pin!(app.serve_with_shutdown(config, stopped));
            let mut task = Context::from_waker(Waker::noop());
            assert!(serving.as_mut().poll(&mut task).is_pending());
            assert_eq!(*events.lock().expect("events"), ["first", "pending"]);
            advance_lifecycle_clock(&clock, &timers, Duration::from_millis(499));
            assert!(serving.as_mut().poll(&mut task).is_pending());
            advance_lifecycle_clock(&clock, &timers, Duration::from_millis(1));
            assert!(matches!(
                serving.as_mut().poll(&mut task),
                Poll::Ready(Err(ServeError::ShutdownTimeout))
            ));
            assert_eq!(
                *events.lock().expect("events"),
                ["first", "pending", "pending dropped", "unstarted dropped"]
            );
        });
        assert_eq!(stop_polls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn application_cleanup_timeout_preserves_startup_and_bind_errors() {
        for startup_failure in [false, true] {
            let (runtime, clock, timers) = lifecycle_runtime();
            let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("occupied address");
            let events = Events::default();
            let pending = Arc::clone(&events);
            let app = App::builder()
                .on_startup(move || {
                    if startup_failure {
                        Err(StartupHookError::new("original startup failure"))
                    } else {
                        Ok(())
                    }
                })
                .on_shutdown_async(move || async move {
                    let _resource = LifecycleDrop(Arc::clone(&pending), "cleanup dropped");
                    pending.lock().expect("events").push("cleanup");
                    std::future::pending::<()>().await;
                })
                .build();
            runtime.block_on(async {
                let config = ServerConfig::new(occupied.local_addr().expect("address").to_string())
                    .with_shutdown_timeout(Duration::from_millis(100));
                let mut serving = std::pin::pin!(app.serve_with_config(config));
                // String addresses resolve on the native blocking pool. Use its
                // real wakeup before advancing virtual cleanup time.
                std::future::poll_fn(|task| {
                    assert!(serving.as_mut().poll(task).is_pending());
                    if events.lock().expect("events").as_slice() == ["cleanup"] {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
                let mut task = Context::from_waker(Waker::noop());
                assert_eq!(*events.lock().expect("events"), ["cleanup"]);
                advance_lifecycle_clock(&clock, &timers, Duration::from_millis(100));
                let Poll::Ready(Err(error)) = serving.as_mut().poll(&mut task) else {
                    panic!("cleanup expiry must return the original error");
                };
                match error {
                    ServeError::Startup(error) if startup_failure => {
                        assert_eq!(error.message, "original startup failure");
                    }
                    ServeError::Server(ServerError::Io(error)) if !startup_failure => {
                        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
                    }
                    error => panic!("wrong primary error: {error}"),
                }
                assert_eq!(
                    *events.lock().expect("events"),
                    ["cleanup", "cleanup dropped"]
                );
            });
        }
    }

    #[test]
    fn idle_application_owner_deadline_closes_listener_before_cleanup() {
        let (runtime, clock, timers) = lifecycle_runtime();
        let cx = runtime.request_cx_with_budget(Budget::new().with_deadline(Time::from_secs(101)));
        let completed = Arc::new(AtomicUsize::new(0));
        let cleanup = Arc::clone(&completed);
        let app = App::builder()
            .on_shutdown(move || {
                cleanup.fetch_add(1, Ordering::SeqCst);
            })
            .build();
        runtime.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("address");
            let _ambient = Cx::set_current(Some(cx));
            let mut serving = std::pin::pin!(app.serve_on_with_shutdown(
                listener,
                ServerConfig::default(),
                std::future::pending(),
            ));
            let mut task = Context::from_waker(Waker::noop());
            assert!(serving.as_mut().poll(&mut task).is_pending());
            assert_eq!(completed.load(Ordering::SeqCst), 0);
            advance_lifecycle_clock(&clock, &timers, Duration::from_secs(1));
            assert!(matches!(
                serving.as_mut().poll(&mut task),
                Poll::Ready(Ok(()))
            ));
            assert_eq!(completed.load(Ordering::SeqCst), 1);
            let _rebound = std::net::TcpListener::bind(addr)
                .expect("the listener must close while the runtime remains alive");
        });
    }

    #[test]
    fn stopped_startup_releases_the_supplied_listener_before_cleanup() {
        let (runtime, _, _) = lifecycle_runtime();
        let called = Arc::new(AtomicBool::new(false));
        let cleanup = Arc::clone(&called);
        runtime.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("address");
            let app = App::builder()
                .on_startup(|| panic!("an already stopped owner must not start resources"))
                .on_shutdown(move || {
                    let _rebound = std::net::TcpListener::bind(addr)
                        .expect("unpolled supplied listener must be released before cleanup");
                    cleanup.store(true, Ordering::SeqCst);
                })
                .build();
            app.serve_on_with_shutdown(listener, ServerConfig::default(), std::future::ready(()))
                .await
                .expect("stop before startup");
        });
        assert!(called.load(Ordering::SeqCst));
    }

    #[test]
    fn zero_cleanup_allowance_discards_hooks_without_timer_or_invocation() {
        let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
        let events = Events::default();
        let resource = LifecycleDrop(Arc::clone(&events), "released");
        let app = App::builder()
            .on_shutdown(move || {
                let _resource = resource;
                panic!("zero allowance must not invoke cleanup callbacks");
            })
            .build();
        runtime.block_on(async {
            let _ambient = Cx::set_current(Some(Cx::for_testing()));
            let config = ServerConfig::new("invalid-address").with_shutdown_timeout(Duration::ZERO);
            assert!(matches!(
                app.serve_with_shutdown(config, std::future::ready(()))
                    .await,
                Err(ServeError::ShutdownTimeout)
            ));
            assert_eq!(*events.lock().expect("events"), ["released"]);
        });
    }

    #[test]
    fn aborted_or_panicking_startup_runs_all_shutdown_hooks_before_returning() {
        for panic in [false, true] {
            let events = Arc::new(Mutex::new(Vec::new()));
            let startup_events = Arc::clone(&events);
            let unreachable_startup = Arc::clone(&events);
            let first_cleanup = Arc::clone(&events);
            let last_cleanup = Arc::clone(&events);
            let app = App::builder()
                .on_startup(move || {
                    startup_events.lock().expect("events").push("acquired");
                    Ok(())
                })
                .on_startup_async(move || async move {
                    if panic {
                        panic!("later startup panics");
                    }
                    Err(StartupHookError::new("later startup fails"))
                })
                .on_startup(move || {
                    unreachable_startup
                        .lock()
                        .expect("events")
                        .push("unexpected startup");
                    panic!("startup must stop at the failed hook");
                })
                .on_shutdown_async(move || async move {
                    first_cleanup.lock().expect("events").push("released");
                })
                .on_shutdown(|| panic!("failed cleanup must not suppress earlier cleanup"))
                .on_shutdown(move || {
                    last_cleanup
                        .lock()
                        .expect("events")
                        .push("last acquired released");
                })
                .build();
            let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
                .build()
                .expect("runtime");
            let result = runtime.block_on(app.serve("invalid-bind-address"));
            let Err(ServeError::Startup(error)) = result else {
                panic!("startup failure must return its error without binding a listener");
            };
            if panic {
                assert!(error.message.contains("panicked"));
            } else {
                assert_eq!(error.message, "later startup fails");
            }
            assert_eq!(
                *events.lock().expect("events"),
                ["acquired", "last acquired released", "released"]
            );
        }
    }

    #[test]
    fn external_shutdown_drops_pending_startup_before_running_shutdown_hooks() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let stop = ShutdownController::new();
        let mut receiver = stop.subscribe();
        let startup = Arc::clone(&events);
        let cleanup = Arc::clone(&events);

        struct PendingStartup(Arc<Mutex<Vec<&'static str>>>);
        impl Drop for PendingStartup {
            fn drop(&mut self) {
                self.0.lock().expect("events").push("startup dropped");
            }
        }

        let app = App::builder()
            .on_startup_async(move || async move {
                let _pending = PendingStartup(Arc::clone(&startup));
                startup.lock().expect("events").push("startup");
                stop.shutdown();
                std::future::pending().await
            })
            .on_startup(|| panic!("later startup must not run"))
            .on_shutdown_async(move || async move {
                cleanup.lock().expect("events").push("shutdown");
            })
            .build();
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("runtime");
        runtime
            .block_on(
                app.serve_with_shutdown(ServerConfig::new("invalid-address"), async {
                    receiver.wait().await;
                }),
            )
            .expect("interrupted startup must finish before bind");
        assert_eq!(
            *events.lock().expect("events"),
            ["startup", "startup dropped", "shutdown"]
        );
    }

    #[test]
    fn externally_signalled_app_drains_connections_before_shutdown_hooks() {
        use std::io::{Read, Write};

        for complete_in_grace in [true, false] {
            let events = Arc::new(Mutex::new(Vec::new()));
            let stop = ShutdownController::new();
            let mut receiver = stop.subscribe();
            let release = ShutdownController::new();
            let release_handler = release.clone();
            let handler = Arc::clone(&events);
            let cleanup = Arc::clone(&events);
            let app = App::builder()
                .get("/", move |ctx, _| {
                    let cleanup = Arc::clone(&handler);
                    ctx.cleanup_stack().push(Box::new(move || {
                        Box::pin(async move {
                            cleanup.lock().expect("events").push("request cleanup");
                        })
                    }));
                    let mut released = release_handler.subscribe();
                    let stop = stop.clone();
                    async move {
                        stop.shutdown();
                        released.wait().await;
                        Response::ok().body_text("finished")
                    }
                })
                .on_shutdown(move || cleanup.lock().expect("events").push("app cleanup"))
                .build();
            let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
            let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
                .with_reactor(reactor)
                .build()
                .expect("runtime");

            runtime.block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
                let addr = listener.local_addr().expect("address");
                let client = std::thread::spawn(move || {
                    let mut client = std::net::TcpStream::connect(addr).expect("connect");
                    client
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .expect("read timeout");
                    client
                        .write_all(
                            b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                        )
                        .expect("write");
                    let mut bytes = Vec::new();
                    match client.read_to_end(&mut bytes) {
                        Ok(_) => {}
                        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                        Err(error) => panic!("reading response: {error}"),
                    }
                    bytes
                });
                let config = ServerConfig::new("invalid-address")
                    .with_drain_timeout(Duration::from_millis(100));
                let serving = app.serve_on_with_shutdown(listener, config, async {
                    receiver.wait().await;
                    if complete_in_grace {
                        release.shutdown();
                    }
                });
                timeout(current_time(), Duration::from_secs(4), serving)
                    .await
                    .expect("application must finish draining")
                    .expect("serve");
                let bytes = client.join().expect("client");
                if complete_in_grace {
                    assert!(bytes.starts_with(b"HTTP/1.1 200"));
                    assert!(bytes.ends_with(b"finished"));
                } else {
                    assert!(bytes.is_empty());
                }
            });
            assert_eq!(
                *events.lock().expect("events"),
                ["request cleanup", "app cleanup"]
            );
        }
    }

    #[test]
    fn listener_bind_failure_releases_successfully_started_resources() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve address");
        let address = occupied.local_addr().expect("address");
        let calls = Arc::new(AtomicUsize::new(0));
        let startup_calls = Arc::clone(&calls);
        let shutdown_calls = Arc::clone(&calls);
        let app = App::builder()
            .on_startup(move || {
                startup_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .on_shutdown_async(move || async move {
                shutdown_calls.fetch_add(1, Ordering::SeqCst);
            })
            .build();
        let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .with_reactor(reactor)
            .build()
            .expect("runtime");
        let result = runtime.block_on(app.serve(address.to_string()));
        assert!(matches!(
            result,
            Err(ServeError::Server(ServerError::Io(error)))
                if error.kind() == io::ErrorKind::AddrInUse
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

#[cfg(test)]
mod concurrent_shutdown_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::mpsc;

    type Events = Arc<Mutex<Vec<&'static str>>>;

    struct DropEvent {
        events: Events,
        label: &'static str,
    }

    impl Drop for DropEvent {
        fn drop(&mut self) {
            self.events.lock().expect("events").push(self.label);
        }
    }

    struct Completion {
        result: Result<(), io::ErrorKind>,
        connections: u64,
        handles: usize,
    }

    struct RunningServer {
        server: Arc<TcpServer>,
        parent: Cx,
        addr: SocketAddr,
        finished: mpsc::Receiver<Completion>,
        release_runtime: ShutdownController,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl RunningServer {
        fn connect(&self) -> std::net::TcpStream {
            self.connect_with_headers("")
        }

        fn connect_with_headers(&self, headers: &str) -> std::net::TcpStream {
            let mut client = std::net::TcpStream::connect(self.addr).expect("connect");
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .expect("read timeout");
            write!(
                client,
                "GET / HTTP/1.1\r\nHost: {}\r\n{headers}\r\n",
                self.addr
            )
            .expect("request");
            client
        }

        fn wait_for_return(&self) -> Result<(), io::ErrorKind> {
            let completed = self
                .finished
                .recv_timeout(Duration::from_secs(3))
                .expect("serving must finish within its drain and cleanup budgets");
            assert_eq!(
                completed.connections, 0,
                "serving returned with an active connection"
            );
            assert_eq!(
                completed.handles, 0,
                "serving returned without joining every owned connection task"
            );
            completed.result
        }

        fn join(mut self) {
            self.release_runtime.shutdown();
            self.thread
                .take()
                .expect("server thread")
                .join()
                .expect("join");
        }
    }

    impl Drop for RunningServer {
        fn drop(&mut self) {
            self.server.shutdown();
            self.release_runtime.shutdown();
        }
    }

    enum ServeMode {
        Concurrent,
        ConcurrentApp,
        FailAccept(Arc<AtomicBool>),
        Inline(ShutdownReceiver),
        Plain,
        App,
        Handler,
    }

    fn spawn_server<H, Fut>(
        grace: Duration,
        handler: H,
        events: Events,
        mode: ServeMode,
    ) -> RunningServer
    where
        H: Fn(RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let server = Arc::new(TcpServer::new(
            ServerConfig::new("127.0.0.1:0").with_drain_timeout(grace),
        ));
        let thread_server = Arc::clone(&server);
        let (address_tx, address_rx) = mpsc::channel();
        let (finished_tx, finished) = mpsc::channel();
        let release_runtime = ShutdownController::new();
        let mut hold_runtime = release_runtime.subscribe();
        let thread = std::thread::spawn(move || {
            let reactor = asupersync::runtime::reactor::create_reactor().expect("reactor");
            let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
                .with_reactor(reactor)
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                let cx = Cx::current().expect("runtime context");
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
                address_tx
                    .send((listener.local_addr().expect("address"), cx.clone()))
                    .expect("send address");
                let result = match mode {
                    ServeMode::FailAccept(accept_failure) => {
                        thread_server
                            .accept_loop_concurrent_with(
                                &cx,
                                |task| {
                                    if accept_failure.load(Ordering::Acquire) {
                                        Poll::Ready(Err(io::Error::new(
                                            io::ErrorKind::NotConnected,
                                            "injected fatal accept error",
                                        )))
                                    } else {
                                        listener.poll_accept(task)
                                    }
                                },
                                Arc::new(handler),
                            )
                            .await
                    }
                    ServeMode::Concurrent => {
                        thread_server
                            .accept_loop_concurrent(&cx, listener, Arc::new(handler))
                            .await
                    }
                    ServeMode::ConcurrentApp => {
                        let app = Arc::new(
                            App::builder()
                                .get("/", move |ctx, req| handler(ctx.clone(), req))
                                .build(),
                        );
                        thread_server
                            .serve_on_app_concurrent(&cx, listener, app)
                            .await
                    }
                    ServeMode::Plain => {
                        match thread_server.serve_on(&cx, listener, handler).await {
                            Err(ServerError::Shutdown) => Ok(()),
                            other => panic!("expected plain serve drain outcome, got {other:?}"),
                        }
                    }
                    ServeMode::App | ServeMode::Handler => {
                        let app = Arc::new(
                            App::builder()
                                .get("/", move |ctx, req| handler(ctx.clone(), req))
                                .build(),
                        );
                        let result = if matches!(mode, ServeMode::App) {
                            thread_server.serve_on_app(&cx, listener, app).await
                        } else {
                            thread_server.serve_on_handler(&cx, listener, app).await
                        };
                        assert!(
                            matches!(result, Err(ServerError::Shutdown)),
                            "expected application drain, got {result:?}"
                        );
                        Ok(())
                    }
                    ServeMode::Inline(mut signal) => thread_server
                        .accept_loop_with_shutdown(&cx, listener, handler, &mut signal)
                        .await
                        .map(|outcome| assert!(outcome.is_shutdown())),
                };
                let result = match result {
                    Ok(()) => Ok(()),
                    Err(ServerError::Io(error)) => Err(error.kind()),
                    Err(error) => panic!("unexpected server error: {error}"),
                };
                // Observe task ownership before runtime destruction could close
                // abandoned sockets or drop unjoined task futures for us.
                let completed = Completion {
                    result,
                    connections: thread_server.current_connections(),
                    handles: thread_server
                        .connection_handles
                        .lock()
                        .expect("handles")
                        .len(),
                };
                events.lock().expect("events").push("server returned");
                finished_tx.send(completed).expect("completion signal");
                hold_runtime.wait().await;
            });
        });
        let (addr, parent) = address_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("address and parent context");
        RunningServer {
            server,
            parent,
            addr,
            finished,
            release_runtime,
            thread: Some(thread),
        }
    }

    fn read_closed(client: &mut std::net::TcpStream) -> Vec<u8> {
        let mut bytes = Vec::new();
        match client.read_to_end(&mut bytes) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
            Err(error) => panic!("connection must close before serving returns: {error}"),
        }
        bytes
    }

    fn register_cleanup(ctx: &RequestContext, events: Events) {
        ctx.cleanup_stack().push(Box::new(move || {
            Box::pin(async move {
                events.lock().expect("events").push("cleanup");
            })
        }));
    }

    #[test]
    fn shutdown_drops_pending_handler_before_cleanup_and_joins() {
        let events = Events::default();
        let handler_events = Arc::clone(&events);
        let (started_tx, started_rx) = mpsc::channel();
        let fixture = spawn_server(
            Duration::from_millis(80),
            move |ctx, _| {
                register_cleanup(&ctx, Arc::clone(&handler_events));
                let probe = DropEvent {
                    events: Arc::clone(&handler_events),
                    label: "handler dropped",
                };
                let started_tx = started_tx.clone();
                async move {
                    let _probe = probe;
                    started_tx.send(()).expect("handler signal");
                    std::future::pending::<Response>().await
                }
            },
            Arc::clone(&events),
            ServeMode::Concurrent,
        );
        let mut client = fixture.connect();
        started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("handler started");
        fixture.server.shutdown();
        fixture.wait_for_return().expect("shutdown");
        assert!(read_closed(&mut client).is_empty());
        assert_eq!(
            *events.lock().expect("events"),
            ["handler dropped", "cleanup", "server returned"]
        );
        fixture.join();
    }

    #[test]
    fn parent_task_cancellation_finalizes_and_joins_owned_connections() {
        for mode in [ServeMode::Concurrent, ServeMode::ConcurrentApp] {
            let events = Events::default();
            let handler_events = Arc::clone(&events);
            let (started, waiting) = mpsc::channel();
            let fixture = spawn_server(
                Duration::from_millis(80),
                move |ctx, _| {
                    register_cleanup(&ctx, Arc::clone(&handler_events));
                    let probe = DropEvent {
                        events: Arc::clone(&handler_events),
                        label: "handler dropped",
                    };
                    let started = started.clone();
                    async move {
                        let _probe = probe;
                        started.send(()).expect("handler started");
                        std::future::pending::<Response>().await
                    }
                },
                Arc::clone(&events),
                mode,
            );
            let mut client = fixture.connect();
            waiting
                .recv_timeout(Duration::from_secs(3))
                .expect("handler reached its wait");
            fixture.parent.cancel_with(
                asupersync::types::CancelKind::User,
                Some("parent task stopped"),
            );
            fixture.wait_for_return().expect("parent cancellation");
            assert!(read_closed(&mut client).is_empty());
            assert_eq!(
                *events.lock().expect("events"),
                ["handler dropped", "cleanup", "server returned"]
            );
            fixture.join();
        }
    }

    #[test]
    fn external_shutdown_finalizes_a_stalled_inline_request() {
        let signal = ShutdownController::new();
        let events = Events::default();
        let handler_events = Arc::clone(&events);
        let (started_tx, started_rx) = mpsc::channel();
        let fixture = spawn_server(
            Duration::from_millis(80),
            move |ctx, _| {
                register_cleanup(&ctx, Arc::clone(&handler_events));
                let probe = DropEvent {
                    events: Arc::clone(&handler_events),
                    label: "handler dropped",
                };
                let started_tx = started_tx.clone();
                async move {
                    let _probe = probe;
                    started_tx.send(()).expect("handler signal");
                    std::future::pending::<Response>().await
                }
            },
            Arc::clone(&events),
            ServeMode::Inline(signal.subscribe()),
        );
        let mut client = fixture.connect();
        started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("handler started");
        signal.shutdown();
        fixture.wait_for_return().expect("shutdown");
        assert!(read_closed(&mut client).is_empty());
        assert_eq!(
            *events.lock().expect("events"),
            ["handler dropped", "cleanup", "server returned"]
        );
        fixture.join();
    }

    #[test]
    fn plain_serve_dispatch_finishes_active_response_during_drain() {
        for mode in [ServeMode::Plain, ServeMode::App, ServeMode::Handler] {
            let events = Events::default();
            let handler_events = Arc::clone(&events);
            let release = ShutdownController::new();
            let handler_release = release.clone();
            let (started_tx, started_rx) = mpsc::channel();
            let fixture = spawn_server(
                Duration::from_secs(1),
                move |ctx, _| {
                    register_cleanup(&ctx, Arc::clone(&handler_events));
                    let started = started_tx.clone();
                    let mut release = handler_release.subscribe();
                    async move {
                        started.send(()).expect("handler started");
                        release.wait().await;
                        Response::ok().body(fastapi_core::ResponseBody::Bytes(b"finished".to_vec()))
                    }
                },
                Arc::clone(&events),
                mode,
            );
            let mut client = fixture.connect();
            started_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("handler started");
            fixture.server.start_drain();
            release.shutdown();
            fixture.wait_for_return().expect("drained");
            assert!(read_closed(&mut client).ends_with(b"finished"));
            assert_eq!(
                *events.lock().expect("events"),
                ["cleanup", "server returned"]
            );
            fixture.join();
        }
    }

    struct PanickingDropEvent(Events);

    impl Drop for PanickingDropEvent {
        fn drop(&mut self) {
            self.0.lock().expect("events").push("handler drop panicked");
            panic!("intentional handler future destructor panic");
        }
    }

    #[test]
    fn shutdown_finalizes_after_handler_drop_panics_and_joins() {
        let events = Events::default();
        let handler_events = Arc::clone(&events);
        let (started_tx, started_rx) = mpsc::channel();
        let fixture = spawn_server(
            Duration::from_millis(80),
            move |ctx, _| {
                register_cleanup(&ctx, Arc::clone(&handler_events));
                let probe = PanickingDropEvent(Arc::clone(&handler_events));
                let started_tx = started_tx.clone();
                async move {
                    let _probe = probe;
                    started_tx.send(()).expect("handler signal");
                    std::future::pending::<Response>().await
                }
            },
            Arc::clone(&events),
            ServeMode::Concurrent,
        );
        let mut client = fixture.connect();
        started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("handler started");
        fixture.server.shutdown();
        fixture
            .wait_for_return()
            .expect("shutdown catches task panic");
        assert!(read_closed(&mut client).is_empty());
        assert_eq!(
            *events.lock().expect("events"),
            ["handler drop panicked", "cleanup", "server returned"]
        );
        fixture.join();
    }

    struct CleanupDropPanic(Events);

    impl Future for CleanupDropPanic {
        type Output = ();

        fn poll(self: Pin<&mut Self>, _: &mut std::task::Context<'_>) -> Poll<()> {
            self.0.lock().expect("events").push("cleanup polled");
            Poll::Ready(())
        }
    }

    impl Drop for CleanupDropPanic {
        fn drop(&mut self) {
            self.0.lock().expect("events").push("cleanup drop panicked");
            panic!("intentional cleanup future destructor panic");
        }
    }

    #[test]
    fn cleanup_drop_panic_preserves_remaining_callbacks_and_connection_joins() {
        for pending_handler in [false, true] {
            let events = Events::default();
            let handler_events = Arc::clone(&events);
            let (started_tx, started_rx) = mpsc::channel();
            let fixture = spawn_server(
                Duration::from_millis(80),
                move |ctx, _| {
                    register_cleanup(&ctx, Arc::clone(&handler_events));
                    let cleanup_events = Arc::clone(&handler_events);
                    // The first LIFO callback completes when polled, then panics
                    // when its future is destroyed. The remaining callback must
                    // still run both normally and after a forced connection close.
                    ctx.cleanup_stack()
                        .push(Box::new(move || Box::pin(CleanupDropPanic(cleanup_events))));
                    let probe = DropEvent {
                        events: Arc::clone(&handler_events),
                        label: "handler dropped",
                    };
                    let started_tx = started_tx.clone();
                    async move {
                        let _probe = probe;
                        started_tx.send(()).expect("handler signal");
                        if pending_handler {
                            std::future::pending::<Response>().await
                        } else {
                            Response::ok()
                        }
                    }
                },
                Arc::clone(&events),
                ServeMode::Concurrent,
            );
            let mut client = fixture.connect();
            started_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("handler started");
            fixture.server.shutdown();
            fixture
                .wait_for_return()
                .expect("cleanup panic must not escape serving");
            let response = read_closed(&mut client);
            if pending_handler {
                assert!(response.is_empty());
            } else {
                assert!(response.starts_with(b"HTTP/1.1 200"));
            }
            assert_eq!(
                *events.lock().expect("events"),
                [
                    "handler dropped",
                    "cleanup polled",
                    "cleanup drop panicked",
                    "cleanup",
                    "server returned",
                ],
                "pending handler: {pending_handler}"
            );
            fixture.join();
        }
    }

    struct PendingBody {
        _probe: DropEvent,
        started: Option<mpsc::Sender<()>>,
    }

    impl Stream for PendingBody {
        type Item = Vec<u8>;

        fn poll_next(
            mut self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> Poll<Option<Self::Item>> {
            if let Some(started) = self.started.take() {
                started.send(()).expect("body signal");
            }
            Poll::Pending
        }
    }

    #[test]
    fn shutdown_drops_stalled_response_before_cleanup_and_skips_background() {
        let events = Events::default();
        let handler_events = Arc::clone(&events);
        let (started_tx, started_rx) = mpsc::channel();
        let fixture = spawn_server(
            Duration::from_millis(80),
            move |ctx, request| {
                register_cleanup(&ctx, Arc::clone(&handler_events));
                let background_events = Arc::clone(&handler_events);
                let tasks = fastapi_core::BackgroundTasks::new();
                tasks.add(move || background_events.lock().expect("events").push("background"));
                request.insert_extension(tasks);
                let body = PendingBody {
                    _probe: DropEvent {
                        events: Arc::clone(&handler_events),
                        label: "body dropped",
                    },
                    started: Some(started_tx.clone()),
                };
                async move { Response::ok().body(fastapi_core::ResponseBody::stream(body)) }
            },
            Arc::clone(&events),
            ServeMode::Concurrent,
        );
        let mut client = fixture.connect();
        started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("body pending");
        fixture.server.shutdown();
        fixture.wait_for_return().expect("shutdown");
        let response = read_closed(&mut client);
        assert!(response.starts_with(b"HTTP/1.1 200"));
        assert!(
            !response.ends_with(b"0\r\n\r\n"),
            "abandoned stream cannot complete"
        );
        assert_eq!(
            *events.lock().expect("events"),
            ["body dropped", "cleanup", "server returned"]
        );
        fixture.join();
    }

    #[test]
    fn shutdown_closes_idle_keep_alive_and_releases_its_slot() {
        let events = Events::default();
        let handler_events = Arc::clone(&events);
        let fixture = spawn_server(
            Duration::from_millis(80),
            move |ctx, _| {
                register_cleanup(&ctx, Arc::clone(&handler_events));
                async { Response::ok().body(fastapi_core::ResponseBody::Bytes(b"ok".to_vec())) }
            },
            Arc::clone(&events),
            ServeMode::Concurrent,
        );
        let mut client = fixture.connect();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            client.read_exact(&mut byte).expect("response headers");
            head.push(byte[0]);
        }
        let mut body = [0; 2];
        client.read_exact(&mut body).expect("response body");
        assert_eq!(&body, b"ok");
        assert!(
            String::from_utf8(head)
                .expect("headers")
                .contains("connection: keep-alive")
        );
        fixture.server.shutdown();
        fixture.wait_for_return().expect("shutdown");
        assert!(read_closed(&mut client).is_empty());
        assert_eq!(
            *events.lock().expect("events"),
            ["cleanup", "server returned"]
        );
        fixture.join();
    }

    #[test]
    fn shutdown_preserves_in_grace_response_background_and_cleanup() {
        let events = Events::default();
        let handler_events = Arc::clone(&events);
        let (started_tx, started_rx) = mpsc::channel();
        let release_handler = ShutdownController::new();
        let release_rx = release_handler.subscribe();
        let fixture = spawn_server(
            Duration::from_secs(1),
            move |ctx, request| {
                register_cleanup(&ctx, Arc::clone(&handler_events));
                let background_events = Arc::clone(&handler_events);
                let tasks = fastapi_core::BackgroundTasks::new();
                tasks.add(move || background_events.lock().expect("events").push("background"));
                request.insert_extension(tasks);
                let events = Arc::clone(&handler_events);
                let mut release_rx = release_rx.clone();
                let started_tx = started_tx.clone();
                async move {
                    started_tx.send(()).expect("handler signal");
                    release_rx.wait().await;
                    events.lock().expect("events").push("handler finished");
                    Response::ok().body(fastapi_core::ResponseBody::Bytes(b"complete".to_vec()))
                }
            },
            Arc::clone(&events),
            ServeMode::Concurrent,
        );
        let mut client = fixture.connect_with_headers("Connection: close\r\n");
        started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("handler started");
        fixture.server.shutdown();
        release_handler.shutdown();
        let response = read_closed(&mut client);
        assert!(response.starts_with(b"HTTP/1.1 200"));
        assert!(response.ends_with(b"complete"));
        fixture.wait_for_return().expect("shutdown");
        assert_eq!(
            *events.lock().expect("events"),
            [
                "handler finished",
                "background",
                "cleanup",
                "server returned"
            ]
        );
        fixture.join();
    }

    #[test]
    fn shutdown_bounds_new_and_already_running_hung_cleanup() {
        for cleanup_in_progress in [false, true] {
            let events = Events::default();
            let handler_events = Arc::clone(&events);
            let (started_tx, started_rx) = mpsc::channel();
            let fixture = spawn_server(
                Duration::from_millis(80),
                move |ctx, _| {
                    let cleanup_events = Arc::clone(&handler_events);
                    let cleanup_started = started_tx.clone();
                    ctx.cleanup_stack().push(Box::new(move || {
                        Box::pin(async move {
                            let _probe = DropEvent {
                                events: Arc::clone(&cleanup_events),
                                label: "cleanup dropped",
                            };
                            cleanup_events
                                .lock()
                                .expect("events")
                                .push("cleanup started");
                            if cleanup_in_progress {
                                cleanup_started.send(()).expect("cleanup signal");
                            }
                            std::future::pending::<()>().await;
                        })
                    }));
                    let events = Arc::clone(&handler_events);
                    let started_tx = started_tx.clone();
                    async move {
                        if cleanup_in_progress {
                            Response::ok()
                        } else {
                            let _probe = DropEvent {
                                events,
                                label: "handler dropped",
                            };
                            started_tx.send(()).expect("handler signal");
                            std::future::pending::<Response>().await
                        }
                    }
                },
                Arc::clone(&events),
                ServeMode::Concurrent,
            );
            let mut client = fixture.connect();
            started_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("request pending");
            fixture.server.shutdown();
            fixture.wait_for_return().expect("bounded shutdown");
            let _ = read_closed(&mut client);
            let expected = if cleanup_in_progress {
                vec!["cleanup started", "cleanup dropped", "server returned"]
            } else {
                vec![
                    "handler dropped",
                    "cleanup started",
                    "cleanup dropped",
                    "server returned",
                ]
            };
            assert_eq!(*events.lock().expect("events"), expected);
            fixture.join();
        }
    }

    #[test]
    fn fatal_accept_error_finalizes_active_connection_and_joins_before_returning() {
        let events = Events::default();
        let handler_events = Arc::clone(&events);
        let accept_failure = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = mpsc::channel();
        let fixture = spawn_server(
            Duration::from_millis(80),
            move |ctx, _| {
                register_cleanup(&ctx, Arc::clone(&handler_events));
                let probe = DropEvent {
                    events: Arc::clone(&handler_events),
                    label: "handler dropped",
                };
                let started_tx = started_tx.clone();
                async move {
                    let _probe = probe;
                    started_tx.send(()).expect("handler signal");
                    std::future::pending::<Response>().await
                }
            },
            Arc::clone(&events),
            ServeMode::FailAccept(Arc::clone(&accept_failure)),
        );
        let mut client = fixture.connect();
        started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("handler started");
        accept_failure.store(true, Ordering::Release);
        let _wake_accept = std::net::TcpStream::connect(fixture.addr).expect("wake listener");
        assert_eq!(fixture.wait_for_return(), Err(io::ErrorKind::NotConnected));
        assert!(read_closed(&mut client).is_empty());
        assert_eq!(
            *events.lock().expect("events"),
            ["handler dropped", "cleanup", "server returned"]
        );
        fixture.join();
    }
}
