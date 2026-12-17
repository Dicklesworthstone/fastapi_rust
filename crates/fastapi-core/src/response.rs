//! HTTP response types.

use parking_lot::Mutex;
use serde::Serialize;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use asupersync::stream::{Stream, StreamExt};
#[cfg(test)]
use asupersync::types::PanicPayload;
use asupersync::types::{CancelKind, CancelReason, Outcome};

/// HTTP status code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StatusCode(u16);

impl StatusCode {
    // Informational
    /// 100 Continue
    pub const CONTINUE: Self = Self(100);
    /// 101 Switching Protocols
    pub const SWITCHING_PROTOCOLS: Self = Self(101);

    // Success
    /// 200 OK
    pub const OK: Self = Self(200);
    /// 201 Created
    pub const CREATED: Self = Self(201);
    /// 202 Accepted
    pub const ACCEPTED: Self = Self(202);
    /// 204 No Content
    pub const NO_CONTENT: Self = Self(204);
    /// 206 Partial Content
    pub const PARTIAL_CONTENT: Self = Self(206);

    // Redirection
    /// 301 Moved Permanently
    pub const MOVED_PERMANENTLY: Self = Self(301);
    /// 302 Found
    pub const FOUND: Self = Self(302);
    /// 303 See Other
    pub const SEE_OTHER: Self = Self(303);
    /// 304 Not Modified
    pub const NOT_MODIFIED: Self = Self(304);
    /// 307 Temporary Redirect
    pub const TEMPORARY_REDIRECT: Self = Self(307);
    /// 308 Permanent Redirect
    pub const PERMANENT_REDIRECT: Self = Self(308);

    // Client Error
    /// 400 Bad Request
    pub const BAD_REQUEST: Self = Self(400);
    /// 401 Unauthorized
    pub const UNAUTHORIZED: Self = Self(401);
    /// 403 Forbidden
    pub const FORBIDDEN: Self = Self(403);
    /// 404 Not Found
    pub const NOT_FOUND: Self = Self(404);
    /// 405 Method Not Allowed
    pub const METHOD_NOT_ALLOWED: Self = Self(405);
    /// 406 Not Acceptable
    pub const NOT_ACCEPTABLE: Self = Self(406);
    /// 408 Request Timeout
    pub const REQUEST_TIMEOUT: Self = Self(408);
    /// 412 Precondition Failed
    pub const PRECONDITION_FAILED: Self = Self(412);
    /// 413 Payload Too Large
    pub const PAYLOAD_TOO_LARGE: Self = Self(413);
    /// 414 URI Too Long
    pub const URI_TOO_LONG: Self = Self(414);
    /// 415 Unsupported Media Type
    pub const UNSUPPORTED_MEDIA_TYPE: Self = Self(415);
    /// 416 Range Not Satisfiable
    pub const RANGE_NOT_SATISFIABLE: Self = Self(416);
    /// 417 Expectation Failed
    pub const EXPECTATION_FAILED: Self = Self(417);
    /// 422 Unprocessable Entity
    pub const UNPROCESSABLE_ENTITY: Self = Self(422);
    /// 428 Precondition Required
    pub const PRECONDITION_REQUIRED: Self = Self(428);
    /// 429 Too Many Requests
    pub const TOO_MANY_REQUESTS: Self = Self(429);
    /// 431 Request Header Fields Too Large
    pub const REQUEST_HEADER_FIELDS_TOO_LARGE: Self = Self(431);
    /// 499 Client Closed Request
    pub const CLIENT_CLOSED_REQUEST: Self = Self(499);

    // Server Error
    /// 500 Internal Server Error
    pub const INTERNAL_SERVER_ERROR: Self = Self(500);
    /// 501 Not Implemented
    pub const NOT_IMPLEMENTED: Self = Self(501);
    /// 503 Service Unavailable
    pub const SERVICE_UNAVAILABLE: Self = Self(503);
    /// 504 Gateway Timeout
    pub const GATEWAY_TIMEOUT: Self = Self(504);

    /// Create a status code from a u16.
    #[must_use]
    pub const fn from_u16(code: u16) -> Self {
        Self(code)
    }

    /// Get the numeric value.
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        self.0
    }

    /// Check if status code allows a body.
    #[must_use]
    pub const fn allows_body(self) -> bool {
        !matches!(self.0, 100..=199 | 204 | 205 | 304)
    }

    /// Get the canonical reason phrase.
    #[must_use]
    pub const fn canonical_reason(self) -> &'static str {
        match self.0 {
            100 => "Continue",
            101 => "Switching Protocols",
            200 => "OK",
            201 => "Created",
            202 => "Accepted",
            204 => "No Content",
            206 => "Partial Content",
            301 => "Moved Permanently",
            302 => "Found",
            303 => "See Other",
            304 => "Not Modified",
            307 => "Temporary Redirect",
            308 => "Permanent Redirect",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            406 => "Not Acceptable",
            408 => "Request Timeout",
            412 => "Precondition Failed",
            413 => "Payload Too Large",
            414 => "URI Too Long",
            415 => "Unsupported Media Type",
            416 => "Range Not Satisfiable",
            417 => "Expectation Failed",
            422 => "Unprocessable Entity",
            428 => "Precondition Required",
            429 => "Too Many Requests",
            431 => "Request Header Fields Too Large",
            499 => "Client Closed Request",
            500 => "Internal Server Error",
            501 => "Not Implemented",
            503 => "Service Unavailable",
            504 => "Gateway Timeout",
            _ => "Unknown",
        }
    }
}

/// A failure while producing a response body.
///
/// An error terminates the response without a successful protocol terminator.
/// Once headers have been sent, the transport must close or reset the stream;
/// it cannot replace the response with an HTTP error page.
#[derive(Debug)]
pub enum StreamError {
    /// An I/O failure, including unexpected EOF in a file representation.
    Io(io::Error),
    /// The request or response stream was cancelled.
    Cancelled,
    /// The configured response buffer budget cannot accommodate a chunk.
    BufferFull,
}

impl StreamError {
    /// Convert a source failure into the transport's I/O error.
    #[must_use]
    pub fn into_io_error(self) -> io::Error {
        match self {
            Self::Io(error) => error,
            Self::Cancelled => io::Error::new(io::ErrorKind::Interrupted, "stream cancelled"),
            Self::BufferFull => io::Error::other("stream buffer full"),
        }
    }
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "streaming I/O error: {error}"),
            Self::Cancelled => f.write_str("stream cancelled"),
            Self::BufferFull => f.write_str("stream buffer full"),
        }
    }
}

impl std::error::Error for StreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Cancelled | Self::BufferFull => None,
        }
    }
}

impl From<io::Error> for StreamError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A streamed response body with explicit source failures.
pub type BodyStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, StreamError>> + Send>>;

/// Poll for the next nonempty response chunk without monopolizing the executor.
///
/// An empty producer chunk carries no response bytes and is not an end marker.
/// After a bounded run of empty chunks, schedule another poll and yield so that
/// cancellation, deadlines, and other requests can make progress. All response
/// owners use this helper, including HTTP/1, HTTP/2, and the in-process client.
#[doc(hidden)]
pub fn poll_body_chunk(
    stream: &mut BodyStream,
    cx: &mut Context<'_>,
) -> Poll<Option<Result<Vec<u8>, StreamError>>> {
    const MAX_EMPTY_CHUNKS_PER_POLL: usize = 32;

    for _ in 0..MAX_EMPTY_CHUNKS_PER_POLL {
        match stream.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) if chunk.is_empty() => {}
            result => return result,
        }
    }

    cx.waker().wake_by_ref();
    Poll::Pending
}

/// Enforce an advertised representation length before a transport can mark the
/// response complete. In particular, reaching the declared length is not EOF:
/// the producer may still report an error or try to send additional bytes.
struct ContentLengthStream {
    inner: Option<BodyStream>,
    remaining: u64,
    initial_error: Option<io::Error>,
}

impl ContentLengthStream {
    fn new(inner: BodyStream, length: io::Result<u64>) -> Self {
        let (remaining, initial_error) = match length {
            Ok(length) => (length, None),
            Err(error) => (0, Some(error)),
        };
        Self {
            inner: Some(inner),
            remaining,
            initial_error,
        }
    }

    fn fail(&mut self, error: StreamError) -> Poll<Option<Result<Vec<u8>, StreamError>>> {
        drop(self.inner.take());
        Poll::Ready(Some(Err(error)))
    }
}

impl Stream for ContentLengthStream {
    type Item = Result<Vec<u8>, StreamError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(error) = this.initial_error.take() {
            return this.fail(error.into());
        }
        let Some(inner) = this.inner.as_mut() else {
            return Poll::Ready(None);
        };
        match poll_body_chunk(inner, cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(chunk))) => {
                if chunk.len() as u64 > this.remaining {
                    return this.fail(
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "response stream exceeded its advertised content-length",
                        )
                        .into(),
                    );
                }
                this.remaining -= chunk.len() as u64;
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(error))) => this.fail(error),
            Poll::Ready(None) => {
                if this.remaining != 0 {
                    return this.fail(
                        io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "response stream ended before its advertised content-length",
                        )
                        .into(),
                    );
                }
                drop(this.inner.take());
                Poll::Ready(None)
            }
        }
    }
}

/// Accept repeated lengths only when every decimal value agrees. Do not pass
/// malformed, conflicting, or overflowing lengths to a protocol encoder.
pub(crate) fn response_content_length(headers: &[(String, Vec<u8>)]) -> io::Result<Option<u64>> {
    let mut length = None;
    for (_, value) in headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
    {
        for mut part in value.split(|&byte| byte == b',') {
            while matches!(part.first(), Some(b' ' | b'\t')) {
                part = &part[1..];
            }
            while matches!(part.last(), Some(b' ' | b'\t')) {
                part = &part[..part.len() - 1];
            }
            let parsed = (!part.is_empty())
                .then(|| {
                    part.iter().try_fold(0u64, |total, &byte| {
                        if byte.is_ascii_digit() {
                            total.checked_mul(10)?.checked_add(u64::from(byte - b'0'))
                        } else {
                            None
                        }
                    })
                })
                .flatten()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid response content-length",
                    )
                })?;
            if length.is_some_and(|previous| previous != parsed) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "conflicting response content-length values",
                ));
            }
            length = Some(parsed);
        }
    }
    Ok(length)
}

/// Preserve source integrity when compression replaces its wire length.
#[cfg(feature = "compression")]
pub(crate) fn enforce_stream_content_length(stream: BodyStream, length: u64) -> BodyStream {
    Box::pin(ContentLengthStream::new(stream, Ok(length)))
}

/// Response body.
pub enum ResponseBody {
    /// Empty body.
    Empty,
    /// Bytes body.
    Bytes(Vec<u8>),
    /// Streaming body.
    Stream(BodyStream),
}

impl ResponseBody {
    /// Create a response body from an infallible stream of byte chunks.
    #[must_use]
    pub fn stream<S>(stream: S) -> Self
    where
        S: Stream<Item = Vec<u8>> + Send + 'static,
    {
        Self::try_stream(stream.map(Ok::<_, StreamError>))
    }

    /// Create a response body whose producer can fail.
    ///
    /// Transports propagate an error without writing a successful end marker.
    /// Dependency cleanup still runs; success-dependent background work does not.
    #[must_use]
    pub fn try_stream<S, E>(stream: S) -> Self
    where
        S: Stream<Item = Result<Vec<u8>, E>> + Send + 'static,
        E: Into<StreamError> + 'static,
    {
        Self::Stream(Box::pin(stream.map(|chunk| chunk.map_err(Into::into))))
    }

    /// Check if body is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty) || matches!(self, Self::Bytes(b) if b.is_empty())
    }

    /// Get body length.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Bytes(b) => b.len(),
            Self::Stream(_) => 0,
        }
    }
}

impl fmt::Debug for ResponseBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.debug_tuple("Empty").finish(),
            Self::Bytes(bytes) => f.debug_tuple("Bytes").field(bytes).finish(),
            Self::Stream(_) => f.debug_tuple("Stream").finish(),
        }
    }
}

/// Default file response chunk size (64 KiB).
pub const DEFAULT_CHUNK_SIZE: usize = 64 * 1024;

/// Default upper bound on a file response chunk (4 MiB).
pub const DEFAULT_MAX_BUFFER_SIZE: usize = 4 * 1024 * 1024;

/// Configuration shared by file responses and HTTP streaming helpers.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    chunk_size: usize,
    max_buffer_size: usize,
    checkpoint_enabled: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            chunk_size: DEFAULT_CHUNK_SIZE,
            max_buffer_size: DEFAULT_MAX_BUFFER_SIZE,
            checkpoint_enabled: true,
        }
    }
}

impl StreamConfig {
    /// Create the default configuration.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the preferred chunk size, with a minimum preference of 1 KiB.
    ///
    /// The actual chunk is also bounded by the maximum buffer size and the
    /// remaining representation length.
    #[must_use]
    pub fn with_chunk_size(mut self, size: usize) -> Self {
        self.chunk_size = size.max(1024);
        self
    }

    /// Set the maximum size of each buffered file chunk.
    ///
    /// Zero is invalid and is rejected when constructing a file stream.
    #[must_use]
    pub fn with_max_buffer_size(mut self, size: usize) -> Self {
        self.max_buffer_size = size;
        self
    }

    /// Enable cooperative yielding between successive chunks.
    #[must_use]
    pub fn with_checkpoint(mut self, enabled: bool) -> Self {
        self.checkpoint_enabled = enabled;
        self
    }

    /// Return the preferred chunk size.
    #[must_use]
    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    /// Return the maximum per-chunk buffer size.
    #[must_use]
    pub fn max_buffer_size(&self) -> usize {
        self.max_buffer_size
    }

    /// Return whether cooperative yielding is enabled.
    #[must_use]
    pub fn checkpoint_enabled(&self) -> bool {
        self.checkpoint_enabled
    }
}

/// A bounded, fallible file response stream.
///
/// The representation length comes from the opened handle. Reads stop at that
/// length, and premature EOF is an error rather than successful completion.
/// Each read uses an explicit file offset. On Unix and Windows, concurrent
/// responses built from cloned handles do not depend on a shared file cursor.
/// Reads use the asupersync blocking pool when available and run synchronously
/// outside the runtime or in a runtime configured without a pool.
///
/// This stream owns its file and at most one output chunk. It does not start
/// another read until the consumer polls again, preserving backpressure.
pub struct FileStream {
    file: Option<Arc<std::fs::File>>,
    file_size: u64,
    modified: Option<std::time::SystemTime>,
    remaining: u64,
    offset: u64,
    pending_read: Option<PendingFileRead>,
    cx: Option<asupersync::Cx>,
    cancellation: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    config: StreamConfig,
    state: FileStreamState,
    yield_before_read: bool,
}

type PendingFileRead = Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileStreamState {
    Ready,
    Streaming,
    Complete,
    Failed,
}

pub(crate) fn open_response_file(path: &std::path::Path) -> io::Result<std::fs::File> {
    // Reject known special files before open: opening a FIFO for reading can
    // otherwise block before the handle-level regular-file check is reached.
    // from_file still validates the opened handle and supplies its actual size.
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file response requires a regular file",
        ));
    }
    std::fs::File::open(path)
}

impl FileStream {
    /// Open a regular file and stream it with request cancellation tracking.
    ///
    /// Opening and metadata inspection are synchronous; body reads are polled
    /// through asupersync. No file contents are read by this constructor.
    ///
    /// # Errors
    ///
    /// Returns an error for an inaccessible/non-regular file or zero buffer budget.
    pub fn open(
        path: impl AsRef<std::path::Path>,
        cx: asupersync::Cx,
        config: StreamConfig,
    ) -> io::Result<Self> {
        Ok(Self::from_file(open_response_file(path.as_ref())?, config)?.with_context(cx))
    }

    /// Stream an already opened regular file, retaining the same handle.
    ///
    /// Reads start at byte zero or the selected range, regardless of the
    /// initial cursor position.
    ///
    /// # Errors
    ///
    /// Returns an error if metadata cannot be read, the file is not regular,
    /// or the configured buffer budget is zero.
    pub fn from_file(file: std::fs::File, config: StreamConfig) -> io::Result<Self> {
        if config.max_buffer_size == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file stream buffer budget must be greater than zero",
            ));
        }
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file response requires a regular file",
            ));
        }
        let file_size = metadata.len();
        Ok(Self {
            file: Some(Arc::new(file)),
            file_size,
            modified: metadata.modified().ok(),
            remaining: file_size,
            offset: 0,
            pending_read: None,
            cx: None,
            cancellation: None,
            config,
            state: FileStreamState::Ready,
            yield_before_read: false,
        })
    }

    /// Attach explicit request cancellation tracking.
    #[must_use]
    pub fn with_context(mut self, cx: asupersync::Cx) -> Self {
        self.cancellation = None;
        self.cx = Some(cx);
        self
    }

    /// Open a file and select a nonempty byte interval.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid file or an interval outside its contents.
    pub fn open_range(
        path: impl AsRef<std::path::Path>,
        start: u64,
        length: u64,
        cx: asupersync::Cx,
        config: StreamConfig,
    ) -> io::Result<Self> {
        let mut stream = Self::open(path, cx, config)?;
        stream.select_range(start, length)?;
        Ok(stream)
    }

    /// Select an interval before the stream is first polled.
    ///
    /// Length is clamped against the opened file without addition overflow.
    ///
    /// # Errors
    ///
    /// Rejects an empty/out-of-bounds interval or a stream already being consumed.
    pub fn select_range(&mut self, start: u64, length: u64) -> io::Result<()> {
        if self.state != FileStreamState::Ready || length == 0 || start >= self.file_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file range is empty, outside the file, or selected after streaming began",
            ));
        }
        self.offset = start;
        self.remaining = length.min(self.file_size - start);
        Ok(())
    }

    /// Size captured from metadata on the opened file.
    #[must_use]
    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    pub(crate) fn modified(&self) -> Option<std::time::SystemTime> {
        self.modified
    }

    /// Bytes still owed by the selected representation.
    #[must_use]
    pub fn remaining(&self) -> u64 {
        self.remaining
    }

    /// Whether the selected representation has completed successfully.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.state == FileStreamState::Complete
    }

    fn poll_cancelled(&mut self, task: &mut Context<'_>) -> bool {
        let Some(context) = &self.cx else {
            return false;
        };
        if context.is_cancel_requested() {
            return true;
        }
        if self.cancellation.is_none() {
            let context = context.clone();
            self.cancellation = Some(Box::pin(async move { context.cancelled().await }));
        }
        self.cancellation
            .as_mut()
            .unwrap()
            .as_mut()
            .poll(task)
            .is_ready()
    }

    fn finish(&mut self, state: FileStreamState) {
        self.state = state;
        // Remove every resource before a user waker destructor can unwind.
        // Locals still release the read and file if waiter retirement panics.
        let read = self.pending_read.take();
        let file = self.file.take();
        let cancellation = self.cancellation.take();
        drop(cancellation);
        drop(read);
        drop(file);
    }

    fn fail(&mut self, error: StreamError) -> Poll<Option<Result<Vec<u8>, StreamError>>> {
        self.finish(FileStreamState::Failed);
        Poll::Ready(Some(Err(error)))
    }
}

/// Read at an absolute position even when another download owns a cloned handle.
fn read_file_chunk(file: &std::fs::File, mut buffer: Vec<u8>, offset: u64) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    let count = std::os::unix::fs::FileExt::read_at(file, &mut buffer, offset)?;
    #[cfg(windows)]
    let count = std::os::windows::fs::FileExt::seek_read(file, &mut buffer, offset)?;
    // Preserve ordinary regular-file streaming on other targets without a
    // positioned read API. As before, these targets need an independent handle.
    #[cfg(not(any(unix, windows)))]
    let count = {
        use std::io::{Read, Seek};
        let mut reader = file;
        reader.seek(io::SeekFrom::Start(offset))?;
        reader.read(&mut buffer)?
    };
    buffer.truncate(count);
    Ok(buffer)
}

impl Stream for FileStream {
    type Item = Result<Vec<u8>, StreamError>;

    fn poll_next(self: Pin<&mut Self>, ctx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if matches!(
            this.state,
            FileStreamState::Complete | FileStreamState::Failed
        ) {
            return Poll::Ready(None);
        }
        if this.poll_cancelled(ctx) {
            return this.fail(StreamError::Cancelled);
        }
        this.state = FileStreamState::Streaming;
        if this.remaining == 0 {
            this.finish(FileStreamState::Complete);
            return Poll::Ready(None);
        }
        if std::mem::take(&mut this.yield_before_read) {
            ctx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let result = if let Some(read) = &mut this.pending_read {
            read.as_mut().poll(ctx)
        } else {
            // Match the runtime file adapter's per-syscall ceiling as well as
            // the caller's chunk budget, even for very large configured chunks.
            let to_read = this
                .config
                .chunk_size
                .min(this.config.max_buffer_size)
                .min(128 * 1024);
            let to_read = (to_read as u64).min(this.remaining) as usize;
            let mut buffer = Vec::new();
            if buffer.try_reserve_exact(to_read).is_err() {
                return this.fail(StreamError::BufferFull);
            }
            buffer.resize(to_read, 0);
            let file = this.file.as_ref().expect("unfinished stream owns its file");
            if asupersync::Cx::current().is_none() {
                Poll::Ready(read_file_chunk(file, buffer, this.offset))
            } else {
                let file = Arc::clone(file);
                let offset = this.offset;
                let future = asupersync::runtime::spawn_blocking_io(move || {
                    read_file_chunk(&file, buffer, offset)
                });
                let read = this.pending_read.insert(Box::pin(future));
                read.as_mut().poll(ctx)
            }
        };
        // A completed or pending read must not hide cancellation of the
        // explicitly bound request, even when polled under another context.
        if this
            .cx
            .as_ref()
            .is_some_and(asupersync::Cx::is_cancel_requested)
        {
            return this.fail(StreamError::Cancelled);
        }
        let result = std::task::ready!(result);
        this.pending_read = None;
        match result {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                ctx.waker().wake_by_ref();
                Poll::Pending
            }
            Err(error) => this.fail(error.into()),
            Ok(bytes) if bytes.is_empty() => this.fail(
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "file ended before its advertised response length",
                )
                .into(),
            ),
            Ok(bytes) => {
                this.offset += bytes.len() as u64;
                this.remaining -= bytes.len() as u64;
                this.yield_before_read = this.config.checkpoint_enabled;
                Poll::Ready(Some(Ok(bytes)))
            }
        }
    }
}

/// Emits framing and file data separately so even large ranges use the same bounded
/// reads, opened handle, cancellation, and early-EOF handling as a single range.
pub(crate) struct MultipartFileStream {
    file: FileStream,
    ranges: crate::range::MultipartRanges,
}

impl MultipartFileStream {
    pub(crate) fn new(mut file: FileStream, ranges: crate::range::MultipartRanges) -> Self {
        // No interval is active until the first part header is requested.
        file.remaining = 0;
        Self { file, ranges }
    }
}

impl Stream for MultipartFileStream {
    type Item = Result<Vec<u8>, StreamError>;

    fn poll_next(self: Pin<&mut Self>, ctx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.file.state == FileStreamState::Failed || this.ranges.closing.is_none() {
            return Poll::Ready(None);
        }
        if this.file.remaining > 0 {
            return Pin::new(&mut this.file).poll_next(ctx);
        }
        if this
            .file
            .cx
            .as_ref()
            .is_some_and(asupersync::Cx::is_cancel_requested)
        {
            return this.file.fail(StreamError::Cancelled);
        }
        if let Some((range, header)) = this.ranges.parts.next() {
            this.file.offset = range.start;
            this.file.remaining = range.len();
            return Poll::Ready(Some(Ok(header)));
        }
        this.file.file = None;
        Poll::Ready(this.ranges.closing.take().map(Ok))
    }
}

// ============================================================================
// Header Validation (CRLF Injection Prevention)
// ============================================================================

/// Check if a header name contains only valid HTTP token characters.
///
/// Valid token characters per RFC 7230:
/// `!#$%&'*+-.0-9A-Z^_`a-z|~`
fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            matches!(b,
                b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' |
                b'0'..=b'9' | b'A'..=b'Z' | b'^' | b'_' | b'`' | b'a'..=b'z' | b'|' | b'~'
            )
        })
}

/// Sanitize a header value to prevent CRLF injection attacks.
///
/// Removes CR (\r) and LF (\n) characters which could be used to inject
/// additional headers. Also removes null bytes.
fn sanitize_header_value(value: Vec<u8>) -> Vec<u8> {
    value
        .into_iter()
        .filter(|&b| b != b'\r' && b != b'\n' && b != 0)
        .collect()
}

// ============================================================================
// Set-Cookie Builder
// ============================================================================

/// SameSite cookie attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    /// Strict SameSite policy.
    Strict,
    /// Lax SameSite policy.
    Lax,
    /// None SameSite policy.
    None,
}

impl SameSite {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "Strict",
            Self::Lax => "Lax",
            Self::None => "None",
        }
    }
}

/// Response cookie builder (serialized into a `Set-Cookie` header).
#[derive(Debug, Clone)]
pub struct SetCookie {
    name: String,
    value: String,
    path: Option<String>,
    domain: Option<String>,
    max_age: Option<i64>,
    http_only: bool,
    secure: bool,
    same_site: Option<SameSite>,
}

impl SetCookie {
    /// Create a new cookie with `name=value`.
    #[must_use]
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            path: Some("/".to_string()),
            domain: None,
            max_age: None,
            http_only: false,
            secure: false,
            same_site: None,
        }
    }

    /// Set the cookie path.
    #[must_use]
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Set the cookie domain.
    #[must_use]
    pub fn domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = Some(domain.into());
        self
    }

    /// Set Max-Age (in seconds). Use `0` to delete the cookie.
    #[must_use]
    pub fn max_age(mut self, seconds: i64) -> Self {
        self.max_age = Some(seconds);
        self
    }

    /// Set HttpOnly flag.
    #[must_use]
    pub fn http_only(mut self, on: bool) -> Self {
        self.http_only = on;
        self
    }

    /// Set Secure flag.
    #[must_use]
    pub fn secure(mut self, on: bool) -> Self {
        self.secure = on;
        self
    }

    /// Set SameSite attribute.
    #[must_use]
    pub fn same_site(mut self, same_site: SameSite) -> Self {
        self.same_site = Some(same_site);
        self
    }

    /// Serialize into a `Set-Cookie` header value.
    #[must_use]
    pub fn to_header_value(&self) -> String {
        // RFC6265-compatible formatting.
        //
        // Note: cookie name and value must use restricted character sets. We validate and
        // omit invalid optional attributes rather than producing broken Set-Cookie headers.
        fn is_valid_cookie_name(name: &str) -> bool {
            // cookie-name is an HTTP token in RFC6265. Reuse our token validator.
            is_valid_header_name(name)
        }

        fn is_valid_cookie_value(value: &str) -> bool {
            // cookie-value = *cookie-octet
            // cookie-octet = %x21 / %x23-2B / %x2D-3A / %x3C-5B / %x5D-7E
            value.is_empty()
                || value.bytes().all(|b| {
                    matches!(
                        b,
                        0x21
                            | 0x23..=0x2B
                            | 0x2D..=0x3A
                            | 0x3C..=0x5B
                            | 0x5D..=0x7E
                    )
                })
        }

        fn is_valid_attr_value(value: &str) -> bool {
            // Keep this conservative: allow visible ASCII excluding ';' and ','.
            value
                .bytes()
                .all(|b| (0x21..=0x7E).contains(&b) && b != b';' && b != b',')
        }

        if !is_valid_cookie_name(&self.name) || !is_valid_cookie_value(&self.value) {
            // An invalid cookie name/value generates a broken header; return empty so
            // callers can choose to drop the header.
            return String::new();
        }

        let mut out = String::new();
        out.push_str(&self.name);
        out.push('=');
        out.push_str(&self.value);

        if let Some(ref path) = self.path
            && is_valid_attr_value(path)
        {
            out.push_str("; Path=");
            out.push_str(path);
        }
        if let Some(ref domain) = self.domain
            && is_valid_attr_value(domain)
        {
            out.push_str("; Domain=");
            out.push_str(domain);
        }
        if let Some(max_age) = self.max_age {
            out.push_str("; Max-Age=");
            out.push_str(&max_age.to_string());
        }
        if let Some(same_site) = self.same_site {
            out.push_str("; SameSite=");
            out.push_str(same_site.as_str());
        }
        if self.http_only {
            out.push_str("; HttpOnly");
        }
        if self.secure {
            out.push_str("; Secure");
        }

        out
    }
}

/// Request-scoped response metadata shared by dependencies and a typed handler.
///
/// Extract this handle as a handler argument, or use [`crate::RequestContext::response`]
/// inside a dependency. Every clone for the same request shares its staged status,
/// headers, and cookies. Separate requests have independent metadata.
///
/// Successful value responses (`Json`, [`ValidatedResponse`], strings, [`Text`],
/// [`Html`], [`Binary`], [`NoContent`], and `()`) apply the metadata once, before
/// response middleware runs. An injected status overrides the route's declared
/// default and the value's default. Header operations run in their original order;
/// later `set_header` calls replace earlier values, while `append_header` and
/// `set_cookie` preserve multiple values.
///
/// Explicit [`Response`], [`Redirect`], and [`FileResponse`] values retain their
/// own metadata. Extraction failures, handler `Err` values, and failed response
/// validation or serialization do not inherit the staged metadata. Custom
/// responders opt in by delegating their context-aware conversion to a value
/// responder. Runtime status changes do not change the route's OpenAPI schema;
/// document additional response statuses explicitly.
///
/// Mutations must happen before successful value conversion. Once converted,
/// later mutations have no effect, including from background tasks or cleanup.
/// No response body is stored here, and streaming responses remain explicit.
///
/// # Example
///
/// ```
/// use fastapi_core::{Json, ResponseContext, SetCookie, StatusCode};
///
/// async fn create_session(response: ResponseContext) -> Json<&'static str> {
///     response.set_status(StatusCode::CREATED);
///     response.set_header("x-session", b"refreshed".to_vec());
///     response.set_cookie(SetCookie::new("session", "token").http_only(true));
///     Json("created")
/// }
/// ```
#[derive(Debug, Clone, Default)]
pub struct ResponseContext {
    inner: Arc<ResponseContextInner>,
}

#[derive(Debug, Default)]
struct ResponseContextInner {
    committed: AtomicBool,
    metadata: OnceLock<Mutex<ResponseMetadata>>,
}

#[derive(Debug, Default)]
struct ResponseMetadata {
    status: Option<StatusCode>,
    headers: Vec<ResponseHeaderMutation>,
}

#[derive(Debug)]
enum ResponseHeaderMutation {
    Set(String, Vec<u8>),
    Append(String, Vec<u8>),
    Remove(String),
}

impl ResponseContext {
    /// Set the status for a successful typed response. The last call wins.
    pub fn set_status(&self, status: StatusCode) {
        self.update(|metadata| metadata.status = Some(status));
    }

    /// Return the staged status, or `None` before it is set or after conversion.
    #[must_use]
    pub fn status(&self) -> Option<StatusCode> {
        self.inner
            .metadata
            .get()
            .and_then(|metadata| metadata.lock().status)
    }

    /// Replace all matching headers, including the value responder's defaults.
    ///
    /// Names are matched case-insensitively. Invalid names are ignored and CR/LF
    /// bytes are removed from values, just as with [`Response::header`].
    pub fn set_header(&self, name: impl Into<String>, value: impl Into<Vec<u8>>) {
        let name = name.into();
        if !is_valid_header_name(&name) {
            return;
        }
        let value = sanitize_header_value(value.into());
        self.update(|metadata| {
            metadata
                .headers
                .push(ResponseHeaderMutation::Set(name, value));
        });
    }

    /// Append another value without replacing matching headers.
    ///
    /// Header validation and sanitization match [`Response::header`].
    pub fn append_header(&self, name: impl Into<String>, value: impl Into<Vec<u8>>) {
        let name = name.into();
        if !is_valid_header_name(&name) {
            return;
        }
        let value = sanitize_header_value(value.into());
        self.update(|metadata| {
            metadata
                .headers
                .push(ResponseHeaderMutation::Append(name, value));
        });
    }

    /// Remove matching headers, including headers supplied by the value responder.
    pub fn remove_header(&self, name: impl Into<String>) {
        let name = name.into();
        if is_valid_header_name(&name) {
            self.update(|metadata| metadata.headers.push(ResponseHeaderMutation::Remove(name)));
        }
    }

    /// Append a `Set-Cookie` header without replacing other cookies.
    pub fn set_cookie(&self, cookie: SetCookie) {
        let value = cookie.to_header_value();
        if !value.is_empty() {
            self.append_header("set-cookie", value.into_bytes());
        }
    }

    /// Expire a cookie using an empty value and `Max-Age=0`.
    ///
    /// To specify a path or domain, use [`Self::set_cookie`] with a configured
    /// [`SetCookie`] whose `max_age` is zero.
    pub fn delete_cookie(&self, name: &str) {
        self.set_cookie(SetCookie::new(name, "").max_age(0));
    }

    fn update(&self, update: impl FnOnce(&mut ResponseMetadata)) {
        if self.inner.committed.load(Ordering::Acquire) {
            return;
        }
        let mut metadata = self.inner.metadata.get_or_init(Mutex::default).lock();
        // A conversion can commit between the first check and initialization.
        // Recheck under the lock; conversion takes this same lock before draining.
        if !self.inner.committed.load(Ordering::Acquire) {
            update(&mut metadata);
        }
    }

    fn take_metadata(&self) -> Option<ResponseMetadata> {
        if self.inner.committed.swap(true, Ordering::AcqRel) {
            return None;
        }
        self.inner
            .metadata
            .get()
            .map(|metadata| std::mem::take(&mut *metadata.lock()))
    }
}

/// HTTP response.
#[derive(Debug)]
pub struct Response {
    status: StatusCode,
    headers: Vec<(String, Vec<u8>)>,
    body: ResponseBody,
}

impl Response {
    /// Create a response with the given status.
    #[must_use]
    pub fn with_status(status: StatusCode) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: ResponseBody::Empty,
        }
    }

    /// Create a 200 OK response.
    #[must_use]
    pub fn ok() -> Self {
        Self::with_status(StatusCode::OK)
    }

    /// Create a 201 Created response.
    #[must_use]
    pub fn created() -> Self {
        Self::with_status(StatusCode::CREATED)
    }

    /// Create a 204 No Content response.
    #[must_use]
    pub fn no_content() -> Self {
        Self::with_status(StatusCode::NO_CONTENT)
    }

    /// Create a 500 Internal Server Error response.
    #[must_use]
    pub fn internal_error() -> Self {
        Self::with_status(StatusCode::INTERNAL_SERVER_ERROR)
    }

    /// Create a 206 Partial Content response.
    ///
    /// Used for range requests. You should also set the `Content-Range` header.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use fastapi_core::{Response, ResponseBody};
    ///
    /// let response = Response::partial_content()
    ///     .header("Content-Range", b"bytes 0-499/1000".to_vec())
    ///     .header("Accept-Ranges", b"bytes".to_vec())
    ///     .body(ResponseBody::Bytes(partial_data));
    /// ```
    #[must_use]
    pub fn partial_content() -> Self {
        Self::with_status(StatusCode::PARTIAL_CONTENT)
    }

    /// Create a 416 Range Not Satisfiable response.
    ///
    /// Used when a Range header specifies a range that cannot be satisfied.
    /// You should also set the `Content-Range` header with the resource size.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use fastapi_core::Response;
    ///
    /// let response = Response::range_not_satisfiable()
    ///     .header("Content-Range", b"bytes */1000".to_vec());
    /// ```
    #[must_use]
    pub fn range_not_satisfiable() -> Self {
        Self::with_status(StatusCode::RANGE_NOT_SATISFIABLE)
    }

    /// Create a 304 Not Modified response.
    ///
    /// Used for conditional requests where the resource has not changed.
    /// The response body is empty per HTTP spec.
    #[must_use]
    pub fn not_modified() -> Self {
        Self::with_status(StatusCode::NOT_MODIFIED)
    }

    /// Create a 412 Precondition Failed response.
    ///
    /// Used when a conditional request's precondition (e.g., `If-Match`) fails.
    #[must_use]
    pub fn precondition_failed() -> Self {
        Self::with_status(StatusCode::PRECONDITION_FAILED)
    }

    /// Set the ETag header on this response.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let response = Response::ok()
    ///     .with_etag("\"abc123\"")
    ///     .body(b"content".to_vec());
    /// ```
    #[must_use]
    pub fn with_etag(self, etag: impl Into<String>) -> Self {
        self.header("ETag", etag.into().into_bytes())
    }

    /// Set a weak ETag header on this response.
    ///
    /// Automatically prefixes with `W/` if not already present.
    #[must_use]
    pub fn with_weak_etag(self, etag: impl Into<String>) -> Self {
        let etag = etag.into();
        let value = if etag.starts_with("W/") {
            etag
        } else {
            format!("W/{}", etag)
        };
        self.header("ETag", value.into_bytes())
    }

    /// Add a header.
    ///
    /// # Security
    ///
    /// Header names are validated to contain only valid token characters.
    /// Header values are sanitized to prevent CRLF injection attacks.
    /// Invalid characters in names will cause the header to be silently dropped.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<Vec<u8>>) -> Self {
        let name = name.into();
        let value = value.into();

        // Validate header name (must be valid HTTP token)
        if !is_valid_header_name(&name) {
            // Silently drop invalid headers to prevent injection
            return self;
        }

        // Sanitize header value (remove CRLF to prevent injection)
        let sanitized_value = sanitize_header_value(value);

        self.headers.push((name, sanitized_value));
        self
    }

    /// Remove all headers matching `name` (case-insensitive).
    ///
    /// This is useful for middleware that needs to suppress or replace headers
    /// produced by handlers or other middleware.
    #[must_use]
    pub fn remove_header(mut self, name: &str) -> Self {
        self.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self
    }

    /// Set the body.
    #[must_use]
    pub fn body(mut self, body: ResponseBody) -> Self {
        self.body = body;
        self
    }

    /// Set a UTF-8 plain-text body and its media type.
    ///
    /// ```
    /// use fastapi_core::{Response, ResponseBody, StatusCode};
    ///
    /// let response = Response::created().header("x-id", b"7".to_vec()).body_text("café");
    /// assert_eq!(response.status(), StatusCode::CREATED);
    /// assert!(response.headers().contains(&("x-id".into(), b"7".to_vec())));
    /// assert!(matches!(response.body_ref(), ResponseBody::Bytes(b) if b == "café".as_bytes()));
    /// ```
    #[must_use]
    pub fn body_text(self, text: impl Into<String>) -> Self {
        self.remove_header("content-type")
            .remove_header("content-length")
            .header("content-type", b"text/plain; charset=utf-8".to_vec())
            .body(ResponseBody::Bytes(text.into().into_bytes()))
    }

    /// Set a JSON body and its media type, keeping the response status and other headers.
    #[must_use]
    pub fn body_json<T: Serialize>(self, value: &T) -> Self {
        match serde_json::to_vec(value) {
            Ok(bytes) => self
                .remove_header("content-type")
                .remove_header("content-length")
                .header("content-type", b"application/json".to_vec())
                .body(ResponseBody::Bytes(bytes)),
            Err(_) => Self::internal_error(),
        }
    }

    /// Set a cookie on the response.
    ///
    /// Adds a `Set-Cookie` header with the serialized cookie value.
    /// Multiple cookies can be set by calling this method multiple times.
    ///
    /// # Example
    ///
    /// ```
    /// use fastapi_core::{Response, SameSite, SetCookie};
    ///
    /// let response = Response::ok()
    ///     .set_cookie(SetCookie::new("session", "abc123").http_only(true))
    ///     .set_cookie(SetCookie::new("prefs", "dark").same_site(SameSite::Lax));
    /// ```
    #[must_use]
    pub fn set_cookie(self, cookie: SetCookie) -> Self {
        let v = cookie.to_header_value();
        if v.is_empty() {
            return self;
        }
        self.header("set-cookie", v.into_bytes())
    }

    /// Delete a cookie by setting it to expire immediately.
    ///
    /// This sets the cookie with an empty value and `Max-Age=0`, which tells
    /// the browser to remove the cookie.
    ///
    /// # Example
    ///
    /// ```
    /// use fastapi_core::Response;
    ///
    /// let response = Response::ok()
    ///     .delete_cookie("session");
    /// ```
    #[must_use]
    pub fn delete_cookie(self, name: &str) -> Self {
        // Create an expired cookie to delete it
        let cookie = SetCookie::new(name, "").max_age(0);
        self.set_cookie(cookie)
    }

    /// Create a JSON response.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails.
    pub fn json<T: Serialize>(value: &T) -> Result<Self, serde_json::Error> {
        let bytes = serde_json::to_vec(value)?;
        Ok(Self::ok()
            .header("content-type", b"application/json".to_vec())
            .body(ResponseBody::Bytes(bytes)))
    }

    /// Get the status code.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Get the headers.
    #[must_use]
    pub fn headers(&self) -> &[(String, Vec<u8>)] {
        &self.headers
    }

    /// Mutably access headers within the crate (e.g., selective cookie filtering).
    pub(crate) fn headers_mut(&mut self) -> &mut Vec<(String, Vec<u8>)> {
        &mut self.headers
    }

    /// Get the body.
    #[must_use]
    pub fn body_ref(&self) -> &ResponseBody {
        &self.body
    }

    /// Decompose this response into its parts.
    #[must_use]
    pub fn into_parts(self) -> (StatusCode, Vec<(String, Vec<u8>)>, ResponseBody) {
        (self.status, self.headers, self.body)
    }

    /// Decompose a response using the request method and HTTP body rules.
    ///
    /// A body of None means the response ends after its headers. HEAD retains
    /// the selected representation length without polling a stream. Statuses
    /// that forbid a body also discard it without polling. All transports and
    /// test owners use this method so framing and resource lifetimes agree.
    /// Buffered body lengths are recomputed. A streaming body's declared length
    /// is checked while it is consumed, so truncation, excess data, and invalid
    /// lengths cannot result in a successful response terminator.
    #[must_use]
    pub fn into_parts_for_method(
        self,
        method: crate::Method,
    ) -> (StatusCode, Vec<(String, Vec<u8>)>, Option<ResponseBody>) {
        let (status, mut headers, body) = self.into_parts();
        let declared_length = response_content_length(&headers);
        headers.retain(|(name, _)| {
            !name.eq_ignore_ascii_case("content-length")
                && !name.eq_ignore_ascii_case("transfer-encoding")
        });

        if method != crate::Method::Head && status.allows_body() {
            let (length, body) = match body {
                ResponseBody::Empty => (Some(0), ResponseBody::Empty),
                ResponseBody::Bytes(bytes) => {
                    (Some(bytes.len() as u64), ResponseBody::Bytes(bytes))
                }
                ResponseBody::Stream(stream) => match declared_length {
                    Ok(None) => (None, ResponseBody::Stream(stream)),
                    Ok(Some(length)) => (
                        Some(length),
                        ResponseBody::Stream(Box::pin(ContentLengthStream::new(
                            stream,
                            Ok(length),
                        ))),
                    ),
                    Err(error) => (
                        None,
                        ResponseBody::Stream(Box::pin(ContentLengthStream::new(
                            stream,
                            Err(error),
                        ))),
                    ),
                },
            };
            if let Some(length) = length {
                headers.push(("content-length".to_owned(), length.to_string().into_bytes()));
            }
            return (status, headers, Some(body));
        }

        let representation_length = declared_length.ok().flatten();
        let length = match status.as_u16() {
            100..=199 | 204 => None,
            205 => Some(0),
            304 => representation_length,
            _ => match &body {
                ResponseBody::Bytes(bytes) => Some(bytes.len() as u64),
                ResponseBody::Empty | ResponseBody::Stream(_) => representation_length,
            },
        };
        if let Some(length) = length {
            headers.push(("content-length".to_owned(), length.to_string().into_bytes()));
        }
        drop(body);
        (status, headers, None)
    }

    /// Rebuilds this response with the given headers, preserving status and body.
    ///
    /// This is useful for middleware that needs to modify the response
    /// but preserve original headers.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let (status, headers, body) = response.into_parts();
    /// // ... modify headers ...
    /// let new_response = Response::with_status(status)
    ///     .body(body)
    ///     .rebuild_with_headers(headers);
    /// ```
    #[must_use]
    pub fn rebuild_with_headers(mut self, headers: Vec<(String, Vec<u8>)>) -> Self {
        for (name, value) in headers {
            self = self.header(name, value);
        }
        self
    }
}

/// Trait for types that can be converted into a response.
pub trait IntoResponse {
    /// The documented successful response when this type has a fixed wire format.
    /// Dynamic responses leave their status and content to explicit route metadata.
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)>
    where
        Self: Sized,
    {
        None
    }

    /// Convert into a response.
    fn into_response(self) -> Response;

    /// Classify a request extraction failure that can join other parameter errors.
    ///
    /// The default preserves the original value. Only typed request validation
    /// errors should opt in; authentication, transport, cancellation and custom
    /// responses remain terminal even when their HTTP status is 422. Generated
    /// routes consult exact-type custom exception handlers before this hook.
    /// Handler return values do not use this classification.
    fn into_validation_errors(self) -> Result<crate::ValidationErrors, Self>
    where
        Self: Sized,
    {
        Err(self)
    }

    /// Convert into a response with access to the active request context and
    /// request extensions (such as the current [`crate::App`]'s
    /// [`crate::ExceptionHandlers`] registry).
    ///
    /// Most response types delegate directly to [`Self::into_response`].
    /// Built-in value responders apply the request's [`ResponseContext`] after
    /// successful conversion; explicit responses preserve their own metadata.
    /// `Result<T, E>` overrides this method to consult exact-type registered
    /// exception handlers for `Err(E)` before falling back to `E::into_response`,
    /// without reinterpreting already-converted [`Response`] values.
    fn into_response_with_context(
        self,
        _ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
    ) -> Response
    where
        Self: Sized,
    {
        self.into_response()
    }

    /// Convert a handler value using the route's declared default status.
    ///
    /// Value responses such as `Json`, `Text`, and `()` use this status after
    /// successful conversion, unless [`ResponseContext::set_status`] overrides
    /// it for the request. Explicit responses, redirects, files, and custom
    /// response types preserve their own status by default. Custom value
    /// responders can override this hook to opt into route defaults.
    /// `Result` applies the default only to its successful branch, preserving
    /// errors and exact-type exception handlers.
    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        req: &crate::request::Request,
        _status: StatusCode,
    ) -> Response
    where
        Self: Sized,
    {
        self.into_response_with_context(ctx, req)
    }
}

fn apply_value_response(
    mut response: Response,
    ctx: &crate::context::RequestContext,
    default_status: Option<StatusCode>,
) -> Response {
    let metadata = ctx.response().take_metadata();
    response.status = metadata
        .as_ref()
        .and_then(|metadata| metadata.status)
        .or(default_status)
        .unwrap_or(response.status);
    if let Some(metadata) = metadata {
        for header in metadata.headers {
            match header {
                ResponseHeaderMutation::Set(name, value) => {
                    response = response.remove_header(&name).header(name, value);
                }
                ResponseHeaderMutation::Append(name, value) => {
                    response = response.header(name, value);
                }
                ResponseHeaderMutation::Remove(name) => {
                    response = response.remove_header(&name);
                }
            }
        }
    }
    // Select the injected status before suppressing a body: a route's 204
    // default can be overridden with 201, which must retain the serialized value.
    if !response.status.allows_body() {
        response.body = ResponseBody::Empty;
    }
    response
}

impl IntoResponse for Response {
    fn into_response(self) -> Response {
        self
    }
}

impl IntoResponse for () {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        NoContent::openapi_success_response()
    }

    fn into_response(self) -> Response {
        Response::no_content()
    }

    fn into_response_with_context(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, None)
    }

    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
        status: StatusCode,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, Some(status))
    }
}

impl IntoResponse for &'static str {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        Text::openapi_success_response()
    }

    fn into_response(self) -> Response {
        Response::ok().body_text(self)
    }

    fn into_response_with_context(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, None)
    }

    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
        status: StatusCode,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, Some(status))
    }
}

impl IntoResponse for String {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        Text::openapi_success_response()
    }

    fn into_response(self) -> Response {
        Response::ok().body_text(self)
    }

    fn into_response_with_context(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, None)
    }

    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
        status: StatusCode,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, Some(status))
    }
}

impl<T: IntoResponse, E: IntoResponse + 'static> IntoResponse for Result<T, E> {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        T::openapi_success_response()
    }

    fn into_response(self) -> Response {
        match self {
            Ok(v) => v.into_response(),
            Err(e) => e.into_response(),
        }
    }

    fn into_response_with_context(
        self,
        ctx: &crate::context::RequestContext,
        req: &crate::request::Request,
    ) -> Response {
        match self {
            Ok(v) => v.into_response_with_context(ctx, req),
            Err(e) => crate::app::resolve_exception_or_into_response(ctx, req, e),
        }
    }

    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        req: &crate::request::Request,
        status: StatusCode,
    ) -> Response {
        match self {
            Ok(value) => value.into_response_with_status(ctx, req, status),
            Err(error) => crate::app::resolve_exception_or_into_response(ctx, req, error),
        }
    }
}

impl IntoResponse for std::convert::Infallible {
    fn into_response(self) -> Response {
        match self {}
    }
}

/// `Json<T>` doubles as a response type, mirroring FastAPI returning a model:
/// `200 OK` with an `application/json` body. A serialization failure is a
/// server bug, so it maps to a `500` via [`crate::error::HttpError::internal`]
/// rather than panicking inside a handler.
impl<T: Serialize> IntoResponse for crate::extract::Json<T> {
    fn into_response(self) -> Response {
        match Response::json(&self.0) {
            Ok(response) => response,
            Err(_) => crate::error::HttpError::internal().into_response(),
        }
    }

    fn into_response_with_context(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
    ) -> Response {
        match Response::json(&self.0) {
            Ok(response) => apply_value_response(response, ctx, None),
            Err(_) => crate::error::HttpError::internal().into_response(),
        }
    }

    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
        status: StatusCode,
    ) -> Response {
        match Response::json(&self.0) {
            Ok(response) => apply_value_response(response, ctx, Some(status)),
            Err(_) => crate::error::HttpError::internal().into_response(),
        }
    }
}

// =============================================================================
// Response Type Checking (OpenAPI)
// =============================================================================

/// Marker trait for compile-time response type verification.
///
/// This trait is used by the route macros to verify at compile time that
/// a handler's return type can produce the declared OpenAPI response schema.
///
/// # How It Works
///
/// When you declare `#[get("/users", response(200, User))]`, the macro
/// generates a compile-time assertion that checks if the handler's return
/// type implements `ResponseProduces<User>`.
///
/// The implementation uses a simple blanket implementation: any type `T`
/// that implements `IntoResponse` trivially produces itself as a schema.
///
/// For wrapper types like `Json<T>`, they implement `ResponseProduces<T>`
/// to indicate they produce the inner type's schema.
///
/// # Example
///
/// ```ignore
/// // This compiles because User produces User schema
/// #[get("/user/{id}", response(200, User))]
/// async fn get_user(Path(id): Path<i64>) -> User {
///     User { id, name: "Alice".into() }
/// }
///
/// // This also compiles because Json<User> produces User schema
/// #[get("/user/{id}", response(200, User))]
/// async fn get_user(Path(id): Path<i64>) -> Json<User> {
///     Json(User { id, name: "Alice".into() })
/// }
/// ```
pub trait ResponseProduces<T> {}

// A type trivially produces itself
impl<T> ResponseProduces<T> for T {}

// Json<T> produces T schema (in addition to producing Json<T>)
impl<T: serde::Serialize + 'static> ResponseProduces<T> for crate::extract::Json<T> {}

impl<T: ResponseModel> ResponseProduces<T> for ValidatedResponse<T> {}

/// Resolve the JSON success payload through aliases and fallible wrappers.
///
/// Route registration uses the Rust type system rather than the spelling of a
/// handler's return type. This metadata never participates in response conversion:
/// each `Result` error still follows its ordinary `IntoResponse` implementation.
#[doc(hidden)]
pub trait JsonResponsePayload {
    type Model;
}

impl<T> JsonResponsePayload for crate::extract::Json<T> {
    type Model = T;
}

impl<T> JsonResponsePayload for ValidatedResponse<T> {
    type Model = T;
}

impl<T: JsonResponsePayload, E> JsonResponsePayload for Result<T, E> {
    type Model = T::Model;
}

/// Check an explicitly declared response against a concrete handler type.
///
/// The marker distinguishes direct values from fallible wrappers, allowing
/// recursive `Result` forwarding without overlapping the identity implementation
/// of `ResponseProduces`. The compiler infers the marker from each concrete
/// handler and declared model; incompatible models have no implementation.
///
/// ```
/// use fastapi_core::response::ResponseTypeCheck;
/// fn check<R, T, K>() where R: ResponseTypeCheck<T, K> {}
/// type Reply = Result<fastapi_core::Json<u32>, fastapi_core::HttpError>;
/// check::<Reply, u32, _>();
/// ```
///
/// ```compile_fail
/// use fastapi_core::response::ResponseTypeCheck;
/// fn check<R, T, K>() where R: ResponseTypeCheck<T, K> {}
/// type Reply = Result<fastapi_core::Json<u32>, fastapi_core::HttpError>;
/// check::<Reply, String, _>();
/// ```
#[doc(hidden)]
pub trait ResponseTypeCheck<T, Kind> {}

#[doc(hidden)]
pub struct DirectResponseModel;

#[doc(hidden)]
pub struct ResultResponseModel<Inner>(std::marker::PhantomData<Inner>);

impl<R: ResponseProduces<T>, T> ResponseTypeCheck<T, DirectResponseModel> for R {}

impl<R, E, T, Inner> ResponseTypeCheck<T, ResultResponseModel<Inner>> for Result<R, E> where
    R: ResponseTypeCheck<T, Inner>
{
}

// =============================================================================
// Specialized Response Types
// =============================================================================

/// HTTP redirect response.
///
/// Creates responses with appropriate redirect status codes and Location header.
///
/// # Examples
///
/// ```
/// use fastapi_core::Redirect;
///
/// // Temporary redirect (307)
/// let response = Redirect::temporary("/new-location");
///
/// // Permanent redirect (308)
/// let response = Redirect::permanent("/moved-permanently");
///
/// // See Other (303) - for POST/redirect/GET pattern
/// let response = Redirect::see_other("/result");
/// ```
#[derive(Debug, Clone)]
pub struct Redirect {
    status: StatusCode,
    location: String,
}

impl Redirect {
    /// Create a 307 Temporary Redirect.
    ///
    /// The request method and body should be preserved when following the redirect.
    #[must_use]
    pub fn temporary(location: impl Into<String>) -> Self {
        Self {
            status: StatusCode::TEMPORARY_REDIRECT,
            location: location.into(),
        }
    }

    /// Create a 308 Permanent Redirect.
    ///
    /// The request method and body should be preserved when following the redirect.
    /// This indicates the resource has permanently moved.
    #[must_use]
    pub fn permanent(location: impl Into<String>) -> Self {
        Self {
            status: StatusCode::PERMANENT_REDIRECT,
            location: location.into(),
        }
    }

    /// Create a 303 See Other redirect.
    ///
    /// The client should use GET to fetch the redirected resource.
    /// Commonly used for POST/redirect/GET pattern.
    #[must_use]
    pub fn see_other(location: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SEE_OTHER,
            location: location.into(),
        }
    }

    /// Create a 301 Moved Permanently redirect.
    ///
    /// Note: Browsers may change POST to GET. Use 308 for method preservation.
    #[must_use]
    pub fn moved_permanently(location: impl Into<String>) -> Self {
        Self {
            status: StatusCode::MOVED_PERMANENTLY,
            location: location.into(),
        }
    }

    /// Create a 302 Found redirect.
    ///
    /// Note: Browsers may change POST to GET. Use 307 for method preservation.
    #[must_use]
    pub fn found(location: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FOUND,
            location: location.into(),
        }
    }

    /// Get the redirect location.
    #[must_use]
    pub fn location(&self) -> &str {
        &self.location
    }

    /// Get the status code.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status
    }
}

impl IntoResponse for Redirect {
    fn into_response(self) -> Response {
        Response::with_status(self.status).header("location", self.location.into_bytes())
    }
}

/// HTML response with proper content-type.
///
/// # Examples
///
/// ```
/// use fastapi_core::Html;
///
/// let response = Html::new("<html><body>Hello</body></html>");
/// ```
#[derive(Debug, Clone)]
pub struct Html(String);

impl Html {
    /// Create a new HTML response from trusted content.
    ///
    /// # Safety Note
    ///
    /// This method does NOT escape the content. Only use with trusted HTML.
    /// For user-provided content, use [`Html::escaped`] instead to prevent XSS.
    #[must_use]
    pub fn new(content: impl Into<String>) -> Self {
        Self(content.into())
    }

    /// Create an HTML response with the content escaped to prevent XSS.
    ///
    /// Use this method when including any user-provided content in HTML.
    /// Characters `& < > " '` are escaped to their HTML entities.
    #[must_use]
    pub fn escaped(content: impl AsRef<str>) -> Self {
        Self(escape_html(content.as_ref()))
    }

    /// Get the HTML content.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.0
    }
}

/// Escape HTML special characters to prevent XSS attacks.
fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

fn documented_body(
    content_type: &str,
    schema: Option<fastapi_openapi::Schema>,
) -> (StatusCode, fastapi_openapi::Response) {
    (
        StatusCode::OK,
        fastapi_openapi::Response {
            description: "Successful response".into(),
            content: std::collections::HashMap::from([(
                content_type.into(),
                fastapi_openapi::MediaType {
                    schema,
                    example: None,
                },
            )]),
        },
    )
}

impl IntoResponse for Html {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        Some(documented_body(
            "text/html",
            Some(fastapi_openapi::Schema::string()),
        ))
    }

    fn into_response(self) -> Response {
        Response::ok()
            .header("content-type", b"text/html; charset=utf-8".to_vec())
            .body(ResponseBody::Bytes(self.0.into_bytes()))
    }

    fn into_response_with_context(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, None)
    }

    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
        status: StatusCode,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, Some(status))
    }
}

impl<S: Into<String>> From<S> for Html {
    fn from(s: S) -> Self {
        Self::new(s)
    }
}

/// Plain text response with proper content-type.
///
/// While `String` and `&str` already implement `IntoResponse` as plain text,
/// this type provides an explicit way to indicate text content.
///
/// # Examples
///
/// ```
/// use fastapi_core::Text;
///
/// let response = Text::new("Hello, World!");
/// ```
#[derive(Debug, Clone)]
pub struct Text(String);

impl Text {
    /// Create a new plain text response.
    #[must_use]
    pub fn new(content: impl Into<String>) -> Self {
        Self(content.into())
    }

    /// Get the text content.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.0
    }
}

impl IntoResponse for Text {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        Some(documented_body(
            "text/plain",
            Some(fastapi_openapi::Schema::string()),
        ))
    }

    fn into_response(self) -> Response {
        Response::ok()
            .header("content-type", b"text/plain; charset=utf-8".to_vec())
            .body(ResponseBody::Bytes(self.0.into_bytes()))
    }

    fn into_response_with_context(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, None)
    }

    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
        status: StatusCode,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, Some(status))
    }
}

impl<S: Into<String>> From<S> for Text {
    fn from(s: S) -> Self {
        Self::new(s)
    }
}

/// No Content (204) response.
///
/// Used for successful operations that don't return a body,
/// such as DELETE operations.
///
/// # Examples
///
/// ```
/// use fastapi_core::NoContent;
///
/// // After a successful DELETE
/// let response = NoContent;
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct NoContent;

impl IntoResponse for NoContent {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        Some((
            StatusCode::NO_CONTENT,
            fastapi_openapi::Response {
                description: "No Content".into(),
                content: std::collections::HashMap::new(),
            },
        ))
    }

    fn into_response(self) -> Response {
        Response::no_content()
    }

    fn into_response_with_context(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, None)
    }

    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
        status: StatusCode,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, Some(status))
    }
}

/// Binary response with `application/octet-stream` content type.
///
/// Use this for raw binary data that doesn't have a specific MIME type.
///
/// # Examples
///
/// ```
/// use fastapi_core::Binary;
///
/// let data = vec![0x00, 0x01, 0x02, 0x03];
/// let response = Binary::new(data);
/// ```
#[derive(Debug, Clone)]
pub struct Binary(Vec<u8>);

impl Binary {
    /// Create a new binary response.
    #[must_use]
    pub fn new(data: impl Into<Vec<u8>>) -> Self {
        Self(data.into())
    }

    /// Get the binary data.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.0
    }

    /// Create with a specific content type override.
    #[must_use]
    pub fn with_content_type(self, content_type: &str) -> BinaryWithType {
        BinaryWithType {
            data: self.0,
            content_type: content_type.to_string(),
        }
    }
}

impl IntoResponse for Binary {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        // OpenAPI 3.1 represents arbitrary octets with the media type alone.
        Some(documented_body("application/octet-stream", None))
    }

    fn into_response(self) -> Response {
        Response::ok()
            .header("content-type", b"application/octet-stream".to_vec())
            .body(ResponseBody::Bytes(self.0))
    }

    fn into_response_with_context(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, None)
    }

    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
        status: StatusCode,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, Some(status))
    }
}

impl From<Vec<u8>> for Binary {
    fn from(data: Vec<u8>) -> Self {
        Self::new(data)
    }
}

impl From<&[u8]> for Binary {
    fn from(data: &[u8]) -> Self {
        Self::new(data.to_vec())
    }
}

/// Binary response with a custom content type.
///
/// # Examples
///
/// ```
/// use fastapi_core::Binary;
///
/// let pdf_data = vec![0x25, 0x50, 0x44, 0x46]; // PDF magic bytes
/// let response = Binary::new(pdf_data).with_content_type("application/pdf");
/// ```
#[derive(Debug, Clone)]
pub struct BinaryWithType {
    data: Vec<u8>,
    content_type: String,
}

impl BinaryWithType {
    /// Get a reference to the underlying data.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Get the content type.
    pub fn content_type(&self) -> &str {
        &self.content_type
    }
}

impl IntoResponse for BinaryWithType {
    fn into_response(self) -> Response {
        Response::ok()
            .header("content-type", self.content_type.into_bytes())
            .body(ResponseBody::Bytes(self.data))
    }

    fn into_response_with_context(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, None)
    }

    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        _req: &crate::request::Request,
        status: StatusCode,
    ) -> Response {
        apply_value_response(self.into_response(), ctx, Some(status))
    }
}

/// File response for serving files.
///
/// Supports:
/// - Automatic content-type inference from file extension
/// - Optional Content-Disposition for downloads
/// - Streaming for large files
///
/// # Examples
///
/// ```ignore
/// use fastapi_core::response::FileResponse;
/// use std::path::Path;
///
/// // Inline display (images, PDFs in browser)
/// let response = FileResponse::new(Path::new("image.png"));
///
/// // Force download with custom filename
/// let response = FileResponse::new(Path::new("data.csv"))
///     .download_as("report.csv");
/// ```
#[derive(Debug)]
pub struct FileResponse {
    path: std::path::PathBuf,
    file: Option<std::fs::File>,
    content_type: Option<String>,
    download_name: Option<String>,
    inline: bool,
    stream_config: StreamConfig,
}

impl FileResponse {
    /// Create a new file response.
    ///
    /// The content-type will be inferred from the file extension.
    #[must_use]
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            path: path.into(),
            file: None,
            content_type: None,
            download_name: None,
            inline: true,
            stream_config: StreamConfig::default(),
        }
    }

    /// Create a response from an already opened file.
    ///
    /// The logical path supplies the MIME type and download filename only;
    /// contents and metadata always come from the supplied handle.
    #[must_use]
    pub fn from_file(file: std::fs::File, logical_path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            file: Some(file),
            ..Self::new(logical_path)
        }
    }

    /// Configure bounded file body reads.
    #[must_use]
    pub fn stream_config(mut self, config: StreamConfig) -> Self {
        self.stream_config = config;
        self
    }

    /// Override the content-type.
    #[must_use]
    pub fn content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = Some(content_type.into());
        self
    }

    /// Set as download with the specified filename.
    ///
    /// Sets Content-Disposition: attachment; filename="..."
    #[must_use]
    pub fn download_as(mut self, filename: impl Into<String>) -> Self {
        self.download_name = Some(filename.into());
        self.inline = false;
        self
    }

    /// Set as inline content (default).
    ///
    /// Sets Content-Disposition: inline
    #[must_use]
    pub fn inline(mut self) -> Self {
        self.inline = true;
        self.download_name = None;
        self
    }

    /// Get the file path.
    #[must_use]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Infer content-type from file extension.
    fn infer_content_type(&self) -> &'static str {
        self.path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| mime_type_for_extension(ext))
            .unwrap_or("application/octet-stream")
    }

    /// Build the Content-Disposition header value.
    fn content_disposition(&self) -> String {
        if self.inline {
            "inline".to_string()
        } else if let Some(ref name) = self.download_name {
            // RFC 6266: filename should be quoted and special chars escaped
            format!("attachment; filename=\"{}\"", name.replace('"', "\\\""))
        } else {
            // Use the actual filename from path
            let filename = self
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("download");
            format!("attachment; filename=\"{}\"", filename.replace('"', "\\\""))
        }
    }

    /// Open the file and create a bounded streaming response.
    ///
    /// This performs synchronous open/metadata work but never reads the whole
    /// file into memory. The body reads asynchronously through asupersync when
    /// polled by a serving runtime. A later read failure or truncated file is
    /// propagated through the response stream.
    ///
    /// # Errors
    ///
    /// Returns 404 for a missing path, 403 for access denied, and 500 for other
    /// opening or configuration errors. Directories cannot be file responses.
    #[must_use]
    pub fn into_response_sync(self) -> Response {
        self.build_response(None, None)
    }

    fn build_response(
        mut self,
        ctx: Option<&crate::RequestContext>,
        request: Option<&crate::Request>,
    ) -> Response {
        let file = self
            .file
            .take()
            .map_or_else(|| open_response_file(&self.path), Ok);
        match file.and_then(|file| FileStream::from_file(file, self.stream_config.clone())) {
            Ok(mut stream) => {
                if let Some(ctx) = ctx {
                    stream = stream.with_context(ctx.cx().clone());
                }
                let content_type = self
                    .content_type
                    .as_deref()
                    .unwrap_or_else(|| self.infer_content_type());

                let response = crate::static_files::serve_file_stream(
                    stream,
                    request,
                    StatusCode::OK,
                    content_type,
                    true,
                    true,
                );
                if matches!(
                    response.status(),
                    StatusCode::OK | StatusCode::PARTIAL_CONTENT
                ) {
                    response.header(
                        "content-disposition",
                        self.content_disposition().into_bytes(),
                    )
                } else {
                    response
                }
            }
            Err(error) => {
                let status = match error.kind() {
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => StatusCode::NOT_FOUND,
                    io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
                    _ => StatusCode::INTERNAL_SERVER_ERROR,
                };
                Response::with_status(status)
            }
        }
    }
}

impl IntoResponse for FileResponse {
    fn into_response(self) -> Response {
        self.into_response_sync()
    }

    fn into_response_with_context(
        self,
        ctx: &crate::RequestContext,
        req: &crate::Request,
    ) -> Response {
        self.build_response(Some(ctx), Some(req))
    }
}

/// Get MIME type for a file extension.
///
/// Returns a reasonable MIME type for common file extensions.
/// Falls back to "application/octet-stream" for unknown types.
#[must_use]
pub fn mime_type_for_extension(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        // Text
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "xml" => "application/xml",
        "txt" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",

        // Images
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "avif" => "image/avif",

        // Fonts
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",

        // Audio
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "m4a" => "audio/mp4",

        // Video
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",

        // Documents
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",

        // Archives
        "zip" => "application/zip",
        "gz" | "gzip" => "application/gzip",
        "tar" => "application/x-tar",
        "rar" => "application/vnd.rar",
        "7z" => "application/x-7z-compressed",

        // Other
        "wasm" => "application/wasm",

        _ => "application/octet-stream",
    }
}

/// Convert an asupersync Outcome into an HTTP response.
///
/// This is the canonical mapping used by the framework when handlers return
/// Outcome values. It preserves normal success/error responses while
/// translating cancellations and panics into appropriate HTTP status codes.
#[must_use]
#[allow(dead_code)] // Will be used when TCP server is wired up
pub fn outcome_to_response<T, E>(outcome: Outcome<T, E>) -> Response
where
    T: IntoResponse,
    E: IntoResponse,
{
    match outcome {
        Outcome::Ok(value) => value.into_response(),
        Outcome::Err(err) => err.into_response(),
        Outcome::Cancelled(reason) => cancelled_to_response(&reason),
        Outcome::Panicked(_payload) => Response::with_status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[allow(dead_code)] // Will be used when TCP server is wired up
fn cancelled_to_response(reason: &CancelReason) -> Response {
    let status = match reason.kind() {
        CancelKind::Timeout => StatusCode::GATEWAY_TIMEOUT,
        CancelKind::Shutdown => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::CLIENT_CLOSED_REQUEST,
    };
    Response::with_status(status)
}

// ============================================================================
// Response Model Configuration
// ============================================================================

/// A nested response field or sequence-element selection.
///
/// `All` selects an entire value. `Fields` selects named object fields, and
/// `Items` selects array elements by their original indices. Negative indices
/// count from the end. An `Items::all` selection is combined with each matching
/// index selection, so a specific index can add fields to the common selection.
///
/// Root model field names are canonical when alias metadata is supplied to
/// [`ResponseModelConfig`]. Nested field names are the actual serialized keys:
/// root alias metadata is never guessed to describe a different nested model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponseFieldSelection {
    /// Select this entire field or element, including all descendants.
    All,
    /// Select object fields and their nested values.
    Fields(std::collections::BTreeMap<String, Self>),
    /// Select array elements. Out-of-bounds indices select nothing.
    Items {
        /// A selection applied to every array element.
        all: Option<Box<Self>>,
        /// Additional selections for individual original array indices.
        indices: std::collections::BTreeMap<isize, Self>,
    },
}

impl ResponseFieldSelection {
    /// Select complete object fields by name.
    #[must_use]
    pub fn fields<I, S>(fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::Fields(
            fields
                .into_iter()
                .map(|name| (name.into(), Self::All))
                .collect(),
        )
    }

    /// Select nested values of named object fields.
    #[must_use]
    pub fn nested<I, S>(fields: I) -> Self
    where
        I: IntoIterator<Item = (S, Self)>,
        S: Into<String>,
    {
        Self::Fields(
            fields
                .into_iter()
                .map(|(name, selection)| (name.into(), selection))
                .collect(),
        )
    }

    /// Apply a selection to every element of an array.
    #[must_use]
    pub fn all_items(selection: Self) -> Self {
        Self::Items {
            all: Some(Box::new(selection)),
            indices: std::collections::BTreeMap::new(),
        }
    }

    /// Select individual array elements, using their original indices.
    #[must_use]
    pub fn items(indices: impl IntoIterator<Item = (isize, Self)>) -> Self {
        Self::Items {
            all: None,
            indices: indices.into_iter().collect(),
        }
    }

    #[allow(clippy::result_large_err)]
    fn object_fields(
        &self,
    ) -> Result<&std::collections::BTreeMap<String, Self>, crate::error::ResponseValidationError>
    {
        match self {
            Self::Fields(fields) => Ok(fields),
            _ => Err(crate::error::ResponseValidationError::serialization_failed(
                "response selection uses array indices for an object",
            )),
        }
    }

    #[allow(clippy::result_large_err)]
    fn union(self, other: Self) -> Result<Self, crate::error::ResponseValidationError> {
        match (self, other) {
            (Self::All, _) | (_, Self::All) => Ok(Self::All),
            (Self::Fields(mut left), Self::Fields(right)) => {
                merge_response_selection_maps(&mut left, right)?;
                Ok(Self::Fields(left))
            }
            (
                Self::Items {
                    all: left_all,
                    indices: mut left,
                },
                Self::Items {
                    all: right_all,
                    indices: right,
                },
            ) => {
                let all = match (left_all, right_all) {
                    (Some(left), Some(right)) => Some(Box::new((*left).union(*right)?)),
                    (left, right) => left.or(right),
                };
                merge_response_selection_maps(&mut left, right)?;
                Ok(Self::Items { all, indices: left })
            }
            _ => Err(crate::error::ResponseValidationError::serialization_failed(
                "response selection combines object fields and array indices for the same value",
            )),
        }
    }
}

#[allow(clippy::result_large_err)]
fn merge_response_selection_maps<K: Ord>(
    left: &mut std::collections::BTreeMap<K, ResponseFieldSelection>,
    right: std::collections::BTreeMap<K, ResponseFieldSelection>,
) -> Result<(), crate::error::ResponseValidationError> {
    for (key, selection) in right {
        let selection = match left.remove(&key) {
            Some(previous) => previous.union(selection)?,
            None => selection,
        };
        left.insert(key, selection);
    }
    Ok(())
}

/// Configuration for response model serialization.
///
/// This provides FastAPI-compatible options for controlling how response
/// data is serialized and validated before sending to clients.
///
/// # Examples
///
/// ```
/// use fastapi_core::ResponseModelConfig;
/// use std::collections::HashSet;
///
/// // Only include specific fields
/// let config = ResponseModelConfig::new()
///     .include(["id", "name", "email"].into_iter().map(String::from).collect());
///
/// // Exclude sensitive fields
/// let config = ResponseModelConfig::new()
///     .exclude(["password", "internal_notes"].into_iter().map(String::from).collect());
///
/// // Use field aliases in output
/// let config = ResponseModelConfig::new()
///     .by_alias(true);
/// ```
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // Mirrors FastAPI's response_model options
pub struct ResponseModelConfig {
    /// Only include these root model fields, including each model in a root array.
    /// If None, all fields are included (subject to exclude).
    pub include: Option<std::collections::HashSet<String>>,

    /// Exclude these root model fields, including each model in a root array.
    pub exclude: Option<std::collections::HashSet<String>>,

    /// A nested inclusion tree, intersected with the flat include selection.
    pub include_selection: Option<ResponseFieldSelection>,

    /// A nested exclusion tree, applied in addition to the flat exclusions.
    pub exclude_selection: Option<ResponseFieldSelection>,

    /// Use serde aliases in output field names.
    pub by_alias: bool,

    /// Exclude fields that were not explicitly set.
    /// Requires the type to track which fields were set.
    pub exclude_unset: bool,

    /// Exclude fields that have their default values.
    pub exclude_defaults: bool,

    /// Exclude null object fields recursively, preserving null array elements.
    pub exclude_none: bool,

    /// Optional alias metadata for `by_alias` transformations.
    ///
    /// In Rust/serde, field rename behavior is compile-time. To support FastAPI-style
    /// `response_model_by_alias` at runtime, callers must provide an explicit mapping
    /// from canonical field names to alias field names.
    ///
    /// The recommended way is to derive it:
    /// `#[derive(fastapi_macros::ResponseModelAliases)]` and then use
    /// `ResponseModelConfig::with_aliases_from::<T>()`.
    aliases: Option<&'static [(&'static str, &'static str)]>,

    /// Optional provider for a default JSON value for the model.
    ///
    /// This is required to implement FastAPI-style `response_model_exclude_defaults`
    /// without reflection. Provide it with `ResponseModelConfig::with_defaults_from::<T>()`
    /// where `T: Default + Serialize`.
    defaults_json: Option<fn() -> Result<serde_json::Value, String>>,

    /// Optional set of canonical field names explicitly set for this response instance.
    ///
    /// This is required to implement FastAPI-style `response_model_exclude_unset`.
    set_fields: Option<std::collections::HashSet<String>>,

    /// Earlier policies remain independent constraints on the original value.
    /// Keeping their own names and indices prevents a later route policy from
    /// broadening an instance's projection after renaming or removing elements.
    constraints: Vec<Self>,
}

/// Compile-time response model metadata: canonical field names to alias field names.
///
/// Implement this with `#[derive(fastapi_macros::ResponseModelAliases)]`.
pub trait ResponseModelAliases {
    /// Returns a mapping of `(canonical_name, alias_name)` pairs.
    ///
    /// Entries with identical names are allowed, but derive implementations typically
    /// only include pairs where the alias differs from the canonical name.
    fn response_model_aliases() -> &'static [(&'static str, &'static str)];
}

/// The root object whose field defaults describe a response model.
///
/// `#[derive(ResponseModelAliases)]` implements this with `Model = Self`.
/// Optional, boxed and sequence wrappers forward their element's model, so
/// configuration resolves type aliases and nested collections without treating
/// an empty collection as the default object. A custom root model can implement
/// this independently of [`ResponseModelAliases`].
pub trait ResponseModelType {
    /// The object used for root-field default comparisons.
    type Model: ?Sized;
}

impl<T: ResponseModelAliases> ResponseModelAliases for Option<T> {
    fn response_model_aliases() -> &'static [(&'static str, &'static str)] {
        T::response_model_aliases()
    }
}

impl<T: ResponseModelAliases + ?Sized> ResponseModelAliases for Box<T> {
    fn response_model_aliases() -> &'static [(&'static str, &'static str)] {
        T::response_model_aliases()
    }
}

impl<T: ResponseModelAliases> ResponseModelAliases for Vec<T> {
    fn response_model_aliases() -> &'static [(&'static str, &'static str)] {
        T::response_model_aliases()
    }
}

impl<T: ResponseModelAliases> ResponseModelAliases for [T] {
    fn response_model_aliases() -> &'static [(&'static str, &'static str)] {
        T::response_model_aliases()
    }
}

impl<T: ResponseModelAliases, const N: usize> ResponseModelAliases for [T; N] {
    fn response_model_aliases() -> &'static [(&'static str, &'static str)] {
        T::response_model_aliases()
    }
}

impl<T: ResponseModelType> ResponseModelType for Option<T> {
    type Model = T::Model;
}

impl<T: ResponseModelType + ?Sized> ResponseModelType for Box<T> {
    type Model = T::Model;
}

impl<T: ResponseModelType> ResponseModelType for Vec<T> {
    type Model = T::Model;
}

impl<T: ResponseModelType> ResponseModelType for [T] {
    type Model = T::Model;
}

impl<T: ResponseModelType, const N: usize> ResponseModelType for [T; N] {
    type Model = T::Model;
}

impl ResponseModelConfig {
    /// Create a new configuration with defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set fields to include (whitelist).
    #[must_use]
    pub fn include(mut self, fields: std::collections::HashSet<String>) -> Self {
        self.include = Some(fields);
        self
    }

    /// Set fields to exclude (blacklist).
    #[must_use]
    pub fn exclude(mut self, fields: std::collections::HashSet<String>) -> Self {
        self.exclude = Some(fields);
        self
    }

    /// Select nested fields or array elements to include.
    ///
    /// This intersects with `include(...)`. Array indices refer to the original
    /// array before any inclusion or exclusion removes elements.
    #[must_use]
    pub fn include_selection(mut self, selection: ResponseFieldSelection) -> Self {
        self.include_selection = Some(selection);
        self
    }

    /// Select nested fields or array elements to exclude.
    ///
    /// This adds to `exclude(...)`. Excluding `ResponseFieldSelection::All`
    /// at the document root produces JSON null.
    #[must_use]
    pub fn exclude_selection(mut self, selection: ResponseFieldSelection) -> Self {
        self.exclude_selection = Some(selection);
        self
    }

    /// Use serde aliases in output.
    ///
    /// To make this meaningful, supply alias metadata using
    /// `with_aliases(...)` or `with_aliases_from::<T>()`.
    #[must_use]
    pub fn by_alias(mut self, value: bool) -> Self {
        self.by_alias = value;
        self
    }

    /// Exclude unset fields.
    ///
    /// To make this meaningful, supply the per-response set field list using
    /// `with_set_fields(...)`.
    #[must_use]
    pub fn exclude_unset(mut self, value: bool) -> Self {
        self.exclude_unset = value;
        self
    }

    /// Exclude fields with default values.
    ///
    /// To make this meaningful, supply default JSON via
    /// `with_defaults_from::<T>()` where `T: Default + Serialize`, or
    /// `with_defaults_json_provider(...)`.
    #[must_use]
    pub fn exclude_defaults(mut self, value: bool) -> Self {
        self.exclude_defaults = value;
        self
    }

    /// Exclude null object fields recursively without removing null array elements.
    #[must_use]
    pub fn exclude_none(mut self, value: bool) -> Self {
        self.exclude_none = value;
        self
    }

    /// Provide alias metadata explicitly.
    #[must_use]
    pub fn with_aliases(mut self, aliases: &'static [(&'static str, &'static str)]) -> Self {
        self.aliases = Some(aliases);
        self
    }

    /// Provide alias metadata from a type-level provider.
    #[must_use]
    pub fn with_aliases_from<T: ResponseModelAliases>(mut self) -> Self {
        self.aliases = Some(T::response_model_aliases());
        self
    }

    /// Provide a default JSON provider explicitly.
    #[must_use]
    pub fn with_defaults_json_provider(
        mut self,
        provider: fn() -> Result<serde_json::Value, String>,
    ) -> Self {
        self.defaults_json = Some(provider);
        self
    }

    fn defaults_json_for<T: Default + Serialize>() -> Result<serde_json::Value, String> {
        serde_json::to_value(T::default()).map_err(|e| e.to_string())
    }

    /// Provide default JSON for the model via `T::default()`.
    #[must_use]
    pub fn with_defaults_from<T: Default + Serialize>(mut self) -> Self {
        self.defaults_json = Some(Self::defaults_json_for::<T>);
        self
    }

    /// Compare each root model's fields with its serialized default object.
    ///
    /// `T` may be the model itself or an optional, boxed or sequence wrapper,
    /// including type aliases. Derive [`ResponseModelAliases`] on the object
    /// model, or implement [`ResponseModelType`] directly, and implement
    /// `Default` for its baseline values. Nested object fields are compared as
    /// complete values without borrowing the enclosing model's aliases or
    /// guessing their own defaults. This does not change the output field names.
    #[must_use]
    pub fn with_model_defaults_from<T>(self) -> Self
    where
        T: ResponseModelType,
        T::Model: Default + Serialize,
    {
        self.with_defaults_from::<T::Model>()
    }

    /// Provide the set of canonical field names that were explicitly set for this response.
    #[must_use]
    pub fn with_set_fields(mut self, fields: std::collections::HashSet<String>) -> Self {
        self.set_fields = Some(fields);
        self
    }

    /// Add a route policy without replacing this instance's restrictions.
    fn constrained_by(mut self, mut route: Self) -> Self {
        let mut constraints = std::mem::take(&mut self.constraints);
        if self.has_filtering() {
            constraints.push(self);
        }
        constraints.append(&mut route.constraints);
        route.constraints = constraints;
        route
    }

    /// Check if any filtering is configured.
    #[must_use]
    pub fn has_filtering(&self) -> bool {
        self.include.is_some()
            || self.exclude.is_some()
            || self.include_selection.is_some()
            || self.exclude_selection.is_some()
            || self.exclude_none
            || self.exclude_unset
            || self.exclude_defaults
            || self.by_alias
            || self.aliases.is_some()
            || !self.constraints.is_empty()
    }

    /// Apply field selections and model metadata to a serialized response.
    ///
    /// Flat selectors, aliases, explicit set-fields, and model defaults apply to
    /// the root object or each model in a root array. Nested selections traverse
    /// objects and arrays explicitly. Null object fields are removed recursively
    /// with `exclude_none`; null array elements retain their positions.
    ///
    /// Missing metadata and selectors that address the wrong container type
    /// produce a response validation error instead of silently bypassing filters.
    #[allow(clippy::result_large_err)]
    pub fn filter_json(
        &self,
        value: serde_json::Value,
    ) -> Result<serde_json::Value, crate::error::ResponseValidationError> {
        if !self.has_filtering() {
            return Ok(value);
        }
        if !self.constraints.is_empty() {
            return self.filter_constrained_json(value);
        }
        let defaults = self.prepare_defaults()?;
        Ok(self
            .filter_value(
                value,
                self.include_selection.as_ref(),
                self.exclude_selection.as_ref(),
                true,
                defaults.as_ref(),
            )?
            .unwrap_or(serde_json::Value::Null))
    }

    #[allow(clippy::result_large_err)]
    fn filter_constrained_json(
        &self,
        value: serde_json::Value,
    ) -> Result<serde_json::Value, crate::error::ResponseValidationError> {
        let policies = self
            .constraints
            .iter()
            .chain(std::iter::once(self))
            .map(ResponseProjectionPolicy::new)
            .collect::<Result<Vec<_>, _>>()?;
        // An omitted route naming option keeps the instance's output names.
        // An explicit by_alias option supplies its own alias metadata, including
        // by_alias(false), and therefore controls the final presentation.
        let naming = policies
            .iter()
            .rev()
            .find(|policy| policy.config.aliases.is_some());
        let cursors = policies
            .iter()
            .map(|policy| ResponseProjectionCursor {
                policy,
                include: policy
                    .config
                    .include_selection
                    .as_ref()
                    .map(std::borrow::Cow::Borrowed),
                exclude: policy
                    .config
                    .exclude_selection
                    .as_ref()
                    .map(std::borrow::Cow::Borrowed),
            })
            .collect::<Vec<_>>();
        Ok(filter_constrained_response(value, &cursors, true, naming)?
            .unwrap_or(serde_json::Value::Null))
    }

    #[allow(clippy::result_large_err)]
    fn prepare_defaults(
        &self,
    ) -> Result<
        Option<serde_json::Map<String, serde_json::Value>>,
        crate::error::ResponseValidationError,
    > {
        // Validate configuration even for an empty collection or a scalar body.
        // Otherwise a response's data could determine whether a safety filter runs.
        if self.exclude_unset && self.set_fields.is_none() {
            return Err(crate::error::ResponseValidationError::serialization_failed(
                "response_model_exclude_unset requires set-fields metadata \
                 (use ResponseModelConfig::with_set_fields)",
            ));
        }
        if self.by_alias && self.aliases.is_none() {
            return Err(crate::error::ResponseValidationError::serialization_failed(
                "response_model_by_alias requires alias metadata \
                 (use ResponseModelConfig::with_aliases(...) or \
                  ResponseModelConfig::with_aliases_from::<T>())",
            ));
        }
        if !self.exclude_defaults {
            return Ok(None);
        }
        let provider = self.defaults_json.ok_or_else(|| {
            crate::error::ResponseValidationError::serialization_failed(
                "response_model_exclude_defaults requires defaults metadata \
                 (use ResponseModelConfig::with_defaults_from::<T>() or \
                  ResponseModelConfig::with_defaults_json_provider)",
            )
        })?;
        let defaults =
            provider().map_err(crate::error::ResponseValidationError::serialization_failed)?;
        let serde_json::Value::Object(mut defaults) = defaults else {
            return Err(crate::error::ResponseValidationError::serialization_failed(
                "defaults provider did not return a JSON object",
            ));
        };
        if let Some(aliases) = self.aliases {
            normalize_to_canonical(&mut defaults, aliases)?;
        }
        Ok(Some(defaults))
    }

    #[allow(clippy::result_large_err)]
    fn filter_value(
        &self,
        value: serde_json::Value,
        include: Option<&ResponseFieldSelection>,
        exclude: Option<&ResponseFieldSelection>,
        root_model: bool,
        defaults: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<Option<serde_json::Value>, crate::error::ResponseValidationError> {
        if matches!(exclude, Some(ResponseFieldSelection::All)) {
            return Ok(None);
        }
        let include = include.filter(|selection| !matches!(selection, ResponseFieldSelection::All));
        if !root_model && include.is_none() && exclude.is_none() && !self.exclude_none {
            return Ok(Some(value));
        }
        match value {
            // Optional nested models and sequence elements may be null. They
            // contain no fields to project; only an explicit All exclusion removes them.
            serde_json::Value::Null => Ok(Some(serde_json::Value::Null)),
            serde_json::Value::Object(map) => self
                .filter_object(map, include, exclude, root_model, defaults)
                .map(Some),
            serde_json::Value::Array(values) => self
                .filter_array(values, include, exclude, root_model, defaults)
                .map(Some),
            value => {
                if include.is_some() || exclude.is_some() {
                    return Err(crate::error::ResponseValidationError::serialization_failed(
                        "response selection addresses fields or indices of a scalar value",
                    ));
                }
                Ok(Some(value))
            }
        }
    }

    #[allow(clippy::result_large_err)]
    fn filter_object(
        &self,
        mut map: serde_json::Map<String, serde_json::Value>,
        include: Option<&ResponseFieldSelection>,
        exclude: Option<&ResponseFieldSelection>,
        root_model: bool,
        defaults: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<serde_json::Value, crate::error::ResponseValidationError> {
        let included = include
            .map(ResponseFieldSelection::object_fields)
            .transpose()?;
        let excluded = exclude
            .map(ResponseFieldSelection::object_fields)
            .transpose()?;

        if root_model {
            if let Some(aliases) = self.aliases {
                normalize_to_canonical(&mut map, aliases)?;
            }
            if let Some(set_fields) = self.set_fields.as_ref().filter(|_| self.exclude_unset) {
                map.retain(|key, _| set_fields.contains(key));
            }
            if let Some(include) = &self.include {
                map.retain(|key, _| include.contains(key));
            }
            if let Some(exclude) = &self.exclude {
                map.retain(|key, _| !exclude.contains(key));
            }
            if let Some(defaults) = defaults {
                // Compare whole original fields, before nested selections or null
                // omission could make a changed field appear equal to its default.
                map.retain(|key, value| defaults.get(key) != Some(&*value));
            }
        }

        let mut filtered = serde_json::Map::new();
        for (name, value) in map {
            if self.exclude_none && value.is_null() {
                continue;
            }
            let include = included.and_then(|fields| fields.get(&name));
            if included.is_some() && include.is_none() {
                continue;
            }
            let exclude = excluded.and_then(|fields| fields.get(&name));
            if let Some(value) = self.filter_value(value, include, exclude, false, defaults)? {
                filtered.insert(name, value);
            }
        }
        if root_model
            && self.by_alias
            && let Some(aliases) = self.aliases
        {
            apply_aliases(&mut filtered, aliases)?;
        }
        Ok(serde_json::Value::Object(filtered))
    }

    #[allow(clippy::result_large_err)]
    fn filter_array(
        &self,
        values: Vec<serde_json::Value>,
        include: Option<&ResponseFieldSelection>,
        exclude: Option<&ResponseFieldSelection>,
        root_model: bool,
        defaults: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<serde_json::Value, crate::error::ResponseValidationError> {
        let included = ResponseItemSelection::new(include, values.len())?;
        let excluded = ResponseItemSelection::new(exclude, values.len())?;
        let mut filtered = Vec::with_capacity(values.len());
        for (index, value) in values.into_iter().enumerate() {
            let include_item = included.at(index)?;
            if include.is_some() && include_item.is_none() {
                continue;
            }
            let exclude_item = excluded.at(index)?;
            if let Some(value) = self.filter_value(
                value,
                include_item.as_deref(),
                exclude_item.as_deref(),
                root_model,
                defaults,
            )? {
                filtered.push(value);
            }
        }
        Ok(serde_json::Value::Array(filtered))
    }
}

/// A policy keeps its original field namespace and default baseline.
struct ResponseProjectionPolicy<'a> {
    config: &'a ResponseModelConfig,
    defaults: Option<serde_json::Map<String, serde_json::Value>>,
    canonical_names: std::collections::BTreeMap<&'static str, &'static str>,
    alias_names: std::collections::BTreeMap<&'static str, &'static str>,
}

impl<'a> ResponseProjectionPolicy<'a> {
    #[allow(clippy::result_large_err)]
    fn new(config: &'a ResponseModelConfig) -> Result<Self, crate::error::ResponseValidationError> {
        let aliases = config.aliases.unwrap_or_default();
        Ok(Self {
            config,
            defaults: config.prepare_defaults()?,
            canonical_names: response_field_renames(
                aliases.iter().map(|&(canonical, alias)| (alias, canonical)),
            )?,
            alias_names: response_field_renames(aliases.iter().copied())?,
        })
    }

    fn field_name<'name>(&self, name: &'name str, root_model: bool) -> &'name str {
        if root_model {
            self.canonical_names.get(name).copied().unwrap_or(name)
        } else {
            name
        }
    }

    fn output_name<'name>(&self, name: &'name str) -> &'name str {
        let canonical = self.field_name(name, true);
        if self.config.by_alias {
            self.alias_names
                .get(canonical)
                .copied()
                .unwrap_or(canonical)
        } else {
            canonical
        }
    }
}

struct ResponseProjectionCursor<'a, 'config> {
    policy: &'a ResponseProjectionPolicy<'config>,
    include: Option<std::borrow::Cow<'a, ResponseFieldSelection>>,
    exclude: Option<std::borrow::Cow<'a, ResponseFieldSelection>>,
}

impl ResponseProjectionCursor<'_, '_> {
    fn include(&self) -> Option<&ResponseFieldSelection> {
        self.include
            .as_deref()
            .filter(|selection| !matches!(selection, ResponseFieldSelection::All))
    }
}

/// Intersect policies against one traversal, before any array item is removed
/// or any field is renamed. Every policy uses the same original values.
#[allow(clippy::result_large_err)]
fn filter_constrained_response(
    value: serde_json::Value,
    cursors: &[ResponseProjectionCursor<'_, '_>],
    root_model: bool,
    naming: Option<&ResponseProjectionPolicy<'_>>,
) -> Result<Option<serde_json::Value>, crate::error::ResponseValidationError> {
    if cursors
        .iter()
        .any(|cursor| matches!(cursor.exclude.as_deref(), Some(ResponseFieldSelection::All)))
    {
        return Ok(None);
    }
    if !root_model
        && cursors.iter().all(|cursor| {
            cursor.include().is_none()
                && cursor.exclude.is_none()
                && !cursor.policy.config.exclude_none
        })
    {
        return Ok(Some(value));
    }
    match value {
        serde_json::Value::Null => Ok(Some(serde_json::Value::Null)),
        serde_json::Value::Object(map) => {
            filter_constrained_object(map, cursors, root_model, naming).map(Some)
        }
        serde_json::Value::Array(values) => {
            filter_constrained_array(values, cursors, root_model, naming).map(Some)
        }
        value => {
            if cursors
                .iter()
                .any(|cursor| cursor.include().is_some() || cursor.exclude.is_some())
            {
                return Err(crate::error::ResponseValidationError::serialization_failed(
                    "response selection addresses fields or indices of a scalar value",
                ));
            }
            Ok(Some(value))
        }
    }
}

#[allow(clippy::result_large_err)]
fn filter_constrained_object(
    map: serde_json::Map<String, serde_json::Value>,
    cursors: &[ResponseProjectionCursor<'_, '_>],
    root_model: bool,
    naming: Option<&ResponseProjectionPolicy<'_>>,
) -> Result<serde_json::Value, crate::error::ResponseValidationError> {
    let mut selections = Vec::with_capacity(cursors.len());
    for cursor in cursors {
        if root_model {
            let mut names = std::collections::HashSet::with_capacity(map.len());
            for name in map.keys() {
                let name = cursor.policy.field_name(name, true);
                if !names.insert(name) {
                    return Err(crate::error::ResponseValidationError::serialization_failed(
                        format!("response model alias mapping produces duplicate field '{name}'"),
                    ));
                }
            }
        }
        selections.push((
            cursor
                .include()
                .map(ResponseFieldSelection::object_fields)
                .transpose()?,
            cursor
                .exclude
                .as_deref()
                .map(ResponseFieldSelection::object_fields)
                .transpose()?,
        ));
    }

    let mut filtered = serde_json::Map::new();
    'field: for (wire_name, value) in map {
        let mut children = Vec::with_capacity(cursors.len());
        for (cursor, (included, excluded)) in cursors.iter().zip(&selections) {
            let config = cursor.policy.config;
            let name = cursor.policy.field_name(&wire_name, root_model);
            if (config.exclude_none && value.is_null())
                || (root_model
                    && ((config.exclude_unset
                        && config
                            .set_fields
                            .as_ref()
                            .is_some_and(|fields| !fields.contains(name)))
                        || config
                            .include
                            .as_ref()
                            .is_some_and(|fields| !fields.contains(name))
                        || config
                            .exclude
                            .as_ref()
                            .is_some_and(|fields| fields.contains(name))
                        || cursor
                            .policy
                            .defaults
                            .as_ref()
                            .is_some_and(|defaults| defaults.get(name) == Some(&value))))
            {
                continue 'field;
            }
            let include = included.and_then(|fields| fields.get(name));
            if included.is_some() && include.is_none() {
                continue 'field;
            }
            children.push(ResponseProjectionCursor {
                policy: cursor.policy,
                include: include.map(std::borrow::Cow::Borrowed),
                exclude: excluded
                    .and_then(|fields| fields.get(name))
                    .map(std::borrow::Cow::Borrowed),
            });
        }
        if let Some(value) = filter_constrained_response(value, &children, false, naming)? {
            let name = if root_model {
                naming.map_or(wire_name.as_str(), |policy| policy.output_name(&wire_name))
            } else {
                &wire_name
            }
            .to_owned();
            if filtered.insert(name.clone(), value).is_some() {
                return Err(crate::error::ResponseValidationError::serialization_failed(
                    format!("response model alias mapping produces duplicate field '{name}'"),
                ));
            }
        }
    }
    Ok(serde_json::Value::Object(filtered))
}

#[allow(clippy::result_large_err)]
fn filter_constrained_array(
    values: Vec<serde_json::Value>,
    cursors: &[ResponseProjectionCursor<'_, '_>],
    root_model: bool,
    naming: Option<&ResponseProjectionPolicy<'_>>,
) -> Result<serde_json::Value, crate::error::ResponseValidationError> {
    let selections = cursors
        .iter()
        .map(|cursor| {
            Ok((
                ResponseItemSelection::new(cursor.include(), values.len())?,
                ResponseItemSelection::new(cursor.exclude.as_deref(), values.len())?,
            ))
        })
        .collect::<Result<Vec<_>, crate::error::ResponseValidationError>>()?;
    let mut filtered = Vec::with_capacity(values.len());
    'item: for (index, value) in values.into_iter().enumerate() {
        let mut children = Vec::with_capacity(cursors.len());
        for (cursor, (included, excluded)) in cursors.iter().zip(&selections) {
            let include = included.at(index)?;
            if cursor.include().is_some() && include.is_none() {
                continue 'item;
            }
            children.push(ResponseProjectionCursor {
                policy: cursor.policy,
                include,
                exclude: excluded.at(index)?,
            });
        }
        if let Some(value) = filter_constrained_response(value, &children, root_model, naming)? {
            filtered.push(value);
        }
    }
    Ok(serde_json::Value::Array(filtered))
}

/// An array selector with negative indices resolved against the original length.
struct ResponseItemSelection<'a> {
    all: Option<&'a ResponseFieldSelection>,
    indices: std::collections::BTreeMap<usize, ResponseFieldSelection>,
}

impl<'a> ResponseItemSelection<'a> {
    #[allow(clippy::result_large_err)]
    fn new(
        selection: Option<&'a ResponseFieldSelection>,
        len: usize,
    ) -> Result<Self, crate::error::ResponseValidationError> {
        let Some(selection) = selection else {
            return Ok(Self {
                all: None,
                indices: std::collections::BTreeMap::new(),
            });
        };
        let ResponseFieldSelection::Items { all, indices } = selection else {
            return Err(crate::error::ResponseValidationError::serialization_failed(
                "response selection uses object fields for an array",
            ));
        };
        let mut resolved: std::collections::BTreeMap<usize, ResponseFieldSelection> =
            std::collections::BTreeMap::new();
        for (index, selection) in indices {
            let index = if *index < 0 {
                len.checked_sub(index.unsigned_abs())
            } else {
                usize::try_from(*index).ok().filter(|index| *index < len)
            };
            if let Some(index) = index {
                let selection = match resolved.remove(&index) {
                    Some(previous) => previous.union(selection.clone())?,
                    None => selection.clone(),
                };
                resolved.insert(index, selection);
            }
        }
        Ok(Self {
            all: all.as_deref(),
            indices: resolved,
        })
    }

    #[allow(clippy::result_large_err)]
    fn at(
        &self,
        index: usize,
    ) -> Result<
        Option<std::borrow::Cow<'_, ResponseFieldSelection>>,
        crate::error::ResponseValidationError,
    > {
        Ok(match (self.all, self.indices.get(&index)) {
            (Some(all), Some(specific)) => Some(std::borrow::Cow::Owned(
                all.clone().union(specific.clone())?,
            )),
            (Some(selection), None) | (None, Some(selection)) => {
                Some(std::borrow::Cow::Borrowed(selection))
            }
            (None, None) => None,
        })
    }
}

#[allow(clippy::result_large_err)]
fn normalize_to_canonical(
    map: &mut serde_json::Map<String, serde_json::Value>,
    aliases: &[(&'static str, &'static str)],
) -> Result<(), crate::error::ResponseValidationError> {
    rename_response_fields(
        map,
        aliases.iter().map(|&(canonical, alias)| (alias, canonical)),
    )
}

#[allow(clippy::result_large_err)]
fn apply_aliases(
    map: &mut serde_json::Map<String, serde_json::Value>,
    aliases: &[(&'static str, &'static str)],
) -> Result<(), crate::error::ResponseValidationError> {
    rename_response_fields(map, aliases.iter().copied())
}

/// Rename each original key exactly once. An alias may be another field's
/// canonical name; rewriting in place would move that value again and could
/// let it escape exclusions on its actual canonical field.
#[allow(clippy::result_large_err)]
fn rename_response_fields(
    map: &mut serde_json::Map<String, serde_json::Value>,
    renames: impl IntoIterator<Item = (&'static str, &'static str)>,
) -> Result<(), crate::error::ResponseValidationError> {
    let names = response_field_renames(renames)?;
    let mut renamed = serde_json::Map::new();
    for (name, value) in std::mem::take(map) {
        let target = names.get(name.as_str()).copied();
        let name = target.map_or(name, str::to_owned);
        if renamed.contains_key(&name) {
            return Err(crate::error::ResponseValidationError::serialization_failed(
                format!("response model alias mapping produces duplicate field '{name}'"),
            ));
        }
        renamed.insert(name, value);
    }
    *map = renamed;
    Ok(())
}

#[allow(clippy::result_large_err)]
fn response_field_renames(
    renames: impl IntoIterator<Item = (&'static str, &'static str)>,
) -> Result<
    std::collections::BTreeMap<&'static str, &'static str>,
    crate::error::ResponseValidationError,
> {
    let mut names = std::collections::BTreeMap::new();
    for (source, target) in renames {
        if let Some(previous) = names.insert(source, target)
            && previous != target
        {
            return Err(crate::error::ResponseValidationError::serialization_failed(
                format!("response model alias metadata maps field '{source}' to multiple names"),
            ));
        }
    }

    Ok(names)
}

/// Trait for types that can be validated as response models.
///
/// This allows custom validation logic to be applied before serialization.
/// Types implementing this trait can verify that the response data is valid
/// according to the declared response model.
///
/// Serializable types implementing [`crate::validation::Validate`] receive an
/// implementation automatically. Use `#[derive(Validate)]` to reuse the same
/// constraints for request and response models. A model without `Validate` can
/// implement this trait directly to provide response-specific validation.
pub trait ResponseModel: Serialize {
    /// Validate the response model before serialization.
    ///
    /// Returns Ok(()) if valid, or a validation error if invalid.
    #[allow(clippy::result_large_err)] // Error provides detailed validation context
    fn validate(&self) -> Result<(), crate::error::ResponseValidationError>;

    /// Get the model name for error messages.
    fn model_name() -> &'static str {
        std::any::type_name::<Self>()
    }
}

impl<T: Serialize + crate::validation::Validate> ResponseModel for T {
    #[allow(clippy::result_large_err)] // Matches the ResponseModel contract.
    fn validate(&self) -> Result<(), crate::error::ResponseValidationError> {
        crate::validation::Validate::validate(self).map_err(|errors| {
            let mut errors = errors.errors;
            for error in &mut errors {
                match error.loc.first().and_then(crate::error::LocItem::as_str) {
                    Some("body") => error.loc[0] = crate::error::LocItem::field("response"),
                    Some("response") => {}
                    _ => error
                        .loc
                        .insert(0, crate::error::LocItem::field("response")),
                }
            }
            crate::error::ResponseValidationError::new()
                .with_summary(format!("Invalid response model {}", Self::model_name()))
                .with_errors(errors)
        })
    }
}

/// A validated response with its configuration.
///
/// This wraps a response value with its model configuration, ensuring
/// the response is validated and filtered before sending.
///
/// # Examples
///
/// ```
/// use fastapi_core::{ValidatedResponse, ResponseModelConfig};
/// use fastapi_macros::Validate;
/// use serde::Serialize;
///
/// #[derive(Serialize, Validate)]
/// struct User {
///     #[validate(range(min = 1))]
///     id: i64,
///     name: String,
///     email: String,
///     password_hash: String,
/// }
///
/// let user = User {
///     id: 1,
///     name: "Alice".to_string(),
///     email: "alice@example.com".to_string(),
///     password_hash: "secret123".to_string(),
/// };
///
/// // Create a validated response that excludes the password
/// let response = ValidatedResponse::new(user)
///     .with_config(ResponseModelConfig::new()
///         .exclude(["password_hash"].into_iter().map(String::from).collect()));
/// ```
///
/// Validation runs before serialization and field filtering. Invalid models
/// produce a generic 500 response; an application's registered
/// [`crate::error::ResponseValidationError`] handler can inspect the details.
#[derive(Debug)]
pub struct ValidatedResponse<T> {
    /// The response value.
    pub value: T,
    /// The serialization configuration.
    pub config: ResponseModelConfig,
}

impl<T> ValidatedResponse<T> {
    /// Create a new validated response.
    #[must_use]
    pub fn new(value: T) -> Self {
        Self {
            value,
            config: ResponseModelConfig::default(),
        }
    }

    /// Set the serialization configuration.
    #[must_use]
    pub fn with_config(mut self, config: ResponseModelConfig) -> Self {
        self.config = config;
        self
    }
}

impl<T: ResponseModel> ValidatedResponse<T> {
    fn try_into_response(self) -> Result<Response, Box<crate::error::ResponseValidationError>> {
        ResponseModel::validate(&self.value).map_err(Box::new)?;

        let serialization_error = |error: serde_json::Error| {
            Box::new(crate::error::ResponseValidationError::serialization_failed(
                error.to_string(),
            ))
        };
        let json_value = serde_json::to_value(&self.value).map_err(serialization_error)?;
        let filtered = self.config.filter_json(json_value).map_err(Box::new)?;
        let bytes = serde_json::to_vec(&filtered).map_err(serialization_error)?;

        Ok(Response::ok()
            .header("content-type", b"application/json".to_vec())
            .body(ResponseBody::Bytes(bytes)))
    }
}

impl<M: ResponseModel + serde::de::DeserializeOwned> ValidatedResponse<M> {
    /// Build a public response model from another serializable representation.
    ///
    /// Serde first serializes the source, then reads the declared model using
    /// its deserialization names, defaults and unknown-field policy. Only the
    /// resulting model is validated and written to the HTTP response.
    #[allow(clippy::result_large_err)]
    pub fn project_from(source: &impl Serialize) -> Result<Self, crate::ResponseValidationError> {
        let bytes = serde_json::to_vec(source)
            .map_err(|err| crate::ResponseValidationError::serialization_failed(err.to_string()))?;
        serde_json::from_slice(&bytes)
            .map(Self::new)
            .map_err(|err| crate::ResponseValidationError::model_validation_failed(err.to_string()))
    }
}

/// Converts a route result to its explicitly declared response model.
/// The handler error and explicit response branches retain their normal dispatch.
/// Exact model values and `ValidatedResponse<M>` retain their Rust value and
/// require only the output contract. JSON sources instead project through the
/// declared model's deserialization contract.
#[doc(hidden)]
pub trait IntoModelResponse<M> {
    type Output: IntoResponse;

    fn into_model_response(self) -> Self::Output;
}

// An already-typed model is authoritative: it needs validation and output
// serialization, not a second pass through its possibly different input codec.
impl<M: ResponseModel> IntoModelResponse<M> for M {
    type Output = ValidatedResponse<M>;

    fn into_model_response(self) -> Self::Output {
        ValidatedResponse::new(self)
    }
}

impl<M: ResponseModel> IntoModelResponse<M> for ValidatedResponse<M> {
    type Output = Self;

    fn into_model_response(self) -> Self::Output {
        self
    }
}

impl<S, M> IntoModelResponse<M> for crate::Json<S>
where
    S: Serialize,
    M: ResponseModel + serde::de::DeserializeOwned,
{
    type Output = Result<ValidatedResponse<M>, crate::ResponseValidationError>;

    fn into_model_response(self) -> Self::Output {
        ValidatedResponse::project_from(&self.0)
    }
}

impl<M: ResponseModel + serde::de::DeserializeOwned> IntoModelResponse<M> for serde_json::Value {
    type Output = Result<ValidatedResponse<M>, crate::ResponseValidationError>;

    fn into_model_response(self) -> Self::Output {
        serde_json::from_value(self)
            .map(ValidatedResponse::new)
            .map_err(|err| crate::ResponseValidationError::model_validation_failed(err.to_string()))
    }
}

impl<M> IntoModelResponse<M> for Response {
    type Output = Self;

    fn into_model_response(self) -> Self::Output {
        self
    }
}

impl<M, T: IntoModelResponse<M>, E: IntoResponse + 'static> IntoModelResponse<M> for Result<T, E> {
    type Output = Result<T::Output, E>;

    fn into_model_response(self) -> Self::Output {
        self.map(T::into_model_response)
    }
}

/// Attach route-level serialization options to a successfully projected model.
/// Generated routes build the options only for a model value, preserving error
/// dispatch and explicit responses, including those inside nested Results.
/// Instance policies remain independent constraints on the original values and
/// array indices. Route options can narrow output without undoing earlier filters.
#[doc(hidden)]
pub trait ConfigureModelResponse: Sized {
    #[must_use]
    fn configure_model_response(self, config: impl FnOnce() -> ResponseModelConfig) -> Self;
}

impl<T> ConfigureModelResponse for ValidatedResponse<T> {
    fn configure_model_response(mut self, config: impl FnOnce() -> ResponseModelConfig) -> Self {
        self.config = self.config.constrained_by(config());
        self
    }
}

impl ConfigureModelResponse for Response {
    fn configure_model_response(self, _config: impl FnOnce() -> ResponseModelConfig) -> Self {
        self
    }
}

impl<T: ConfigureModelResponse, E> ConfigureModelResponse for Result<T, E> {
    fn configure_model_response(self, config: impl FnOnce() -> ResponseModelConfig) -> Self {
        self.map(|value| value.configure_model_response(config))
    }
}

impl<T: ResponseModel> IntoResponse for ValidatedResponse<T> {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        Some(documented_body("application/json", None))
    }

    fn into_response(self) -> Response {
        self.try_into_response()
            .unwrap_or_else(|error| (*error).into_response())
    }

    fn into_response_with_context(
        self,
        ctx: &crate::context::RequestContext,
        req: &crate::request::Request,
    ) -> Response {
        match self.try_into_response() {
            Ok(response) => apply_value_response(response, ctx, None),
            Err(error) => crate::app::resolve_exception_or_into_response(ctx, req, *error),
        }
    }

    fn into_response_with_status(
        self,
        ctx: &crate::context::RequestContext,
        req: &crate::request::Request,
        status: StatusCode,
    ) -> Response {
        match self.try_into_response() {
            Ok(response) => apply_value_response(response, ctx, Some(status)),
            Err(error) => crate::app::resolve_exception_or_into_response(ctx, req, *error),
        }
    }
}

/// Macro helper for creating validated responses with field exclusion.
///
/// This is a convenience wrapper that excludes specified fields from the response.
#[must_use]
pub fn exclude_fields<T: ResponseModel>(value: T, fields: &[&str]) -> ValidatedResponse<T> {
    ValidatedResponse::new(value).with_config(
        ResponseModelConfig::new().exclude(fields.iter().map(|s| (*s).to_string()).collect()),
    )
}

/// Macro helper for creating validated responses with field inclusion.
///
/// This is a convenience wrapper that only includes specified fields in the response.
#[must_use]
pub fn include_fields<T: ResponseModel>(value: T, fields: &[&str]) -> ValidatedResponse<T> {
    ValidatedResponse::new(value).with_config(
        ResponseModelConfig::new().include(fields.iter().map(|s| (*s).to_string()).collect()),
    )
}

// ============================================================================
// Conditional requests and representation preconditions
// ============================================================================

/// An invalid application-supplied entity tag.
///
/// Validators must be complete quoted entity tags, optionally prefixed by the
/// case-sensitive `W/` marker. This is a server configuration error, distinct
/// from a malformed conditional request field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidEntityTag;

impl fmt::Display for InvalidEntityTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Invalid representation entity tag")
    }
}

impl std::error::Error for InvalidEntityTag {}

impl IntoResponse for InvalidEntityTag {
    fn into_response(self) -> Response {
        crate::HttpError::internal()
            .with_detail(self.to_string())
            .into_response()
    }
}

/// A malformed entity-tag precondition supplied by the client.
///
/// Date conditions with invalid syntax or multiple occurrences are ignored.
/// Entity-tag conditions reject malformed syntax instead of silently allowing
/// a state-changing request to proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreconditionError {
    /// `If-Match` is not a valid wildcard or entity-tag list.
    InvalidIfMatch,
    /// `If-None-Match` is not a valid wildcard or entity-tag list.
    InvalidIfNoneMatch,
}

impl fmt::Display for PreconditionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidIfMatch => "Invalid If-Match entity-tag condition",
            Self::InvalidIfNoneMatch => "Invalid If-None-Match entity-tag condition",
        })
    }
}

impl std::error::Error for PreconditionError {}

impl IntoResponse for PreconditionError {
    fn into_response(self) -> Response {
        crate::HttpError::bad_request()
            .with_detail(self.to_string())
            .into_response()
            .header("Cache-Control", b"no-store".to_vec())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EntityTag {
    bytes: Vec<u8>,
    weak: bool,
}

impl EntityTag {
    fn parse(value: &[u8]) -> Result<Self, InvalidEntityTag> {
        let value = trim_conditional_ows(value);
        let (tag, consumed) = Self::parse_prefix(value)?;
        if consumed != value.len() {
            return Err(InvalidEntityTag);
        }
        Ok(tag)
    }

    fn parse_prefix(value: &[u8]) -> Result<(Self, usize), InvalidEntityTag> {
        let weak = value.starts_with(b"W/");
        let start = if weak { 2 } else { 0 };
        if value.get(start) != Some(&b'"') {
            return Err(InvalidEntityTag);
        }
        let mut end = start + 1;
        while let Some(&byte) = value.get(end) {
            if byte == b'"' {
                return Ok((
                    Self {
                        bytes: value[..=end].to_vec(),
                        weak,
                    },
                    end + 1,
                ));
            }
            // opaque-tag is not a quoted-string: commas and backslashes are
            // literal bytes; quotes cannot be backslash-escaped. obs-text is
            // valid even when the field is not UTF-8.
            if byte < 0x21 || byte == 0x7f {
                return Err(InvalidEntityTag);
            }
            end += 1;
        }
        Err(InvalidEntityTag)
    }

    fn opaque(&self) -> &[u8] {
        let start = if self.weak { 3 } else { 1 };
        &self.bytes[start..self.bytes.len() - 1]
    }

    fn matches(&self, current: &Self, strong: bool) -> bool {
        (!strong || (!self.weak && !current.weak)) && self.opaque() == current.opaque()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntityTagCondition {
    Any,
    Tags(Vec<EntityTag>),
}

impl EntityTagCondition {
    fn parse(fields: &[&[u8]]) -> Result<Self, InvalidEntityTag> {
        if fields.len() == 1 && trim_conditional_ows(fields[0]) == b"*" {
            return Ok(Self::Any);
        }
        let mut tags = Vec::new();
        for &field in fields {
            let mut rest = trim_conditional_ows(field);
            while !rest.is_empty() {
                // HTTP list syntax allows empty members, including an empty
                // list. Presence still suppresses the corresponding date.
                if let Some(next) = rest.strip_prefix(b",") {
                    rest = trim_conditional_ows(next);
                    continue;
                }
                let (tag, consumed) = EntityTag::parse_prefix(rest)?;
                tags.push(tag);
                rest = trim_conditional_ows(&rest[consumed..]);
                if let Some(next) = rest.strip_prefix(b",") {
                    rest = trim_conditional_ows(next);
                } else if !rest.is_empty() {
                    return Err(InvalidEntityTag);
                }
            }
        }
        Ok(Self::Tags(tags))
    }

    fn matches(&self, current: &RepresentationValidators, strong: bool) -> bool {
        if !current.exists {
            return false;
        }
        match self {
            Self::Any => true,
            Self::Tags(tags) => current
                .etag
                .as_ref()
                .is_some_and(|current| tags.iter().any(|tag| tag.matches(current, strong))),
        }
    }
}

/// Current existence and validators of the representation selected by a route.
///
/// Existence is independent of whether an ETag or modification time is known.
/// Construct this snapshot from the same resource state that will be read or
/// changed. For writes, retain the application's lock or transaction across
/// snapshot creation, [`RequestPreconditions::evaluate`], and mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepresentationValidators {
    exists: bool,
    etag: Option<EntityTag>,
    last_modified: Option<i64>,
}

impl RepresentationValidators {
    /// A selected representation exists, with no validators known yet.
    #[must_use]
    pub fn existing() -> Self {
        Self {
            exists: true,
            etag: None,
            last_modified: None,
        }
    }

    /// No current representation exists at the target.
    ///
    /// Use this when normal request checks permit creation. A missing-resource
    /// retrieval should return its ordinary 404 before evaluating conditions.
    #[must_use]
    pub fn absent() -> Self {
        Self {
            exists: false,
            etag: None,
            last_modified: None,
        }
    }

    /// Attach a complete valid entity tag, preserving opaque bytes.
    ///
    /// Adding validators never changes existence. An absent representation
    /// cannot satisfy `If-Match`, even if stale validators were attached.
    pub fn with_etag(mut self, value: impl AsRef<[u8]>) -> Result<Self, InvalidEntityTag> {
        self.etag = Some(EntityTag::parse(value.as_ref())?);
        Ok(self)
    }

    /// Attach a modification time, compared at HTTP's whole-second precision.
    #[must_use]
    pub fn with_last_modified(mut self, time: std::time::SystemTime) -> Self {
        self.last_modified = conditional_seconds(time);
        self
    }

    /// Whether the selected representation currently exists.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.exists
    }

    /// The complete entity tag, including quotes and any weak marker.
    #[must_use]
    pub fn etag(&self) -> Option<&[u8]> {
        self.etag.as_ref().map(|tag| tag.bytes.as_slice())
    }
}

/// Result of checking conditions against the current representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "check the decision before reading or changing the selected representation"]
pub enum PreconditionDecision {
    /// The operation can proceed while the evaluated resource state is current.
    Proceed,
    /// GET or HEAD can return a bodyless 304 with current cache metadata.
    NotModified,
    /// The operation must not run; return 412.
    PreconditionFailed,
}

impl PreconditionDecision {
    /// Status for a request that must not proceed, or `None` when it may run.
    #[must_use]
    pub fn status(self) -> Option<StatusCode> {
        match self {
            Self::Proceed => None,
            Self::NotModified => Some(StatusCode::NOT_MODIFIED),
            Self::PreconditionFailed => Some(StatusCode::PRECONDITION_FAILED),
        }
    }
}

/// Parsed HTTP preconditions, usable as a generated-route extractor.
///
/// Parsing does not access or modify the resource. After authentication and
/// normal request checks, evaluate against the selected resource's current
/// [`RepresentationValidators`]. A write must keep the same lock/transaction
/// held until mutation completes; this type does not provide a database lock
/// or an atomic compare-and-swap by itself.
///
/// `If-Match` precedes `If-Unmodified-Since`, followed by `If-None-Match` and
/// the GET/HEAD-only `If-Modified-Since`. A supplied entity-tag field suppresses
/// its date counterpart even when its list is empty. Invalid or repeated date
/// fields are ignored. OPTIONS and TRACE ignore preconditions entirely. The
/// framework's method type does not currently represent CONNECT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestPreconditions {
    method: crate::request::Method,
    if_match: Option<EntityTagCondition>,
    if_none_match: Option<EntityTagCondition>,
    if_unmodified_since: Option<i64>,
    if_modified_since: Option<i64>,
}

impl RequestPreconditions {
    /// Parse all original field occurrences without consuming the request body.
    pub fn parse(request: &crate::Request) -> Result<Self, PreconditionError> {
        Self::parse_fields(request.method(), |name| {
            request.headers().get_all(name).collect()
        })
    }

    /// Parse an ordered header list, retaining repeated field semantics.
    pub fn from_headers(
        method: crate::request::Method,
        headers: &[(String, Vec<u8>)],
    ) -> Result<Self, PreconditionError> {
        Self::parse_fields(method, |name| {
            headers
                .iter()
                .filter(|(field, _)| field.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_slice())
                .collect()
        })
    }

    /// Whether the request supplies an `If-Match` condition, including an empty list.
    ///
    /// Applications can require this for update endpoints. Its absence otherwise
    /// means that the request does not require an entity-tag match.
    #[must_use]
    pub fn has_if_match(&self) -> bool {
        self.if_match.is_some()
    }

    /// Whether the request supplies an `If-None-Match` condition.
    #[must_use]
    pub fn has_if_none_match(&self) -> bool {
        self.if_none_match.is_some()
    }

    fn parse_fields<'a>(
        method: crate::request::Method,
        fields: impl Fn(&str) -> Vec<&'a [u8]>,
    ) -> Result<Self, PreconditionError> {
        let mut conditions = Self {
            method,
            if_match: None,
            if_none_match: None,
            if_unmodified_since: None,
            if_modified_since: None,
        };
        if !conditional_representation_method(method) {
            return Ok(conditions);
        }
        let if_match = fields("if-match");
        if !if_match.is_empty() {
            conditions.if_match = Some(
                EntityTagCondition::parse(&if_match)
                    .map_err(|_| PreconditionError::InvalidIfMatch)?,
            );
        }
        let if_none_match = fields("if-none-match");
        if !if_none_match.is_empty() {
            conditions.if_none_match = Some(
                EntityTagCondition::parse(&if_none_match)
                    .map_err(|_| PreconditionError::InvalidIfNoneMatch)?,
            );
        }
        if conditions.if_match.is_none() {
            conditions.if_unmodified_since = conditional_date(&fields("if-unmodified-since"));
        }
        if conditions.if_none_match.is_none()
            && matches!(method, crate::Method::Get | crate::Method::Head)
        {
            conditions.if_modified_since = conditional_date(&fields("if-modified-since"));
        }
        Ok(conditions)
    }

    /// Evaluate without side effects against the currently selected resource.
    ///
    /// Failed `If-None-Match` returns 304 only for GET/HEAD, otherwise 412.
    /// Missing validators do not imply an absent resource: wildcard conditions
    /// use existence, while a concrete tag requires an available matching tag.
    pub fn evaluate(&self, current: &RepresentationValidators) -> PreconditionDecision {
        if !conditional_representation_method(self.method) {
            return PreconditionDecision::Proceed;
        }
        if let Some(condition) = &self.if_match {
            if !condition.matches(current, true) {
                return PreconditionDecision::PreconditionFailed;
            }
        } else if current.exists
            && current
                .last_modified
                .zip(self.if_unmodified_since)
                .is_some_and(|(modified, limit)| modified > limit)
        {
            return PreconditionDecision::PreconditionFailed;
        }
        if let Some(condition) = &self.if_none_match {
            if condition.matches(current, false) {
                return if matches!(self.method, crate::Method::Get | crate::Method::Head) {
                    PreconditionDecision::NotModified
                } else {
                    PreconditionDecision::PreconditionFailed
                };
            }
        } else if current.exists
            && current
                .last_modified
                .zip(self.if_modified_since)
                .is_some_and(|(modified, limit)| modified <= limit)
        {
            return PreconditionDecision::NotModified;
        }
        PreconditionDecision::Proceed
    }
}

impl crate::FromRequest for RequestPreconditions {
    type Error = PreconditionError;

    async fn from_request(
        _ctx: &crate::RequestContext,
        request: &mut crate::Request,
    ) -> Result<Self, Self::Error> {
        Self::parse(request)
    }
}

fn conditional_representation_method(method: crate::Method) -> bool {
    !matches!(method, crate::Method::Options | crate::Method::Trace)
}

fn trim_conditional_ows(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .position(|&byte| !matches!(byte, b' ' | b'\t'))
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|&byte| !matches!(byte, b' ' | b'\t'))
        .map_or(start, |index| index + 1);
    &value[start..end]
}

fn conditional_date(fields: &[&[u8]]) -> Option<i64> {
    let [value] = fields else {
        return None;
    };
    std::str::from_utf8(trim_conditional_ows(value))
        .ok()
        .and_then(crate::static_files::parse_http_date)
}

fn conditional_seconds(time: std::time::SystemTime) -> Option<i64> {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).ok(),
        Err(error) => {
            let duration = error.duration();
            let seconds = i64::try_from(duration.as_secs()).ok()?;
            seconds
                .checked_neg()?
                .checked_sub(i64::from(duration.subsec_nanos() != 0))
        }
    }
}

/// Build an existing-representation snapshot for successful response adapters.
pub(crate) fn response_validators(
    response: &Response,
) -> Result<RepresentationValidators, InvalidEntityTag> {
    let mut current = RepresentationValidators::existing();
    let mut etags = response
        .headers()
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("etag"));
    if let Some((_, tag)) = etags.next() {
        if etags.next().is_some() {
            return Err(InvalidEntityTag);
        }
        current = current.with_etag(tag)?;
    }
    let dates: Vec<_> = response
        .headers()
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("last-modified"))
        .map(|(_, value)| value.as_slice())
        .collect();
    current.last_modified = conditional_date(&dates);
    Ok(current)
}

/// Drop the previous payload while retaining validators and response metadata.
pub(crate) fn conditional_response(response: Response, status: StatusCode) -> Response {
    let (_, mut headers, _) = response.into_parts();
    headers.retain(|(name, _)| {
        !matches!(
            name.to_ascii_lowercase().as_str(),
            "content-length"
                | "transfer-encoding"
                | "trailer"
                | "content-range"
                | "content-type"
                | "content-encoding"
                | "content-disposition"
                | "content-md5"
                | "content-digest"
                | "digest"
        ) && (status == StatusCode::NOT_MODIFIED
            || (!name.eq_ignore_ascii_case("cache-control")
                && !name.eq_ignore_ascii_case("expires")))
    });
    let response = Response::with_status(status).rebuild_with_headers(headers);
    if status == StatusCode::NOT_MODIFIED {
        response
    } else {
        response.header("Cache-Control", b"no-store".to_vec())
    }
}

/// Check an `If-None-Match` header value against an ETag.
///
/// Returns `true` if the condition is met (i.e., the resource HAS changed and the
/// full response should be sent). Returns `false` only for a matching valid
/// condition and validator. Invalid syntax is a cache miss (`true`), never a
/// claim that a cached representation is current. Use [`RequestPreconditions`]
/// for typed malformed-request rejections and all mutation conditions; this
/// legacy cache predicate cannot report a 400 error.
///
/// Handles:
/// - `*` wildcard (matches any ETag)
/// - Multiple comma-separated ETags
/// - Weak ETag comparison (W/ prefix stripped for comparison)
///
/// # Example
///
/// ```ignore
/// use fastapi_core::response::check_if_none_match;
///
/// let current_etag = "\"abc123\"";
/// let if_none_match = "\"abc123\"";
/// // Returns false: ETag matches, so send 304
/// assert!(!check_if_none_match(if_none_match, current_etag));
/// ```
pub fn check_if_none_match(if_none_match: &str, current_etag: &str) -> bool {
    let Ok(current) = RepresentationValidators::existing().with_etag(current_etag) else {
        return true;
    };
    EntityTagCondition::parse(&[if_none_match.as_bytes()])
        .map_or(true, |condition| !condition.matches(&current, false))
}

/// Check an `If-Match` header value against an ETag.
///
/// Returns `true` if the precondition is met (the resource matches and the
/// request should proceed). Returns `false` if a 412 Precondition Failed
/// should be returned.
///
/// Uses strong comparison (W/ weak ETags never match). Invalid syntax returns
/// false. Prefer [`RequestPreconditions`] for typed request rejections and
/// checking a resource atomically before mutation.
pub fn check_if_match(if_match: &str, current_etag: &str) -> bool {
    let Ok(current) = RepresentationValidators::existing().with_etag(current_etag) else {
        return false;
    };
    EntityTagCondition::parse(&[if_match.as_bytes()])
        .is_ok_and(|condition| condition.matches(&current, true))
}

/// Evaluate conditional request headers against a response and return the
/// appropriate response (304, 412, or the original).
///
/// Applies only to GET/HEAD responses with status 200 or 206. Other methods and
/// statuses pass through unchanged. This function runs after a response has
/// been prepared and cannot prevent or undo a mutation; write handlers must use
/// [`RequestPreconditions::evaluate`] while holding their resource lock or
/// transaction before changing state.
///
/// # Arguments
///
/// * `request_headers` - Iterator of (name, value) pairs from the request
/// * `method` - The HTTP method
/// * `response` - The prepared 200/206 representation, with any available
///   ETag and Last-Modified metadata. Wildcards do not require an ETag.
///
/// # Returns
///
/// Either the original response or a bodyless 304/412 with current metadata.
/// Malformed entity-tag conditions return 400; invalid response validators are
/// server configuration errors. A 304 retains cache policy, Vary, validators,
/// cookies and security headers while dropping payload framing and metadata.
pub fn apply_conditional(
    request_headers: &[(String, Vec<u8>)],
    method: crate::request::Method,
    response: Response,
) -> Response {
    if !matches!(method, crate::Method::Get | crate::Method::Head)
        || !matches!(
            response.status(),
            StatusCode::OK | StatusCode::PARTIAL_CONTENT
        )
    {
        return response;
    }
    let conditions = match RequestPreconditions::from_headers(method, request_headers) {
        Ok(conditions) => conditions,
        Err(error) => return error.into_response(),
    };
    let current = match response_validators(&response) {
        Ok(current) => current,
        Err(error) => return error.into_response(),
    };
    match conditions.evaluate(&current).status() {
        Some(status) => conditional_response(response, status),
        None => response,
    }
}

// ============================================================================
// Link Header (RFC 8288)
// ============================================================================

/// Link relation type per RFC 8288.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkRel {
    /// The current resource.
    Self_,
    /// Next page in a paginated collection.
    Next,
    /// Previous page in a paginated collection.
    Prev,
    /// First page in a paginated collection.
    First,
    /// Last page in a paginated collection.
    Last,
    /// A related resource.
    Related,
    /// An alternate representation.
    Alternate,
    /// Custom relation type.
    Custom(String),
}

impl fmt::Display for LinkRel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Self_ => write!(f, "self"),
            Self::Next => write!(f, "next"),
            Self::Prev => write!(f, "prev"),
            Self::First => write!(f, "first"),
            Self::Last => write!(f, "last"),
            Self::Related => write!(f, "related"),
            Self::Alternate => write!(f, "alternate"),
            Self::Custom(s) => write!(f, "{s}"),
        }
    }
}

/// A single link entry in a Link header.
#[derive(Debug, Clone)]
pub struct Link {
    url: String,
    rel: LinkRel,
    title: Option<String>,
    media_type: Option<String>,
}

impl Link {
    /// Create a new link with the given URL and relation.
    pub fn new(url: impl Into<String>, rel: LinkRel) -> Self {
        Self {
            url: url.into(),
            rel,
            title: None,
            media_type: None,
        }
    }

    /// Set the title parameter.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the type parameter (media type).
    #[must_use]
    pub fn media_type(mut self, media_type: impl Into<String>) -> Self {
        self.media_type = Some(media_type.into());
        self
    }
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{}>; rel=\"{}\"", self.url, self.rel)?;
        if let Some(ref title) = self.title {
            write!(f, "; title=\"{title}\"")?;
        }
        if let Some(ref mt) = self.media_type {
            write!(f, "; type=\"{mt}\"")?;
        }
        Ok(())
    }
}

/// Builder for constructing RFC 8288 Link headers.
///
/// Supports multiple links in a single header value, pagination helpers,
/// and custom relation types.
///
/// # Example
///
/// ```
/// use fastapi_core::{LinkHeader, LinkRel};
///
/// let header = LinkHeader::new()
///     .link("https://api.example.com/users?page=2", LinkRel::Next)
///     .link("https://api.example.com/users?page=1", LinkRel::Prev)
///     .link("https://api.example.com/users?page=1", LinkRel::First)
///     .link("https://api.example.com/users?page=5", LinkRel::Last);
///
/// assert!(header.to_string().contains("rel=\"next\""));
/// ```
#[derive(Debug, Clone, Default)]
pub struct LinkHeader {
    links: Vec<Link>,
}

impl LinkHeader {
    /// Create an empty link header builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a link with the given URL and relation.
    #[must_use]
    pub fn link(mut self, url: impl Into<String>, rel: LinkRel) -> Self {
        self.links.push(Link::new(url, rel));
        self
    }

    /// Add a fully configured [`Link`] entry.
    #[must_use]
    #[allow(clippy::should_implement_trait)]
    pub fn add(mut self, link: Link) -> Self {
        self.links.push(link);
        self
    }

    /// Add pagination links from page/per_page/total parameters.
    ///
    /// Generates `first`, `last`, `next`, `prev`, and `self` links
    /// using the given base URL and query parameters.
    #[must_use]
    pub fn paginate(self, base_url: &str, page: u64, per_page: u64, total: u64) -> Self {
        let last_page = if total == 0 {
            1
        } else {
            total.div_ceil(per_page)
        };
        let sep = if base_url.contains('?') { '&' } else { '?' };

        let mut h = self.link(
            format!("{base_url}{sep}page={page}&per_page={per_page}"),
            LinkRel::Self_,
        );
        h = h.link(
            format!("{base_url}{sep}page=1&per_page={per_page}"),
            LinkRel::First,
        );
        h = h.link(
            format!("{base_url}{sep}page={last_page}&per_page={per_page}"),
            LinkRel::Last,
        );
        if page > 1 {
            h = h.link(
                format!("{base_url}{sep}page={}&per_page={per_page}", page - 1),
                LinkRel::Prev,
            );
        }
        if page < last_page {
            h = h.link(
                format!("{base_url}{sep}page={}&per_page={per_page}", page + 1),
                LinkRel::Next,
            );
        }
        h
    }

    /// Returns true if no links have been added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }

    /// Returns the number of links.
    #[must_use]
    pub fn len(&self) -> usize {
        self.links.len()
    }

    /// Convert to the header value string (RFC 8288 format).
    #[must_use]
    pub fn to_header_value(&self) -> String {
        self.to_string()
    }

    /// Apply this Link header to a response.
    pub fn apply(self, response: Response) -> Response {
        if self.is_empty() {
            return response;
        }
        response.header("link", self.to_string().into_bytes())
    }
}

impl fmt::Display for LinkHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, link) in self.links.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{link}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::HttpError;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn response_context_shares_scoped_edits_and_commits_them_once() {
        let ctx = crate::RequestContext::new(asupersync::Cx::for_testing(), 1);
        let cloned = ctx.clone();
        let scoped = ctx.with_security_scopes(&["items:write"]);
        ctx.response().set_status(StatusCode::CREATED);
        cloned
            .response()
            .append_header("x-order", b"cloned".to_vec());
        scoped
            .response()
            .append_header("x-order", b"scoped".to_vec());
        let request = crate::Request::new(crate::Method::Get, "/");

        let response = "created".into_response_with_context(&ctx, &request);
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            response
                .headers()
                .iter()
                .filter(|(name, _)| name == "x-order")
                .map(|(_, value)| value.as_slice())
                .collect::<Vec<_>>(),
            [b"cloned".as_slice(), b"scoped".as_slice()]
        );
        assert_eq!(scoped.response().status(), None);

        // Retained handles cannot mutate already converted response metadata or
        // cause a second wrapper conversion to repeat cookies and other headers.
        scoped.response().set_status(StatusCode::ACCEPTED);
        cloned
            .response()
            .set_cookie(SetCookie::new("late", "ignored"));
        let again = "second".into_response_with_context(&ctx, &request);
        assert_eq!(again.status(), StatusCode::OK);
        assert_eq!(again.headers().len(), 1);
        assert_eq!(again.headers()[0].0, "content-type");

        let untouched = crate::RequestContext::new(asupersync::Cx::for_testing(), 2);
        let _ = "unchanged".into_response_with_context(&untouched, &request);
        untouched.response().set_status(StatusCode::ACCEPTED);
        assert_eq!(untouched.response().status(), None);
    }

    #[test]
    fn response_context_is_separate_for_every_request_constructor() {
        let overrides = Arc::new(crate::DependencyOverrides::new());
        let contexts = [
            crate::RequestContext::new(asupersync::Cx::for_testing(), 1),
            crate::RequestContext::with_body_limit(asupersync::Cx::for_testing(), 2, 512),
            crate::RequestContext::with_overrides(
                asupersync::Cx::for_testing(),
                3,
                overrides.clone(),
            ),
            crate::RequestContext::with_overrides_and_body_limit(
                asupersync::Cx::for_testing(),
                4,
                overrides,
                1024,
            ),
        ];
        for (index, context) in contexts.iter().enumerate() {
            context
                .response()
                .set_header("x-request", index.to_string().into_bytes());
        }
        let request = crate::Request::new(crate::Method::Get, "/");
        for (index, context) in contexts.iter().enumerate() {
            let response = "independent".into_response_with_context(context, &request);
            let values: Vec<_> = response
                .headers()
                .iter()
                .filter(|(name, _)| name == "x-request")
                .map(|(_, value)| value.as_slice())
                .collect();
            assert_eq!(values, [index.to_string().as_bytes()]);
        }
    }

    #[test]
    fn response_context_applies_to_each_builtin_value_responder() {
        fn check<T: IntoResponse>(make: impl Fn() -> T, has_body: bool) {
            for declared_status in [None, Some(StatusCode::NO_CONTENT)] {
                let ctx = crate::RequestContext::new(asupersync::Cx::for_testing(), 1);
                let request = crate::Request::new(crate::Method::Get, "/");
                ctx.response().set_status(StatusCode::CREATED);
                ctx.response().set_header("x-injected", b"yes".to_vec());
                let response = match declared_status {
                    Some(status) => make().into_response_with_status(&ctx, &request, status),
                    None => make().into_response_with_context(&ctx, &request),
                };
                assert_eq!(response.status(), StatusCode::CREATED);
                assert!(
                    response
                        .headers()
                        .iter()
                        .any(|(name, value)| name == "x-injected" && value == b"yes")
                );
                assert_eq!(
                    matches!(response.body_ref(), ResponseBody::Bytes(bytes) if !bytes.is_empty()),
                    has_body
                );
            }
        }

        #[derive(Serialize, fastapi_macros::Validate)]
        struct Record {
            quantity: u32,
        }

        check(|| (), false);
        check(|| NoContent, false);
        check(|| "text", true);
        check(|| String::from("text"), true);
        check(|| Text::new("text"), true);
        check(|| Html::new("<p>text</p>"), true);
        check(|| Binary::new(vec![1, 2]), true);
        check(
            || Binary::new(vec![1, 2]).with_content_type("image/test"),
            true,
        );
        check(|| crate::Json(serde_json::json!({"quantity": 1})), true);
        check(|| ValidatedResponse::new(Record { quantity: 1 }), true);
        check(
            || Ok::<_, HttpError>(crate::Json(Record { quantity: 1 })),
            true,
        );
    }

    struct ContentLengthProbe {
        chunks: std::vec::IntoIter<Result<Vec<u8>, StreamError>>,
        polls: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }

    impl Stream for ContentLengthProbe {
        type Item = Result<Vec<u8>, StreamError>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(self.chunks.next())
        }
    }

    impl Drop for ContentLengthProbe {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn buffered_response_lengths_replace_invalid_or_conflicting_declarations() {
        for (body, expected) in [
            (ResponseBody::Empty, b"0".as_slice()),
            (ResponseBody::Bytes(b"body".to_vec()), b"4".as_slice()),
        ] {
            let response = Response::ok()
                .header("Content-Length", b"invalid".to_vec())
                .header("content-length", b"99".to_vec())
                .header("transfer-encoding", b"chunked".to_vec())
                .header("x-preserved", b"yes".to_vec())
                .body(body);
            let (_, headers, body) = response.into_parts_for_method(crate::Method::Get);
            assert!(body.is_some());
            assert_eq!(
                headers,
                vec![
                    ("x-preserved".to_owned(), b"yes".to_vec()),
                    ("content-length".to_owned(), expected.to_vec())
                ]
            );
        }
    }

    #[test]
    fn response_stream_lengths_reject_short_and_long_producers_and_fuse() {
        for (chunks, expected_error) in [
            (vec![Ok(b"ab".to_vec())], io::ErrorKind::UnexpectedEof),
            (
                vec![Ok(b"ab".to_vec()), Ok(b"cde".to_vec())],
                io::ErrorKind::InvalidData,
            ),
        ] {
            let polls = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicBool::new(false));
            let response = Response::ok().header("content-length", b"4".to_vec()).body(
                ResponseBody::try_stream(ContentLengthProbe {
                    chunks: chunks.into_iter(),
                    polls: Arc::clone(&polls),
                    dropped: Arc::clone(&dropped),
                }),
            );
            let (_, _, Some(ResponseBody::Stream(mut stream))) =
                response.into_parts_for_method(crate::Method::Get)
            else {
                panic!("expected a streaming response");
            };
            futures_executor::block_on(async {
                let first = std::future::poll_fn(|cx| poll_body_chunk(&mut stream, cx))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(first, b"ab");
                let error = std::future::poll_fn(|cx| poll_body_chunk(&mut stream, cx))
                    .await
                    .unwrap()
                    .unwrap_err();
                assert!(matches!(error, StreamError::Io(error) if error.kind() == expected_error));
                assert!(
                    dropped.load(Ordering::SeqCst),
                    "drop before reporting failure"
                );
                let prior_polls = polls.load(Ordering::SeqCst);
                assert!(
                    std::future::poll_fn(|cx| poll_body_chunk(&mut stream, cx))
                        .await
                        .is_none()
                );
                assert_eq!(polls.load(Ordering::SeqCst), prior_polls);
            });
        }
    }

    #[test]
    fn exact_response_stream_length_still_observes_eof_and_late_source_errors() {
        for fail in [false, true] {
            let polls = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicBool::new(false));
            let mut chunks = vec![Ok(b"body".to_vec())];
            chunks.extend((0..129).map(|_| Ok(Vec::new())));
            if fail {
                chunks.push(Err(StreamError::Cancelled));
            }
            let response = Response::ok()
                .header("content-length", b" 004,\t4 ".to_vec())
                .header("Content-Length", b"04".to_vec())
                .body(ResponseBody::try_stream(ContentLengthProbe {
                    chunks: chunks.into_iter(),
                    polls: Arc::clone(&polls),
                    dropped: Arc::clone(&dropped),
                }));
            let (_, headers, Some(ResponseBody::Stream(mut stream))) =
                response.into_parts_for_method(crate::Method::Get)
            else {
                panic!("expected a streaming response");
            };
            assert_eq!(headers, vec![("content-length".to_owned(), b"4".to_vec())]);
            futures_executor::block_on(async {
                let first = std::future::poll_fn(|cx| poll_body_chunk(&mut stream, cx))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(first, b"body");
                assert!(!dropped.load(Ordering::SeqCst));
                let end = std::future::poll_fn(|cx| poll_body_chunk(&mut stream, cx)).await;
                if fail {
                    assert!(matches!(end, Some(Err(StreamError::Cancelled))));
                } else {
                    assert!(end.is_none());
                }
                assert!(dropped.load(Ordering::SeqCst));
            });
        }
    }

    #[test]
    fn invalid_stream_lengths_fail_without_polling_the_producer() {
        for values in [
            vec![""],
            vec!["+4"],
            vec!["4.0"],
            vec!["4,"],
            vec!["4,5"],
            vec!["4", "5"],
            vec!["18446744073709551616"],
            vec!["\u{000b}4"],
        ] {
            let polls = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicBool::new(false));
            let mut response = Response::ok().body(ResponseBody::try_stream(ContentLengthProbe {
                chunks: vec![Ok(b"body".to_vec())].into_iter(),
                polls: Arc::clone(&polls),
                dropped: Arc::clone(&dropped),
            }));
            for value in values {
                response = response.header("Content-Length", value.as_bytes().to_vec());
            }
            let (_, headers, Some(ResponseBody::Stream(mut stream))) =
                response.into_parts_for_method(crate::Method::Get)
            else {
                panic!("expected a streaming response");
            };
            assert!(headers.iter().all(|(name, _)| name != "content-length"));
            let error = futures_executor::block_on(std::future::poll_fn(|cx| {
                poll_body_chunk(&mut stream, cx)
            }))
            .unwrap()
            .unwrap_err();
            assert!(
                matches!(error, StreamError::Io(error) if error.kind() == io::ErrorKind::InvalidInput)
            );
            assert_eq!(polls.load(Ordering::SeqCst), 0);
            assert!(dropped.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn suppressed_streams_keep_valid_metadata_without_polling() {
        use crate::Method::{Get, Head};

        for (method, status, declared, expected) in [
            (Head, 200, "04, 4", Some("4")),
            (Head, 200, "4, 5", None),
            (Get, 304, "04, 4", Some("4")),
            (Get, 304, "18446744073709551616", None),
            (Head, 204, "4", None),
            (Get, 205, "4", Some("0")),
            (Get, 101, "4", None),
        ] {
            let polls = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicBool::new(false));
            let response = Response::with_status(StatusCode::from_u16(status))
                .header("content-length", declared.as_bytes().to_vec())
                .body(ResponseBody::try_stream(ContentLengthProbe {
                    chunks: vec![Err(StreamError::Cancelled)].into_iter(),
                    polls: Arc::clone(&polls),
                    dropped: Arc::clone(&dropped),
                }));
            let (_, headers, body) = response.into_parts_for_method(method);
            assert!(body.is_none());
            assert_eq!(polls.load(Ordering::SeqCst), 0);
            assert!(dropped.load(Ordering::SeqCst));
            let length = headers
                .iter()
                .find(|(name, _)| name == "content-length")
                .map(|(_, value)| value.as_slice());
            assert_eq!(length, expected.map(str::as_bytes));
        }
    }

    #[test]
    fn response_chunk_polling_preserves_data_errors_and_eof_across_empty_runs() {
        for fail in [false, true] {
            let mut chunks = Vec::new();
            chunks.extend((0..129).map(|_| Ok(Vec::new())));
            chunks.push(Ok(b"payload".to_vec()));
            chunks.extend((0..129).map(|_| Ok(Vec::new())));
            if fail {
                chunks.push(Err(StreamError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "source failed after empty chunks",
                ))));
            }
            let mut stream: BodyStream = Box::pin(asupersync::stream::iter(chunks));
            futures_executor::block_on(async {
                let chunk = std::future::poll_fn(|cx| poll_body_chunk(&mut stream, cx))
                    .await
                    .expect("data after empty chunks")
                    .expect("successful data chunk");
                assert_eq!(chunk, b"payload");
                let terminal = std::future::poll_fn(|cx| poll_body_chunk(&mut stream, cx)).await;
                if fail {
                    assert!(matches!(
                        terminal,
                        Some(Err(StreamError::Io(error))) if error.kind() == io::ErrorKind::UnexpectedEof
                    ));
                } else {
                    assert!(terminal.is_none());
                }
            });
        }
    }

    #[test]
    fn response_remove_header_removes_all_instances_case_insensitive() {
        let resp = Response::ok()
            .header("X-Test", b"1".to_vec())
            .header("x-test", b"2".to_vec())
            .header("Other", b"3".to_vec())
            .remove_header("X-Test");

        assert!(
            resp.headers()
                .iter()
                .all(|(n, _)| !n.eq_ignore_ascii_case("x-test"))
        );
        assert!(
            resp.headers()
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("other"))
        );
    }

    #[test]
    fn outcome_ok_maps_to_response() {
        let response = Response::created();
        let mapped = outcome_to_response::<Response, HttpError>(Outcome::Ok(response));
        assert_eq!(mapped.status().as_u16(), 201);
    }

    #[test]
    fn outcome_err_maps_to_response() {
        let mapped =
            outcome_to_response::<Response, HttpError>(Outcome::Err(HttpError::bad_request()));
        assert_eq!(mapped.status().as_u16(), 400);
    }

    #[test]
    fn outcome_cancelled_timeout_maps_to_504() {
        let mapped =
            outcome_to_response::<Response, HttpError>(Outcome::Cancelled(CancelReason::timeout()));
        assert_eq!(mapped.status().as_u16(), 504);
    }

    #[test]
    fn outcome_cancelled_user_maps_to_499() {
        let mapped = outcome_to_response::<Response, HttpError>(Outcome::Cancelled(
            CancelReason::user("client disconnected"),
        ));
        assert_eq!(mapped.status().as_u16(), 499);
    }

    #[test]
    fn outcome_panicked_maps_to_500() {
        let mapped = outcome_to_response::<Response, HttpError>(Outcome::Panicked(
            PanicPayload::new("boom"),
        ));
        assert_eq!(mapped.status().as_u16(), 500);
    }

    // =========================================================================
    // Redirect tests
    // =========================================================================

    #[test]
    fn redirect_temporary_returns_307() {
        let redirect = Redirect::temporary("/new-location");
        let response = redirect.into_response();
        assert_eq!(response.status().as_u16(), 307);
    }

    #[test]
    fn redirect_permanent_returns_308() {
        let redirect = Redirect::permanent("/moved");
        let response = redirect.into_response();
        assert_eq!(response.status().as_u16(), 308);
    }

    #[test]
    fn redirect_see_other_returns_303() {
        let redirect = Redirect::see_other("/result");
        let response = redirect.into_response();
        assert_eq!(response.status().as_u16(), 303);
    }

    #[test]
    fn redirect_moved_permanently_returns_301() {
        let redirect = Redirect::moved_permanently("/gone");
        let response = redirect.into_response();
        assert_eq!(response.status().as_u16(), 301);
    }

    #[test]
    fn redirect_found_returns_302() {
        let redirect = Redirect::found("/elsewhere");
        let response = redirect.into_response();
        assert_eq!(response.status().as_u16(), 302);
    }

    #[test]
    fn redirect_sets_location_header() {
        let redirect = Redirect::temporary("/target?query=1");
        let response = redirect.into_response();

        let location = response
            .headers()
            .iter()
            .find(|(name, _)| name == "location")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());

        assert_eq!(location, Some("/target?query=1".to_string()));
    }

    #[test]
    fn redirect_location_accessor() {
        let redirect = Redirect::permanent("https://example.com/new");
        assert_eq!(redirect.location(), "https://example.com/new");
    }

    #[test]
    fn redirect_status_accessor() {
        let redirect = Redirect::see_other("/done");
        assert_eq!(redirect.status().as_u16(), 303);
    }

    // =========================================================================
    // Html tests
    // =========================================================================

    #[test]
    fn html_response_has_correct_content_type() {
        let html = Html::new("<html><body>Hello</body></html>");
        let response = html.into_response();

        let content_type = response
            .headers()
            .iter()
            .find(|(name, _)| name == "content-type")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());

        assert_eq!(content_type, Some("text/html; charset=utf-8".to_string()));
    }

    #[test]
    fn html_response_has_status_200() {
        let html = Html::new("<p>test</p>");
        let response = html.into_response();
        assert_eq!(response.status().as_u16(), 200);
    }

    #[test]
    fn html_content_accessor() {
        let html = Html::new("<div>content</div>");
        assert_eq!(html.content(), "<div>content</div>");
    }

    #[test]
    fn html_from_string() {
        let html: Html = "hello".into();
        assert_eq!(html.content(), "hello");
    }

    // =========================================================================
    // Text tests
    // =========================================================================

    #[test]
    fn text_response_has_correct_content_type() {
        let text = Text::new("Plain text content");
        let response = text.into_response();

        let content_type = response
            .headers()
            .iter()
            .find(|(name, _)| name == "content-type")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());

        assert_eq!(content_type, Some("text/plain; charset=utf-8".to_string()));
    }

    #[test]
    fn text_response_has_status_200() {
        let text = Text::new("hello");
        let response = text.into_response();
        assert_eq!(response.status().as_u16(), 200);
    }

    #[test]
    fn text_content_accessor() {
        let text = Text::new("my content");
        assert_eq!(text.content(), "my content");
    }

    // =========================================================================
    // NoContent tests
    // =========================================================================

    #[test]
    fn no_content_returns_204() {
        let response = NoContent.into_response();
        assert_eq!(response.status().as_u16(), 204);
    }

    #[test]
    fn no_content_has_empty_body() {
        let response = NoContent.into_response();
        assert!(response.body_ref().is_empty());
    }

    // =========================================================================
    // FileResponse tests
    // =========================================================================

    #[test]
    fn file_response_infers_png_content_type() {
        let file = FileResponse::new("/path/to/image.png");
        // We test the internal method indirectly through the response
        assert_eq!(file.path().to_str(), Some("/path/to/image.png"));
    }

    #[test]
    fn file_response_download_as_sets_attachment() {
        let file = FileResponse::new("/data/report.csv").download_as("my-report.csv");
        let disposition = file.content_disposition();
        assert!(disposition.contains("attachment"));
        assert!(disposition.contains("my-report.csv"));
    }

    #[test]
    fn file_response_inline_sets_inline() {
        let file = FileResponse::new("/image.png").inline();
        let disposition = file.content_disposition();
        assert_eq!(disposition, "inline");
    }

    #[test]
    fn file_response_custom_content_type() {
        // Create a temp file for testing
        let temp_dir = std::env::temp_dir();
        let test_file = temp_dir.join("test_response_file.txt");
        std::fs::write(&test_file, b"test content").unwrap();

        let file = FileResponse::new(&test_file).content_type("application/custom");
        let response = file.into_response();

        let content_type = response
            .headers()
            .iter()
            .find(|(name, _)| name == "content-type")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());

        assert_eq!(content_type, Some("application/custom".to_string()));

        // Cleanup
        let _ = std::fs::remove_file(test_file);
    }

    #[test]
    fn file_response_includes_accept_ranges_header() {
        // Create a temp file for testing
        let temp_dir = std::env::temp_dir();
        let test_file = temp_dir.join("test_accept_ranges.txt");
        std::fs::write(&test_file, b"test content for range support").unwrap();

        let file = FileResponse::new(&test_file);
        let response = file.into_response();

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
    fn file_response_not_found_returns_404() {
        let file = FileResponse::new("/nonexistent/path/file.txt");
        let response = file.into_response();
        assert_eq!(response.status().as_u16(), 404);
    }

    fn file_stream_fixture(label: &str) -> std::path::PathBuf {
        static NEXT_FILE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT_FILE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "fastapi-file-body-{label}-{}-{timestamp}-{id}",
            std::process::id()
        ))
    }

    mod file_cancellation_wake {
        use super::*;
        use asupersync::Cx;
        use std::task::{Wake, Waker};

        #[derive(Default)]
        struct WakeCount(AtomicUsize);

        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        #[derive(Default)]
        struct ReadCounts {
            polls: AtomicUsize,
            drops: AtomicUsize,
        }

        #[derive(Clone, Copy)]
        enum ReadStep {
            Pending,
            Bytes,
            Empty,
            Error,
            Interrupted,
        }

        struct ControlledRead {
            step: ReadStep,
            cancel: Option<Cx>,
            counts: Arc<ReadCounts>,
        }

        impl Future for ControlledRead {
            type Output = io::Result<Vec<u8>>;

            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
                self.counts.polls.fetch_add(1, Ordering::SeqCst);
                if let Some(context) = &self.cancel {
                    context.set_cancel_requested(true);
                }
                match self.step {
                    ReadStep::Pending => Poll::Pending,
                    ReadStep::Bytes => Poll::Ready(Ok(b"abc".to_vec())),
                    ReadStep::Empty => Poll::Ready(Ok(Vec::new())),
                    ReadStep::Error => Poll::Ready(Err(io::Error::other("read failed"))),
                    ReadStep::Interrupted => Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "interrupted",
                    ))),
                }
            }
        }

        impl Drop for ControlledRead {
            fn drop(&mut self) {
                self.counts.drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn file_with_read(cx: &Cx, step: ReadStep, cancel: bool) -> (FileStream, Arc<ReadCounts>) {
            let path = file_stream_fixture("cancel-wake");
            std::fs::write(&path, b"abc").unwrap();
            let mut stream = FileStream::open(path, cx.clone(), StreamConfig::new()).unwrap();
            let counts = Arc::new(ReadCounts::default());
            // Control readiness at the pending-read boundary while exercising
            // the real file owner and native cancellation registration.
            stream.pending_read = Some(Box::pin(ControlledRead {
                step,
                cancel: cancel.then(|| cx.clone()),
                counts: Arc::clone(&counts),
            }));
            (stream, counts)
        }

        #[test]
        fn pending_read_is_woken_by_its_explicit_request_context() {
            let owner = Cx::for_testing();
            let ambient = Cx::for_testing();
            let _ambient = Cx::set_current(Some(ambient.clone()));
            let (mut stream, counts) = file_with_read(&owner, ReadStep::Pending, false);
            let file = Arc::downgrade(stream.file.as_ref().unwrap());
            let first = Arc::new(WakeCount::default());
            let latest = Arc::new(WakeCount::default());
            let first_waker = Waker::from(Arc::clone(&first));
            let latest_waker = Waker::from(Arc::clone(&latest));
            assert!(
                Pin::new(&mut stream)
                    .poll_next(&mut Context::from_waker(&first_waker))
                    .is_pending()
            );
            ambient.set_cancel_requested(true);
            assert_eq!(first.0.load(Ordering::SeqCst), 0);
            let mut task = Context::from_waker(&latest_waker);
            assert!(Pin::new(&mut stream).poll_next(&mut task).is_pending());
            owner.set_cancel_requested(true);
            assert_eq!(first.0.load(Ordering::SeqCst), 0);
            assert!(latest.0.load(Ordering::SeqCst) > 0);
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut task),
                Poll::Ready(Some(Err(StreamError::Cancelled)))
            ));
            assert!(file.upgrade().is_none());
            assert_eq!(counts.drops.load(Ordering::SeqCst), 1);
            assert!(!stream.is_complete());
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut task),
                Poll::Ready(None)
            ));
            assert_eq!(counts.polls.load(Ordering::SeqCst), 2);
            assert_eq!(counts.drops.load(Ordering::SeqCst), 1);
        }

        #[test]
        fn cancellation_during_read_overrides_pending_bytes_eof_and_errors() {
            for step in [
                ReadStep::Pending,
                ReadStep::Bytes,
                ReadStep::Empty,
                ReadStep::Error,
                ReadStep::Interrupted,
            ] {
                let cx = Cx::for_testing();
                let (mut stream, counts) = file_with_read(&cx, step, true);
                let file = Arc::downgrade(stream.file.as_ref().unwrap());
                let mut task = Context::from_waker(Waker::noop());
                assert!(matches!(
                    Pin::new(&mut stream).poll_next(&mut task),
                    Poll::Ready(Some(Err(StreamError::Cancelled)))
                ));
                assert_eq!(stream.remaining(), 3);
                assert_eq!(stream.offset, 0);
                assert!(file.upgrade().is_none());
                assert_eq!(counts.drops.load(Ordering::SeqCst), 1);
                assert!(matches!(
                    Pin::new(&mut stream).poll_next(&mut task),
                    Poll::Ready(None)
                ));
                assert_eq!(counts.polls.load(Ordering::SeqCst), 1);
            }
        }

        #[test]
        fn completion_failure_and_drop_unregister_only_the_file_waiter() {
            for step in [
                ReadStep::Bytes,
                ReadStep::Empty,
                ReadStep::Error,
                ReadStep::Pending,
            ] {
                let cx = Cx::for_testing();
                let (mut stream, counts) = file_with_read(&cx, step, false);
                let file = Arc::downgrade(stream.file.as_ref().unwrap());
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
                let mut task = Context::from_waker(&body_waker);
                let next = Pin::new(&mut stream).poll_next(&mut task);
                match step {
                    ReadStep::Bytes => {
                        assert!(
                            matches!(next, Poll::Ready(Some(Ok(ref bytes))) if bytes == b"abc")
                        );
                        assert!(matches!(
                            Pin::new(&mut stream).poll_next(&mut task),
                            Poll::Ready(None)
                        ));
                        assert!(stream.is_complete());
                    }
                    ReadStep::Empty | ReadStep::Error => {
                        assert!(matches!(next, Poll::Ready(Some(Err(StreamError::Io(_))))))
                    }
                    ReadStep::Pending => assert!(next.is_pending()),
                    ReadStep::Interrupted => unreachable!(),
                }
                drop(stream);
                assert!(file.upgrade().is_none());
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

        struct PanicDropWake(Arc<AtomicUsize>);

        impl Wake for PanicDropWake {
            fn wake(self: Arc<Self>) {}
        }

        impl Drop for PanicDropWake {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
                panic!("cancellation waker destructor panicked");
            }
        }

        #[test]
        fn terminal_release_survives_a_cancellation_waker_destructor_panic() {
            let cx = Cx::for_testing();
            let (mut stream, counts) = file_with_read(&cx, ReadStep::Pending, false);
            let file = Arc::downgrade(stream.file.as_ref().unwrap());
            let waker_drops = Arc::new(AtomicUsize::new(0));
            let waker = Waker::from(Arc::new(PanicDropWake(Arc::clone(&waker_drops))));
            assert!(
                Pin::new(&mut stream)
                    .poll_next(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            // The native waiter now owns the last waker references. Retiring
            // that waiter exercises the destructor at the actual boundary.
            drop(waker);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                stream.fail(StreamError::Cancelled)
            }));
            assert!(result.is_err());
            assert_eq!(waker_drops.load(Ordering::SeqCst), 1);
            assert_eq!(counts.drops.load(Ordering::SeqCst), 1);
            assert!(file.upgrade().is_none());
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(None)
            ));
            assert_eq!(counts.polls.load(Ordering::SeqCst), 1);
        }

        #[test]
        fn rebinding_a_file_context_unregisters_the_previous_waiter() {
            let previous = Cx::for_testing();
            let replacement = Cx::for_testing();
            let (mut stream, counts) = file_with_read(&previous, ReadStep::Pending, false);
            let wakes = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wakes));
            let mut task = Context::from_waker(&waker);
            assert!(Pin::new(&mut stream).poll_next(&mut task).is_pending());
            stream = stream.with_context(replacement.clone());
            previous.set_cancel_requested(true);
            assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
            assert!(Pin::new(&mut stream).poll_next(&mut task).is_pending());
            replacement.set_cancel_requested(true);
            assert!(wakes.0.load(Ordering::SeqCst) > 0);
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut task),
                Poll::Ready(Some(Err(StreamError::Cancelled)))
            ));
            assert_eq!(counts.polls.load(Ordering::SeqCst), 2);
            assert_eq!(counts.drops.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn file_response_streams_large_file_with_bounded_chunks() {
        use std::io::{Seek, Write};

        let path = file_stream_fixture("bounded");
        let mut file = std::fs::File::create(&path).unwrap();
        let length = 8 * 1024 * 1024 + 17;
        file.set_len(length).unwrap();
        file.write_all(b"begin").unwrap();
        file.seek(io::SeekFrom::End(-3)).unwrap();
        file.write_all(b"end").unwrap();
        drop(file);

        let response = FileResponse::new(&path)
            .stream_config(StreamConfig::new().with_max_buffer_size(4096))
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .iter()
                .find(|(name, _)| name == "content-length")
                .unwrap()
                .1,
            length.to_string().as_bytes(),
        );
        let (_, _, body) = response.into_parts();
        let ResponseBody::Stream(mut stream) = body else {
            panic!("large files must not be buffered during response construction");
        };
        futures_executor::block_on(async {
            let mut received = 0;
            let mut last_chunk = Vec::new();
            while let Some(chunk) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
                let chunk = chunk.unwrap();
                assert!(!chunk.is_empty() && chunk.len() <= 4096);
                if received == 0 {
                    assert!(chunk.starts_with(b"begin"));
                }
                received += chunk.len() as u64;
                last_chunk = chunk;
            }
            assert_eq!(received, length);
            assert!(last_chunk.ends_with(b"end"));
        });
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn cloned_handle_downloads_keep_independent_full_and_range_offsets() {
        use std::io::Seek;

        let path = file_stream_fixture("cloned-cursors");
        std::fs::write(&path, b"0123456789abcdef").unwrap();
        let mut file = std::fs::File::open(&path).unwrap();
        let context = crate::RequestContext::new(asupersync::Cx::for_testing(), 1);
        let download = |range: Option<&str>| {
            let mut request = crate::Request::new(crate::Method::Get, "/file");
            if let Some(range) = range {
                request
                    .headers_mut()
                    .insert("range", range.as_bytes().to_vec());
            }
            let response = FileResponse::from_file(file.try_clone().unwrap(), "asset.txt")
                .stream_config(StreamConfig::new().with_max_buffer_size(2))
                .into_response_with_context(&context, &request);
            let (status, _, ResponseBody::Stream(body)) = response.into_parts() else {
                panic!("expected streamed download");
            };
            assert_eq!(
                status,
                if range.is_some() {
                    StatusCode::PARTIAL_CONTENT
                } else {
                    StatusCode::OK
                }
            );
            body
        };

        let mut full = download(None);
        let mut range = download(Some("bytes=6-9"));
        let mut multi = download(Some("bytes=2-5,12-15"));
        futures_executor::block_on(async {
            assert_eq!(full.next().await.unwrap().unwrap(), b"01");
            assert_eq!(range.next().await.unwrap().unwrap(), b"67");
            let first_header = multi.next().await.unwrap().unwrap();
            assert!(
                std::str::from_utf8(&first_header)
                    .unwrap()
                    .contains("bytes 2-5/16")
            );
            assert_eq!(multi.next().await.unwrap().unwrap(), b"23");

            // Another owner may also move the shared cursor between body polls.
            file.seek(io::SeekFrom::End(0)).unwrap();
            assert_eq!(full.next().await.unwrap().unwrap(), b"23");
            assert_eq!(range.next().await.unwrap().unwrap(), b"89");
            assert_eq!(multi.next().await.unwrap().unwrap(), b"45");
            assert!(range.next().await.is_none());
            let second_header = multi.next().await.unwrap().unwrap();
            assert!(
                std::str::from_utf8(&second_header)
                    .unwrap()
                    .contains("bytes 12-15/16")
            );
            assert_eq!(multi.next().await.unwrap().unwrap(), b"cd");
            let mut rest = Vec::new();
            while let Some(chunk) = full.next().await {
                rest.extend(chunk.unwrap());
            }
            assert_eq!(rest, b"456789abcdef");
            assert_eq!(multi.next().await.unwrap().unwrap(), b"ef");
            assert!(multi.next().await.unwrap().unwrap().ends_with(b"--\r\n"));
            assert!(multi.next().await.is_none());
        });
    }

    #[test]
    fn file_response_reports_truncation_after_first_chunk_and_then_fuses() {
        let path = file_stream_fixture("truncated");
        std::fs::write(&path, vec![b'x'; 4096]).unwrap();
        let response = FileResponse::new(&path)
            .stream_config(StreamConfig::new().with_chunk_size(1024))
            .into_response();
        let (_, _, body) = response.into_parts();
        let ResponseBody::Stream(mut stream) = body else {
            panic!("expected file stream");
        };
        futures_executor::block_on(async {
            let first = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first, vec![b'x'; 1024]);
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_len(0)
                .unwrap();
            let error = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx))
                .await
                .unwrap()
                .unwrap_err();
            assert!(
                matches!(error, StreamError::Io(ref error) if error.kind() == io::ErrorKind::UnexpectedEof)
            );
            assert!(
                std::future::poll_fn(|cx| stream.as_mut().poll_next(cx))
                    .await
                    .is_none()
            );
        });
    }

    #[test]
    fn multipart_file_response_reuses_its_handle_and_reports_late_truncation() {
        let path = file_stream_fixture("multipart");
        std::fs::write(&path, b"0123456789").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let context = crate::RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut request = crate::Request::new(crate::Method::Get, "/file");
        request
            .headers_mut()
            .insert("range", b"bytes=1-2,7-9".to_vec());
        let response = FileResponse::from_file(file, "logical.txt")
            .stream_config(StreamConfig::new().with_max_buffer_size(1))
            .into_response_with_context(&context, &request);
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let (_, _, ResponseBody::Stream(mut stream)) = response.into_parts() else {
            panic!("expected streamed multipart response");
        };
        // Replacing the path cannot change which file supplies later intervals.
        let original = path.with_extension("original");
        std::fs::rename(&path, &original).unwrap();
        std::fs::write(&path, b"abcdefghij").unwrap();
        futures_executor::block_on(async {
            assert!(stream.next().await.unwrap().unwrap().starts_with(b"--"));
            assert_eq!(stream.next().await.unwrap().unwrap(), b"1");
            assert_eq!(stream.next().await.unwrap().unwrap(), b"2");
            let second_header = stream.next().await.unwrap().unwrap();
            assert!(
                std::str::from_utf8(&second_header)
                    .unwrap()
                    .contains("bytes 7-9/10")
            );
            std::fs::OpenOptions::new()
                .write(true)
                .open(original)
                .unwrap()
                .set_len(4)
                .unwrap();
            assert!(
                matches!(stream.next().await, Some(Err(StreamError::Io(error))) if error.kind() == io::ErrorKind::UnexpectedEof)
            );
            assert!(stream.next().await.is_none());
        });
    }

    #[test]
    fn file_response_observes_request_cancellation_after_headers() {
        let path = file_stream_fixture("request-cancel");
        std::fs::write(&path, vec![b'x'; 4096]).unwrap();
        let ctx = crate::RequestContext::new(asupersync::Cx::for_testing(), 1);
        let request = crate::Request::new(crate::Method::Get, "/download");
        let response = FileResponse::new(&path)
            .stream_config(StreamConfig::new().with_chunk_size(1024))
            .into_response_with_context(&ctx, &request);
        let ResponseBody::Stream(mut body) = response.into_parts().2 else {
            panic!("expected file stream");
        };
        futures_executor::block_on(async {
            let first = std::future::poll_fn(|cx| body.as_mut().poll_next(cx)).await;
            assert_eq!(first.unwrap().unwrap().len(), 1024);
            ctx.cx().set_cancel_requested(true);
            let cancelled = std::future::poll_fn(|cx| body.as_mut().poll_next(cx)).await;
            assert!(matches!(cancelled, Some(Err(StreamError::Cancelled))));
            assert!(
                std::future::poll_fn(|cx| body.as_mut().poll_next(cx))
                    .await
                    .is_none()
            );
        });
    }

    #[test]
    fn file_response_uses_opened_handle_and_does_not_read_appended_bytes() {
        use std::io::Write;

        let path = file_stream_fixture("opened-handle");
        std::fs::write(&path, b"original").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let response = FileResponse::from_file(file, "/missing/logical/report.txt").into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let mut appended = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        appended
            .write_all(b"more data written after metadata")
            .unwrap();
        let (_, _, body) = response.into_parts();
        let ResponseBody::Stream(mut stream) = body else {
            panic!("expected file stream");
        };
        let bytes = futures_executor::block_on(async {
            let mut bytes = Vec::new();
            while let Some(chunk) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
                bytes.extend_from_slice(&chunk.unwrap());
            }
            bytes
        });
        assert_eq!(bytes, b"original");
    }

    #[test]
    fn file_stream_reports_read_errors_and_rejects_zero_budget() {
        use std::io::Write;

        let path = file_stream_fixture("write-only");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"not readable from a write-only descriptor")
            .unwrap();
        let mut stream = FileStream::from_file(file, StreamConfig::new()).unwrap();
        futures_executor::block_on(async {
            let error = std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx))
                .await
                .unwrap()
                .unwrap_err();
            assert!(matches!(error, StreamError::Io(_)));
            assert!(!stream.is_complete());
            assert!(
                std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx))
                    .await
                    .is_none()
            );
        });
        let file = std::fs::File::open(&path).unwrap();
        let result = FileStream::from_file(file, StreamConfig::new().with_max_buffer_size(0));
        assert!(matches!(result, Err(ref error) if error.kind() == io::ErrorKind::InvalidInput));
    }

    // =========================================================================
    // MIME type tests
    // =========================================================================

    #[test]
    fn mime_type_for_common_extensions() {
        assert_eq!(mime_type_for_extension("html"), "text/html; charset=utf-8");
        assert_eq!(mime_type_for_extension("css"), "text/css; charset=utf-8");
        assert_eq!(
            mime_type_for_extension("js"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(mime_type_for_extension("json"), "application/json");
        assert_eq!(mime_type_for_extension("png"), "image/png");
        assert_eq!(mime_type_for_extension("jpg"), "image/jpeg");
        assert_eq!(mime_type_for_extension("pdf"), "application/pdf");
        assert_eq!(mime_type_for_extension("zip"), "application/zip");
    }

    #[test]
    fn mime_type_case_insensitive() {
        assert_eq!(mime_type_for_extension("HTML"), "text/html; charset=utf-8");
        assert_eq!(mime_type_for_extension("PNG"), "image/png");
        assert_eq!(mime_type_for_extension("Json"), "application/json");
    }

    #[test]
    fn mime_type_unknown_returns_octet_stream() {
        assert_eq!(
            mime_type_for_extension("unknown"),
            "application/octet-stream"
        );
        assert_eq!(mime_type_for_extension("xyz"), "application/octet-stream");
    }

    // =========================================================================
    // StatusCode tests
    // =========================================================================

    #[test]
    fn status_code_see_other_is_303() {
        assert_eq!(StatusCode::SEE_OTHER.as_u16(), 303);
    }

    #[test]
    fn status_code_see_other_canonical_reason() {
        assert_eq!(StatusCode::SEE_OTHER.canonical_reason(), "See Other");
    }

    #[test]
    fn status_code_partial_content_is_206() {
        assert_eq!(StatusCode::PARTIAL_CONTENT.as_u16(), 206);
    }

    #[test]
    fn status_code_partial_content_canonical_reason() {
        assert_eq!(
            StatusCode::PARTIAL_CONTENT.canonical_reason(),
            "Partial Content"
        );
    }

    #[test]
    fn status_code_range_not_satisfiable_is_416() {
        assert_eq!(StatusCode::RANGE_NOT_SATISFIABLE.as_u16(), 416);
    }

    #[test]
    fn status_code_range_not_satisfiable_canonical_reason() {
        assert_eq!(
            StatusCode::RANGE_NOT_SATISFIABLE.canonical_reason(),
            "Range Not Satisfiable"
        );
    }

    /// The server sends both, so neither may go out as "Unknown".
    #[test]
    fn request_timeout_and_expectation_failed_have_reasons() {
        assert_eq!(StatusCode::REQUEST_TIMEOUT.as_u16(), 408);
        assert_eq!(
            StatusCode::REQUEST_TIMEOUT.canonical_reason(),
            "Request Timeout"
        );
        assert_eq!(StatusCode::EXPECTATION_FAILED.as_u16(), 417);
        assert_eq!(
            StatusCode::EXPECTATION_FAILED.canonical_reason(),
            "Expectation Failed"
        );
    }

    /// The server answers parse refusals with these.
    #[test]
    fn parse_refusal_statuses_have_reasons() {
        for (status, code, reason) in [
            (StatusCode::URI_TOO_LONG, 414, "URI Too Long"),
            (
                StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                431,
                "Request Header Fields Too Large",
            ),
            (StatusCode::NOT_IMPLEMENTED, 501, "Not Implemented"),
        ] {
            assert_eq!(status.as_u16(), code);
            assert_eq!(status.canonical_reason(), reason);
        }
    }

    #[test]
    fn response_partial_content_returns_206() {
        let response = Response::partial_content();
        assert_eq!(response.status().as_u16(), 206);
    }

    #[test]
    fn response_range_not_satisfiable_returns_416() {
        let response = Response::range_not_satisfiable();
        assert_eq!(response.status().as_u16(), 416);
    }

    // =========================================================================
    // Cookie setting tests
    // =========================================================================

    #[test]
    fn response_set_cookie_adds_header() {
        let response = Response::ok().set_cookie(SetCookie::new("session", "abc123"));

        let cookie_header = response
            .headers()
            .iter()
            .find(|(name, _)| name == "set-cookie")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());

        assert!(cookie_header.is_some());
        let header_value = cookie_header.unwrap();
        assert!(header_value.contains("session=abc123"));
    }

    #[test]
    fn response_set_cookie_with_attributes() {
        let response = Response::ok().set_cookie(
            SetCookie::new("session", "token123")
                .http_only(true)
                .secure(true)
                .same_site(SameSite::Strict)
                .max_age(3600)
                .path("/api"),
        );

        let cookie_header = response
            .headers()
            .iter()
            .find(|(name, _)| name == "set-cookie")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string())
            .unwrap();

        assert!(cookie_header.contains("session=token123"));
        assert!(cookie_header.contains("HttpOnly"));
        assert!(cookie_header.contains("Secure"));
        assert!(cookie_header.contains("SameSite=Strict"));
        assert!(cookie_header.contains("Max-Age=3600"));
        assert!(cookie_header.contains("Path=/api"));
    }

    #[test]
    fn response_set_multiple_cookies() {
        let response = Response::ok()
            .set_cookie(SetCookie::new("session", "abc"))
            .set_cookie(SetCookie::new("prefs", "dark"));

        let cookie_headers: Vec<_> = response
            .headers()
            .iter()
            .filter(|(name, _)| name == "set-cookie")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string())
            .collect();

        assert_eq!(cookie_headers.len(), 2);
        assert!(cookie_headers.iter().any(|h| h.contains("session=abc")));
        assert!(cookie_headers.iter().any(|h| h.contains("prefs=dark")));
    }

    #[test]
    fn response_delete_cookie_sets_max_age_zero() {
        let response = Response::ok().delete_cookie("session");

        let cookie_header = response
            .headers()
            .iter()
            .find(|(name, _)| name == "set-cookie")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string())
            .unwrap();

        assert!(cookie_header.contains("session="));
        assert!(cookie_header.contains("Max-Age=0"));
    }

    #[test]
    fn response_set_and_delete_cookies() {
        // Set a new cookie and delete an old one in the same response
        let response = Response::ok()
            .set_cookie(SetCookie::new("new_session", "xyz"))
            .delete_cookie("old_session");

        let cookie_headers: Vec<_> = response
            .headers()
            .iter()
            .filter(|(name, _)| name == "set-cookie")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string())
            .collect();

        assert_eq!(cookie_headers.len(), 2);
        assert!(cookie_headers.iter().any(|h| h.contains("new_session=xyz")));
        assert!(
            cookie_headers
                .iter()
                .any(|h| h.contains("old_session=") && h.contains("Max-Age=0"))
        );
    }

    // =========================================================================
    // Binary tests
    // =========================================================================

    #[test]
    fn binary_new_creates_from_vec() {
        let data = vec![0x01, 0x02, 0x03, 0x04];
        let binary = Binary::new(data.clone());
        assert_eq!(binary.data(), &data[..]);
    }

    #[test]
    fn binary_new_creates_from_slice() {
        let data = [0xDE, 0xAD, 0xBE, 0xEF];
        let binary = Binary::new(&data[..]);
        assert_eq!(binary.data(), &data);
    }

    #[test]
    fn binary_into_response_has_correct_content_type() {
        let binary = Binary::new(vec![1, 2, 3]);
        let response = binary.into_response();

        let content_type = response
            .headers()
            .iter()
            .find(|(name, _)| name == "content-type")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());

        assert_eq!(content_type, Some("application/octet-stream".to_string()));
    }

    #[test]
    fn binary_into_response_has_status_200() {
        let binary = Binary::new(vec![1, 2, 3]);
        let response = binary.into_response();
        assert_eq!(response.status().as_u16(), 200);
    }

    #[test]
    fn binary_into_response_has_correct_body() {
        let data = vec![0x48, 0x65, 0x6C, 0x6C, 0x6F]; // "Hello" in bytes
        let binary = Binary::new(data.clone());
        let response = binary.into_response();

        if let ResponseBody::Bytes(bytes) = response.body_ref() {
            assert_eq!(bytes, &data);
        } else {
            panic!("Expected Bytes body");
        }
    }

    #[test]
    fn json_into_response_is_200_application_json_with_serialized_body() {
        #[derive(serde::Serialize)]
        struct Item {
            id: i64,
            name: &'static str,
        }
        let response = crate::extract::Json(Item {
            id: 7,
            name: "Widget",
        })
        .into_response();

        assert_eq!(response.status().as_u16(), 200);
        let content_type = response
            .headers()
            .iter()
            .find(|(name, _)| name == "content-type")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());
        assert_eq!(content_type, Some("application/json".to_string()));
        if let ResponseBody::Bytes(bytes) = response.body_ref() {
            assert_eq!(bytes, br#"{"id":7,"name":"Widget"}"#);
        } else {
            panic!("Expected Bytes body");
        }
    }

    #[test]
    fn json_into_response_maps_serialization_failure_to_500() {
        struct Unserializable;
        impl serde::Serialize for Unserializable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("boom"))
            }
        }
        let response = crate::extract::Json(Unserializable).into_response();
        assert_eq!(response.status().as_u16(), 500);
    }

    #[test]
    fn binary_with_content_type_returns_binary_with_type() {
        let data = vec![0x89, 0x50, 0x4E, 0x47]; // PNG magic bytes
        let binary = Binary::new(data);
        let binary_typed = binary.with_content_type("image/png");

        assert_eq!(binary_typed.content_type(), "image/png");
    }

    #[test]
    fn binary_with_type_into_response_has_correct_content_type() {
        let data = vec![0xFF, 0xD8, 0xFF]; // JPEG magic bytes
        let binary = Binary::new(data).with_content_type("image/jpeg");
        let response = binary.into_response();

        let content_type = response
            .headers()
            .iter()
            .find(|(name, _)| name == "content-type")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());

        assert_eq!(content_type, Some("image/jpeg".to_string()));
    }

    #[test]
    fn binary_with_type_into_response_has_correct_body() {
        let data = vec![0x25, 0x50, 0x44, 0x46]; // PDF magic bytes
        let binary = Binary::new(data.clone()).with_content_type("application/pdf");
        let response = binary.into_response();

        if let ResponseBody::Bytes(bytes) = response.body_ref() {
            assert_eq!(bytes, &data);
        } else {
            panic!("Expected Bytes body");
        }
    }

    #[test]
    fn binary_with_type_data_accessor() {
        let data = vec![1, 2, 3, 4, 5];
        let binary = Binary::new(data.clone()).with_content_type("application/custom");
        assert_eq!(binary.data(), &data[..]);
    }

    #[test]
    fn binary_with_type_status_200() {
        let binary = Binary::new(vec![0]).with_content_type("text/plain");
        let response = binary.into_response();
        assert_eq!(response.status().as_u16(), 200);
    }

    // =========================================================================
    // ResponseModelConfig tests
    // =========================================================================

    #[test]
    fn declared_model_policies_keep_each_field_namespace_and_output_precedence() {
        let value = serde_json::json!({
            "privateKey": "private",
            "displayName": "visible",
            "nested": {"privateKey": "a different nested field"},
        });
        let instance =
            ResponseModelConfig::new().exclude(["privateKey".to_owned()].into_iter().collect());
        let route = ResponseModelConfig::new()
            .with_aliases(&[
                ("credential", "privateKey"),
                ("display_name", "displayName"),
            ])
            .include(
                ["credential", "display_name", "nested"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            );
        assert_eq!(
            instance
                .constrained_by(route)
                .filter_json(value.clone())
                .unwrap(),
            serde_json::json!({
                "display_name": "visible",
                "nested": {"privateKey": "a different nested field"},
            })
        );

        let instance = ResponseModelConfig::new()
            .with_aliases(&[
                ("credential", "privateKey"),
                ("display_name", "displayName"),
            ])
            .exclude(["credential".to_owned()].into_iter().collect());
        let route =
            ResponseModelConfig::new().exclude(["displayName".to_owned()].into_iter().collect());
        assert_eq!(
            instance.constrained_by(route).filter_json(value).unwrap(),
            serde_json::json!({"nested": {"privateKey": "a different nested field"}})
        );

        let aliases = &[("public", "private"), ("private", "public")];
        for by_alias in [false, true] {
            let instance = ResponseModelConfig::new()
                .with_aliases(aliases)
                .exclude(["private".to_owned()].into_iter().collect());
            let route = ResponseModelConfig::new()
                .with_aliases(aliases)
                .by_alias(by_alias);
            let expected = if by_alias {
                serde_json::json!({"private": "visible"})
            } else {
                serde_json::json!({"public": "visible"})
            };
            assert_eq!(
                instance
                    .constrained_by(route)
                    .filter_json(serde_json::json!({"private": "visible", "public": "secret"}))
                    .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn declared_model_policies_intersect_original_array_positions() {
        use ResponseFieldSelection as Selection;
        let value = serde_json::json!([
            {"id": 1, "secret": "first"},
            {"id": 2, "secret": "second"},
            {"id": 3, "secret": "third"},
        ]);
        let instance = ResponseModelConfig::new().exclude_selection(Selection::Items {
            all: Some(Box::new(Selection::fields(["secret"]))),
            indices: [(0, Selection::All)].into_iter().collect(),
        });
        let route = ResponseModelConfig::new().include_selection(Selection::items([
            (0, Selection::All),
            (-1, Selection::All),
        ]));
        assert_eq!(
            instance
                .constrained_by(route)
                .filter_json(value.clone())
                .unwrap(),
            serde_json::json!([{"id": 3}])
        );

        // Positive and negative selectors only intersect after resolving each
        // against this original array's length, before either policy removes items.
        let first = ResponseModelConfig::new()
            .include_selection(Selection::items([(0, Selection::fields(["id"]))]));
        let same =
            ResponseModelConfig::new().include_selection(Selection::items([(-3, Selection::All)]));
        let last = ResponseModelConfig::new()
            .exclude_selection(Selection::all_items(Selection::fields(["secret"])));
        assert_eq!(
            first
                .constrained_by(same)
                .constrained_by(last)
                .filter_json(value)
                .unwrap(),
            serde_json::json!([{"id": 1}])
        );
    }

    #[test]
    fn declared_model_policies_compare_original_defaults_before_nested_filtering() {
        fn defaults() -> Result<serde_json::Value, String> {
            serde_json::from_str(r#"{"child":{"name":"same"},"active":false}"#)
                .map_err(|error| error.to_string())
        }
        let instance = ResponseModelConfig::new().exclude_selection(
            ResponseFieldSelection::nested([("child", ResponseFieldSelection::fields(["secret"]))]),
        );
        let route = ResponseModelConfig::new()
            .with_defaults_json_provider(defaults)
            .exclude_defaults(true);
        assert_eq!(
            instance
                .constrained_by(route)
                .filter_json(serde_json::json!({
                    "child": {"name": "same", "secret": "private"}, "active": false,
                }))
                .unwrap(),
            serde_json::json!({"child": {"name": "same"}})
        );
    }

    #[test]
    fn declared_model_policies_retain_unset_null_and_independent_includes() {
        let instance = ResponseModelConfig::new()
            .with_set_fields(
                ["id", "secret", "note"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            )
            .exclude_unset(true)
            .include(
                ["id", "secret", "note", "not_set"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            )
            .exclude(["secret".to_owned()].into_iter().collect())
            .exclude_none(true);
        let route = ResponseModelConfig::new()
            .include(
                ["id", "secret", "note", "not_set", "extra"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            )
            .exclude_none(false);
        assert_eq!(
            instance
                .constrained_by(route)
                .filter_json(serde_json::json!({
                    "id": 1, "secret": "private", "note": null, "not_set": "default", "extra": 5,
                }))
                .unwrap(),
            serde_json::json!({"id": 1})
        );
    }

    #[test]
    fn declared_model_policies_validate_every_config_before_empty_or_excluded_output() {
        for value in [
            serde_json::json!([]),
            serde_json::json!(null),
            serde_json::json!(1),
        ] {
            for instance in [
                ResponseModelConfig::new().exclude_unset(true),
                ResponseModelConfig::new().exclude_defaults(true),
                ResponseModelConfig::new().by_alias(true),
            ] {
                let route =
                    ResponseModelConfig::new().exclude_selection(ResponseFieldSelection::All);
                assert!(
                    instance
                        .constrained_by(route)
                        .filter_json(value.clone())
                        .is_err()
                );
            }
        }
        let instance = ResponseModelConfig::new().with_aliases(&[("same", "one"), ("same", "two")]);
        let route = ResponseModelConfig::new().exclude_selection(ResponseFieldSelection::All);
        assert!(
            instance
                .constrained_by(route)
                .filter_json(serde_json::json!([]))
                .is_err()
        );
    }

    #[test]
    fn response_model_config_default() {
        let config = ResponseModelConfig::new();
        assert!(config.include.is_none());
        assert!(config.exclude.is_none());
        assert!(!config.by_alias);
        assert!(!config.exclude_unset);
        assert!(!config.exclude_defaults);
        assert!(!config.exclude_none);
    }

    #[test]
    fn response_model_config_include() {
        let fields: std::collections::HashSet<String> =
            ["id", "name"].iter().map(|s| (*s).to_string()).collect();
        let config = ResponseModelConfig::new().include(fields.clone());
        assert_eq!(config.include, Some(fields));
    }

    #[test]
    fn response_model_config_exclude() {
        let fields: std::collections::HashSet<String> =
            ["password"].iter().map(|s| (*s).to_string()).collect();
        let config = ResponseModelConfig::new().exclude(fields.clone());
        assert_eq!(config.exclude, Some(fields));
    }

    #[test]
    fn response_model_config_by_alias() {
        let config = ResponseModelConfig::new().by_alias(true);
        assert!(config.by_alias);
    }

    #[test]
    fn response_model_config_exclude_none() {
        let config = ResponseModelConfig::new().exclude_none(true);
        assert!(config.exclude_none);
    }

    #[test]
    fn response_model_config_exclude_unset() {
        let config = ResponseModelConfig::new().exclude_unset(true);
        assert!(config.exclude_unset);
    }

    #[test]
    fn response_model_config_exclude_defaults() {
        let config = ResponseModelConfig::new().exclude_defaults(true);
        assert!(config.exclude_defaults);
    }

    #[test]
    fn response_model_config_has_filtering() {
        let config = ResponseModelConfig::new();
        assert!(!config.has_filtering());

        let config =
            ResponseModelConfig::new().include(["id"].iter().map(|s| (*s).to_string()).collect());
        assert!(config.has_filtering());

        let config = ResponseModelConfig::new()
            .exclude(["password"].iter().map(|s| (*s).to_string()).collect());
        assert!(config.has_filtering());

        let config = ResponseModelConfig::new().exclude_none(true);
        assert!(config.has_filtering());
    }

    #[test]
    fn response_model_config_filter_json_include() {
        let config = ResponseModelConfig::new()
            .include(["id", "name"].iter().map(|s| (*s).to_string()).collect());

        let value = serde_json::json!({
            "id": 1,
            "name": "Alice",
            "email": "alice@example.com",
            "password": "secret"
        });

        let filtered = config.filter_json(value).unwrap();
        assert_eq!(filtered.get("id"), Some(&serde_json::json!(1)));
        assert_eq!(filtered.get("name"), Some(&serde_json::json!("Alice")));
        assert!(filtered.get("email").is_none());
        assert!(filtered.get("password").is_none());
    }

    #[test]
    fn response_model_config_filter_json_exclude() {
        let config = ResponseModelConfig::new().exclude(
            ["password", "secret"]
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        );

        let value = serde_json::json!({
            "id": 1,
            "name": "Alice",
            "password": "secret123",
            "secret": "hidden"
        });

        let filtered = config.filter_json(value).unwrap();
        assert_eq!(filtered.get("id"), Some(&serde_json::json!(1)));
        assert_eq!(filtered.get("name"), Some(&serde_json::json!("Alice")));
        assert!(filtered.get("password").is_none());
        assert!(filtered.get("secret").is_none());
    }

    #[test]
    fn response_model_config_filter_json_exclude_none() {
        let config = ResponseModelConfig::new().exclude_none(true);

        let value = serde_json::json!({
            "id": 1,
            "name": "Alice",
            "middle_name": null,
            "nickname": null
        });

        let filtered = config.filter_json(value).unwrap();
        assert_eq!(filtered.get("id"), Some(&serde_json::json!(1)));
        assert_eq!(filtered.get("name"), Some(&serde_json::json!("Alice")));
        assert!(filtered.get("middle_name").is_none());
        assert!(filtered.get("nickname").is_none());
    }

    #[test]
    fn response_model_config_filter_json_combined() {
        let config = ResponseModelConfig::new()
            .include(
                ["id", "name", "email", "middle_name"]
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
            )
            .exclude_none(true);

        let value = serde_json::json!({
            "id": 1,
            "name": "Alice",
            "email": "alice@example.com",
            "middle_name": null,
            "password": "secret"
        });

        let filtered = config.filter_json(value).unwrap();
        assert_eq!(filtered.get("id"), Some(&serde_json::json!(1)));
        assert_eq!(filtered.get("name"), Some(&serde_json::json!("Alice")));
        assert_eq!(
            filtered.get("email"),
            Some(&serde_json::json!("alice@example.com"))
        );
        assert!(filtered.get("middle_name").is_none()); // null, excluded
        assert!(filtered.get("password").is_none()); // not in include
    }

    #[test]
    fn response_model_config_by_alias_requires_alias_metadata() {
        let config = ResponseModelConfig::new().by_alias(true);
        let value = serde_json::json!({"userId": 1, "name": "Alice"});
        assert!(config.filter_json(value).is_err());
    }

    #[test]
    fn response_model_config_by_alias_normalizes_and_realiases() {
        static ALIASES: &[(&str, &str)] = &[("user_id", "userId")];

        // Input uses alias, output canonical when by_alias is false.
        let config = ResponseModelConfig::new().with_aliases(ALIASES);
        let value = serde_json::json!({"userId": 1, "name": "Alice"});
        let filtered = config.filter_json(value).unwrap();
        assert_eq!(filtered.get("user_id"), Some(&serde_json::json!(1)));
        assert!(filtered.get("userId").is_none());

        // Input uses canonical, output alias when by_alias is true.
        let config = ResponseModelConfig::new()
            .with_aliases(ALIASES)
            .by_alias(true);
        let value = serde_json::json!({"user_id": 1, "name": "Alice"});
        let filtered = config.filter_json(value).unwrap();
        assert_eq!(filtered.get("userId"), Some(&serde_json::json!(1)));
        assert!(filtered.get("user_id").is_none());
    }

    #[test]
    fn response_model_config_cross_aliases_do_not_rewrite_fields_twice() {
        for aliases in [
            &[("a", "wire_a"), ("c", "a")][..],
            &[("c", "a"), ("a", "wire_a")][..],
        ] {
            for by_alias in [false, true] {
                let config = ResponseModelConfig::new()
                    .with_aliases(aliases)
                    .by_alias(by_alias);
                let input = serde_json::json!({"wire_a": "secret", "a": "public"});
                let expected = if by_alias {
                    input.clone()
                } else {
                    serde_json::json!({"a": "secret", "c": "public"})
                };
                assert_eq!(config.filter_json(input.clone()).unwrap(), expected);

                let config = config.exclude(["a".to_owned()].into_iter().collect());
                let expected = if by_alias {
                    serde_json::json!({"a": "public"})
                } else {
                    serde_json::json!({"c": "public"})
                };
                assert_eq!(config.filter_json(input).unwrap(), expected);
                assert_eq!(
                    config
                        .filter_json(serde_json::json!({"wire_a": "secret"}))
                        .unwrap(),
                    serde_json::json!({})
                );
            }
        }
    }

    #[test]
    fn response_model_config_alias_cycles_roundtrip_and_filter_correct_fields() {
        for aliases in [&[("a", "b"), ("b", "a")][..], &[("b", "a"), ("a", "b")][..]] {
            let config = ResponseModelConfig::new().with_aliases(aliases);
            let input = serde_json::json!({"a": "public", "b": "secret"});
            assert_eq!(
                config.filter_json(input.clone()).unwrap(),
                serde_json::json!({"a": "secret", "b": "public"})
            );
            assert_eq!(
                config
                    .clone()
                    .by_alias(true)
                    .filter_json(input.clone())
                    .unwrap(),
                input
            );
            for by_alias in [false, true] {
                let expected = if by_alias {
                    serde_json::json!({"a": "public"})
                } else {
                    serde_json::json!({"b": "public"})
                };
                assert_eq!(
                    config
                        .clone()
                        .by_alias(by_alias)
                        .exclude(["a".to_owned()].into_iter().collect())
                        .filter_json(input.clone())
                        .unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn response_model_config_ambiguous_aliases_fail_closed() {
        for (aliases, input) in [
            (
                &[("a", "wire")][..],
                serde_json::json!({"a": "canonical", "wire": "alias"}),
            ),
            (
                &[("a", "wire"), ("b", "wire")][..],
                serde_json::json!({"wire": "ambiguous"}),
            ),
            (
                &[("a", "wire_a"), ("a", "wire_b")][..],
                serde_json::json!({"wire_a": "first", "wire_b": "second"}),
            ),
        ] {
            for by_alias in [false, true] {
                assert!(
                    ResponseModelConfig::new()
                        .with_aliases(aliases)
                        .by_alias(by_alias)
                        .filter_json(input.clone())
                        .is_err()
                );
            }
        }
        assert!(
            ResponseModelConfig::new()
                .with_aliases(&[("a", "wire_a"), ("a", "wire_b")])
                .by_alias(true)
                .filter_json(serde_json::json!({"wire_a": "ambiguous output"}))
                .is_err()
        );
        assert_eq!(
            ResponseModelConfig::new()
                .with_aliases(&[("a", "wire_a"), ("a", "wire_a"), ("b", "b")])
                .by_alias(true)
                .filter_json(serde_json::json!({"wire_a": 1, "b": 2}))
                .unwrap(),
            serde_json::json!({"wire_a": 1, "b": 2})
        );
    }

    #[test]
    fn response_model_config_exclude_defaults_requires_defaults_provider() {
        let config = ResponseModelConfig::new().exclude_defaults(true);
        let value = serde_json::json!({"active": false});
        assert!(config.filter_json(value).is_err());
    }

    #[test]
    fn response_model_config_exclude_defaults_filters_matching_fields() {
        #[derive(Default, Serialize)]
        struct UserDefaults {
            active: bool,
            name: String,
        }

        // Default active=false, name=""; should drop active but keep name when name != default.
        let config = ResponseModelConfig::new()
            .with_defaults_from::<UserDefaults>()
            .exclude_defaults(true);
        let value = serde_json::json!({"active": false, "name": "Alice"});
        let filtered = config.filter_json(value).unwrap();
        assert!(filtered.get("active").is_none());
        assert_eq!(filtered.get("name"), Some(&serde_json::json!("Alice")));
    }

    #[test]
    fn response_model_metadata_follows_optional_boxed_and_sequence_aliases() {
        #[derive(Default, Serialize)]
        struct Model {
            #[serde(rename = "displayName")]
            display_name: String,
            active: bool,
        }

        // Existing manual alias implementations need no additional member.
        impl ResponseModelAliases for Model {
            fn response_model_aliases() -> &'static [(&'static str, &'static str)] {
                &[("display_name", "displayName")]
            }
        }
        impl ResponseModelType for Model {
            type Model = Self;
        }

        type Rows = Vec<Option<Box<[Model; 1]>>>;
        let config = ResponseModelConfig::new()
            .with_aliases_from::<Rows>()
            .by_alias(false)
            .with_model_defaults_from::<Rows>()
            .exclude_defaults(true);
        assert_eq!(
            config
                .filter_json(serde_json::json!([
                    [{"displayName": "Alice", "active": false}],
                    null
                ]))
                .unwrap(),
            serde_json::json!([[{"display_name": "Alice"}], null])
        );

        // Defaults alone preserve Serde names and also resolve boxed slices.
        let config = ResponseModelConfig::new()
            .with_model_defaults_from::<Box<[Model]>>()
            .exclude_defaults(true);
        assert_eq!(
            config
                .filter_json(serde_json::json!([{"displayName": "Alice", "active": false}]))
                .unwrap(),
            serde_json::json!([{"displayName": "Alice"}])
        );
    }

    #[test]
    fn response_model_config_exclude_unset_requires_set_fields() {
        let config = ResponseModelConfig::new().exclude_unset(true);
        let value = serde_json::json!({"id": 1, "name": "Alice"});
        assert!(config.filter_json(value).is_err());
    }

    #[test]
    fn response_model_config_exclude_unset_filters_not_set() {
        let set_fields: std::collections::HashSet<String> =
            ["id", "name"].iter().map(|s| (*s).to_string()).collect();
        let config = ResponseModelConfig::new()
            .with_set_fields(set_fields)
            .exclude_unset(true);
        let value = serde_json::json!({"id": 1, "name": "Alice", "email": "a@b.com"});
        let filtered = config.filter_json(value).unwrap();
        assert_eq!(filtered.get("id"), Some(&serde_json::json!(1)));
        assert_eq!(filtered.get("name"), Some(&serde_json::json!("Alice")));
        assert!(filtered.get("email").is_none());
    }

    #[test]
    fn response_model_config_filters_each_root_collection_model() {
        let config = ResponseModelConfig::new()
            .include(
                ["id", "password", "child"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            )
            .exclude(["password"].into_iter().map(String::from).collect());
        let value = serde_json::json!([
            [{
                "id": 1,
                "password": "private",
                "email": "not included",
                "child": {"password": "nested field needs an explicit selection"},
            }],
            null,
            {"id": 2, "password": "also private", "child": {"flag": null}},
        ]);
        assert_eq!(
            config.filter_json(value).unwrap(),
            serde_json::json!([
                [{
                    "id": 1,
                    "child": {"password": "nested field needs an explicit selection"},
                }],
                null,
                {"id": 2, "child": {"flag": null}},
            ])
        );
    }

    #[test]
    fn response_selection_combines_default_and_original_index_selections() {
        use ResponseFieldSelection as Selection;

        let config = ResponseModelConfig::new()
            .include_selection(Selection::Items {
                all: Some(Box::new(Selection::fields(["id"]))),
                indices: [
                    (0, Selection::fields(["name"])),
                    (-3, Selection::fields(["role"])),
                    (-1, Selection::All),
                    (99, Selection::All),
                    (isize::MIN, Selection::All),
                ]
                .into_iter()
                .collect(),
            })
            .exclude_selection(Selection::Items {
                all: Some(Box::new(Selection::fields(["password"]))),
                indices: [(1, Selection::All)].into_iter().collect(),
            });
        let value = serde_json::json!([
            {"id": 1, "name": "first", "role": "reader", "password": "a"},
            {"id": 2, "name": "second", "role": "writer", "password": "b"},
            {"id": 3, "name": "third", "role": "reader", "password": "c"},
        ]);
        assert_eq!(
            config.filter_json(value).unwrap(),
            serde_json::json!([
                {"id": 1, "name": "first", "role": "reader"},
                {"id": 3, "name": "third", "role": "reader"},
            ])
        );
    }

    #[test]
    fn response_selection_omits_nested_null_fields_but_keeps_null_elements() {
        use ResponseFieldSelection as Selection;

        let config = ResponseModelConfig::new()
            .exclude_none(true)
            .exclude_selection(Selection::nested([
                (
                    "items",
                    Selection::all_items(Selection::fields(["password"])),
                ),
                ("optional", Selection::fields(["secret"])),
            ]));
        let value = serde_json::json!({
            "none": null,
            "optional": null,
            "items": [
                null,
                {"password": "private", "absent": null, "inner": {"none": null, "keep": true}},
            ],
            "matrix": [[null, {"missing": null}], null],
        });
        assert_eq!(
            config.filter_json(value).unwrap(),
            serde_json::json!({
                "items": [null, {"inner": {"keep": true}}],
                "matrix": [[null, {}], null],
            })
        );
    }

    #[test]
    fn response_model_defaults_normalize_aliases_without_rewriting_nested_models() {
        static ALIASES: &[(&str, &str)] = &[
            ("display_name", "displayName"),
            ("enabled_flag", "enabledFlag"),
        ];
        let value = serde_json::json!([
            {"displayName": "Alice", "enabledFlag": false, "child": {"enabledFlag": false}},
            {"displayName": "", "enabledFlag": true, "child": {"enabledFlag": false}},
        ]);
        for by_alias in [false, true] {
            let config = ResponseModelConfig::new()
                .with_aliases(ALIASES)
                .by_alias(by_alias)
                .with_defaults_json_provider(|| {
                    Ok(serde_json::json!({"displayName": "", "enabledFlag": false}))
                })
                .exclude_defaults(true);
            let expected = if by_alias {
                serde_json::json!([
                    {"displayName": "Alice", "child": {"enabledFlag": false}},
                    {"enabledFlag": true, "child": {"enabledFlag": false}},
                ])
            } else {
                serde_json::json!([
                    {"display_name": "Alice", "child": {"enabledFlag": false}},
                    {"enabled_flag": true, "child": {"enabledFlag": false}},
                ])
            };
            assert_eq!(config.filter_json(value.clone()).unwrap(), expected);
        }
    }

    #[test]
    fn response_model_defaults_compare_fields_before_recursive_omission() {
        let config = ResponseModelConfig::new()
            .with_defaults_json_provider(|| Ok(serde_json::json!({"details": {}})))
            .exclude_defaults(true)
            .exclude_none(true);
        let value = serde_json::json!([
            {"details": {"omitted": null}},
            {"details": {}},
        ]);
        assert_eq!(
            config.filter_json(value).unwrap(),
            serde_json::json!([{"details": {}}, {}])
        );
    }

    #[test]
    fn response_model_metadata_is_required_even_for_empty_collections() {
        for config in [
            ResponseModelConfig::new().by_alias(true),
            ResponseModelConfig::new().exclude_unset(true),
            ResponseModelConfig::new().exclude_defaults(true),
        ] {
            assert!(config.filter_json(serde_json::json!([])).is_err());
            assert!(config.filter_json(serde_json::Value::Null).is_err());
        }

        let config = ResponseModelConfig::new()
            .with_aliases(&[])
            .by_alias(true)
            .with_set_fields(["id"].into_iter().map(String::from).collect())
            .exclude_unset(true);
        assert_eq!(
            config
                .filter_json(serde_json::json!([
                    {"id": 1, "name": "Alice"},
                    {"id": 2, "name": "Bob"},
                ]))
                .unwrap(),
            serde_json::json!([{"id": 1}, {"id": 2}])
        );
        assert_eq!(
            config.filter_json(serde_json::json!([])).unwrap(),
            serde_json::json!([])
        );
    }

    #[test]
    fn response_selection_rejects_incompatible_containers_and_merges() {
        use ResponseFieldSelection as Selection;

        for (selection, value) in [
            (Selection::fields(["password"]), serde_json::json!([])),
            (
                Selection::items([(0, Selection::All)]),
                serde_json::json!({}),
            ),
            (
                Selection::nested([("user", Selection::fields(["password"]))]),
                serde_json::json!({"user": "opaque"}),
            ),
            (
                Selection::Items {
                    all: Some(Box::new(Selection::fields(["password"]))),
                    indices: [(0, Selection::items([(0, Selection::All)]))]
                        .into_iter()
                        .collect(),
                },
                serde_json::json!([{"password": "private"}]),
            ),
        ] {
            let config = ResponseModelConfig::new().exclude_selection(selection);
            assert!(config.filter_json(value).is_err());
        }

        let optional = ResponseModelConfig::new().include_selection(Selection::nested([(
            "profile",
            Selection::fields(["name"]),
        )]));
        assert_eq!(
            optional
                .filter_json(serde_json::json!({"profile": null, "ignored": true}))
                .unwrap(),
            serde_json::json!({"profile": null})
        );
    }

    #[test]
    fn response_selection_composes_with_flat_filters_and_whole_value_selection() {
        use ResponseFieldSelection as Selection;

        let config = ResponseModelConfig::new()
            .include(["id", "password"].into_iter().map(String::from).collect())
            .exclude(["password"].into_iter().map(String::from).collect())
            .include_selection(Selection::fields(["id", "name", "password"]));
        assert_eq!(
            config
                .filter_json(serde_json::json!({"id": 1, "name": "Alice", "password": "private"}))
                .unwrap(),
            serde_json::json!({"id": 1})
        );
        assert_eq!(
            ResponseModelConfig::new()
                .exclude_selection(Selection::All)
                .filter_json(serde_json::json!({"password": "private"}))
                .unwrap(),
            serde_json::Value::Null
        );
        assert_eq!(
            ResponseModelConfig::new()
                .include_selection(Selection::fields(Vec::<String>::new()))
                .filter_json(serde_json::json!({"id": 1}))
                .unwrap(),
            serde_json::json!({})
        );
        assert_eq!(
            ResponseModelConfig::new()
                .include_selection(Selection::items([]))
                .filter_json(serde_json::json!([1, 2]))
                .unwrap(),
            serde_json::json!([])
        );
    }

    #[test]
    fn response_model_collection_alias_collisions_and_invalid_defaults_fail() {
        let aliases = ResponseModelConfig::new().with_aliases(&[("user_id", "userId")]);
        assert!(
            aliases
                .filter_json(serde_json::json!([{"user_id": 1, "userId": 2}]))
                .is_err()
        );
        let defaults = ResponseModelConfig::new()
            .with_defaults_json_provider(|| Ok(serde_json::json!([])))
            .exclude_defaults(true);
        assert!(defaults.filter_json(serde_json::json!([])).is_err());
    }

    // =========================================================================
    // ValidatedResponse tests
    // =========================================================================

    #[test]
    fn validated_response_serializes_struct() {
        #[derive(Serialize, fastapi_macros::Validate)]
        struct User {
            #[validate(range(min = 1))]
            id: i64,
            name: String,
        }

        let user = User {
            id: 1,
            name: "Alice".to_string(),
        };

        let response = ValidatedResponse::new(user).into_response();
        assert_eq!(response.status().as_u16(), 200);

        if let ResponseBody::Bytes(bytes) = response.body_ref() {
            let parsed: serde_json::Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(parsed["id"], 1);
            assert_eq!(parsed["name"], "Alice");
        } else {
            panic!("Expected Bytes body");
        }
    }

    #[test]
    fn validated_response_excludes_fields() {
        #[derive(Serialize, fastapi_macros::Validate)]
        struct User {
            #[validate(range(min = 1))]
            id: i64,
            name: String,
            password: String,
        }

        let user = User {
            id: 1,
            name: "Alice".to_string(),
            password: "secret123".to_string(),
        };

        let response = ValidatedResponse::new(user)
            .with_config(
                ResponseModelConfig::new()
                    .exclude(["password"].iter().map(|s| (*s).to_string()).collect()),
            )
            .into_response();

        assert_eq!(response.status().as_u16(), 200);

        if let ResponseBody::Bytes(bytes) = response.body_ref() {
            let parsed: serde_json::Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(parsed["id"], 1);
            assert_eq!(parsed["name"], "Alice");
            assert!(parsed.get("password").is_none());
        } else {
            panic!("Expected Bytes body");
        }
    }

    #[test]
    fn validated_response_includes_fields() {
        #[derive(Serialize, fastapi_macros::Validate)]
        struct User {
            #[validate(range(min = 1))]
            id: i64,
            name: String,
            email: String,
            password: String,
        }

        let user = User {
            id: 1,
            name: "Alice".to_string(),
            email: "alice@example.com".to_string(),
            password: "secret123".to_string(),
        };

        let response = ValidatedResponse::new(user)
            .with_config(
                ResponseModelConfig::new()
                    .include(["id", "name"].iter().map(|s| (*s).to_string()).collect()),
            )
            .into_response();

        assert_eq!(response.status().as_u16(), 200);

        if let ResponseBody::Bytes(bytes) = response.body_ref() {
            let parsed: serde_json::Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(parsed["id"], 1);
            assert_eq!(parsed["name"], "Alice");
            assert!(parsed.get("email").is_none());
            assert!(parsed.get("password").is_none());
        } else {
            panic!("Expected Bytes body");
        }
    }

    #[test]
    fn validated_response_exclude_none_values() {
        #[derive(Serialize, fastapi_macros::Validate)]
        struct User {
            #[validate(range(min = 1))]
            id: i64,
            name: String,
            nickname: Option<String>,
        }

        let user = User {
            id: 1,
            name: "Alice".to_string(),
            nickname: None,
        };

        let response = ValidatedResponse::new(user)
            .with_config(ResponseModelConfig::new().exclude_none(true))
            .into_response();

        assert_eq!(response.status().as_u16(), 200);

        if let ResponseBody::Bytes(bytes) = response.body_ref() {
            let parsed: serde_json::Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(parsed["id"], 1);
            assert_eq!(parsed["name"], "Alice");
            assert!(parsed.get("nickname").is_none());
        } else {
            panic!("Expected Bytes body");
        }
    }

    #[test]
    fn validated_response_content_type_is_json() {
        #[derive(Serialize, fastapi_macros::Validate)]
        struct Data {
            #[validate(range(min = 1))]
            value: i32,
        }

        let response = ValidatedResponse::new(Data { value: 42 }).into_response();

        let content_type = response
            .headers()
            .iter()
            .find(|(name, _)| name == "content-type")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());

        assert_eq!(content_type, Some("application/json".to_string()));
    }

    // =========================================================================
    // Helper function tests
    // =========================================================================

    #[test]
    fn exclude_fields_helper() {
        #[derive(Serialize, fastapi_macros::Validate)]
        struct User {
            #[validate(range(min = 1))]
            id: i64,
            name: String,
            password: String,
        }

        let user = User {
            id: 1,
            name: "Alice".to_string(),
            password: "secret".to_string(),
        };

        let response = exclude_fields(user, &["password"]).into_response();

        if let ResponseBody::Bytes(bytes) = response.body_ref() {
            let parsed: serde_json::Value = serde_json::from_slice(bytes).unwrap();
            assert!(parsed.get("id").is_some());
            assert!(parsed.get("name").is_some());
            assert!(parsed.get("password").is_none());
        } else {
            panic!("Expected Bytes body");
        }
    }

    #[test]
    fn include_fields_helper() {
        #[derive(Serialize, fastapi_macros::Validate)]
        struct User {
            #[validate(range(min = 1))]
            id: i64,
            name: String,
            email: String,
            password: String,
        }

        let user = User {
            id: 1,
            name: "Alice".to_string(),
            email: "alice@example.com".to_string(),
            password: "secret".to_string(),
        };

        let response = include_fields(user, &["id", "name"]).into_response();

        if let ResponseBody::Bytes(bytes) = response.body_ref() {
            let parsed: serde_json::Value = serde_json::from_slice(bytes).unwrap();
            assert!(parsed.get("id").is_some());
            assert!(parsed.get("name").is_some());
            assert!(parsed.get("email").is_none());
            assert!(parsed.get("password").is_none());
        } else {
            panic!("Expected Bytes body");
        }
    }

    // ====================================================================
    // Conditional request (ETag) tests
    // ====================================================================

    #[test]
    fn status_code_precondition_failed() {
        assert_eq!(StatusCode::PRECONDITION_FAILED.as_u16(), 412);
        assert_eq!(
            StatusCode::PRECONDITION_FAILED.canonical_reason(),
            "Precondition Failed"
        );
    }

    #[test]
    fn response_not_modified_status() {
        let resp = Response::not_modified();
        assert_eq!(resp.status().as_u16(), 304);
    }

    #[test]
    fn response_precondition_failed_status() {
        let resp = Response::precondition_failed();
        assert_eq!(resp.status().as_u16(), 412);
    }

    #[test]
    fn response_with_etag() {
        let resp = Response::ok().with_etag("\"abc123\"");
        let etag = resp
            .headers()
            .iter()
            .find(|(n, _)| n == "ETag")
            .map(|(_, v)| String::from_utf8_lossy(v).to_string());
        assert_eq!(etag, Some("\"abc123\"".to_string()));
    }

    #[test]
    fn response_with_weak_etag() {
        let resp = Response::ok().with_weak_etag("\"abc123\"");
        let etag = resp
            .headers()
            .iter()
            .find(|(n, _)| n == "ETag")
            .map(|(_, v)| String::from_utf8_lossy(v).to_string());
        assert_eq!(etag, Some("W/\"abc123\"".to_string()));
    }

    #[test]
    fn response_with_weak_etag_already_prefixed() {
        let resp = Response::ok().with_weak_etag("W/\"abc123\"");
        let etag = resp
            .headers()
            .iter()
            .find(|(n, _)| n == "ETag")
            .map(|(_, v)| String::from_utf8_lossy(v).to_string());
        assert_eq!(etag, Some("W/\"abc123\"".to_string()));
    }

    #[test]
    fn check_if_none_match_exact() {
        // Exact match -> false (send 304)
        assert!(!check_if_none_match("\"abc\"", "\"abc\""));
    }

    #[test]
    fn check_if_none_match_no_match() {
        // No match -> true (send full response)
        assert!(check_if_none_match("\"abc\"", "\"def\""));
    }

    #[test]
    fn check_if_none_match_wildcard() {
        assert!(!check_if_none_match("*", "\"anything\""));
    }

    #[test]
    fn check_if_none_match_multiple_etags() {
        // Second ETag matches
        assert!(!check_if_none_match("\"aaa\", \"bbb\", \"ccc\"", "\"bbb\""));
        // None match
        assert!(check_if_none_match("\"aaa\", \"bbb\"", "\"ccc\""));
    }

    #[test]
    fn check_if_none_match_weak_comparison() {
        // Weak ETags should match in If-None-Match (weak comparison)
        assert!(!check_if_none_match("W/\"abc\"", "\"abc\""));
        assert!(!check_if_none_match("\"abc\"", "W/\"abc\""));
        assert!(!check_if_none_match("W/\"abc\"", "W/\"abc\""));
    }

    #[test]
    fn check_if_match_exact() {
        // Exact match -> true (proceed)
        assert!(check_if_match("\"abc\"", "\"abc\""));
    }

    #[test]
    fn check_if_match_no_match() {
        // No match -> false (412)
        assert!(!check_if_match("\"abc\"", "\"def\""));
    }

    #[test]
    fn check_if_match_wildcard() {
        assert!(check_if_match("*", "\"anything\""));
    }

    #[test]
    fn check_if_match_weak_etag_fails() {
        // If-Match requires strong comparison - weak ETags never match
        assert!(!check_if_match("W/\"abc\"", "\"abc\""));
        assert!(!check_if_match("\"abc\"", "W/\"abc\""));
    }

    #[test]
    fn check_if_match_multiple_etags() {
        assert!(check_if_match("\"aaa\", \"bbb\"", "\"bbb\""));
        assert!(!check_if_match("\"aaa\", \"bbb\"", "\"ccc\""));
    }

    #[test]
    fn apply_conditional_get_304() {
        use crate::request::Method;

        let headers = vec![("If-None-Match".to_string(), b"\"abc123\"".to_vec())];
        let response = Response::ok().with_etag("\"abc123\"");
        let result = apply_conditional(&headers, Method::Get, response);
        assert_eq!(result.status().as_u16(), 304);
    }

    #[test]
    fn apply_conditional_get_no_match_200() {
        use crate::request::Method;

        let headers = vec![("If-None-Match".to_string(), b"\"old\"".to_vec())];
        let response = Response::ok().with_etag("\"new\"");
        let result = apply_conditional(&headers, Method::Get, response);
        assert_eq!(result.status().as_u16(), 200);
    }

    #[test]
    fn apply_conditional_does_not_claim_to_protect_completed_mutations() {
        use crate::request::Method;

        let headers = vec![("If-Match".to_string(), b"\"old\"".to_vec())];
        for method in [Method::Post, Method::Put, Method::Patch, Method::Delete] {
            let response = Response::created()
                .with_etag("\"new\"")
                .body_text("already changed");
            let result = apply_conditional(&headers, method, response);
            assert_eq!(result.status(), StatusCode::CREATED);
            assert!(
                matches!(result.body_ref(), ResponseBody::Bytes(bytes) if bytes == b"already changed")
            );
        }
    }

    #[test]
    fn apply_conditional_put_match_200() {
        use crate::request::Method;

        let headers = vec![("If-Match".to_string(), b"\"current\"".to_vec())];
        let response = Response::ok().with_etag("\"current\"");
        let result = apply_conditional(&headers, Method::Put, response);
        assert_eq!(result.status().as_u16(), 200);
    }

    #[test]
    fn apply_conditional_no_etag_passthrough() {
        use crate::request::Method;

        let headers = vec![("If-None-Match".to_string(), b"\"abc\"".to_vec())];
        let response = Response::ok(); // No ETag
        let result = apply_conditional(&headers, Method::Get, response);
        assert_eq!(result.status().as_u16(), 200);
    }

    fn parsed_preconditions(
        method: crate::Method,
        fields: &[(&str, &[u8])],
    ) -> RequestPreconditions {
        let mut request = crate::Request::new(method, "/resource");
        for &(name, value) in fields {
            request.headers_mut().append(name, value.to_vec());
        }
        RequestPreconditions::parse(&request).unwrap()
    }

    #[test]
    fn preconditions_use_existence_independently_of_validator_availability() {
        use crate::Method;
        use PreconditionDecision::{NotModified, PreconditionFailed, Proceed};

        for method in [
            Method::Get,
            Method::Head,
            Method::Post,
            Method::Put,
            Method::Patch,
            Method::Delete,
        ] {
            let required = parsed_preconditions(method, &[("if-match", b"*")]);
            assert_eq!(
                required.evaluate(&RepresentationValidators::existing()),
                Proceed
            );
            assert_eq!(
                required.evaluate(&RepresentationValidators::absent()),
                PreconditionFailed
            );
            let excluded = parsed_preconditions(method, &[("if-none-match", b"*")]);
            assert_eq!(
                excluded.evaluate(&RepresentationValidators::absent()),
                Proceed
            );
            assert_eq!(
                excluded.evaluate(&RepresentationValidators::existing()),
                if matches!(method, Method::Get | Method::Head) {
                    NotModified
                } else {
                    PreconditionFailed
                }
            );
        }
        let required = parsed_preconditions(Method::Put, &[("if-match", b"\"revision\"")]);
        let stale_absent = RepresentationValidators::absent()
            .with_etag("\"revision\"")
            .unwrap();
        assert_eq!(required.evaluate(&stale_absent), PreconditionFailed);
        assert_eq!(
            required.evaluate(&RepresentationValidators::existing()),
            PreconditionFailed
        );
        let no_conditions = parsed_preconditions(Method::Put, &[]);
        assert!(!no_conditions.has_if_match());
        assert!(!no_conditions.has_if_none_match());
        assert_eq!(
            no_conditions.evaluate(&RepresentationValidators::absent()),
            Proceed
        );
    }

    #[test]
    fn preconditions_compare_opaque_bytes_and_all_original_header_occurrences() {
        use crate::Method;
        use PreconditionDecision::{NotModified, PreconditionFailed, Proceed};

        for tag in [b"\"a,b\"".as_slice(), b"\"a\\\"", b"\"\xff\"", b"\"\""] {
            let current = RepresentationValidators::existing().with_etag(tag).unwrap();
            assert_eq!(
                parsed_preconditions(Method::Put, &[("if-match", tag)]).evaluate(&current),
                Proceed
            );
            assert_eq!(
                parsed_preconditions(Method::Post, &[("if-none-match", tag)]).evaluate(&current),
                PreconditionFailed
            );
            for combined in [false, true] {
                let mut request = crate::Request::new(Method::Get, "/resource");
                request.headers_mut().append("If-None-Match", tag.to_vec());
                if combined {
                    request.headers_mut().append_with_separator(
                        "if-none-match",
                        b"\"other\"".to_vec(),
                        b", ",
                    );
                } else {
                    request
                        .headers_mut()
                        .append("if-none-match", b"\"other\"".to_vec());
                }
                assert_eq!(
                    RequestPreconditions::parse(&request)
                        .unwrap()
                        .evaluate(&current),
                    NotModified
                );
            }
        }
        let strong = RepresentationValidators::existing()
            .with_etag("\"a,b\"")
            .unwrap();
        let weak = RepresentationValidators::existing()
            .with_etag("W/\"a,b\"")
            .unwrap();
        let weak_match = parsed_preconditions(Method::Put, &[("if-match", b"W/\"a,b\"")]);
        assert_eq!(weak_match.evaluate(&strong), PreconditionFailed);
        assert_eq!(weak_match.evaluate(&weak), PreconditionFailed);
        let weak_cache = parsed_preconditions(Method::Get, &[("if-none-match", b"W/\"a,b\"")]);
        assert_eq!(weak_cache.evaluate(&strong), NotModified);
        assert_eq!(weak_cache.evaluate(&weak), NotModified);
        assert!(check_if_match("\"other\", \"a,b\"", "\"a,b\""));
        assert!(!check_if_none_match("\"other\", W/\"a,b\"", "\"a,b\""));
    }

    #[test]
    fn malformed_tag_conditions_are_typed_errors_while_empty_lists_remain_conditions() {
        use crate::Method;
        for name in ["if-match", "if-none-match"] {
            for value in [
                b"unquoted".as_slice(),
                b"w/\"tag\"",
                b"W/ \"tag\"",
                b"\"tag",
                b"\"a b\"",
                b"\"a\x7f\"",
                b"*, \"tag\"",
                b"\"tag\" \"other\"",
            ] {
                let fields = vec![(name.to_owned(), value.to_vec())];
                let error = RequestPreconditions::from_headers(Method::Put, &fields).unwrap_err();
                assert_eq!(
                    error,
                    if name == "if-match" {
                        PreconditionError::InvalidIfMatch
                    } else {
                        PreconditionError::InvalidIfNoneMatch
                    }
                );
                let response = error.into_response();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert!(
                    response
                        .headers()
                        .iter()
                        .any(|(name, value)| name.eq_ignore_ascii_case("cache-control")
                            && value == b"no-store")
                );
            }
            let repeated_wildcard = vec![
                (name.to_owned(), b"*".to_vec()),
                (name.to_owned(), b"*".to_vec()),
            ];
            assert!(RequestPreconditions::from_headers(Method::Put, &repeated_wildcard).is_err());
        }
        let empty_match = parsed_preconditions(Method::Put, &[("if-match", b", ,\t")]);
        assert!(empty_match.has_if_match());
        assert_eq!(
            empty_match.evaluate(&RepresentationValidators::existing()),
            PreconditionDecision::PreconditionFailed
        );
        let empty_none = parsed_preconditions(Method::Get, &[("if-none-match", b"")]);
        assert!(empty_none.has_if_none_match());
        assert_eq!(
            empty_none.evaluate(&RepresentationValidators::existing()),
            PreconditionDecision::Proceed
        );
        assert!(check_if_none_match("\"unterminated", "\"current\""));
        assert!(!check_if_match("\"unterminated", "\"current\""));
        assert_eq!(
            InvalidEntityTag.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(StatusCode::PRECONDITION_REQUIRED.as_u16(), 428);
        assert_eq!(
            StatusCode::PRECONDITION_REQUIRED.canonical_reason(),
            "Precondition Required"
        );
    }

    #[test]
    fn preconditions_preserve_tag_date_precedence_and_ignore_invalid_or_repeated_dates() {
        use crate::Method;
        use PreconditionDecision::{NotModified, PreconditionFailed, Proceed};
        const PAST: &[u8] = b"Thu, 01 Jan 1970 00:00:01 GMT";
        const SAME: &[u8] = b"Thu, 01 Jan 1970 00:00:02 GMT";
        const FUTURE: &[u8] = b"Thu, 01 Jan 1970 00:00:03 GMT";
        let current = RepresentationValidators::existing()
            .with_etag("\"current\"")
            .unwrap()
            .with_last_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(2999));
        for (fields, expected) in [
            (
                vec![
                    ("if-match", b"\"other\"".as_slice()),
                    ("if-none-match", b"\"current\""),
                ],
                PreconditionFailed,
            ),
            (
                vec![
                    ("if-match", b"\"current\"".as_slice()),
                    ("if-unmodified-since", PAST),
                ],
                Proceed,
            ),
            (
                vec![
                    ("if-unmodified-since", PAST),
                    ("if-none-match", b"\"current\""),
                ],
                PreconditionFailed,
            ),
            (
                vec![
                    ("if-none-match", b"\"other\"".as_slice()),
                    ("if-modified-since", FUTURE),
                ],
                Proceed,
            ),
            (
                vec![
                    ("if-none-match", b"".as_slice()),
                    ("if-modified-since", FUTURE),
                ],
                Proceed,
            ),
            (vec![("if-modified-since", SAME)], NotModified),
            (vec![("if-unmodified-since", SAME)], Proceed),
            (
                vec![("if-unmodified-since", PAST), ("if-unmodified-since", PAST)],
                Proceed,
            ),
            (
                vec![("if-modified-since", FUTURE), ("if-modified-since", FUTURE)],
                Proceed,
            ),
            (
                vec![("if-modified-since", b"invalid date".as_slice())],
                Proceed,
            ),
            (
                vec![("if-unmodified-since", b"invalid date".as_slice())],
                Proceed,
            ),
        ] {
            assert_eq!(
                parsed_preconditions(Method::Get, &fields).evaluate(&current),
                expected,
                "{fields:?}"
            );
        }
        assert_eq!(
            parsed_preconditions(Method::Put, &[("if-modified-since", FUTURE)]).evaluate(&current),
            Proceed
        );
        assert_eq!(
            parsed_preconditions(Method::Get, &[("if-modified-since", FUTURE)])
                .evaluate(&RepresentationValidators::existing()),
            Proceed
        );
        assert_eq!(
            conditional_seconds(std::time::UNIX_EPOCH - std::time::Duration::from_millis(1)),
            Some(-1)
        );
    }

    #[test]
    fn non_representation_methods_ignore_even_malformed_conditions() {
        for method in [crate::Method::Options, crate::Method::Trace] {
            let conditions = parsed_preconditions(
                method,
                &[("if-match", b"invalid"), ("if-none-match", b"*, \"tag\"")],
            );
            assert!(!conditions.has_if_match());
            assert!(!conditions.has_if_none_match());
            assert_eq!(
                conditions.evaluate(&RepresentationValidators::absent()),
                PreconditionDecision::Proceed
            );
        }
    }

    #[test]
    fn response_adapter_preserves_cache_metadata_and_evaluates_match_before_cache_hits() {
        use crate::Method;
        let original = || {
            Response::ok()
                .with_etag("\"a,b\"")
                .header("Last-Modified", b"Thu, 01 Jan 1970 00:00:02 GMT".to_vec())
                .header("Cache-Control", b"private, max-age=60".to_vec())
                .header("Vary", b"Accept-Encoding".to_vec())
                .header("Content-Location", b"/resource".to_vec())
                .header("Date", b"Thu, 01 Jan 1970 00:00:03 GMT".to_vec())
                .header("Expires", b"Thu, 01 Jan 1970 00:01:03 GMT".to_vec())
                .header("Set-Cookie", b"session=kept; Secure".to_vec())
                .header(
                    "Access-Control-Allow-Origin",
                    b"https://example.test".to_vec(),
                )
                .header("Content-Length", b"7".to_vec())
                .header("Content-Range", b"bytes 0-6/20".to_vec())
                .header("Content-Digest", b"sha-256=:old:".to_vec())
                .body_text("payload")
        };
        let headers = vec![
            ("If-None-Match".to_owned(), b"\"other\"".to_vec()),
            ("if-none-match".to_owned(), b"W/\"a,b\"".to_vec()),
        ];
        let cached = apply_conditional(&headers, Method::Get, original());
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert!(cached.body_ref().is_empty());
        for name in [
            "etag",
            "last-modified",
            "cache-control",
            "vary",
            "content-location",
            "date",
            "expires",
            "set-cookie",
            "access-control-allow-origin",
        ] {
            assert_eq!(
                cached
                    .headers()
                    .iter()
                    .filter(|(field, _)| field.eq_ignore_ascii_case(name))
                    .count(),
                1,
                "{name}"
            );
        }
        for name in [
            "content-length",
            "content-range",
            "content-type",
            "content-digest",
        ] {
            assert!(
                cached
                    .headers()
                    .iter()
                    .all(|(field, _)| !field.eq_ignore_ascii_case(name))
            );
        }
        let headers = vec![
            ("If-Match".to_owned(), b"\"other\"".to_vec()),
            ("If-None-Match".to_owned(), b"*".to_vec()),
        ];
        let failed = apply_conditional(&headers, Method::Get, original());
        assert_eq!(failed.status(), StatusCode::PRECONDITION_FAILED);
        assert!(failed.headers().iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("cache-control") && value == b"no-store"
        }));
        assert!(
            failed
                .headers()
                .iter()
                .all(|(name, _)| !name.eq_ignore_ascii_case("expires"))
        );
        let no_tag = apply_conditional(
            &[("If-None-Match".to_owned(), b"*".to_vec())],
            Method::Head,
            Response::ok(),
        );
        assert_eq!(no_tag.status(), StatusCode::NOT_MODIFIED);
        let dates = apply_conditional(
            &[(
                "If-Modified-Since".to_owned(),
                b"Thu, 01 Jan 1970 00:00:02 GMT".to_vec(),
            )],
            Method::Get,
            Response::ok().header("Last-Modified", b"Thu, 01 Jan 1970 00:00:01 GMT".to_vec()),
        );
        assert_eq!(dates.status(), StatusCode::NOT_MODIFIED);
    }

    #[test]
    fn response_adapter_keeps_normal_request_failures_and_non_representation_statuses() {
        for status in [
            StatusCode::ACCEPTED,
            StatusCode::NO_CONTENT,
            StatusCode::NOT_FOUND,
            StatusCode::UNAUTHORIZED,
            StatusCode::METHOD_NOT_ALLOWED,
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::PRECONDITION_FAILED,
        ] {
            for value in [b"*".as_slice(), b"malformed"] {
                let headers = vec![("If-None-Match".to_owned(), value.to_vec())];
                let response = Response::with_status(status)
                    .with_etag("\"existing\"")
                    .body_text("original outcome");
                let result = apply_conditional(&headers, crate::Method::Get, response);
                assert_eq!(result.status(), status);
                assert!(
                    matches!(result.body_ref(), ResponseBody::Bytes(bytes) if bytes == b"original outcome")
                );
            }
        }
    }

    // ====================================================================
    // Link Header Tests
    // ====================================================================

    #[test]
    fn link_header_single() {
        let h = LinkHeader::new().link("https://example.com/next", LinkRel::Next);
        assert_eq!(h.to_string(), r#"<https://example.com/next>; rel="next""#);
    }

    #[test]
    fn link_header_multiple() {
        let h = LinkHeader::new()
            .link("/page/2", LinkRel::Next)
            .link("/page/0", LinkRel::Prev);
        let s = h.to_string();
        assert!(s.contains(r#"</page/2>; rel="next""#));
        assert!(s.contains(r#"</page/0>; rel="prev""#));
        assert!(s.contains(", "));
    }

    #[test]
    fn link_with_title_and_type() {
        let link = Link::new("https://api.example.com", LinkRel::Related)
            .title("API Docs")
            .media_type("text/html");
        let s = link.to_string();
        assert!(s.contains(r#"title="API Docs""#));
        assert!(s.contains(r#"type="text/html""#));
    }

    #[test]
    fn link_header_custom_rel() {
        let h = LinkHeader::new().link("/schema", LinkRel::Custom("describedby".to_string()));
        assert!(h.to_string().contains(r#"rel="describedby""#));
    }

    #[test]
    fn link_header_paginate_first_page() {
        let h = LinkHeader::new().paginate("/users", 1, 10, 50);
        let s = h.to_string();
        assert!(s.contains(r#"rel="self""#));
        assert!(s.contains(r#"rel="first""#));
        assert!(s.contains(r#"rel="last""#));
        assert!(s.contains(r#"rel="next""#));
        assert!(!s.contains(r#"rel="prev""#)); // No prev on first page
        assert!(s.contains("page=5")); // last page = 50/10 = 5
    }

    #[test]
    fn link_header_paginate_middle_page() {
        let h = LinkHeader::new().paginate("/users", 3, 10, 50);
        let s = h.to_string();
        assert!(s.contains(r#"rel="prev""#));
        assert!(s.contains(r#"rel="next""#));
        assert!(s.contains("page=2")); // prev
        assert!(s.contains("page=4")); // next
    }

    #[test]
    fn link_header_paginate_last_page() {
        let h = LinkHeader::new().paginate("/users", 5, 10, 50);
        let s = h.to_string();
        assert!(s.contains(r#"rel="prev""#));
        assert!(!s.contains(r#"rel="next""#)); // No next on last page
    }

    #[test]
    fn link_header_paginate_with_existing_query() {
        let h = LinkHeader::new().paginate("/users?sort=name", 1, 10, 20);
        let s = h.to_string();
        assert!(s.contains("sort=name&page="));
    }

    #[test]
    fn link_header_empty() {
        let h = LinkHeader::new();
        assert!(h.is_empty());
        assert_eq!(h.len(), 0);
        assert_eq!(h.to_string(), "");
    }

    #[test]
    fn link_header_apply_to_response() {
        let h = LinkHeader::new().link("/next", LinkRel::Next);
        let response = h.apply(Response::ok());
        let link_hdr = response
            .headers()
            .iter()
            .find(|(n, _)| n == "link")
            .map(|(_, v)| std::str::from_utf8(v).unwrap().to_string());
        assert!(link_hdr.unwrap().contains("rel=\"next\""));
    }

    #[test]
    fn link_header_apply_empty_noop() {
        let h = LinkHeader::new();
        let response = h.apply(Response::ok());
        let has_link = response.headers().iter().any(|(n, _)| n == "link");
        assert!(!has_link);
    }

    #[test]
    fn link_rel_display() {
        assert_eq!(LinkRel::Self_.to_string(), "self");
        assert_eq!(LinkRel::Next.to_string(), "next");
        assert_eq!(LinkRel::Prev.to_string(), "prev");
        assert_eq!(LinkRel::First.to_string(), "first");
        assert_eq!(LinkRel::Last.to_string(), "last");
        assert_eq!(LinkRel::Related.to_string(), "related");
        assert_eq!(LinkRel::Alternate.to_string(), "alternate");
    }
}
