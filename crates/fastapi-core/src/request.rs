//! HTTP request types.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, Weak};

// Re-export Method from fastapi-types
pub use fastapi_types::Method;

use asupersync::stream::Stream;

/// Error yielded by streaming request bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestBodyStreamError {
    /// The body exceeded the configured maximum size.
    TooLarge { received: usize, max: usize },
    /// The connection closed before the full body was read.
    ConnectionClosed,
    /// The transport framing was malformed, such as an invalid chunk or trailer.
    InvalidFraming(String),
    /// An I/O error occurred while reading the body.
    Io(String),
}

impl fmt::Display for RequestBodyStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { received, max } => write!(
                f,
                "request body too large: received {received} bytes (max {max})"
            ),
            Self::ConnectionClosed => write!(f, "connection closed while reading request body"),
            Self::InvalidFraming(detail) => write!(f, "invalid request body framing: {detail}"),
            Self::Io(e) => write!(f, "I/O error while reading request body: {e}"),
        }
    }
}

impl std::error::Error for RequestBodyStreamError {}

/// Streamed request body type (yields chunks or a streaming error).
pub type RequestBodyStream =
    Pin<Box<dyn Stream<Item = Result<Vec<u8>, RequestBodyStreamError>> + Send>>;

/// A mounted application's limit also applies to direct request-stream consumers.
struct LimitedRequestBodyStream {
    stream: Option<RequestBodyStream>,
    received: usize,
    max: usize,
}

impl Stream for LimitedRequestBodyStream {
    type Item = Result<Vec<u8>, RequestBodyStreamError>;

    fn poll_next(
        self: Pin<&mut Self>,
        task: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;
        let this = self.get_mut();
        let Some(stream) = this.stream.as_mut() else {
            return Poll::Ready(None);
        };
        match stream.as_mut().poll_next(task) {
            Poll::Ready(Some(Ok(chunk))) => {
                this.received = this.received.saturating_add(chunk.len());
                if this.received > this.max {
                    this.stream = None;
                    Poll::Ready(Some(Err(RequestBodyStreamError::TooLarge {
                        received: this.received,
                        max: this.max,
                    })))
                } else {
                    Poll::Ready(Some(Ok(chunk)))
                }
            }
            Poll::Ready(terminal) => {
                this.stream = None;
                Poll::Ready(terminal)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// HTTP protocol version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpVersion {
    /// HTTP/1.0
    Http10,
    /// HTTP/1.1
    Http11,
    /// HTTP/2
    Http2,
}

impl HttpVersion {
    /// Parse an HTTP version string like "HTTP/1.1".
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "HTTP/1.0" => Some(Self::Http10),
            "HTTP/1.1" => Some(Self::Http11),
            "HTTP/2" | "HTTP/2.0" => Some(Self::Http2),
            _ => None,
        }
    }
}

/// Connection metadata supplied by the server (or test harness).
///
/// The core request type does not inherently know whether it arrived over TLS;
/// servers should insert this as an extension when that information is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionInfo {
    /// True if the connection is using TLS (HTTPS).
    pub is_tls: bool,
}

impl ConnectionInfo {
    /// Plain HTTP connection.
    #[allow(dead_code)]
    pub const HTTP: Self = Self { is_tls: false };
    /// HTTPS connection (TLS).
    #[allow(dead_code)]
    pub const HTTPS: Self = Self { is_tls: true };
}

/// A syntactically validated DNS, IPv4, or bracketed IPv6 request authority.
///
/// Parsing does not authorize a host or establish proxy trust. The server applies
/// its host policy before storing an admitted authority on [`Request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestAuthority {
    host: String,
    port: Option<u16>,
    ipv6: bool,
}

impl RequestAuthority {
    /// Parse an authority without userinfo, a path, or an invalid supplied port.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim_matches([' ', '\t']);
        if value.is_empty() || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return None;
        }

        if let Some(bracketed) = value.strip_prefix('[') {
            let (host, rest) = bracketed.split_once(']')?;
            let address = host.parse::<Ipv6Addr>().ok()?;
            let port = if rest.is_empty() {
                None
            } else {
                Some(Self::parse_port(rest.strip_prefix(':')?)?)
            };
            return Some(Self {
                host: address.to_string(),
                port,
                ipv6: true,
            });
        }

        let (host, port) = match value.split_once(':') {
            Some((host, port)) => (host, Some(Self::parse_port(port)?)),
            None => (value, None),
        };
        if host.parse::<Ipv4Addr>().is_err() && !Self::is_valid_hostname(host) {
            return None;
        }
        Some(Self {
            host: host.to_ascii_lowercase(),
            port,
            ipv6: false,
        })
    }

    fn parse_port(port: &str) -> Option<u16> {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port = port.parse::<u16>().ok()?;
        (port != 0).then_some(port)
    }

    fn is_valid_hostname(host: &str) -> bool {
        !host.is_empty()
            && host.len() <= 253
            && host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
    }

    /// Return the normalized host without an HTTP port or IPv6 brackets.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Return the explicitly supplied HTTP port, if present.
    #[must_use]
    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// Format the host for a URI authority, retaining brackets around IPv6.
    #[must_use]
    pub fn host_for_uri(&self) -> String {
        if self.ipv6 {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }
}

/// Read-only handle to validated trailing fields for one request body.
///
/// Clone the handle before moving a streaming body into an async handler. After
/// successfully consuming the body, `get` returns its trailing fields when any
/// were supplied. Malformed or interrupted trailer sections are never published.
/// Typed routes can declare this extractor alongside a body parameter. Extraction
/// only captures the handle and never polls or consumes the request body.
#[derive(Debug, Clone, Default)]
pub struct RequestTrailers(Option<Arc<OnceLock<Headers>>>);

impl RequestTrailers {
    /// Return the completed, nonempty trailer section if available.
    #[must_use]
    pub fn get(&self) -> Option<&Headers> {
        self.0.as_deref()?.get()
    }
}

impl crate::FromRequest for RequestTrailers {
    type Error = std::convert::Infallible;

    async fn from_request(
        _ctx: &crate::RequestContext,
        req: &mut Request,
    ) -> Result<Self, Self::Error> {
        Ok(req.trailer_handle().unwrap_or_default())
    }
}

/// HTTP headers collection.
#[derive(Debug, Default)]
pub struct Headers {
    inner: HashMap<String, HeaderEntry>,
}

/// A single field needs only its byte-buffer allocation.
/// Repeated fields retain their boundaries independently of a transport's
/// optional combined view for existing scalar consumers.
#[derive(Debug)]
enum HeaderEntry {
    Single(Vec<u8>),
    Repeated {
        values: Vec<Vec<u8>>,
        combined: Option<Vec<u8>>,
    },
}

impl HeaderEntry {
    fn value(&self) -> &[u8] {
        match self {
            Self::Single(value) => value,
            Self::Repeated { values, combined } => combined
                .as_deref()
                .unwrap_or_else(|| values.last().expect("repeated headers are nonempty")),
        }
    }

    fn values(&self) -> &[Vec<u8>] {
        match self {
            Self::Single(value) => std::slice::from_ref(value),
            Self::Repeated { values, .. } => values,
        }
    }

    fn into_value(self) -> Vec<u8> {
        match self {
            Self::Single(value) => value,
            Self::Repeated {
                mut values,
                combined,
            } => combined.unwrap_or_else(|| values.pop().expect("repeated headers are nonempty")),
        }
    }

    fn append(&mut self, value: Vec<u8>, separator: Option<&[u8]>) {
        match self {
            Self::Single(previous) => {
                let combined = separator.map(|separator| {
                    let mut combined = previous.clone();
                    combined.extend_from_slice(separator);
                    combined.extend_from_slice(&value);
                    combined
                });
                *self = Self::Repeated {
                    values: vec![std::mem::take(previous), value],
                    combined,
                };
            }
            Self::Repeated { values, combined } => {
                *combined = separator.map(|separator| {
                    let mut joined = combined.take().unwrap_or_else(|| {
                        values
                            .last()
                            .expect("repeated headers are nonempty")
                            .clone()
                    });
                    joined.extend_from_slice(separator);
                    joined.extend_from_slice(&value);
                    joined
                });
                values.push(value);
            }
        }
    }
}

impl Headers {
    /// Create empty headers.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Get a header value by name (case-insensitive).
    ///
    /// Appended fields use the last occurrence unless the transport supplies a
    /// combined scalar view. Use [`Self::get_all`] for the original field values.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&[u8]> {
        self.inner
            .get(&name.to_ascii_lowercase())
            .map(HeaderEntry::value)
    }

    /// Get every occurrence of a header in its original order.
    ///
    /// Header names are case-insensitive. Field values remain separate even
    /// when a value contains commas or a transport supplies a combined view.
    pub fn get_all<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a [u8]> + use<'a> {
        self.inner
            .get(&name.to_ascii_lowercase())
            .into_iter()
            .flat_map(|entry| entry.values().iter().map(Vec::as_slice))
    }

    /// Returns true if a header is present (case-insensitive).
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.inner.contains_key(&name.to_ascii_lowercase())
    }

    /// Insert a header, replacing all previous occurrences of the same name.
    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<Vec<u8>>) {
        self.inner.insert(
            name.into().to_ascii_lowercase(),
            HeaderEntry::Single(value.into()),
        );
    }

    /// Insert a header from borrowed name/value slices.
    ///
    /// This is a convenience for parsers that already have `&str`/`&[u8]` and want
    /// to avoid constructing intermediate owned buffers.
    pub fn insert_from_slice(&mut self, name: &str, value: &[u8]) {
        self.inner.insert(
            name.to_ascii_lowercase(),
            HeaderEntry::Single(value.to_vec()),
        );
    }

    /// Append a header without losing earlier occurrences.
    ///
    /// Scalar lookup returns this occurrence. Use [`Self::insert`] when an
    /// explicit replacement is intended.
    pub fn append(&mut self, name: impl Into<String>, value: impl Into<Vec<u8>>) {
        self.append_value(name.into().to_ascii_lowercase(), value.into(), None);
    }

    /// Append borrowed parser slices without an intermediate owned name.
    pub fn append_from_slice(&mut self, name: &str, value: &[u8]) {
        self.append_value(name.to_ascii_lowercase(), value.to_vec(), None);
    }

    /// Append an occurrence while retaining a transport's combined scalar view.
    ///
    /// The previous [`Self::get`] value and new value are joined with `separator`;
    /// [`Self::get_all`] still returns the original, unsplit occurrences. HTTP/2
    /// uses this for its existing list and Cookie lookup behavior.
    pub fn append_with_separator(
        &mut self,
        name: impl Into<String>,
        value: impl Into<Vec<u8>>,
        separator: &[u8],
    ) {
        self.append_value(
            name.into().to_ascii_lowercase(),
            value.into(),
            Some(separator),
        );
    }

    fn append_value(&mut self, name: String, value: Vec<u8>, separator: Option<&[u8]>) {
        match self.inner.entry(name) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(HeaderEntry::Single(value));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.get_mut().append(value, separator);
            }
        }
    }

    /// Remove all occurrences, returning the prior scalar lookup value.
    pub fn remove(&mut self, name: &str) -> Option<Vec<u8>> {
        self.inner
            .remove(&name.to_ascii_lowercase())
            .map(HeaderEntry::into_value)
    }

    /// Iterate over one scalar lookup value per header name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.inner
            .iter()
            .map(|(name, entry)| (name.as_str(), entry.value()))
    }

    /// Iterate over every raw field occurrence, preserving order within a name.
    pub fn iter_all(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.inner.iter().flat_map(|(name, entry)| {
            entry
                .values()
                .iter()
                .map(move |value| (name.as_str(), value.as_slice()))
        })
    }

    /// Returns the number of distinct header names.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns true if there are no headers.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

#[cfg(test)]
mod header_tests {
    use super::Headers;

    #[test]
    fn appended_occurrences_preserve_boundaries_and_scalar_last_value() {
        let mut headers = Headers::new();
        headers.append("X-Tag", b"first, quoted".to_vec());
        headers.append_from_slice("x-TAG", b"");
        headers.append("X-TAG", vec![0xff]);

        assert_eq!(headers.len(), 1);
        assert_eq!(headers.get("x-tag"), Some([0xff].as_slice()));
        assert_eq!(
            headers.get_all("X-Tag").collect::<Vec<_>>(),
            vec![b"first, quoted".as_slice(), b"".as_slice(), &[0xff]]
        );
        assert_eq!(headers.iter().count(), 1);
        assert_eq!(headers.iter_all().count(), 3);
        assert!(headers.get_all("missing").next().is_none());
    }

    #[test]
    fn explicit_replacement_and_removal_clear_all_occurrences() {
        let mut headers = Headers::new();
        headers.append("x-tag", b"first".to_vec());
        headers.append("x-tag", b"second".to_vec());
        headers.insert_from_slice("X-TAG", b"replacement");
        assert_eq!(
            headers.get_all("x-tag").collect::<Vec<_>>(),
            vec![b"replacement".as_slice()]
        );
        headers.append("x-tag", b"last".to_vec());
        assert_eq!(headers.remove("X-Tag"), Some(b"last".to_vec()));
        assert!(!headers.contains("x-tag"));
        assert!(headers.get_all("x-tag").next().is_none());
        assert!(headers.is_empty());
    }

    #[test]
    fn combined_lookup_keeps_original_values_and_reuses_the_joined_view() {
        let mut headers = Headers::new();
        for value in [b"a, b".as_slice(), b"c", b"d"] {
            headers.append_with_separator("accept", value.to_vec(), b", ");
        }
        assert_eq!(headers.get("accept"), Some(b"a, b, c, d".as_slice()));
        assert_eq!(
            headers.get_all("accept").collect::<Vec<_>>(),
            vec![b"a, b".as_slice(), b"c", b"d"]
        );
        assert_eq!(headers.remove("accept"), Some(b"a, b, c, d".to_vec()));
        assert!(headers.is_empty());

        headers.append_with_separator("cookie", b"a=1".to_vec(), b"; ");
        headers.append_with_separator("COOKIE", b"b=2".to_vec(), b"; ");
        assert_eq!(headers.get("cookie"), Some(b"a=1; b=2".as_slice()));
        headers.insert("cookie", b"c=3".to_vec());
        assert_eq!(
            headers.get_all("cookie").collect::<Vec<_>>(),
            vec![b"c=3".as_slice()]
        );
    }
}

/// Request body.
pub enum Body {
    /// Empty body.
    Empty,
    /// Bytes body.
    Bytes(Vec<u8>),
    /// Streaming body, optionally with a known content length.
    Stream {
        /// Streamed chunks.
        stream: Mutex<RequestBodyStream>,
        /// Known content length, if available.
        content_length: Option<usize>,
    },
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.debug_tuple("Empty").finish(),
            Self::Bytes(b) => f.debug_tuple("Bytes").field(b).finish(),
            Self::Stream { content_length, .. } => f
                .debug_struct("Stream")
                .field("content_length", content_length)
                .finish(),
        }
    }
}

impl Body {
    /// Create a streaming body.
    #[must_use]
    pub fn streaming<S>(stream: S) -> Self
    where
        S: Stream<Item = Result<Vec<u8>, RequestBodyStreamError>> + Send + 'static,
    {
        Self::Stream {
            stream: Mutex::new(Box::pin(stream)),
            content_length: None,
        }
    }

    /// Create a streaming body with a known content length.
    #[must_use]
    pub fn streaming_with_size<S>(stream: S, content_length: usize) -> Self
    where
        S: Stream<Item = Result<Vec<u8>, RequestBodyStreamError>> + Send + 'static,
    {
        Self::Stream {
            stream: Mutex::new(Box::pin(stream)),
            content_length: Some(content_length),
        }
    }

    /// Get body as bytes, consuming it.
    ///
    /// Note: streaming bodies cannot be synchronously collected; this returns
    /// an empty vector for `Body::Stream`.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Empty => Vec::new(),
            Self::Bytes(b) => b,
            Self::Stream { .. } => Vec::new(),
        }
    }

    /// Check if body is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
            || matches!(self, Self::Bytes(b) if b.is_empty())
            || matches!(
                self,
                Self::Stream {
                    content_length: Some(0),
                    ..
                }
            )
    }

    /// Take ownership of the inner stream, if this is a streaming body.
    pub fn into_stream(self) -> Option<(RequestBodyStream, Option<usize>)> {
        match self {
            Self::Stream {
                stream,
                content_length,
            } => Some((
                stream.into_inner().unwrap_or_else(|e| e.into_inner()),
                content_length,
            )),
            _ => None,
        }
    }
}

type TaskList = Vec<Pin<Box<dyn Future<Output = ()> + Send>>>;

/// Storage for a list of pending background tasks.
pub type BackgroundTasksInner = Mutex<TaskList>;

enum BackgroundQueue {
    Owner(Arc<Mutex<Option<TaskList>>>),
    Sender(Weak<Mutex<Option<TaskList>>>),
}

/// Request-scoped work executed in registration order after response delivery.
///
/// A handler can accept this type as an extractor. Dependencies and handlers
/// enqueue on the same queue. Only its owner can finish the queue, and keeping
/// an extracted handle never extends the lifetime of the request's work.
pub struct BackgroundTasks {
    queue: BackgroundQueue,
}

impl fmt::Debug for BackgroundTasks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackgroundTasks").finish_non_exhaustive()
    }
}

impl BackgroundTasks {
    /// Create an empty background task set.
    #[must_use]
    pub fn new() -> Self {
        Self {
            queue: BackgroundQueue::Owner(Arc::new(Mutex::new(Some(Vec::new())))),
        }
    }

    fn sender(&self) -> Self {
        let sender = match &self.queue {
            BackgroundQueue::Owner(queue) => Arc::downgrade(queue),
            BackgroundQueue::Sender(queue) => queue.clone(),
        };
        Self {
            queue: BackgroundQueue::Sender(sender),
        }
    }

    fn finish(self) -> TaskList {
        match self.queue {
            BackgroundQueue::Owner(queue) => queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .unwrap_or_default(),
            BackgroundQueue::Sender(_) => Vec::new(),
        }
    }

    /// Add a synchronous task to run after the response is written.
    ///
    /// This matches FastAPI's `BackgroundTasks.add_task(...)` UX: you enqueue work
    /// and the server runs it after the response is sent.
    pub fn add<F>(&self, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.add_async(async move { f() });
    }

    /// Add an async task (future) to run after the response is written.
    /// Work submitted after the request queue closes is dropped immediately.
    pub fn add_async<Fut>(&self, fut: Fut)
    where
        Fut: Future<Output = ()> + Send + 'static,
    {
        let queue = match &self.queue {
            BackgroundQueue::Owner(queue) => Arc::clone(queue),
            BackgroundQueue::Sender(weak) => {
                let Some(queue) = weak.upgrade() else { return };
                queue
            }
        };
        let mut guard = queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(tasks) = guard.as_mut() {
            tasks.push(Box::pin(fut));
        }
    }

    /// Discard queued work without polling it after an unsuccessful response.
    ///
    /// Each future is dropped separately so an unwinding destructor panic cannot
    /// skip later task drops or request dependency cleanup. Call this before
    /// releasing the resources captured by these tasks. Aborting panics are not
    /// caught, and the normal panic hook still reports unwinding failures.
    /// Consuming an injected sender leaves finalization to the request owner.
    pub fn discard_all(self) {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        for task in self.finish() {
            let _ = catch_unwind(AssertUnwindSafe(|| drop(task)));
        }
    }

    /// Execute all background tasks sequentially.
    ///
    /// An unwinding panic in one task does not prevent subsequent tasks or
    /// request cleanup from running. The normal panic hook still reports the
    /// failure. Aborting panics and cancellation of this executor are not caught.
    /// Consuming an injected sender leaves execution to the request owner.
    pub async fn execute_all(self) {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::task::Poll;

        for mut task in self.finish() {
            std::future::poll_fn(|cx| {
                match catch_unwind(AssertUnwindSafe(|| task.as_mut().poll(cx))) {
                    Ok(result) => result,
                    Err(_) => Poll::Ready(()),
                }
            })
            .await;
            // Dropping the completed or failed future may itself run user code.
            let _ = catch_unwind(AssertUnwindSafe(|| drop(task)));
        }
    }
}

impl Default for BackgroundTasks {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::FromRequest for BackgroundTasks {
    type Error = std::convert::Infallible;

    async fn from_request(
        _ctx: &crate::RequestContext,
        req: &mut Request,
    ) -> Result<Self, Self::Error> {
        Ok(req.background_tasks().sender())
    }
}

/// HTTP request.
#[derive(Debug)]
pub struct Request {
    method: Method,
    version: HttpVersion,
    path: String,
    /// Trusted public prefix while dispatching an independently mounted app.
    root_path_override: Option<String>,
    query: Option<String>,
    raw_target: Option<String>,
    admitted_authority: Option<RequestAuthority>,
    headers: Headers,
    body: Body,
    /// Completed JSON/form/multipart input is shared by dependency and handler extractors.
    /// An unfinished read is distinct from an originally absent body.
    buffered_body: Option<BufferedBody>,
    // Extensions for middleware/extractors
    #[allow(dead_code)] // Used in future implementation
    extensions: HashMap<std::any::TypeId, Box<dyn std::any::Any + Send + Sync>>,
}

enum BufferedBody {
    Reading,
    Complete(Vec<u8>),
    Multipart(crate::multipart::CachedMultipart),
}

impl fmt::Debug for BufferedBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reading => f.debug_tuple("Reading").finish(),
            Self::Complete(bytes) => f
                .debug_struct("Complete")
                .field("len", &bytes.len())
                .finish(),
            Self::Multipart(_) => f.debug_tuple("Multipart").finish_non_exhaustive(),
        }
    }
}

impl Request {
    /// Create a request from an already-decoded routing path.
    ///
    /// This low-level constructor preserves the path verbatim and does not
    /// split a query string. Use [`Self::from_target`] for an encoded HTTP
    /// request target, including in transports and test clients.
    #[must_use]
    pub fn new(method: Method, path: impl Into<String>) -> Self {
        Self {
            method,
            version: HttpVersion::Http11,
            path: path.into(),
            root_path_override: None,
            query: None,
            raw_target: None,
            admitted_authority: None,
            headers: Headers::new(),
            body: Body::Empty,
            buffered_body: None,
            extensions: HashMap::new(),
        }
    }

    /// Create a request from an encoded target, decoding its routing path once.
    ///
    /// The query string remains encoded, including an explicitly empty query.
    /// [`Self::raw_target`] retains the exact original target. Plus signs in
    /// the path remain literal; malformed percent escapes are retained to
    /// preserve the HTTP/1 parser's existing behavior. Transport-specific
    /// request-target and authority validation remain the caller's responsibility.
    ///
    /// # Errors
    ///
    /// Returns an error if percent-decoding the path produces invalid UTF-8.
    ///
    /// ```
    /// use fastapi_core::{Method, Request};
    ///
    /// let request = Request::from_target(Method::Get, "/files/a%20b.txt?tag=a%2Fb").unwrap();
    /// assert_eq!(request.path(), "/files/a b.txt");
    /// assert_eq!(request.query(), Some("tag=a%2Fb"));
    /// assert_eq!(request.raw_target(), Some("/files/a%20b.txt?tag=a%2Fb"));
    /// ```
    pub fn from_target(
        method: Method,
        target: impl Into<String>,
    ) -> Result<Self, std::string::FromUtf8Error> {
        let target = target.into();
        let (encoded_path, query) = target
            .split_once('?')
            .map_or((target.as_str(), None), |(path, query)| (path, Some(query)));
        let mut request = Self::new(method, decode_target_path(encoded_path)?);
        request.query = query.map(str::to_owned);
        request.raw_target = Some(target);
        Ok(request)
    }

    /// Create a request from an already-decoded path and explicit HTTP version.
    ///
    /// Like [`Self::new`], this preserves the path verbatim. For encoded input,
    /// use [`Self::from_target`] followed by [`Self::set_version`].
    #[must_use]
    pub fn with_version(method: Method, path: impl Into<String>, version: HttpVersion) -> Self {
        let mut req = Self::new(method, path);
        req.version = version;
        req
    }

    /// Get the HTTP method.
    #[must_use]
    pub fn method(&self) -> Method {
        self.method
    }

    /// Get the HTTP version.
    #[must_use]
    pub fn version(&self) -> HttpVersion {
        self.version
    }

    /// Set the HTTP version.
    pub fn set_version(&mut self, version: HttpVersion) {
        self.version = version;
    }

    /// Get the request path.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// External path prefix configured by the application serving this request.
    ///
    /// The routing path remains local; this value comes from application
    /// configuration, never from untrusted forwarding headers.
    #[must_use]
    pub fn root_path(&self) -> &str {
        self.root_path_override.as_deref().unwrap_or_else(|| {
            self.get_extension::<std::sync::Arc<crate::routing::UrlRegistry>>()
                .map_or("", |registry| registry.root_path())
        })
    }

    pub(crate) fn root_path_override(&self) -> Option<&str> {
        self.root_path_override.as_deref()
    }

    /// Change only routing scope; encoded target, query, headers and body stay intact.
    pub(crate) fn replace_route_scope(
        &mut self,
        path: String,
        root_path: Option<String>,
    ) -> (String, Option<String>) {
        (
            std::mem::replace(&mut self.path, path),
            std::mem::replace(&mut self.root_path_override, root_path),
        )
    }

    /// Generate an external URL path for a registered operation in this app.
    ///
    /// Available to middleware and handlers, including apps with docs disabled.
    pub fn url_for(
        &self,
        operation_id: &str,
        params: &[(&str, &str)],
        query: &[(&str, &str)],
    ) -> Result<String, crate::routing::UrlError> {
        self.get_extension::<std::sync::Arc<crate::routing::UrlRegistry>>()
            .ok_or_else(|| crate::routing::UrlError::RouteNotFound {
                name: operation_id.to_owned(),
            })?
            .url_for_with_root(operation_id, params, query, self.root_path())
    }

    /// Get the query string.
    #[must_use]
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }

    /// Return the original encoded request target supplied by the HTTP parser.
    ///
    /// This is separate from the decoded routing path and unmodified by query
    /// extraction. Its presence does not imply that it is an origin-form URI.
    #[must_use]
    pub fn raw_target(&self) -> Option<&str> {
        self.raw_target.as_deref()
    }

    /// Preserve an original encoded request target without changing routing.
    pub fn set_raw_target(&mut self, target: impl Into<String>) {
        self.raw_target = Some(target.into());
    }

    /// Return the effective authority admitted by the server's host policy.
    #[must_use]
    pub fn admitted_authority(&self) -> Option<&RequestAuthority> {
        self.admitted_authority.as_ref()
    }

    /// Store an effective authority after applying the server's host/proxy policy.
    ///
    /// Applications supplying requests directly must also enforce that policy;
    /// syntactic parsing alone does not authorize a forwarded host.
    pub fn set_admitted_authority(&mut self, authority: RequestAuthority) {
        self.admitted_authority = Some(authority);
    }

    /// Get the headers.
    #[must_use]
    pub fn headers(&self) -> &Headers {
        &self.headers
    }

    /// Get mutable headers.
    pub fn headers_mut(&mut self) -> &mut Headers {
        &mut self.headers
    }

    /// Get the body.
    #[must_use]
    pub fn body(&self) -> &Body {
        &self.body
    }

    /// Take the body, replacing with Empty.
    ///
    /// Explicit consumption also discards buffered JSON/form/multipart input retained by
    /// earlier extractors. Subsequent extractors cannot replay that old input.
    pub fn take_body(&mut self) -> Body {
        self.buffered_body = None;
        std::mem::replace(&mut self.body, Body::Empty)
    }

    /// A failed or abandoned buffered read must not become optional absence.
    pub(crate) fn buffered_body(&self) -> Result<Option<&[u8]>, ()> {
        match &self.buffered_body {
            None => Ok(None),
            Some(BufferedBody::Reading | BufferedBody::Multipart(_)) => Err(()),
            Some(BufferedBody::Complete(bytes)) => Ok(Some(bytes)),
        }
    }

    pub(crate) fn buffered_multipart(
        &self,
    ) -> Result<Option<&crate::multipart::CachedMultipart>, ()> {
        match &self.buffered_body {
            None => Ok(None),
            Some(BufferedBody::Multipart(parsed)) => Ok(Some(parsed)),
            // An optional body probe may have already established actual EOF.
            Some(BufferedBody::Complete(bytes)) if bytes.is_empty() => Ok(None),
            Some(BufferedBody::Reading | BufferedBody::Complete(_)) => Err(()),
        }
    }

    pub(crate) fn begin_buffering_body(&mut self) -> Body {
        let body = self.take_body();
        self.buffered_body = Some(BufferedBody::Reading);
        body
    }

    pub(crate) fn complete_buffering_body(&mut self, bytes: Vec<u8>) {
        self.buffered_body = Some(BufferedBody::Complete(bytes));
    }

    pub(crate) fn complete_buffering_multipart(
        &mut self,
        parsed: crate::multipart::CachedMultipart,
    ) {
        self.buffered_body = Some(BufferedBody::Multipart(parsed));
    }

    /// Trailing fields validated by the transport, separate from the initial headers.
    /// Streamed bodies may need to be consumed before the fields become available.
    #[must_use]
    pub fn trailers(&self) -> Option<&Headers> {
        self.get_extension::<RequestTrailers>()?.get()
    }

    /// Retain access to trailers when moving the request body into an async task.
    #[must_use]
    pub fn trailer_handle(&self) -> Option<RequestTrailers> {
        self.get_extension::<RequestTrailers>().cloned()
    }

    /// Install a new trailer receiver and return its transport-owned publication slot.
    #[doc(hidden)]
    pub fn prepare_trailers(&mut self) -> Arc<OnceLock<Headers>> {
        let slot = Arc::new(OnceLock::new());
        self.insert_extension(RequestTrailers(Some(Arc::clone(&slot))));
        slot
    }

    /// Set the body.
    pub fn set_body(&mut self, body: Body) {
        self.buffered_body = None;
        self.body = body;
    }

    pub(crate) fn restrict_body_limit(&mut self, max: usize) {
        // Changing the transport's limit does not replace its content. Keep a
        // completed buffer; each extractor checks the new request limit again.
        self.body = match std::mem::replace(&mut self.body, Body::Empty) {
            Body::Stream {
                stream,
                content_length,
            } => Body::Stream {
                stream: Mutex::new(Box::pin(LimitedRequestBodyStream {
                    stream: Some(
                        stream
                            .into_inner()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()),
                    ),
                    received: 0,
                    max,
                })),
                content_length,
            },
            body => body,
        };
    }

    /// Set the query string.
    pub fn set_query(&mut self, query: Option<String>) {
        self.query = query;
    }

    /// Insert a typed extension value.
    pub fn insert_extension<T: Any + Send + Sync>(&mut self, value: T) {
        self.extensions.insert(TypeId::of::<T>(), Box::new(value));
    }

    /// Get a typed extension value.
    #[must_use]
    pub fn get_extension<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.extensions
            .get(&TypeId::of::<T>())
            .and_then(|boxed| boxed.downcast_ref::<T>())
    }

    /// Get a mutable typed extension value.
    pub fn get_extension_mut<T: Any + Send + Sync>(&mut self) -> Option<&mut T> {
        self.extensions
            .get_mut(&TypeId::of::<T>())
            .and_then(|boxed| boxed.downcast_mut::<T>())
    }

    /// Remove and return a typed extension value.
    pub fn take_extension<T: Any + Send + Sync>(&mut self) -> Option<T> {
        self.extensions
            .remove(&TypeId::of::<T>())
            .and_then(|boxed| boxed.downcast::<T>().ok())
            .map(|boxed| *boxed)
    }

    /// Access (and lazily create) the request-scoped background tasks container.
    pub fn background_tasks(&mut self) -> &BackgroundTasks {
        if !self
            .extensions
            .contains_key(&TypeId::of::<BackgroundTasks>())
        {
            self.insert_extension(BackgroundTasks::new());
        }
        self.get_extension::<BackgroundTasks>()
            .expect("BackgroundTasks extension should exist")
    }
}

/// Shared decoding boundary for transports and in-process test clients.
fn decode_target_path(path: &str) -> Result<String, std::string::FromUtf8Error> {
    if !path.contains('%') {
        return Ok(path.to_owned());
    }
    let hex = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    };
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (bytes.get(index + 1), bytes.get(index + 2))
            && let (Some(high), Some(low)) = (hex(*high), hex(*low))
        {
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded)
}

#[cfg(test)]
mod request_target_tests {
    use super::{HttpVersion, Method, Request};

    #[test]
    fn encoded_target_normalizes_path_and_preserves_original_query() {
        let target = "/assets/private%2Etxt?tag=a%2Fb&next=%2F";
        let request = Request::from_target(Method::Get, target).unwrap();
        assert_eq!(request.path(), "/assets/private.txt");
        assert_eq!(request.query(), Some("tag=a%2Fb&next=%2F"));
        assert_eq!(request.raw_target(), Some(target));
        assert_eq!(request.version(), HttpVersion::Http11);
    }

    #[test]
    fn encoded_path_delimiters_do_not_split_the_decoded_path_again() {
        let request = Request::from_target(Method::Get, "/a%3Fb%23c?query=%3F").unwrap();
        assert_eq!(request.path(), "/a?b#c");
        assert_eq!(request.query(), Some("query=%3F"));
    }

    #[test]
    fn target_decoding_is_single_pass_and_plus_is_literal() {
        let request = Request::from_target(Method::Get, "/%252e%252e/%253F/%2B+").unwrap();
        assert_eq!(request.path(), "/%2e%2e/%3F/++");
        assert_eq!(request.raw_target(), Some("/%252e%252e/%253F/%2B+"));
    }

    #[test]
    fn target_decoding_preserves_legacy_malformed_escapes_and_rejects_invalid_utf8() {
        for path in ["/%", "/%2", "/bad%GG", "/a+b"] {
            assert_eq!(
                Request::from_target(Method::Get, path).unwrap().path(),
                path
            );
        }
        for path in ["/%FF", "/%C0%AF", "/%E2%82"] {
            assert!(Request::from_target(Method::Get, path).is_err(), "{path}");
        }
        assert_eq!(
            Request::from_target(Method::Get, "/caf%C3%A9")
                .unwrap()
                .path(),
            "/café"
        );
    }

    #[test]
    fn target_distinguishes_empty_and_absent_query() {
        assert_eq!(
            Request::from_target(Method::Get, "/assets?")
                .unwrap()
                .query(),
            Some("")
        );
        assert_eq!(
            Request::from_target(Method::Get, "/assets")
                .unwrap()
                .query(),
            None
        );
    }

    #[test]
    fn decoded_path_constructors_do_not_decode_literal_percent_names() {
        let decoded = "/literal%2e%2e.txt";
        let request = Request::new(Method::Get, decoded);
        assert_eq!(request.path(), decoded);
        assert_eq!(request.raw_target(), None);
        let versioned = Request::with_version(Method::Get, decoded, HttpVersion::Http2);
        assert_eq!(versioned.path(), decoded);
        assert_eq!(versioned.version(), HttpVersion::Http2);
    }
}

#[cfg(test)]
mod authority_tests {
    use super::*;

    #[test]
    fn authorities_preserve_valid_host_kind_and_explicit_port() {
        for (input, host, port, uri_host) in [
            ("Example.COM", "example.com", None, "example.com"),
            (
                "api.example.com:8080",
                "api.example.com",
                Some(8080),
                "api.example.com",
            ),
            ("127.0.0.1:80", "127.0.0.1", Some(80), "127.0.0.1"),
            (
                "[2001:db8::1]:8080",
                "2001:db8::1",
                Some(8080),
                "[2001:db8::1]",
            ),
            ("[::1]", "::1", None, "[::1]"),
        ] {
            let authority = RequestAuthority::parse(input).expect("valid authority");
            assert_eq!(authority.host(), host, "{input}");
            assert_eq!(authority.port(), port, "{input}");
            assert_eq!(authority.host_for_uri(), uri_host, "{input}");
        }
    }

    #[test]
    fn authority_rejects_userinfo_malformed_hosts_and_supplied_ports() {
        for input in [
            "",
            "user@example.com",
            "good.example@evil.example",
            "example.com/path",
            "example.com\\evil",
            "example.com?x=1",
            "example.com#fragment",
            "bad host",
            "example.com\r\n",
            "example.com:",
            "example.com:bad",
            "example.com:0",
            "example.com:65536",
            "example.com:80:90",
            "[::1",
            "[::1]suffix",
            "[::1]:",
            "[::1]:bad",
            "[::1]:0",
            "[::1]:65536",
            "::1",
            "-bad.example",
        ] {
            assert!(
                RequestAuthority::parse(input).is_none(),
                "accepted {input:?}"
            );
        }
    }

    #[test]
    fn original_target_does_not_replace_decoded_routing_path_or_query() {
        let mut request = Request::new(Method::Get, "/a?part#fragment/end");
        request.set_query(Some("tag=a&tag=b".to_string()));
        request.set_raw_target("/a%3Fpart%23fragment%2Fend?tag=a&tag=b");
        assert_eq!(request.path(), "/a?part#fragment/end");
        assert_eq!(request.query(), Some("tag=a&tag=b"));
        assert_eq!(
            request.raw_target(),
            Some("/a%3Fpart%23fragment%2Fend?tag=a&tag=b")
        );
    }
}

#[cfg(test)]
mod background_task_tests {
    use super::BackgroundTasks;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    #[test]
    fn extracted_senders_cannot_keep_abandoned_or_finished_work_alive() {
        for discard in [true, false] {
            let tasks = BackgroundTasks::new();
            let sender = tasks.sender();
            let captured = tasks.sender();
            let value = Arc::new(());
            let weak = Arc::downgrade(&value);
            sender.add(move || drop((value, captured)));
            if discard {
                tasks.discard_all();
            } else {
                drop(tasks);
            }
            assert!(weak.upgrade().is_none());
            let value = Arc::new(());
            let weak = Arc::downgrade(&value);
            sender.add(move || drop(value));
            assert!(weak.upgrade().is_none());
        }
    }

    #[test]
    fn discard_isolates_every_destructor_and_never_polls_work() {
        struct QueuedTask {
            index: usize,
            panic_on_drop: bool,
            polls: Arc<AtomicUsize>,
            drops: Arc<Mutex<Vec<usize>>>,
        }

        impl Future for QueuedTask {
            type Output = ();

            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
                self.polls.fetch_add(1, Ordering::SeqCst);
                Poll::Ready(())
            }
        }

        impl Drop for QueuedTask {
            fn drop(&mut self) {
                self.drops.lock().unwrap().push(self.index);
                assert!(!self.panic_on_drop, "queued task destructor failed");
            }
        }

        let polls = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(Mutex::new(Vec::new()));
        let tasks = BackgroundTasks::new();
        for (index, panic_on_drop) in [false, true, true, false].into_iter().enumerate() {
            tasks.add_async(QueuedTask {
                index,
                panic_on_drop,
                polls: Arc::clone(&polls),
                drops: Arc::clone(&drops),
            });
        }

        tasks.discard_all();
        assert_eq!(polls.load(Ordering::SeqCst), 0);
        assert_eq!(*drops.lock().unwrap(), [0, 1, 2, 3]);
    }

    #[test]
    fn synchronous_task_panic_preserves_remaining_fifo_work() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let tasks = BackgroundTasks::new();
        let first_events = Arc::clone(&events);
        tasks.add(move || first_events.lock().unwrap().push("first"));
        let panic_events = Arc::clone(&events);
        tasks.add(move || {
            panic_events.lock().unwrap().push("panic");
            panic!("background task failed");
        });
        let last_events = Arc::clone(&events);
        tasks.add(move || last_events.lock().unwrap().push("last"));

        futures_executor::block_on(tasks.execute_all());
        assert_eq!(*events.lock().unwrap(), ["first", "panic", "last"]);
    }

    #[test]
    fn asynchronous_task_panic_after_pending_is_dropped_before_next_task() {
        struct PanickingFuture {
            polls: Arc<AtomicUsize>,
            dropped: Arc<AtomicBool>,
        }

        impl Future for PanickingFuture {
            type Output = ();

            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                if self.polls.fetch_add(1, Ordering::SeqCst) == 0 {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                panic!("asynchronous background task failed");
            }
        }

        impl Drop for PanickingFuture {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        let polls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let continued = Arc::new(AtomicBool::new(false));
        let tasks = BackgroundTasks::new();
        tasks.add_async(PanickingFuture {
            polls: Arc::clone(&polls),
            dropped: Arc::clone(&dropped),
        });
        let observed_dropped = Arc::clone(&dropped);
        let observed_continued = Arc::clone(&continued);
        tasks.add(move || {
            observed_continued.store(observed_dropped.load(Ordering::SeqCst), Ordering::SeqCst);
        });

        futures_executor::block_on(tasks.execute_all());
        assert_eq!(polls.load(Ordering::SeqCst), 2);
        assert!(dropped.load(Ordering::SeqCst));
        assert!(continued.load(Ordering::SeqCst));
    }

    #[test]
    fn task_destructor_panic_preserves_remaining_work() {
        struct PanickingDrop;

        impl Future for PanickingDrop {
            type Output = ();

            fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
                Poll::Ready(())
            }
        }

        impl Drop for PanickingDrop {
            fn drop(&mut self) {
                panic!("background task destructor failed");
            }
        }

        let continued = Arc::new(AtomicBool::new(false));
        let tasks = BackgroundTasks::new();
        tasks.add_async(PanickingDrop);
        let observed_continued = Arc::clone(&continued);
        tasks.add(move || observed_continued.store(true, Ordering::SeqCst));

        futures_executor::block_on(tasks.execute_all());
        assert!(continued.load(Ordering::SeqCst));
    }
}
