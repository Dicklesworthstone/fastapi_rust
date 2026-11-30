//! HTTP response writer.

use asupersync::stream::Stream;
use fastapi_core::{BodyStream, Method, Response, ResponseBody, StatusCode, StreamError};
use std::borrow::Cow;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Serialized response output.
pub enum ResponseWrite {
    /// Fully-buffered response bytes.
    Full(Vec<u8>),
    /// Chunked stream (head + body chunks).
    Stream(ChunkedEncoder),
}

/// HTTP trailers sent after a chunked response body.
///
/// Per RFC 7230, trailers are headers sent after the final chunk in a
/// chunked transfer encoding. Common uses include content digests,
/// signatures, and final status after streaming.
///
/// # Example
///
/// ```
/// use fastapi_http::Trailers;
///
/// let trailers = Trailers::new()
///     .add("Content-MD5", "Q2hlY2tzdW0=")
///     .add("Server-Timing", "total;dur=123");
/// ```
#[derive(Debug, Clone, Default)]
pub struct Trailers {
    headers: Vec<(String, String)>,
}

impl Trailers {
    /// Create an empty trailers set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a trailer header.
    #[must_use]
    pub fn add(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Returns true if no trailers are set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.headers.is_empty()
    }

    /// Returns the trailer header names as a comma-separated string
    /// for the `Trailer` response header.
    #[must_use]
    pub fn trailer_header_value(&self) -> String {
        self.headers
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Encode the trailers as bytes for the chunked encoding terminator.
    ///
    /// Format: `name: value\r\n` for each trailer.
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, value) in &self.headers {
            write_header_line(&mut out, name, value.as_bytes());
        }
        out
    }
}

/// Streaming chunked response encoder.
///
/// A body failure is emitted once and terminates the encoder without a final
/// zero chunk or trailers. The transport must close the incomplete response.
pub struct ChunkedEncoder {
    head: Option<Vec<u8>>,
    body: Option<BodyStream>,
    finished: bool,
    trailers: Option<Trailers>,
}

impl ChunkedEncoder {
    fn new(head: Vec<u8>, body: BodyStream) -> Self {
        Self {
            head: Some(head),
            body: Some(body),
            finished: false,
            trailers: None,
        }
    }

    /// Set trailers to be sent after the final chunk.
    #[must_use]
    pub fn with_trailers(mut self, trailers: Trailers) -> Self {
        self.trailers = Some(trailers);
        self
    }

    fn encode_chunk(chunk: &[u8]) -> Vec<u8> {
        // Use std::io::Write to format hex directly into buffer without allocation.
        // Max hex digits for usize is 16 (64-bit), so we pre-allocate conservatively.
        use std::io::Write as _;
        let mut out = Vec::with_capacity(20 + chunk.len() + 4);
        write!(out, "{:x}\r\n", chunk.len()).expect("write to Vec cannot fail");
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
        out
    }

    /// Encode the final chunk with optional trailers.
    ///
    /// Per RFC 7230 Section 4.1:
    /// - Without trailers: `0\r\n\r\n`
    /// - With trailers: `0\r\n<trailer-headers>\r\n`
    fn encode_final_chunk(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"0\r\n");
        if let Some(ref trailers) = self.trailers {
            out.extend_from_slice(&trailers.encode());
        }
        out.extend_from_slice(b"\r\n");
        out
    }
}

impl Stream for ChunkedEncoder {
    type Item = Result<Vec<u8>, StreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(head) = self.head.take() {
            return Poll::Ready(Some(Ok(head)));
        }

        if self.finished {
            return Poll::Ready(None);
        }

        let Some(body) = self.body.as_mut() else {
            return Poll::Ready(None);
        };
        match fastapi_core::response::poll_body_chunk(body, cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(chunk))) => Poll::Ready(Some(Ok(Self::encode_chunk(&chunk)))),
            Poll::Ready(Some(Err(error))) => {
                self.finished = true;
                // Release the failed producer before the transport begins
                // connection teardown and request dependency cleanup.
                drop(self.body.take());
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                self.finished = true;
                drop(self.body.take());
                Poll::Ready(Some(Ok(self.encode_final_chunk())))
            }
        }
    }
}

/// A body of `None` means the response ends with its header section.
pub(crate) struct WireResponse {
    pub status: StatusCode,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Option<ResponseBody>,
}

impl WireResponse {
    pub(crate) fn new(method: Method, response: Response) -> Self {
        let (status, headers, body) = response.into_parts_for_method(method);
        Self {
            status,
            headers,
            body,
        }
    }
}

/// Writes HTTP responses to a buffer.
pub struct ResponseWriter {
    buffer: Vec<u8>,
}

impl ResponseWriter {
    /// Create a new response writer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            buffer: Vec::with_capacity(4096),
        }
    }

    /// Write a response into either a full buffer or a stream.
    #[must_use]
    pub fn write(&mut self, response: Response) -> ResponseWrite {
        self.write_for_method(Method::Get, response)
    }

    /// Serialize a response with the original request method's wire semantics.
    #[must_use]
    pub fn write_for_method(&mut self, method: Method, response: Response) -> ResponseWrite {
        let WireResponse {
            status,
            headers,
            body,
        } = WireResponse::new(method, response);
        let Some(body) = body else {
            self.start_response(status);
            for (name, value) in headers {
                write_header_line(&mut self.buffer, &name, &value);
            }
            self.buffer.extend_from_slice(b"\r\n");
            return ResponseWrite::Full(self.take_buffer());
        };
        match body {
            ResponseBody::Empty => {
                let bytes = self.write_full(status, &headers, &[]);
                ResponseWrite::Full(bytes)
            }
            ResponseBody::Bytes(body) => {
                let bytes = self.write_full(status, &headers, &body);
                ResponseWrite::Full(bytes)
            }
            ResponseBody::Stream(body) => {
                let head = self.write_stream_head(status, &headers);
                ResponseWrite::Stream(ChunkedEncoder::new(head, body))
            }
        }
    }

    fn write_full(
        &mut self,
        status: StatusCode,
        headers: &[(String, Vec<u8>)],
        body: &[u8],
    ) -> Vec<u8> {
        self.start_response(status);

        // Headers (filter hop-by-hop content-length/transfer-encoding)
        for (name, value) in headers {
            if is_content_length(name) || is_transfer_encoding(name) {
                continue;
            }
            write_header_line(&mut self.buffer, name, value);
        }

        // Content-Length
        self.buffer.extend_from_slice(b"content-length: ");
        self.buffer
            .extend_from_slice(body.len().to_string().as_bytes());
        self.buffer.extend_from_slice(b"\r\n");

        // End of headers
        self.buffer.extend_from_slice(b"\r\n");

        // Body
        self.buffer.extend_from_slice(body);

        self.take_buffer()
    }

    fn write_stream_head(&mut self, status: StatusCode, headers: &[(String, Vec<u8>)]) -> Vec<u8> {
        self.start_response(status);

        // Headers (filter hop-by-hop content-length/transfer-encoding)
        for (name, value) in headers {
            if is_content_length(name) || is_transfer_encoding(name) {
                continue;
            }
            write_header_line(&mut self.buffer, name, value);
        }

        // Transfer-Encoding: chunked
        self.buffer
            .extend_from_slice(b"transfer-encoding: chunked\r\n");

        // End of headers
        self.buffer.extend_from_slice(b"\r\n");

        self.take_buffer()
    }

    fn start_response(&mut self, status: StatusCode) {
        self.buffer.clear();
        self.buffer.extend_from_slice(b"HTTP/1.1 ");
        self.write_status(status);
        self.buffer.extend_from_slice(b"\r\n");
    }

    fn write_status(&mut self, status: StatusCode) {
        let code = status.as_u16();
        self.buffer.extend_from_slice(code.to_string().as_bytes());
        self.buffer.extend_from_slice(b" ");
        self.buffer
            .extend_from_slice(status.canonical_reason().as_bytes());
    }

    fn take_buffer(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        std::mem::swap(&mut out, &mut self.buffer);
        self.buffer = Vec::with_capacity(out.capacity());
        out
    }
}

fn is_content_length(name: &str) -> bool {
    name.eq_ignore_ascii_case("content-length")
}

fn is_transfer_encoding(name: &str) -> bool {
    name.eq_ignore_ascii_case("transfer-encoding")
}

fn write_header_line(buffer: &mut Vec<u8>, name: &str, value: &[u8]) {
    if !is_valid_header_name(name) {
        return;
    }
    buffer.extend_from_slice(name.as_bytes());
    buffer.extend_from_slice(b": ");
    buffer.extend_from_slice(sanitize_header_value(value).as_ref());
    buffer.extend_from_slice(b"\r\n");
}

fn sanitize_header_value(value: &[u8]) -> Cow<'_, [u8]> {
    if value
        .iter()
        .all(|&byte| byte != b'\r' && byte != b'\n' && byte != 0)
    {
        return Cow::Borrowed(value);
    }
    Cow::Owned(
        value
            .iter()
            .copied()
            .filter(|&byte| byte != b'\r' && byte != b'\n' && byte != 0)
            .collect(),
    )
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            matches!(
                byte,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'0'..=b'9'
                    | b'A'..=b'Z'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'a'..=b'z'
                    | b'|'
                    | b'~'
            )
        })
}

impl Default for ResponseWriter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use asupersync::stream::iter;
    use std::task::Waker;

    fn noop_waker() -> Waker {
        Waker::noop().clone()
    }

    fn collect_stream<S: Stream<Item = Result<Vec<u8>, StreamError>> + Unpin>(
        mut stream: S,
    ) -> Vec<u8> {
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut out = Vec::new();

        loop {
            match Pin::new(&mut stream).poll_next(&mut cx) {
                Poll::Ready(Some(Ok(chunk))) => out.extend_from_slice(&chunk),
                Poll::Ready(Some(Err(error))) => panic!("unexpected stream failure: {error}"),
                Poll::Ready(None) => break,
                Poll::Pending => panic!("unexpected pending stream"),
            }
        }

        out
    }

    #[test]
    fn write_full_sets_content_length() {
        let response = Response::ok()
            .header("content-type", b"text/plain".to_vec())
            .body(ResponseBody::Bytes(b"hello".to_vec()));
        let mut writer = ResponseWriter::new();
        let bytes = match writer.write(response) {
            ResponseWrite::Full(bytes) => bytes,
            ResponseWrite::Stream(_) => panic!("expected full response"),
        };
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("content-length: 5\r\n"));
        assert!(text.contains("\r\n\r\nhello"));
    }

    #[test]
    fn write_stream_uses_chunked_encoding() {
        let stream = iter(vec![b"hello".to_vec(), b"world".to_vec()]);
        let response = Response::ok()
            .header("content-type", b"text/plain".to_vec())
            .body(ResponseBody::stream(stream));
        let mut writer = ResponseWriter::new();
        let bytes = match writer.write(response) {
            ResponseWrite::Stream(stream) => collect_stream(stream),
            ResponseWrite::Full(_) => panic!("expected stream response"),
        };

        let expected = b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n5\r\nworld\r\n0\r\n\r\n";
        assert_eq!(bytes, expected);
    }

    #[test]
    fn chunked_encoder_yields_and_can_cancel_an_always_ready_empty_body() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::task::Wake;

        struct EmptyBody {
            polls: Arc<AtomicUsize>,
            dropped: Arc<AtomicBool>,
        }

        impl Stream for EmptyBody {
            type Item = Result<Vec<u8>, StreamError>;

            fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                // Fail promptly if the encoder spins, instead of hanging the
                // test runner with an unbounded source.
                assert!(self.polls.fetch_add(1, Ordering::SeqCst) < 128);
                Poll::Ready(Some(Ok(Vec::new())))
            }
        }

        impl Drop for EmptyBody {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        struct WakeFlag(AtomicBool);

        impl Wake for WakeFlag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let polls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let request_cx = asupersync::Cx::for_testing();
        let body = crate::streaming::CancelAwareStream::new(
            EmptyBody {
                polls: Arc::clone(&polls),
                dropped: Arc::clone(&dropped),
            },
            request_cx.clone(),
        );
        let response = Response::ok().body(ResponseBody::try_stream(body));
        let ResponseWrite::Stream(mut encoder) = ResponseWriter::new().write(response) else {
            panic!("expected a streaming response");
        };
        let wake = Arc::new(WakeFlag(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&wake));
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(
            Pin::new(&mut encoder).poll_next(&mut cx),
            Poll::Ready(Some(Ok(_)))
        ));
        assert!(Pin::new(&mut encoder).poll_next(&mut cx).is_pending());
        assert!(polls.load(Ordering::SeqCst) > 0);
        assert!(
            wake.0.load(Ordering::SeqCst),
            "yield must schedule a repoll"
        );
        assert!(!dropped.load(Ordering::SeqCst));

        request_cx.set_cancel_requested(true);
        assert!(matches!(
            Pin::new(&mut encoder).poll_next(&mut cx),
            Poll::Ready(Some(Err(StreamError::Cancelled)))
        ));
        assert!(dropped.load(Ordering::SeqCst));
        assert!(matches!(
            Pin::new(&mut encoder).poll_next(&mut cx),
            Poll::Ready(None)
        ));
    }

    struct FailingBody {
        polls: usize,
        dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Stream for FailingBody {
        type Item = Result<Vec<u8>, StreamError>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.polls += 1;
            match self.polls {
                1 => Poll::Ready(Some(Ok(b"prefix".to_vec()))),
                2 => Poll::Ready(Some(Err(StreamError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "file truncated while streaming",
                ))))),
                _ => panic!("failed body must not be polled again"),
            }
        }
    }

    impl Drop for FailingBody {
        fn drop(&mut self) {
            self.dropped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn chunked_encoder_failure_drops_body_and_never_sends_success_terminator() {
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let response = Response::ok().body(ResponseBody::try_stream(FailingBody {
            polls: 0,
            dropped: std::sync::Arc::clone(&dropped),
        }));
        let ResponseWrite::Stream(encoder) = ResponseWriter::new().write(response) else {
            panic!("expected a streaming response");
        };
        let mut encoder = encoder.with_trailers(Trailers::new().add("Checksum", "complete"));
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        let Poll::Ready(Some(Ok(head))) = Pin::new(&mut encoder).poll_next(&mut cx) else {
            panic!("expected response headers");
        };
        assert!(head.starts_with(b"HTTP/1.1 200 OK\r\n"));
        let Poll::Ready(Some(Ok(chunk))) = Pin::new(&mut encoder).poll_next(&mut cx) else {
            panic!("expected body prefix");
        };
        assert_eq!(chunk, b"6\r\nprefix\r\n");
        let Poll::Ready(Some(Err(StreamError::Io(error)))) =
            Pin::new(&mut encoder).poll_next(&mut cx)
        else {
            panic!("expected the source error instead of a successful final chunk");
        };
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        for _ in 0..2 {
            assert!(matches!(
                Pin::new(&mut encoder).poll_next(&mut cx),
                Poll::Ready(None)
            ));
        }
    }

    #[test]
    fn chunked_encoder_rejects_declared_length_failures_without_a_final_chunk() {
        use std::io::ErrorKind;

        for (declared, excess, expected_error, expected_body) in [
            (
                "8",
                false,
                ErrorKind::UnexpectedEof,
                b"6\r\nprefix\r\n".as_slice(),
            ),
            (
                "6",
                true,
                ErrorKind::InvalidData,
                b"6\r\nprefix\r\n".as_slice(),
            ),
            ("6, 7", false, ErrorKind::InvalidInput, b"".as_slice()),
        ] {
            let mut chunks = vec![Ok::<_, StreamError>(b"prefix".to_vec())];
            if excess {
                chunks.push(Ok(b"excess".to_vec()));
            }
            let response = Response::ok()
                .header("content-length", declared.as_bytes().to_vec())
                .body(ResponseBody::Stream(Box::pin(iter(chunks))));
            let ResponseWrite::Stream(mut encoder) = ResponseWriter::new().write(response) else {
                panic!("expected a streaming response");
            };
            let waker = noop_waker();
            let mut cx = Context::from_waker(&waker);
            let Poll::Ready(Some(Ok(head))) = Pin::new(&mut encoder).poll_next(&mut cx) else {
                panic!("expected response headers");
            };
            let head = std::str::from_utf8(&head).unwrap();
            assert!(head.contains("transfer-encoding: chunked\r\n"));
            assert!(!head.contains("content-length:"));

            let mut body = Vec::new();
            loop {
                match Pin::new(&mut encoder).poll_next(&mut cx) {
                    Poll::Ready(Some(Ok(chunk))) => body.extend_from_slice(&chunk),
                    Poll::Ready(Some(Err(StreamError::Io(error)))) => {
                        assert_eq!(error.kind(), expected_error);
                        break;
                    }
                    other => panic!("expected a declared-length error, got {other:?}"),
                }
            }
            assert_eq!(
                body, expected_body,
                "no successful final chunk or excess bytes"
            );
            assert!(matches!(
                Pin::new(&mut encoder).poll_next(&mut cx),
                Poll::Ready(None)
            ));
        }
    }

    // ====================================================================
    // Trailer Tests
    // ====================================================================

    #[test]
    fn trailers_empty() {
        let t = Trailers::new();
        assert!(t.is_empty());
        assert_eq!(t.trailer_header_value(), "");
    }

    #[test]
    fn trailers_encode() {
        let t = Trailers::new()
            .add("Content-MD5", "abc123")
            .add("Server-Timing", "total;dur=50");
        assert!(!t.is_empty());
        assert_eq!(t.trailer_header_value(), "Content-MD5, Server-Timing");
        let encoded = t.encode();
        let s = std::str::from_utf8(&encoded).unwrap();
        assert!(s.contains("Content-MD5: abc123\r\n"));
        assert!(s.contains("Server-Timing: total;dur=50\r\n"));
    }

    #[test]
    fn chunked_encoder_with_trailers() {
        let stream = iter(vec![Ok::<_, StreamError>(b"data".to_vec())]);
        let body = Box::pin(stream) as BodyStream;
        let head = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        let trailers = Trailers::new().add("Checksum", "deadbeef");
        let encoder = ChunkedEncoder::new(head, body).with_trailers(trailers);
        let bytes = collect_stream(encoder);
        let s = std::str::from_utf8(&bytes).unwrap();
        // Should contain the trailer after the final chunk
        assert!(s.contains("0\r\nChecksum: deadbeef\r\n\r\n"));
    }

    #[test]
    fn chunked_encoder_without_trailers_unchanged() {
        let stream = iter(vec![Ok::<_, StreamError>(b"hi".to_vec())]);
        let body = Box::pin(stream) as BodyStream;
        let head = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        let encoder = ChunkedEncoder::new(head, body);
        let bytes = collect_stream(encoder);
        assert!(bytes.ends_with(b"0\r\n\r\n"));
    }

    #[test]
    fn final_chunk_format_with_multiple_trailers() {
        let t = Trailers::new()
            .add("Digest", "sha-256=abc")
            .add("Signature", "sig123");
        let encoder = ChunkedEncoder {
            head: None,
            body: Some(Box::pin(iter(Vec::<Result<Vec<u8>, StreamError>>::new()))),
            finished: false,
            trailers: Some(t),
        };
        let final_chunk = encoder.encode_final_chunk();
        let s = std::str::from_utf8(&final_chunk).unwrap();
        assert_eq!(s, "0\r\nDigest: sha-256=abc\r\nSignature: sig123\r\n\r\n");
    }

    #[test]
    fn write_full_drops_invalid_header_names_and_sanitizes_values() {
        let mut writer = ResponseWriter::new();
        let headers = vec![
            ("x-ok".to_string(), b"safe".to_vec()),
            ("bad\r\nname".to_string(), b"ignored".to_vec()),
            ("x-test".to_string(), b"hello\r\nx-injected: yes".to_vec()),
        ];

        let bytes = writer.write_full(StatusCode::OK, &headers, b"body");
        let text = String::from_utf8_lossy(&bytes);

        assert!(text.contains("x-ok: safe\r\n"));
        assert!(!text.contains("bad\r\nname:"));
        assert!(text.contains("x-test: hellox-injected: yes\r\n"));
        assert!(!text.contains("\r\nx-injected: yes\r\n"));
    }

    #[test]
    fn write_stream_head_drops_invalid_header_names_and_sanitizes_values() {
        let mut writer = ResponseWriter::new();
        let headers = vec![
            ("content-type".to_string(), b"text/plain".to_vec()),
            ("bad\nname".to_string(), b"ignored".to_vec()),
            ("x-test".to_string(), b"hello\r\nx-injected: yes".to_vec()),
        ];

        let bytes = writer.write_stream_head(StatusCode::OK, &headers);
        let text = String::from_utf8_lossy(&bytes);

        assert!(text.contains("content-type: text/plain\r\n"));
        assert!(!text.contains("bad\nname:"));
        assert!(text.contains("x-test: hellox-injected: yes\r\n"));
        assert!(!text.contains("\r\nx-injected: yes\r\n"));
    }

    #[test]
    fn trailers_encode_drops_invalid_names_and_sanitizes_values() {
        let encoded = Trailers::new()
            .add("Checksum", "abc123")
            .add("Bad\r\nName", "ignored")
            .add("Signature", "sig\r\nInjected: yes")
            .encode();
        let text = std::str::from_utf8(&encoded).unwrap();

        assert!(text.contains("Checksum: abc123\r\n"));
        assert!(!text.contains("Bad\r\nName"));
        assert!(text.contains("Signature: sigInjected: yes\r\n"));
        assert!(!text.contains("\r\nInjected: yes\r\n"));
    }
}
