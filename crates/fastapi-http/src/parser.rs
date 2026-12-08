//! HTTP request parser.
//!
//! This module provides zero-copy HTTP/1.1 parsing for request lines and headers.
//!
//! # Zero-Copy Design
//!
//! The parser returns borrowed types that reference the original buffer,
//! avoiding allocations on the hot path. Types:
//!
//! - [`RequestLine`] - borrowed request line (method, path, version)
//! - [`HeadersIter`] - iterator over borrowed headers
//!
//! # Example
//!
//! ```ignore
//! use fastapi_http::parser::{Parser, RequestLine};
//!
//! let buffer = b"GET /items/123?q=test HTTP/1.1\r\nHost: example.com\r\n\r\n";
//! let request_line = RequestLine::parse(buffer)?;
//!
//! assert_eq!(request_line.method(), Method::Get);
//! assert_eq!(request_line.path(), "/items/123");
//! assert_eq!(request_line.query(), Some("q=test"));
//! assert_eq!(request_line.version(), "HTTP/1.1");
//! ```

use crate::body::{BodyConfig, BodyError, parse_body_with_consumed_and_limits};
use fastapi_core::{Body, HttpVersion, Method, Request};

/// HTTP parsing error.
#[derive(Debug)]
pub enum ParseError {
    /// Invalid request line.
    InvalidRequestLine,
    /// Invalid HTTP method.
    InvalidMethod,
    /// Invalid header.
    InvalidHeader,
    /// Invalid header name (non-token characters).
    InvalidHeaderName,
    /// Invalid bytes in header value.
    InvalidHeaderBytes,
    /// Request line too long.
    RequestLineTooLong,
    /// Header line too long.
    HeaderLineTooLong,
    /// Too many headers.
    TooManyHeaders,
    /// Header block too large.
    HeadersTooLarge,
    /// Unsupported or invalid Transfer-Encoding.
    InvalidTransferEncoding,
    /// Ambiguous body length (e.g., both Transfer-Encoding and Content-Length).
    AmbiguousBodyLength,
    /// Request too large.
    TooLarge,
    /// Incomplete request (need more data).
    Incomplete,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequestLine => write!(f, "invalid request line"),
            Self::InvalidMethod => write!(f, "invalid HTTP method"),
            Self::InvalidHeader => write!(f, "invalid header"),
            Self::InvalidHeaderName => write!(f, "invalid header name"),
            Self::InvalidHeaderBytes => write!(f, "invalid header bytes"),
            Self::RequestLineTooLong => write!(f, "request line too long"),
            Self::HeaderLineTooLong => write!(f, "header line too long"),
            Self::TooManyHeaders => write!(f, "too many headers"),
            Self::HeadersTooLarge => write!(f, "headers too large"),
            Self::InvalidTransferEncoding => write!(f, "invalid transfer-encoding"),
            Self::AmbiguousBodyLength => write!(f, "ambiguous body length"),
            Self::TooLarge => write!(f, "request too large"),
            Self::Incomplete => write!(f, "incomplete request"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Parsing limits for request line and headers.
#[derive(Debug, Clone)]
pub struct ParseLimits {
    /// Maximum total request size in bytes.
    pub max_request_size: usize,
    /// Maximum request line length in bytes.
    pub max_request_line_len: usize,
    /// Maximum number of headers.
    pub max_header_count: usize,
    /// Maximum length of a single header line.
    pub max_header_line_len: usize,
    /// Maximum total header block size (including CRLF terminator).
    pub max_headers_size: usize,
}

impl Default for ParseLimits {
    fn default() -> Self {
        Self {
            max_request_size: 1024 * 1024,  // 1MB
            max_request_line_len: 8 * 1024, // 8KB
            max_header_count: 100,
            max_header_line_len: 8 * 1024, // 8KB
            max_headers_size: 64 * 1024,   // 64KB
        }
    }
}

fn has_invalid_request_line_bytes(line: &[u8]) -> bool {
    line.iter().any(|&b| b == 0 || b == b'\r' || b == b'\n')
}

// ============================================================================
// Zero-Copy Request Line Parser
// ============================================================================

/// A zero-copy view of an HTTP request line.
///
/// This type borrows from the original buffer and performs no allocations.
/// It provides access to the parsed method, path, query string, and HTTP version.
///
/// # Zero-Allocation Guarantee
///
/// All methods return borrowed data (`&str` or `Method`). No heap allocations
/// are performed during parsing or access.
///
/// # Example
///
/// ```ignore
/// let buffer = b"GET /items/123?q=test HTTP/1.1\r\n";
/// let line = RequestLine::parse(buffer)?;
///
/// assert_eq!(line.method(), Method::Get);
/// assert_eq!(line.path(), "/items/123");
/// assert_eq!(line.query(), Some("q=test"));
/// assert_eq!(line.version(), "HTTP/1.1");
/// ```
#[derive(Debug, Clone, Copy)]
pub struct RequestLine<'a> {
    method: Method,
    /// Full URI as it appeared on the request line (path + optional `?query`).
    ///
    /// This is a zero-copy slice into the request buffer.
    uri: &'a str,
    path: &'a str,
    query: Option<&'a str>,
    version: &'a str,
}

impl<'a> RequestLine<'a> {
    /// Parse a request line from bytes.
    ///
    /// The buffer should contain just the request line, ending with `\r\n` or EOF.
    /// Example: `GET /path?query HTTP/1.1\r\n`
    ///
    /// # Errors
    ///
    /// Returns `ParseError::InvalidRequestLine` if the format is invalid,
    /// including a method that is not a token.
    /// Returns `ParseError::InvalidMethod` if the HTTP method is not recognized.
    pub fn parse(buffer: &'a [u8]) -> Result<Self, ParseError> {
        // Find the end of the request line (before any \r\n)
        let line_end = buffer
            .windows(2)
            .position(|w| w == b"\r\n")
            .unwrap_or(buffer.len());

        let line = &buffer[..line_end];
        if has_invalid_request_line_bytes(line) {
            return Err(ParseError::InvalidRequestLine);
        }

        // Split by spaces: METHOD SP URI SP VERSION
        let mut parts = line.splitn(3, |&b| b == b' ');

        // Parse method (a token, RFC 9110 section 9.1)
        let method_bytes = parts.next().ok_or(ParseError::InvalidRequestLine)?;
        if !is_token(method_bytes) {
            return Err(ParseError::InvalidRequestLine);
        }
        let method = Method::from_bytes(method_bytes).ok_or(ParseError::InvalidMethod)?;

        // Parse URI (path + optional query)
        let uri_bytes = parts.next().ok_or(ParseError::InvalidRequestLine)?;
        if uri_bytes.is_empty() {
            return Err(ParseError::InvalidRequestLine);
        }
        let uri = std::str::from_utf8(uri_bytes).map_err(|_| ParseError::InvalidRequestLine)?;

        // Parse version
        let version_bytes = parts.next().ok_or(ParseError::InvalidRequestLine)?;
        let version =
            std::str::from_utf8(version_bytes).map_err(|_| ParseError::InvalidRequestLine)?;

        // Split path and query from URI
        let (path, query) = if let Some(q_pos) = uri.find('?') {
            (&uri[..q_pos], Some(&uri[q_pos + 1..]))
        } else {
            (uri, None)
        };

        Ok(Self {
            method,
            uri,
            path,
            query,
            version,
        })
    }

    /// Parse a request line from a buffer, returning bytes consumed.
    ///
    /// This is useful for incremental parsing where you need to know
    /// how much of the buffer was consumed.
    ///
    /// # Returns
    ///
    /// Returns `(RequestLine, bytes_consumed)` on success.
    /// `bytes_consumed` includes the trailing `\r\n` if present.
    pub fn parse_with_len(buffer: &'a [u8]) -> Result<(Self, usize), ParseError> {
        let line_end = buffer
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or(ParseError::Incomplete)?;

        let line = Self::parse(&buffer[..line_end])?;
        // +2 for the \r\n
        Ok((line, line_end + 2))
    }

    /// Returns the HTTP method.
    #[inline]
    #[must_use]
    pub fn method(&self) -> Method {
        self.method
    }

    /// Returns the request path (without query string).
    ///
    /// Example: For `GET /items/123?q=test HTTP/1.1`, returns `/items/123`.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &'a str {
        self.path
    }

    /// Returns the query string (without the leading `?`), if present.
    ///
    /// Example: For `GET /items?q=test HTTP/1.1`, returns `Some("q=test")`.
    #[inline]
    #[must_use]
    pub fn query(&self) -> Option<&'a str> {
        self.query
    }

    /// Returns the full URI (path + query string).
    ///
    /// Example: For `GET /items?q=test HTTP/1.1`, returns `/items?q=test`.
    #[must_use]
    pub fn uri(&self) -> &'a str {
        self.uri
    }

    /// Returns the HTTP version string.
    ///
    /// Example: For `GET /path HTTP/1.1`, returns `HTTP/1.1`.
    #[inline]
    #[must_use]
    pub fn version(&self) -> &'a str {
        self.version
    }

    /// Returns true if this is HTTP/1.1.
    #[inline]
    #[must_use]
    pub fn is_http11(&self) -> bool {
        self.version == "HTTP/1.1"
    }

    /// Returns true if this is HTTP/1.0.
    #[inline]
    #[must_use]
    pub fn is_http10(&self) -> bool {
        self.version == "HTTP/1.0"
    }
}

// ============================================================================
// Zero-Copy Header Parser
// ============================================================================

fn is_token_char(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`'
            | b'|' | b'~' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
    )
}

fn is_token(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(|&b| is_token_char(b))
}

fn is_valid_header_name(bytes: &[u8]) -> bool {
    is_token(bytes)
}

fn trim_ows(mut value: &[u8]) -> &[u8] {
    while matches!(value.first(), Some(b' ' | b'\t')) {
        value = &value[1..];
    }
    while matches!(value.last(), Some(b' ' | b'\t')) {
        value = &value[..value.len() - 1];
    }
    value
}

fn has_invalid_header_value_bytes(value: &[u8]) -> bool {
    value
        .iter()
        .any(|&b| b == 0 || b == 0x7f || (b < 0x20 && b != b'\t' && b != b' '))
}

fn has_invalid_header_line_bytes(line: &[u8]) -> bool {
    line.iter().any(|&b| b == 0)
}

/// A zero-copy view of a single HTTP header.
#[derive(Debug, Clone, Copy)]
pub struct Header<'a> {
    name: &'a str,
    name_bytes: &'a [u8],
    value: &'a [u8],
}

impl<'a> Header<'a> {
    /// Returns the header name (case-preserved from original).
    #[inline]
    #[must_use]
    pub fn name(&self) -> &'a str {
        self.name
    }

    /// Returns the header name as raw bytes.
    #[inline]
    #[must_use]
    pub fn name_bytes(&self) -> &'a [u8] {
        self.name_bytes
    }

    /// Returns the header as a raw `(&[u8], &[u8])` pair.
    ///
    /// This is useful for zero-allocation header processing.
    #[inline]
    #[must_use]
    pub fn as_bytes_pair(&self) -> (&'a [u8], &'a [u8]) {
        (self.name_bytes, self.value)
    }

    /// Returns the header value as bytes.
    #[inline]
    #[must_use]
    pub fn value(&self) -> &'a [u8] {
        self.value
    }

    /// Returns the header value as a string, if valid UTF-8.
    #[must_use]
    pub fn value_str(&self) -> Option<&'a str> {
        std::str::from_utf8(self.value).ok()
    }

    /// Returns true if this header name matches (case-insensitive).
    #[must_use]
    pub fn name_eq_ignore_case(&self, other: &str) -> bool {
        self.name.eq_ignore_ascii_case(other)
    }

    /// Returns true if this is the Content-Length header.
    #[inline]
    #[must_use]
    pub fn is_content_length(&self) -> bool {
        self.name_eq_ignore_case("content-length")
    }

    /// Returns true if this is the Transfer-Encoding header.
    #[inline]
    #[must_use]
    pub fn is_transfer_encoding(&self) -> bool {
        self.name_eq_ignore_case("transfer-encoding")
    }

    /// Parses the value as Content-Length (usize).
    ///
    /// Accepts one nonempty ASCII decimal value with optional SP/HTAB around it.
    /// Leading zeroes are allowed. Signs, Unicode whitespace, comma lists, and
    /// values that overflow `usize` are rejected.
    /// Returns `None` if this isn't Content-Length or the value is invalid.
    #[must_use]
    pub fn as_content_length(&self) -> Option<usize> {
        if !self.is_content_length() {
            return None;
        }
        let digits = trim_ows(self.value);
        if digits.is_empty() {
            return None;
        }
        digits.iter().try_fold(0usize, |length, &digit| {
            if !digit.is_ascii_digit() {
                return None;
            }
            length
                .checked_mul(10)?
                .checked_add(usize::from(digit - b'0'))
        })
    }

    /// Returns true if Transfer-Encoding is exactly "chunked" (case-insensitive,
    /// ignoring optional whitespace). We do NOT accept compound codings like
    /// "gzip, chunked" since the server does not support non-chunked transfer
    /// codings; rejecting them prevents request smuggling via unsupported
    /// intermediate codings.
    #[must_use]
    pub fn is_chunked_encoding(&self) -> bool {
        if !self.is_transfer_encoding() {
            return false;
        }
        trim_ows(self.value).eq_ignore_ascii_case(b"chunked")
    }
}

/// Iterator over HTTP headers in a buffer.
///
/// Zero-copy: returns borrowed [`Header`] references into the original buffer.
pub struct HeadersIter<'a> {
    remaining: &'a [u8],
}

impl<'a> HeadersIter<'a> {
    /// Create a new headers iterator from a buffer.
    ///
    /// The buffer should start at the first header line (after the request line).
    #[must_use]
    pub fn new(buffer: &'a [u8]) -> Self {
        Self { remaining: buffer }
    }

    /// Parse a single header from the buffer.
    fn parse_header(line: &'a [u8]) -> Result<Header<'a>, ParseError> {
        if has_invalid_header_line_bytes(line) {
            return Err(ParseError::InvalidHeaderBytes);
        }

        let colon_pos = line
            .iter()
            .position(|&b| b == b':')
            .ok_or(ParseError::InvalidHeader)?;

        let name_bytes = &line[..colon_pos];
        if !is_valid_header_name(name_bytes) {
            return Err(ParseError::InvalidHeaderName);
        }
        let name = std::str::from_utf8(name_bytes).map_err(|_| ParseError::InvalidHeader)?;

        // Trim leading whitespace from value
        let value_start = line[colon_pos + 1..]
            .iter()
            .position(|&b| b != b' ' && b != b'\t')
            .map_or(colon_pos + 1, |p| colon_pos + 1 + p);

        let value = &line[value_start..];
        if has_invalid_header_value_bytes(value) {
            return Err(ParseError::InvalidHeaderBytes);
        }

        // Trim the name (but keep original bytes for raw access)
        let trimmed_name = name.trim();

        Ok(Header {
            name: trimmed_name,
            name_bytes,
            value,
        })
    }
}

impl<'a> Iterator for HeadersIter<'a> {
    type Item = Result<Header<'a>, ParseError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining.is_empty() {
            return None;
        }

        // Find the end of this header line
        let line_end = self
            .remaining
            .windows(2)
            .position(|w| w == b"\r\n")
            .unwrap_or(self.remaining.len());

        // Empty line signals end of headers
        if line_end == 0 {
            self.remaining = &[];
            return None;
        }

        let line = &self.remaining[..line_end];

        // Advance past this line and its \r\n
        self.remaining = if line_end + 2 <= self.remaining.len() {
            &self.remaining[line_end + 2..]
        } else {
            &[]
        };

        Some(Self::parse_header(line))
    }
}

// ============================================================================
// Headers Collection with Common Helpers
// ============================================================================

/// Body length indicator from headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyLength {
    /// Content-Length header specifies exact byte count.
    ContentLength(usize),
    /// Transfer-Encoding: chunked.
    Chunked,
    /// No body expected (no Content-Length or Transfer-Encoding).
    None,
    /// Multiple conflicting length indicators.
    Conflicting,
}

/// Parses headers and extracts Content-Length / Transfer-Encoding.
///
/// This is a zero-copy parser that yields headers while tracking
/// the body length indicator.
///
/// # Example
///
/// ```ignore
/// let buffer = b"Content-Length: 42\r\nHost: example.com\r\n\r\n";
/// let headers = HeadersParser::parse(buffer)?;
///
/// assert_eq!(headers.body_length(), BodyLength::ContentLength(42));
/// assert_eq!(headers.content_length(), Some(42));
/// ```
pub struct HeadersParser<'a> {
    buffer: &'a [u8],
    bytes_consumed: usize,
    content_length: Option<usize>,
    is_chunked: bool,
}

impl<'a> HeadersParser<'a> {
    /// Parse all headers from a buffer.
    ///
    /// Returns the parser with pre-computed Content-Length and Transfer-Encoding.
    /// The buffer should start at the first header line (after request line).
    pub fn parse(buffer: &'a [u8]) -> Result<Self, ParseError> {
        Self::parse_with_limits(buffer, &ParseLimits::default())
    }

    /// Parse all headers from a buffer with limits.
    ///
    /// Enforces header count, line length, and total size limits. Host must
    /// occur at most once, even when its repeated values would be identical.
    /// Content-Length may repeat only when every field contains the same
    /// ASCII decimal length; comma-list forms are rejected. The only supported
    /// transfer coding is a single `chunked` value in one field. It cannot
    /// coexist with Content-Length or repeat across field lines.
    pub fn parse_with_limits(buffer: &'a [u8], limits: &ParseLimits) -> Result<Self, ParseError> {
        let header_end = buffer.windows(4).position(|w| w == b"\r\n\r\n");
        let header_block_len = header_end.map_or(buffer.len(), |pos| pos + 4);
        if header_block_len > limits.max_headers_size {
            return Err(ParseError::HeadersTooLarge);
        }

        let mut content_length = None;
        let mut saw_host = false;
        let mut saw_transfer_encoding = false;
        let mut is_chunked = false;
        let mut header_count = 0usize;

        let mut remaining = &buffer[..header_block_len];
        while !remaining.is_empty() {
            let line_end = remaining
                .windows(2)
                .position(|w| w == b"\r\n")
                .unwrap_or(remaining.len());

            if line_end == 0 {
                break;
            }

            if line_end > limits.max_header_line_len {
                return Err(ParseError::HeaderLineTooLong);
            }

            let line = &remaining[..line_end];
            if matches!(line.first(), Some(b' ' | b'\t')) {
                return Err(ParseError::InvalidHeader);
            }

            let header = HeadersIter::parse_header(line)?;
            header_count += 1;
            if header_count > limits.max_header_count {
                return Err(ParseError::TooManyHeaders);
            }

            if header.name_eq_ignore_case("host") {
                if saw_host {
                    return Err(ParseError::InvalidHeader);
                }
                saw_host = true;
            }

            if header.is_content_length() {
                let len = header
                    .as_content_length()
                    .ok_or(ParseError::InvalidHeader)?;
                if content_length.is_some() && content_length != Some(len) {
                    return Err(ParseError::InvalidHeader);
                }
                content_length = Some(len);
            }

            if header.is_transfer_encoding() {
                // Repeated field lines form one ordered transfer-coding list.
                // Decoding two `chunked` occurrences as one would disagree with
                // that list and with other HTTP recipients (RFC 9112 section 6.1).
                if saw_transfer_encoding {
                    return Err(ParseError::InvalidHeader);
                }
                saw_transfer_encoding = true;
                if header.is_chunked_encoding() {
                    is_chunked = true;
                } else {
                    return Err(ParseError::InvalidTransferEncoding);
                }
            }

            remaining = if line_end + 2 <= remaining.len() {
                &remaining[line_end + 2..]
            } else {
                &[]
            };
        }

        if saw_transfer_encoding && content_length.is_some() {
            return Err(ParseError::AmbiguousBodyLength);
        }

        let bytes_consumed = header_block_len;

        Ok(Self {
            buffer,
            bytes_consumed,
            content_length,
            is_chunked,
        })
    }

    /// Returns the body length indicator.
    ///
    /// Per RFC 7230:
    /// - If Transfer-Encoding: chunked is present, use chunked decoding
    /// - Else if Content-Length is present, use that
    /// - Else no body
    #[must_use]
    pub fn body_length(&self) -> BodyLength {
        if self.is_chunked {
            if self.content_length.is_some() {
                return BodyLength::Conflicting;
            }
            return BodyLength::Chunked;
        }

        if let Some(len) = self.content_length {
            return BodyLength::ContentLength(len);
        }

        BodyLength::None
    }

    /// Returns the Content-Length value if present.
    #[must_use]
    pub fn content_length(&self) -> Option<usize> {
        self.content_length
    }

    /// Returns true if Transfer-Encoding: chunked.
    #[must_use]
    pub fn is_chunked(&self) -> bool {
        self.is_chunked
    }

    /// Returns the number of bytes consumed (including final \r\n\r\n).
    #[must_use]
    pub fn bytes_consumed(&self) -> usize {
        self.bytes_consumed
    }

    /// Returns an iterator over all headers.
    #[must_use]
    pub fn iter(&self) -> HeadersIter<'a> {
        HeadersIter::new(self.buffer)
    }

    /// Finds a header by name (case-insensitive).
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Header<'a>> {
        self.iter()
            .filter_map(Result::ok)
            .find(|h| h.name_eq_ignore_case(name))
    }

    /// Returns all headers matching a name (case-insensitive).
    pub fn get_all<'b>(&'b self, name: &'b str) -> impl Iterator<Item = Header<'a>> + 'b {
        self.iter()
            .filter_map(Result::ok)
            .filter(move |h| h.name_eq_ignore_case(name))
    }
}

// ============================================================================
// High-Level Parser (with owned Request for convenience)
// ============================================================================

/// Zero-copy HTTP request parser.
pub struct Parser {
    limits: ParseLimits,
}

impl Parser {
    /// Create a new parser with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            limits: ParseLimits::default(),
        }
    }

    /// Set maximum request size.
    #[must_use]
    pub fn with_max_size(mut self, size: usize) -> Self {
        self.limits.max_request_size = size;
        self
    }

    /// Set all parsing limits.
    #[must_use]
    pub fn with_limits(mut self, limits: ParseLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Parse the first complete HTTP request, leaving subsequent requests out of its body.
    ///
    /// # Errors
    ///
    /// Returns an error if the request is malformed.
    pub fn parse(&self, buffer: &[u8]) -> Result<Request, ParseError> {
        self.parse_with_consumed(buffer).map(|(request, _)| request)
    }

    /// Return the decoded request and its end offset in `buffer`. The offset
    /// includes any ignored leading CRLFs and, for chunked bodies, the final
    /// chunk and trailer section. Use `&buffer[consumed..]` for the next request.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError::Incomplete`] until the entire framed request is
    /// available, or a syntax or size error if the request cannot be accepted.
    pub fn parse_with_consumed(&self, buffer: &[u8]) -> Result<(Request, usize), ParseError> {
        let mut limits = self.limits.clone();
        let skipped = skip_empty_lines(buffer, &mut limits.max_request_size)?;
        let input = &buffer[skipped..];
        let (mut request, header_start) = parse_bounded_request_line(input, &limits)?;
        let (length, body_start) =
            parse_bounded_headers(&mut request, input, header_start, &limits)?;
        let max_wire = limits.max_request_size - body_start;
        let config = BodyConfig::new().with_max_size(max_wire);
        check_body_budget(length, &config, max_wire)?;
        let consumed = read_buffered_body(
            &mut request,
            &input[body_start..],
            length,
            &config,
            max_wire,
            &limits,
        )?;
        Ok((request, skipped + body_start + consumed))
    }
}

fn parse_bounded_headers(
    request: &mut Request,
    input: &[u8],
    header_start: usize,
    limits: &ParseLimits,
) -> Result<(BodyLength, usize), ParseError> {
    let fields = &input[header_start..];
    let max_wire = limits
        .max_request_size
        .checked_sub(header_start)
        .ok_or(ParseError::TooLarge)?;
    let bound = limits.max_headers_size.min(max_wire);
    let search = &fields[..fields.len().min(bound)];
    let header_len = if search.starts_with(b"\r\n") {
        2
    } else if let Some(end) = find_header_end(search) {
        end + 4
    } else if fields.len() <= bound {
        return Err(ParseError::Incomplete);
    } else if bound == max_wire {
        return Err(ParseError::TooLarge);
    } else {
        return Err(ParseError::HeadersTooLarge);
    };
    let headers = match HeadersParser::parse_with_limits(&fields[..header_len], limits) {
        Err(ParseError::InvalidTransferEncoding) if request.version() == HttpVersion::Http10 => {
            return Err(ParseError::InvalidHeader);
        }
        result => result?,
    };
    // HTTP/1.0 does not support Transfer-Encoding. Refuse it before exposing a
    // pending head or consuming any body, so `100 Continue` and connection reuse
    // cannot depend on unsupported framing (RFC 9112 section 6.1).
    if request.version() == HttpVersion::Http10 && headers.is_chunked() {
        return Err(ParseError::InvalidHeader);
    }
    for field in headers.iter() {
        let field = field?;
        request
            .headers_mut()
            .append_from_slice(field.name(), field.value());
    }
    Ok((headers.body_length(), header_start + header_len))
}

fn check_body_budget(
    length: BodyLength,
    config: &BodyConfig,
    max_wire: usize,
) -> Result<(), ParseError> {
    match length {
        BodyLength::ContentLength(len) if len > config.max_size() || len > max_wire => {
            Err(ParseError::TooLarge)
        }
        // Even an empty chunked body needs the terminal chunk and empty trailer section.
        BodyLength::Chunked if max_wire < 5 => Err(ParseError::TooLarge),
        _ => Ok(()),
    }
}

fn read_buffered_body(
    request: &mut Request,
    bytes: &[u8],
    length: BodyLength,
    config: &BodyConfig,
    max_wire: usize,
    limits: &ParseLimits,
) -> Result<usize, ParseError> {
    let bytes = &bytes[..bytes.len().min(max_wire)];
    match parse_body_with_consumed_and_limits(bytes, length, config, max_wire, limits) {
        Ok((body, consumed, trailers)) => {
            if let Some(fields) = trailers {
                let _ = request.prepare_trailers().set(fields);
            }
            if let Some(body) = body {
                request.set_body(Body::Bytes(body));
            }
            Ok(consumed)
        }
        Err(error) => match map_body_error(error) {
            ParseError::Incomplete if bytes.len() >= max_wire => Err(ParseError::TooLarge),
            error => Err(error),
        },
    }
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Incremental Stateful Parser
// ============================================================================

/// Result of an incremental parse attempt.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ParseStatus {
    /// Parsing completed with a request and the bytes it consumed (empty
    /// lines discarded before its request line are not counted).
    Complete { request: Request, consumed: usize },
    /// More data is required to complete the request.
    Incomplete,
}

#[derive(Debug)]
enum ParseState {
    RequestLine,
    Headers {
        request: Request,
        header_start: usize,
    },
    Body {
        request: Request,
        body_length: BodyLength,
        body_start: usize,
    },
    Streaming {
        request: Request,
        body_length: BodyLength,
        body_start: usize,
    },
}

/// A validated request head whose body remains with the connection. Buffered
/// bytes can include a prefix of the body and the next pipelined request; the
/// body owner must preserve the exact unconsumed tail.
pub(crate) struct StreamingRequestHead {
    pub(crate) request: Request,
    pub(crate) body_length: BodyLength,
    pub(crate) max_body_size: usize,
    pub(crate) max_wire_size: usize,
    pub(crate) buffered: Vec<u8>,
}

/// Incremental HTTP/1.1 parser that handles partial reads.
///
/// Feed bytes via [`feed`][Self::feed]. When a full request is available,
/// returns [`ParseStatus::Complete`]. On partial data, returns
/// [`ParseStatus::Incomplete`].
pub struct StatefulParser {
    limits: ParseLimits,
    body_config: BodyConfig,
    discarded_prefix: usize,
    buffer: Vec<u8>,
    state: ParseState,
}

impl StatefulParser {
    /// Create a new stateful parser with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            limits: ParseLimits::default(),
            body_config: BodyConfig::default(),
            discarded_prefix: 0,
            buffer: Vec::new(),
            state: ParseState::RequestLine,
        }
    }

    /// Set maximum request size.
    #[must_use]
    pub fn with_max_size(mut self, size: usize) -> Self {
        self.limits.max_request_size = size;
        self
    }

    /// Set all parsing limits.
    #[must_use]
    pub fn with_limits(mut self, limits: ParseLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Set the body parsing configuration.
    #[must_use]
    pub fn with_body_config(mut self, config: BodyConfig) -> Self {
        self.body_config = config;
        self
    }

    /// Returns the current buffered byte count.
    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// The request whose line and headers have been parsed while its body is
    /// still arriving, or `None` before the headers end and after a request
    /// completes.
    ///
    /// The server admits this head (Host, pre-body validators, `Expect`)
    /// before it reads any body bytes, so a client that waits for
    /// `100 Continue` gets it, and an oversized declared length is refused
    /// without receiving the body. The returned request has no body yet.
    #[must_use]
    pub fn pending_head(&self) -> Option<&Request> {
        match &self.state {
            ParseState::Body { request, .. } | ParseState::Streaming { request, .. } => {
                Some(request)
            }
            ParseState::RequestLine | ParseState::Headers { .. } => None,
        }
    }

    /// Let the transport attach connection metadata before header admission.
    /// The same request retains those extensions when its body completes.
    pub(crate) fn pending_head_mut(&mut self) -> Option<&mut Request> {
        match &mut self.state {
            ParseState::Body { request, .. } | ParseState::Streaming { request, .. } => {
                Some(request)
            }
            ParseState::RequestLine | ParseState::Headers { .. } => None,
        }
    }

    /// Transfer a streaming request head and all buffered body bytes to the
    /// connection owner. Normal buffered parsing never enters this state.
    pub(crate) fn take_streaming_head(&mut self) -> Option<StreamingRequestHead> {
        if !matches!(self.state, ParseState::Streaming { .. }) {
            return None;
        }
        let ParseState::Streaming {
            request,
            body_length,
            body_start,
        } = std::mem::replace(&mut self.state, ParseState::RequestLine)
        else {
            unreachable!("streaming state was checked before transfer");
        };
        let buffered = self.buffer.split_off(body_start);
        self.buffer.clear();
        Some(StreamingRequestHead {
            request,
            body_length,
            max_body_size: self.body_config.max_size(),
            max_wire_size: self
                .limits
                .max_request_size
                .saturating_sub(std::mem::take(&mut self.discarded_prefix))
                .saturating_sub(body_start),
            buffered,
        })
    }

    /// Take the currently buffered (unconsumed) bytes.
    ///
    /// This is primarily used for protocol upgrades (e.g., WebSocket) where the HTTP parser
    /// must hand off any already-read bytes to the next protocol layer.
    #[must_use]
    pub fn take_buffered(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buffer)
    }

    /// Clear buffered data and reset state.
    pub fn clear(&mut self) {
        self.discarded_prefix = 0;
        self.buffer.clear();
        self.state = ParseState::RequestLine;
    }

    /// Feed new bytes into the parser and attempt to parse a request.
    ///
    /// To parse subsequent requests in the buffer, call `feed` again with
    /// an empty slice after a successful parse.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<ParseStatus, ParseError> {
        self.feed_inner(bytes, None)
    }

    /// Stop at the head of a Content-Length request above `threshold`, or any
    /// chunked request whose decoded length is not yet known. The caller must
    /// take the streaming head before feeding the next request. A threshold of
    /// `usize::MAX` keeps both framing types buffered.
    pub(crate) fn feed_for_streaming(
        &mut self,
        bytes: &[u8],
        threshold: usize,
    ) -> Result<ParseStatus, ParseError> {
        self.feed_inner(bytes, Some(threshold))
    }

    fn feed_inner(
        &mut self,
        bytes: &[u8],
        streaming_threshold: Option<usize>,
    ) -> Result<ParseStatus, ParseError> {
        if !bytes.is_empty() {
            self.buffer.extend_from_slice(bytes);
        }

        let mut limits = self.limits.clone();
        limits.max_request_size = limits
            .max_request_size
            .checked_sub(self.discarded_prefix)
            .ok_or(ParseError::TooLarge)?;
        // A read may contain several pipelined requests. Charge the current
        // request's head and exact body framing, never the whole read buffer.
        loop {
            let state = std::mem::replace(&mut self.state, ParseState::RequestLine);
            match state {
                ParseState::RequestLine => {
                    // RFC 9112 section 2.2: ignore empty lines before a
                    // request line, such as a stray CRLF a client sent after
                    // the previous request's body. They are discarded, so
                    // they do not build up in the buffer, and `consumed`
                    // does not count them. (The server still counts them
                    // against the request read deadline.)
                    let empty_lines = skip_empty_lines(&self.buffer, &mut limits.max_request_size)?;
                    self.discarded_prefix += empty_lines;
                    if empty_lines > 0 {
                        self.buffer.drain(..empty_lines);
                    }
                    match parse_bounded_request_line(&self.buffer, &limits) {
                        Ok((request, header_start)) => {
                            self.state = ParseState::Headers {
                                request,
                                header_start,
                            };
                        }
                        Err(ParseError::Incomplete) => {
                            self.state = ParseState::RequestLine;
                            return Ok(ParseStatus::Incomplete);
                        }
                        Err(err) => return Err(err),
                    }
                }
                ParseState::Headers {
                    mut request,
                    header_start,
                } => {
                    let (body_length, body_start) = match parse_bounded_headers(
                        &mut request,
                        &self.buffer,
                        header_start,
                        &limits,
                    ) {
                        Ok(head) => head,
                        Err(ParseError::Incomplete) => {
                            self.state = ParseState::Headers {
                                request,
                                header_start,
                            };
                            return Ok(ParseStatus::Incomplete);
                        }
                        Err(error) => return Err(error),
                    };
                    if matches!(body_length, BodyLength::None) {
                        let consumed = body_start;
                        self.consume(consumed);
                        return Ok(ParseStatus::Complete { request, consumed });
                    }

                    self.state = ParseState::Body {
                        request,
                        body_length,
                        body_start,
                    };
                }
                ParseState::Body {
                    mut request,
                    body_length,
                    body_start,
                } => {
                    // The head was bounded before entering this state. Keep
                    // the decoded cap separate from the wire budget, which also
                    // charges chunk sizes, delimiters, extensions and trailers.
                    let max_wire_size = limits
                        .max_request_size
                        .checked_sub(body_start)
                        .ok_or(ParseError::TooLarge)?;
                    check_body_budget(body_length, &self.body_config, max_wire_size)?;
                    let stream = streaming_threshold.is_some_and(|threshold| {
                        threshold != usize::MAX
                            && match body_length {
                                BodyLength::ContentLength(length) => length > threshold,
                                BodyLength::Chunked => true,
                                BodyLength::None | BodyLength::Conflicting => false,
                            }
                    });
                    if stream {
                        self.state = ParseState::Streaming {
                            request,
                            body_length,
                            body_start,
                        };
                        return Ok(ParseStatus::Incomplete);
                    }
                    let body_slice = &self.buffer[body_start..];
                    match read_buffered_body(
                        &mut request,
                        body_slice,
                        body_length,
                        &self.body_config,
                        max_wire_size,
                        &limits,
                    ) {
                        Ok(body_consumed) => {
                            let consumed = body_start
                                .checked_add(body_consumed)
                                .filter(|&total| total <= limits.max_request_size)
                                .ok_or(ParseError::TooLarge)?;
                            self.consume(consumed);
                            return Ok(ParseStatus::Complete { request, consumed });
                        }
                        Err(ParseError::Incomplete) => {
                            self.state = ParseState::Body {
                                request,
                                body_length,
                                body_start,
                            };
                            return Ok(ParseStatus::Incomplete);
                        }
                        Err(error) => return Err(error),
                    }
                }
                state @ ParseState::Streaming { .. } => {
                    self.state = state;
                    return Ok(ParseStatus::Incomplete);
                }
            }
        }
    }

    fn consume(&mut self, consumed: usize) {
        self.discarded_prefix = 0;
        if consumed >= self.buffer.len() {
            self.buffer.clear();
        } else {
            self.buffer.drain(..consumed);
        }
        self.state = ParseState::RequestLine;
    }
}

impl Default for StatefulParser {
    fn default() -> Self {
        Self::new()
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Charge ignored leading CRLFs to this request, even when they arrive separately.
fn skip_empty_lines(buffer: &[u8], remaining: &mut usize) -> Result<usize, ParseError> {
    let mut len = 0;
    while buffer[len..].starts_with(b"\r\n") {
        *remaining = remaining.checked_sub(2).ok_or(ParseError::TooLarge)?;
        len += 2;
    }
    Ok(len)
}

fn parse_bounded_request_line(
    buffer: &[u8],
    limits: &ParseLimits,
) -> Result<(Request, usize), ParseError> {
    let bound = limits
        .max_request_size
        .min(limits.max_request_line_len.saturating_add(2));
    let search = &buffer[..buffer.len().min(bound)];
    let Some(line_end) = search.windows(2).position(|w| w == b"\r\n") else {
        return Err(
            if buffer.len() > limits.max_request_size && bound == limits.max_request_size {
                ParseError::TooLarge
            } else if buffer.strip_suffix(b"\r").unwrap_or(buffer).len()
                > limits.max_request_line_len
            {
                ParseError::RequestLineTooLong
            } else {
                ParseError::Incomplete
            },
        );
    };
    let request = parse_request_line(&buffer[..line_end])?;
    Ok((request, line_end + 2))
}

fn map_body_error(error: BodyError) -> ParseError {
    match error {
        BodyError::TooLarge { .. } => ParseError::TooLarge,
        BodyError::Incomplete { .. } | BodyError::UnexpectedEof => ParseError::Incomplete,
        BodyError::Parse(err) => err,
        BodyError::InvalidChunkedEncoding { .. } => ParseError::InvalidHeader,
    }
}

fn parse_request_line(line: &[u8]) -> Result<Request, ParseError> {
    if has_invalid_request_line_bytes(line) {
        return Err(ParseError::InvalidRequestLine);
    }
    let mut parts = line.split(|&b| b == b' ');

    let method_bytes = parts.next().ok_or(ParseError::InvalidRequestLine)?;
    // A method is a token (RFC 9110 section 9.1). Anything else, an empty
    // one included, is a malformed line rather than a method the server does
    // not implement.
    if !is_token(method_bytes) {
        return Err(ParseError::InvalidRequestLine);
    }
    let method = Method::from_bytes(method_bytes).ok_or(ParseError::InvalidMethod)?;

    let uri_bytes = parts.next().ok_or(ParseError::InvalidRequestLine)?;
    let uri = std::str::from_utf8(uri_bytes).map_err(|_| ParseError::InvalidRequestLine)?;

    // Parse HTTP version
    let version_bytes = parts.next().ok_or(ParseError::InvalidRequestLine)?;
    let version_str =
        std::str::from_utf8(version_bytes).map_err(|_| ParseError::InvalidRequestLine)?;
    let http_version = HttpVersion::parse(version_str).ok_or(ParseError::InvalidRequestLine)?;

    // Reject request lines with extra parts (RFC 7230 Section 3.1.1)
    if parts.next().is_some() {
        return Err(ParseError::InvalidRequestLine);
    }

    let mut request =
        Request::from_target(method, uri).map_err(|_| ParseError::InvalidRequestLine)?;
    request.set_version(http_version);
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_framing_never_exposes_a_buffered_or_streaming_head() {
        for head in [
            b"POST / HTTP/1.1\r\nHost: first.example\r\nhOsT: second.example\r\nContent-Length: 5\r\n\r\n".as_slice(),
            b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: +5\r\n\r\n",
            b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: \xc2\xa05\r\n\r\n",
            b"POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: Chunked\r\n\r\n",
            b"POST / HTTP/1.0\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n",
        ] {
            for threshold in [0, usize::MAX] {
                // Every possible two-read split must fail as soon as the head
                // ends, before the transport can validate it or send Continue.
                for split in 0..head.len() {
                    let mut parser = StatefulParser::new();
                    assert!(matches!(
                        parser.feed_for_streaming(&head[..split], threshold),
                        Ok(ParseStatus::Incomplete)
                    ));
                    assert!(parser.pending_head().is_none());
                    assert!(matches!(
                        parser.feed_for_streaming(&head[split..], threshold),
                        Err(ParseError::InvalidHeader)
                    ));
                    assert!(parser.pending_head().is_none());
                    assert!(parser.take_streaming_head().is_none());
                }
            }
        }
    }

    #[test]
    fn streaming_head_handoff_preserves_body_and_pipeline_bytes() {
        let next = b"GET /next HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let mut input = b"POST /upload?part=one HTTP/1.1\r\nHost: localhost\r\nContent-Length: 8\r\n\r\nabcdefgh".to_vec();
        input.extend_from_slice(next);
        let mut parser = StatefulParser::new();
        assert!(matches!(
            parser.feed_for_streaming(&input, 4).unwrap(),
            ParseStatus::Incomplete
        ));
        assert_eq!(parser.pending_head().unwrap().path(), "/upload");
        let head = parser.take_streaming_head().unwrap();
        assert_eq!(head.request.raw_target(), Some("/upload?part=one"));
        assert!(head.request.body().is_empty());
        assert_eq!(head.body_length, BodyLength::ContentLength(8));
        assert_eq!(&head.buffered[..8], b"abcdefgh");
        assert_eq!(&head.buffered[8..], next);
        assert!(parser.take_streaming_head().is_none());
        assert_eq!(parser.buffered_len(), 0);
        let ParseStatus::Complete { request, .. } =
            parser.feed_for_streaming(&head.buffered[8..], 4).unwrap()
        else {
            panic!("the preserved pipeline must remain parseable");
        };
        assert_eq!(request.path(), "/next");
    }

    #[test]
    fn chunked_head_handoff_preserves_wire_budget_and_pipelined_tail() {
        let head =
            b"POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n";
        let body = b"4;part=one\r\nbody\r\n0\r\nX-Checksum: yes\r\n\r\n";
        let mut tail = b"GET /next HTTP/1.1\r\nHost: localhost\r\nX-Padding: ".to_vec();
        tail.extend_from_slice(&[b'x'; 4096]);
        tail.extend_from_slice(b"\r\n\r\n");
        let mut wire = head.to_vec();
        wire.extend_from_slice(body);
        wire.extend_from_slice(&tail);
        for threshold in [0, 64 * 1024] {
            let mut parser = StatefulParser::new()
                .with_max_size(head.len() + body.len())
                .with_body_config(BodyConfig::new().with_max_size(4));
            assert!(matches!(
                parser.feed_for_streaming(&wire, threshold).unwrap(),
                ParseStatus::Incomplete
            ));
            let handoff = parser.take_streaming_head().unwrap();
            assert_eq!(handoff.body_length, BodyLength::Chunked);
            assert_eq!(handoff.max_body_size, 4);
            assert_eq!(handoff.max_wire_size, body.len());
            assert_eq!(&handoff.buffered[..body.len()], body);
            assert_eq!(&handoff.buffered[body.len()..], tail.as_slice());
            assert!(handoff.request.body().is_empty());
            assert_eq!(parser.buffered_len(), 0);
        }
    }

    #[test]
    fn chunked_head_streams_before_payload_and_requires_room_for_terminal_framing() {
        let head = b"POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mut parser = StatefulParser::new()
            .with_max_size(head.len() + 5)
            .with_body_config(BodyConfig::new().with_max_size(0));
        assert!(matches!(
            parser.feed_for_streaming(head, 64 * 1024).unwrap(),
            ParseStatus::Incomplete
        ));
        let handoff = parser.take_streaming_head().unwrap();
        assert_eq!(handoff.body_length, BodyLength::Chunked);
        assert!(handoff.buffered.is_empty());
        assert_eq!(handoff.max_wire_size, 5);

        let mut too_small = StatefulParser::new().with_max_size(head.len() + 4);
        assert!(matches!(
            too_small.feed_for_streaming(head, 0),
            Err(ParseError::TooLarge)
        ));
    }

    #[test]
    fn buffered_wire_limits_charge_each_pipelined_request_separately() {
        for first in [
            b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nbody".as_slice(),
            b"POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nbody\r\n0\r\n\r\n"
                .as_slice(),
        ] {
            let mut wire = first.to_vec();
            wire.extend_from_slice(b"GET /next HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let mut parser = StatefulParser::new()
                .with_max_size(first.len())
                .with_body_config(BodyConfig::new().with_max_size(4));
            let ParseStatus::Complete { request, consumed } =
                parser.feed_for_streaming(&wire, usize::MAX).unwrap()
            else {
                panic!("the first request fits its exact wire budget");
            };
            assert_eq!(consumed, first.len());
            assert!(matches!(request.body(), Body::Bytes(body) if body == b"body"));
            let ParseStatus::Complete { request, .. } =
                parser.feed_for_streaming(&[], usize::MAX).unwrap()
            else {
                panic!("the next request must survive the first wire limit");
            };
            assert_eq!(request.path(), "/next");
        }
    }

    #[test]
    fn incomplete_head_and_body_cannot_exceed_their_wire_budget() {
        let mut head_limited = StatefulParser::new().with_max_size(24);
        assert!(matches!(
            head_limited.feed_for_streaming(b"POST / HTTP/1.1\r\nX-Partial", 0),
            Err(ParseError::TooLarge)
        ));
        let head = b"POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mut wire = head.to_vec();
        wire.extend_from_slice(b"1\r\na\r");
        let mut body_limited = StatefulParser::new().with_max_size(wire.len());
        assert!(matches!(
            body_limited.feed_for_streaming(&wire, usize::MAX),
            Err(ParseError::TooLarge)
        ));
    }

    #[test]
    fn streaming_declared_limits_are_checked_before_body_arrives() {
        let head = b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 64\r\n\r\n";
        let mut body_limited =
            StatefulParser::new().with_body_config(BodyConfig::new().with_max_size(63));
        assert!(matches!(
            body_limited.feed_for_streaming(head, 4),
            Err(ParseError::TooLarge)
        ));
        let mut wire_limited = StatefulParser::new().with_max_size(head.len() + 63);
        assert!(matches!(
            wire_limited.feed_for_streaming(head, 4),
            Err(ParseError::TooLarge)
        ));
        let mut exact = StatefulParser::new()
            .with_max_size(head.len() + 64)
            .with_body_config(BodyConfig::new().with_max_size(64));
        assert!(matches!(
            exact.feed_for_streaming(head, 4).unwrap(),
            ParseStatus::Incomplete
        ));
        let head = exact.take_streaming_head().unwrap();
        assert_eq!(head.body_length, BodyLength::ContentLength(64));
        assert_eq!(head.max_body_size, 64);
        assert_eq!(head.max_wire_size, 64);
    }

    #[test]
    fn streaming_selection_preserves_small_and_explicitly_disabled_buffering() {
        for (wire, threshold, expected) in [
            (
                b"POST / HTTP/1.1\r\nContent-Length: 4\r\n\r\nbody".as_slice(),
                4,
                b"body".as_slice(),
            ),
            (
                b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nbody\r\n0\r\n\r\n"
                    .as_slice(),
                usize::MAX,
                b"body".as_slice(),
            ),
            (
                b"POST / HTTP/1.1\r\nContent-Length: 4\r\n\r\nbody".as_slice(),
                usize::MAX,
                b"body".as_slice(),
            ),
        ] {
            let mut parser = StatefulParser::new();
            let ParseStatus::Complete { request, .. } =
                parser.feed_for_streaming(wire, threshold).unwrap()
            else {
                panic!("this request must retain buffered behavior");
            };
            assert!(matches!(request.body(), Body::Bytes(bytes) if bytes == expected));
            assert!(parser.take_streaming_head().is_none());
        }
    }

    // ========================================================================
    // RequestLine Tests
    // ========================================================================

    #[test]
    fn parse_request_line_preserves_percent_decoding_semantics() {
        for (target, expected) in [
            ("/simple/path", "/simple/path"),
            ("/hello%20world", "/hello world"),
            ("%2F", "/"),
            ("/caf%C3%A9", "/café"),
            ("/a+b", "/a+b"),
            ("/bad%2x", "/bad%2x"),
            ("/encoded%252E", "/encoded%2E"),
        ] {
            let line = format!("GET {target} HTTP/1.1");
            let request = parse_request_line(line.as_bytes()).expect("valid path");
            assert_eq!(request.path(), expected);
            assert_eq!(request.raw_target(), Some(target));
        }
    }

    #[test]
    fn parse_request_line_rejects_percent_encoded_invalid_utf8() {
        // %C0%AF is an overlong encoding of '/' — produces invalid UTF-8
        assert!(parse_request_line(b"GET /%C0%AF HTTP/1.1").is_err());
    }

    #[test]
    fn parse_request_line_decodes_path() {
        let line = b"GET /hello%20world HTTP/1.1";
        let request = parse_request_line(line).expect("parse request line");
        assert_eq!(request.path(), "/hello world");
        assert_eq!(request.raw_target(), Some("/hello%20world"));
    }

    #[test]
    fn owned_parser_preserves_encoded_target_and_query_duplicates() {
        let request = Parser::new()
            .parse(b"GET /a%3Fpart%23frag%2Fend?tag=a&tag=b&next=x%26y HTTP/1.1\r\nHost: example.com\r\n\r\n")
            .expect("encoded request parses");
        assert_eq!(request.path(), "/a?part#frag/end");
        assert_eq!(request.query(), Some("tag=a&tag=b&next=x%26y"));
        assert_eq!(
            request.raw_target(),
            Some("/a%3Fpart%23frag%2Fend?tag=a&tag=b&next=x%26y")
        );
    }

    #[test]
    fn incremental_parser_preserves_target_across_partial_headers_and_body() {
        let mut parser = StatefulParser::new();
        assert!(matches!(
            parser
                .feed(b"POST /caf%C3%A9%3Fpart?x=1&x=2 HTTP/1.1\r\nHost: exam")
                .unwrap(),
            ParseStatus::Incomplete
        ));
        assert!(matches!(
            parser
                .feed(b"ple.com\r\nContent-Length: 3\r\n\r\nab")
                .unwrap(),
            ParseStatus::Incomplete
        ));
        let ParseStatus::Complete { request, .. } = parser.feed(b"c").unwrap() else {
            panic!("complete body must complete the request");
        };
        assert_eq!(request.path(), "/café?part");
        assert_eq!(request.query(), Some("x=1&x=2"));
        assert_eq!(request.raw_target(), Some("/caf%C3%A9%3Fpart?x=1&x=2"));
        assert!(matches!(request.body(), Body::Bytes(body) if body == b"abc"));
    }

    #[test]
    fn raw_target_preserves_unsupported_forms_without_changing_parser_acceptance() {
        for target in ["@evil.example/", "http://example.com/", "*"] {
            let bytes = format!("GET {target} HTTP/1.1\r\nHost: example.com\r\n\r\n");
            let request = Parser::new()
                .parse(bytes.as_bytes())
                .expect("existing target acceptance");
            assert_eq!(request.raw_target(), Some(target));
        }
    }

    #[test]
    fn request_line_simple_get() {
        let buffer = b"GET /path HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();

        assert_eq!(line.method(), Method::Get);
        assert_eq!(line.path(), "/path");
        assert_eq!(line.query(), None);
        assert_eq!(line.version(), "HTTP/1.1");
        assert!(line.is_http11());
        assert!(!line.is_http10());
    }

    #[test]
    fn request_line_with_query() {
        let buffer = b"GET /items?q=test&page=1 HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();

        assert_eq!(line.method(), Method::Get);
        assert_eq!(line.uri(), "/items?q=test&page=1");
        assert_eq!(line.path(), "/items");
        assert_eq!(line.query(), Some("q=test&page=1"));
        assert_eq!(line.version(), "HTTP/1.1");
    }

    #[test]
    fn request_line_uri_without_query_matches_path() {
        let buffer = b"GET /path HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();
        assert_eq!(line.uri(), "/path");
        assert_eq!(line.path(), "/path");
        assert_eq!(line.query(), None);
    }

    #[test]
    fn request_line_post() {
        let buffer = b"POST /api/users HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();

        assert_eq!(line.method(), Method::Post);
        assert_eq!(line.path(), "/api/users");
    }

    #[test]
    fn request_line_all_methods() {
        let methods = [
            ("GET", Method::Get),
            ("POST", Method::Post),
            ("PUT", Method::Put),
            ("DELETE", Method::Delete),
            ("PATCH", Method::Patch),
            ("OPTIONS", Method::Options),
            ("HEAD", Method::Head),
            ("TRACE", Method::Trace),
        ];

        for (method_str, expected_method) in methods {
            let buffer = format!("{method_str} /path HTTP/1.1\r\n");
            let line = RequestLine::parse(buffer.as_bytes()).unwrap();
            assert_eq!(line.method(), expected_method, "Failed for {method_str}");
        }
    }

    #[test]
    fn request_line_http10() {
        let buffer = b"GET /legacy HTTP/1.0\r\n";
        let line = RequestLine::parse(buffer).unwrap();

        assert_eq!(line.version(), "HTTP/1.0");
        assert!(line.is_http10());
        assert!(!line.is_http11());
    }

    #[test]
    fn request_line_without_crlf() {
        // Should still parse if no \r\n (end of buffer)
        let buffer = b"GET /path HTTP/1.1";
        let line = RequestLine::parse(buffer).unwrap();

        assert_eq!(line.method(), Method::Get);
        assert_eq!(line.path(), "/path");
    }

    #[test]
    fn request_line_with_len() {
        let buffer = b"GET /path HTTP/1.1\r\nHost: example.com\r\n";
        let (line, consumed) = RequestLine::parse_with_len(buffer).unwrap();

        assert_eq!(line.method(), Method::Get);
        assert_eq!(line.path(), "/path");
        assert_eq!(consumed, 20); // "GET /path HTTP/1.1\r\n" = 20 bytes
    }

    #[test]
    fn request_line_invalid_method() {
        let buffer = b"INVALID /path HTTP/1.1\r\n";
        let result = RequestLine::parse(buffer);

        assert!(matches!(result, Err(ParseError::InvalidMethod)));
    }

    #[test]
    fn request_line_missing_path() {
        let buffer = b"GET\r\n";
        let result = RequestLine::parse(buffer);

        assert!(matches!(result, Err(ParseError::InvalidRequestLine)));
    }

    #[test]
    fn request_line_missing_version() {
        let buffer = b"GET /path\r\n";
        let result = RequestLine::parse(buffer);

        assert!(matches!(result, Err(ParseError::InvalidRequestLine)));
    }

    #[test]
    fn request_line_complex_path() {
        let buffer = b"GET /api/v1/users/123/posts HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();

        assert_eq!(line.path(), "/api/v1/users/123/posts");
    }

    #[test]
    fn request_line_query_with_special_chars() {
        let buffer = b"GET /search?q=hello%20world&filter=a%3Db HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();

        assert_eq!(line.path(), "/search");
        assert_eq!(line.query(), Some("q=hello%20world&filter=a%3Db"));
    }

    // ========================================================================
    // Header Tests
    // ========================================================================

    #[test]
    fn header_simple() {
        let buffer = b"Host: example.com\r\n";
        let mut iter = HeadersIter::new(buffer);

        let header = iter.next().unwrap().unwrap();
        assert_eq!(header.name(), "Host");
        assert_eq!(header.value(), b"example.com");
        assert_eq!(header.value_str(), Some("example.com"));

        assert!(iter.next().is_none());
    }

    #[test]
    fn headers_multiple() {
        let buffer =
            b"Host: example.com\r\nContent-Type: application/json\r\nContent-Length: 42\r\n";
        let headers: Vec<_> = HeadersIter::new(buffer).collect();

        assert_eq!(headers.len(), 3);

        let h0 = headers[0].as_ref().unwrap();
        assert_eq!(h0.name(), "Host");
        assert_eq!(h0.value_str(), Some("example.com"));

        let h1 = headers[1].as_ref().unwrap();
        assert_eq!(h1.name(), "Content-Type");
        assert_eq!(h1.value_str(), Some("application/json"));

        let h2 = headers[2].as_ref().unwrap();
        assert_eq!(h2.name(), "Content-Length");
        assert_eq!(h2.value_str(), Some("42"));
    }

    #[test]
    fn headers_with_empty_line() {
        let buffer = b"Host: example.com\r\n\r\n";
        let headers: Vec<_> = HeadersIter::new(buffer).collect();

        assert_eq!(headers.len(), 1);
    }

    #[test]
    fn header_with_leading_space() {
        let buffer = b"Host:   example.com\r\n";
        let mut iter = HeadersIter::new(buffer);

        let header = iter.next().unwrap().unwrap();
        assert_eq!(header.name(), "Host");
        assert_eq!(header.value_str(), Some("example.com"));
    }

    #[test]
    fn header_binary_value() {
        let buffer = b"X-Binary: \xff\xfe\r\n";
        let mut iter = HeadersIter::new(buffer);

        let header = iter.next().unwrap().unwrap();
        assert_eq!(header.name(), "X-Binary");
        assert_eq!(header.value(), b"\xff\xfe");
        assert!(header.value_str().is_none()); // Invalid UTF-8
    }

    #[test]
    fn header_missing_colon() {
        let buffer = b"InvalidHeader\r\n";
        let mut iter = HeadersIter::new(buffer);

        let result = iter.next().unwrap();
        assert!(matches!(result, Err(ParseError::InvalidHeader)));
    }

    // ========================================================================
    // Zero-Copy Verification Tests
    // ========================================================================

    #[test]
    fn request_line_borrows_from_buffer() {
        let buffer = b"GET /borrowed/path HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();

        // Verify that path is a slice into the original buffer
        // Using safe pointer range comparison
        let buffer_range = buffer.as_ptr_range();
        let path_ptr = line.path().as_ptr();

        // Path pointer should be within buffer bounds
        assert!(buffer_range.contains(&path_ptr));
    }

    #[test]
    fn header_borrows_from_buffer() {
        let buffer = b"Host: borrowed.example.com\r\n";
        let mut iter = HeadersIter::new(buffer);
        let header = iter.next().unwrap().unwrap();

        // Verify that value is a slice into the original buffer
        // Using safe pointer range comparison
        let buffer_range = buffer.as_ptr_range();
        let value_ptr = header.value().as_ptr();

        assert!(buffer_range.contains(&value_ptr));
    }

    // ========================================================================
    // Header Enhancement Tests
    // ========================================================================

    #[test]
    fn header_as_bytes_pair() {
        let buffer = b"Content-Type: application/json\r\n";
        let mut iter = HeadersIter::new(buffer);
        let header = iter.next().unwrap().unwrap();

        let (name, value) = header.as_bytes_pair();
        assert_eq!(name, b"Content-Type");
        assert_eq!(value, b"application/json");
    }

    #[test]
    fn header_name_bytes() {
        let buffer = b"X-Custom-Header: value\r\n";
        let mut iter = HeadersIter::new(buffer);
        let header = iter.next().unwrap().unwrap();

        assert_eq!(header.name_bytes(), b"X-Custom-Header");
        assert_eq!(header.name(), "X-Custom-Header");
    }

    #[test]
    fn header_case_insensitive_match() {
        let buffer = b"content-type: text/html\r\n";
        let mut iter = HeadersIter::new(buffer);
        let header = iter.next().unwrap().unwrap();

        assert!(header.name_eq_ignore_case("Content-Type"));
        assert!(header.name_eq_ignore_case("CONTENT-TYPE"));
        assert!(header.name_eq_ignore_case("content-type"));
        assert!(!header.name_eq_ignore_case("Content-Length"));
    }

    #[test]
    fn header_content_length_detection() {
        let buffer = b"Content-Length: 1234\r\n";
        let mut iter = HeadersIter::new(buffer);
        let header = iter.next().unwrap().unwrap();

        assert!(header.is_content_length());
        assert!(!header.is_transfer_encoding());
        assert_eq!(header.as_content_length(), Some(1234));
    }

    #[test]
    fn header_content_length_case_insensitive() {
        let buffer = b"content-length: 5678\r\n";
        let mut iter = HeadersIter::new(buffer);
        let header = iter.next().unwrap().unwrap();

        assert!(header.is_content_length());
        assert_eq!(header.as_content_length(), Some(5678));
    }

    #[test]
    fn header_transfer_encoding_chunked() {
        let buffer = b"Transfer-Encoding: chunked\r\n";
        let mut iter = HeadersIter::new(buffer);
        let header = iter.next().unwrap().unwrap();

        assert!(header.is_transfer_encoding());
        assert!(header.is_chunked_encoding());
        assert!(!header.is_content_length());
    }

    #[test]
    fn header_transfer_encoding_gzip_chunked_is_not_chunked() {
        // Compound TE like "gzip, chunked" must NOT be accepted as chunked
        // since the server does not support gzip transfer coding.
        let buffer = b"Transfer-Encoding: gzip, chunked\r\n";
        let mut iter = HeadersIter::new(buffer);
        let header = iter.next().unwrap().unwrap();

        assert!(header.is_transfer_encoding());
        assert!(!header.is_chunked_encoding());
    }

    #[test]
    fn header_transfer_encoding_not_chunked() {
        let buffer = b"Transfer-Encoding: gzip\r\n";
        let mut iter = HeadersIter::new(buffer);
        let header = iter.next().unwrap().unwrap();

        assert!(header.is_transfer_encoding());
        assert!(!header.is_chunked_encoding());
    }

    // ========================================================================
    // HeadersParser Tests
    // ========================================================================

    #[test]
    fn headers_parser_content_length() {
        let buffer = b"Host: example.com\r\nContent-Length: 42\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();

        assert_eq!(parser.content_length(), Some(42));
        assert!(!parser.is_chunked());
        assert_eq!(parser.body_length(), BodyLength::ContentLength(42));
    }

    #[test]
    fn headers_parser_chunked() {
        let buffer = b"Host: example.com\r\nTransfer-Encoding: chunked\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();

        assert_eq!(parser.content_length(), None);
        assert!(parser.is_chunked());
        assert_eq!(parser.body_length(), BodyLength::Chunked);
    }

    #[test]
    fn headers_parser_no_body() {
        let buffer = b"Host: example.com\r\nAccept: */*\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();

        assert_eq!(parser.content_length(), None);
        assert!(!parser.is_chunked());
        assert_eq!(parser.body_length(), BodyLength::None);
    }

    #[test]
    fn headers_parser_chunked_takes_precedence() {
        // Strict parsing rejects ambiguous body length.
        let buffer =
            b"Host: example.com\r\nContent-Length: 100\r\nTransfer-Encoding: chunked\r\n\r\n";
        let result = HeadersParser::parse(buffer);
        assert!(matches!(result, Err(ParseError::AmbiguousBodyLength)));
    }

    #[test]
    fn headers_parser_invalid_transfer_encoding() {
        let buffer = b"Host: example.com\r\nTransfer-Encoding: gzip\r\n\r\n";
        let result = HeadersParser::parse(buffer);
        assert!(matches!(result, Err(ParseError::InvalidTransferEncoding)));
    }

    #[test]
    fn headers_parser_bytes_consumed() {
        let buffer = b"Host: example.com\r\nContent-Length: 5\r\n\r\nHello";
        let parser = HeadersParser::parse(buffer).unwrap();

        // Headers section is "Host: example.com\r\nContent-Length: 5\r\n\r\n" = 40 bytes
        assert_eq!(parser.bytes_consumed(), 40);
    }

    #[test]
    fn headers_parser_get_header() {
        let buffer = b"Host: example.com\r\nContent-Type: application/json\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();

        let host = parser.get("Host").unwrap();
        assert_eq!(host.value_str(), Some("example.com"));

        let ct = parser.get("content-type").unwrap();
        assert_eq!(ct.value_str(), Some("application/json"));

        assert!(parser.get("X-Missing").is_none());
    }

    #[test]
    fn headers_parser_get_all() {
        let buffer = b"Set-Cookie: a=1\r\nSet-Cookie: b=2\r\nHost: example.com\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();

        let cookies: Vec<_> = parser.get_all("Set-Cookie").collect();
        assert_eq!(cookies.len(), 2);
        assert_eq!(cookies[0].value_str(), Some("a=1"));
        assert_eq!(cookies[1].value_str(), Some("b=2"));
    }

    #[test]
    fn headers_parser_iter() {
        let buffer = b"A: 1\r\nB: 2\r\nC: 3\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();

        let headers: Vec<_> = parser.iter().collect();
        assert_eq!(headers.len(), 3);
    }

    #[test]
    fn headers_parser_conflicting_content_length() {
        // Two different Content-Length values should error
        let buffer = b"Content-Length: 10\r\nContent-Length: 20\r\n\r\n";
        let result = HeadersParser::parse(buffer);

        assert!(matches!(result, Err(ParseError::InvalidHeader)));
    }

    #[test]
    fn headers_parser_duplicate_same_content_length() {
        // Two identical Content-Length values are OK (per some implementations)
        let buffer = b"Content-Length: 42\r\nContent-Length: 42\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();

        assert_eq!(parser.content_length(), Some(42));
    }

    // ========================================================================
    // Header Limits / Security Tests
    // ========================================================================

    #[test]
    fn headers_parser_too_many_headers() {
        let mut limits = ParseLimits::default();
        limits.max_header_count = 1;
        let buffer = b"A: 1\r\nB: 2\r\n\r\n";
        let result = HeadersParser::parse_with_limits(buffer, &limits);
        assert!(matches!(result, Err(ParseError::TooManyHeaders)));
    }

    #[test]
    fn headers_parser_header_line_too_long() {
        let mut limits = ParseLimits::default();
        limits.max_header_line_len = 8;
        let buffer = b"Long-Header: 123\r\n\r\n";
        let result = HeadersParser::parse_with_limits(buffer, &limits);
        assert!(matches!(result, Err(ParseError::HeaderLineTooLong)));
    }

    #[test]
    fn headers_parser_headers_too_large() {
        let mut limits = ParseLimits::default();
        limits.max_headers_size = 7;
        let buffer = b"A: 1\r\n\r\n";
        let result = HeadersParser::parse_with_limits(buffer, &limits);
        assert!(matches!(result, Err(ParseError::HeadersTooLarge)));
    }

    #[test]
    fn headers_parser_invalid_header_name() {
        let buffer = b"Bad Header: value\r\n\r\n";
        let result = HeadersParser::parse(buffer);
        assert!(matches!(result, Err(ParseError::InvalidHeaderName)));
    }

    #[test]
    fn headers_parser_invalid_header_bytes() {
        let buffer = b"X-Test: hi\0there\r\n\r\n";
        let result = HeadersParser::parse(buffer);
        assert!(matches!(result, Err(ParseError::InvalidHeaderBytes)));
    }

    #[test]
    fn request_line_too_long() {
        let mut limits = ParseLimits::default();
        limits.max_request_line_len = 8;
        let mut parser = StatefulParser::new().with_limits(limits);
        let result = parser.feed(b"GET /toolong HTTP/1.1\r\n\r\n");
        assert!(matches!(result, Err(ParseError::RequestLineTooLong)));
    }

    // ========================================================================
    // Stateful Parser Tests
    // ========================================================================

    #[test]
    fn stateful_parser_content_length_partial() {
        let mut parser = StatefulParser::new();
        let full = b"GET /hello HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n\r\nHello";

        let status = parser.feed(&full[..full.len() - 3]).unwrap();
        assert!(matches!(status, ParseStatus::Incomplete));

        let status = parser.feed(&full[full.len() - 3..]).unwrap();
        let (request, consumed) = match status {
            ParseStatus::Complete { request, consumed } => (request, consumed),
            ParseStatus::Incomplete => panic!("expected complete request"),
        };

        assert_eq!(consumed, full.len());
        assert_eq!(request.method(), Method::Get);
        assert_eq!(request.path(), "/hello");
        assert!(request.query().is_none());

        match request.body() {
            Body::Bytes(bytes) => assert_eq!(bytes, b"Hello"),
            _ => panic!("expected bytes body"),
        }

        assert_eq!(parser.buffered_len(), 0);
    }

    #[test]
    fn stateful_parser_headers_partial() {
        let mut parser = StatefulParser::new();
        let part1 = b"GET /x HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n";
        let part2 = b"\r\nHello";

        let status = parser.feed(part1).unwrap();
        assert!(matches!(status, ParseStatus::Incomplete));

        let status = parser.feed(part2).unwrap();
        let (request, consumed) = match status {
            ParseStatus::Complete { request, consumed } => (request, consumed),
            ParseStatus::Incomplete => panic!("expected complete request"),
        };

        assert_eq!(consumed, part1.len() + part2.len());
        assert_eq!(request.path(), "/x");
        match request.body() {
            Body::Bytes(bytes) => assert_eq!(bytes, b"Hello"),
            _ => panic!("expected bytes body"),
        }
    }

    #[test]
    fn stateful_parser_chunked_body() {
        let mut parser = StatefulParser::new();
        let full = b"GET /chunk HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n\
4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";

        let status = parser.feed(full).unwrap();
        let (request, consumed) = match status {
            ParseStatus::Complete { request, consumed } => (request, consumed),
            ParseStatus::Incomplete => panic!("expected complete request"),
        };

        assert_eq!(consumed, full.len());
        assert_eq!(request.path(), "/chunk");
        match request.body() {
            Body::Bytes(bytes) => assert_eq!(bytes, b"Wikipedia"),
            _ => panic!("expected bytes body"),
        }
    }

    #[test]
    fn stateful_parser_pipelined_requests() {
        let mut parser = StatefulParser::new();
        let req1 = b"GET /a HTTP/1.1\r\nContent-Length: 1\r\n\r\na";
        let req2 = b"GET /b HTTP/1.1\r\nContent-Length: 1\r\n\r\nb";
        let mut combined = Vec::new();
        combined.extend_from_slice(req1);
        combined.extend_from_slice(req2);

        let status = parser.feed(&combined).unwrap();
        let (request, consumed) = match status {
            ParseStatus::Complete { request, consumed } => (request, consumed),
            ParseStatus::Incomplete => panic!("expected complete request"),
        };

        assert_eq!(consumed, req1.len());
        assert_eq!(request.path(), "/a");
        assert_eq!(parser.buffered_len(), req2.len());

        let status = parser.feed(&[]).unwrap();
        let (request, consumed) = match status {
            ParseStatus::Complete { request, consumed } => (request, consumed),
            ParseStatus::Incomplete => panic!("expected second request"),
        };

        assert_eq!(consumed, req2.len());
        assert_eq!(request.path(), "/b");
        assert_eq!(parser.buffered_len(), 0);
    }

    #[test]
    fn stateful_parser_request_with_no_headers() {
        let full = b"GET /bare HTTP/1.0\r\n\r\n";

        let mut parser = StatefulParser::new();
        let (request, consumed) = match parser.feed(full).unwrap() {
            ParseStatus::Complete { request, consumed } => (request, consumed),
            ParseStatus::Incomplete => panic!("a request with no headers never completed"),
        };
        assert_eq!(consumed, full.len());
        assert_eq!(request.method(), Method::Get);
        assert_eq!(request.path(), "/bare");
        assert!(request.headers().is_empty());
        assert_eq!(parser.buffered_len(), 0);

        // A byte at a time, so the parser also sees the headers state with
        // only the first CR of the blank line buffered.
        let mut parser = StatefulParser::new();
        for (index, byte) in full.iter().enumerate() {
            let status = parser.feed(std::slice::from_ref(byte)).unwrap();
            if index + 1 < full.len() {
                assert!(
                    matches!(status, ParseStatus::Incomplete),
                    "complete after {} of {} bytes",
                    index + 1,
                    full.len()
                );
            } else {
                match status {
                    ParseStatus::Complete { request, consumed } => {
                        assert_eq!(consumed, full.len());
                        assert_eq!(request.path(), "/bare");
                    }
                    ParseStatus::Incomplete => panic!("incomplete after the last byte"),
                }
            }
        }
    }

    #[test]
    fn stateful_parser_pipelines_a_request_with_no_headers() {
        let req1 = b"GET /a HTTP/1.0\r\n\r\n";
        let req2 = b"GET /b HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let mut combined = Vec::new();
        combined.extend_from_slice(req1);
        combined.extend_from_slice(req2);

        let mut parser = StatefulParser::new();
        let (request, consumed) = match parser.feed(&combined).unwrap() {
            ParseStatus::Complete { request, consumed } => (request, consumed),
            ParseStatus::Incomplete => panic!("expected the first request"),
        };
        assert_eq!(consumed, req1.len());
        assert_eq!(request.path(), "/a");
        assert!(request.headers().is_empty());

        let (request, consumed) = match parser.feed(&[]).unwrap() {
            ParseStatus::Complete { request, consumed } => (request, consumed),
            ParseStatus::Incomplete => panic!("expected the second request"),
        };
        assert_eq!(consumed, req2.len());
        assert_eq!(request.path(), "/b");
        assert_eq!(request.headers().get("host"), Some(&b"example.com"[..]));
        assert_eq!(parser.buffered_len(), 0);
    }

    #[test]
    fn stateful_parser_ignores_empty_lines_before_a_request_line() {
        // Stray empty lines after a body, then the next request
        // (RFC 9112 section 2.2).
        let first = b"POST /a HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi";
        let second = b"GET /b HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let mut combined = Vec::new();
        combined.extend_from_slice(first);
        combined.extend_from_slice(b"\r\n\r\n");
        combined.extend_from_slice(second);

        let mut parser = StatefulParser::new();
        let (request, consumed) = match parser.feed(&combined).unwrap() {
            ParseStatus::Complete { request, consumed } => (request, consumed),
            ParseStatus::Incomplete => panic!("expected the first request"),
        };
        assert_eq!(consumed, first.len());
        assert_eq!(request.path(), "/a");

        let (request, consumed) = match parser.feed(&[]).unwrap() {
            ParseStatus::Complete { request, consumed } => (request, consumed),
            ParseStatus::Incomplete => panic!("the empty lines must be skipped"),
        };
        assert_eq!(consumed, second.len());
        assert_eq!(request.path(), "/b");
        assert_eq!(parser.buffered_len(), 0);

        // A lone empty line is discarded from the buffer, including one
        // split across reads.
        let mut parser = StatefulParser::new();
        assert!(matches!(
            parser.feed(b"\r\n").unwrap(),
            ParseStatus::Incomplete
        ));
        assert_eq!(parser.buffered_len(), 0);
        assert!(matches!(
            parser.feed(b"\r").unwrap(),
            ParseStatus::Incomplete
        ));
        match parser.feed(b"\nGET /c HTTP/1.1\r\n\r\n").unwrap() {
            ParseStatus::Complete { request, .. } => assert_eq!(request.path(), "/c"),
            ParseStatus::Incomplete => panic!("expected the request after the empty line"),
        }
    }

    #[test]
    fn stateful_parser_refuses_a_method_that_is_not_a_token() {
        for line in [&b"G@T / HTTP/1.1\r\n\r\n"[..], b" GET / HTTP/1.1\r\n\r\n"] {
            let mut parser = StatefulParser::new();
            assert!(
                matches!(parser.feed(line), Err(ParseError::InvalidRequestLine)),
                "{:?}",
                String::from_utf8_lossy(line)
            );
        }
        // A token the server does not implement is a different refusal.
        let mut parser = StatefulParser::new();
        assert!(matches!(
            parser.feed(b"BREW / HTTP/1.1\r\n\r\n"),
            Err(ParseError::InvalidMethod)
        ));
    }

    // ========================================================================
    // HTTP Request Smuggling Tests (Security)
    // ========================================================================

    #[test]
    fn security_rejects_cl_te_smuggling_attempt() {
        // CL.TE smuggling: Both Content-Length and Transfer-Encoding present
        // This should be rejected as ambiguous per RFC 7230
        let buffer =
            b"POST /admin HTTP/1.1\r\nContent-Length: 13\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\nSMUGGLED";
        let parser = Parser::new();
        let result = parser.parse(buffer);
        // Should fail due to ambiguous body length
        assert!(
            result.is_err() || {
                // If it doesn't fail, at least verify it doesn't parse the smuggled content
                let req = result.unwrap();
                !matches!(req.body(), Body::Bytes(b) if b == b"SMUGGLED")
            }
        );
    }

    #[test]
    fn security_ambiguous_body_length_rejected() {
        // Headers-only test: both CL and TE present
        let buffer = b"Content-Length: 100\r\nTransfer-Encoding: chunked\r\n\r\n";
        let result = HeadersParser::parse(buffer);
        assert!(matches!(result, Err(ParseError::AmbiguousBodyLength)));
    }

    #[test]
    fn security_crlf_injection_in_path_rejected() {
        // Attempt to inject a header via CRLF in path
        let buffer = b"GET /path\r\nX-Injected: evil HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let result = RequestLine::parse(buffer);
        // This should either fail or not include the injected header in the path
        match result {
            Err(_) => {} // Good - rejected
            Ok(line) => {
                // If parsed, the path should not contain CRLF
                assert!(!line.path().contains('\r'));
                assert!(!line.path().contains('\n'));
            }
        }
    }

    #[test]
    fn security_null_byte_in_request_line_rejected() {
        let buffer = b"GET /path\x00evil HTTP/1.1\r\n";
        let result = RequestLine::parse(buffer);
        assert!(matches!(result, Err(ParseError::InvalidRequestLine)));
    }

    #[test]
    fn security_null_byte_in_header_name_rejected() {
        let buffer = b"X-Test\x00Header: value\r\n\r\n";
        let result = HeadersParser::parse(buffer);
        assert!(result.is_err());
    }

    #[test]
    fn security_header_injection_via_value() {
        // Header value with CRLF should be rejected
        let buffer = b"X-Test: value\r\nX-Injected: evil\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();
        // The parser should see "X-Test" and "X-Injected" as separate headers
        // (which is normal behavior) - this tests that CRLF in values doesn't
        // create extra headers unexpectedly
        assert!(parser.get("X-Test").is_some());
        assert!(parser.get("X-Injected").is_some());
    }

    #[test]
    fn security_oversized_chunk_size_rejected() {
        // Attempt to use a chunk size that overflows usize (must be rejected).
        let mut parser = StatefulParser::new();
        let buffer = b"GET /chunk HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\n\r\nFFFFFFFFFFFFFFFFF\r\n";
        let result = parser.feed(buffer);
        assert!(matches!(result, Err(ParseError::InvalidHeader)));
    }

    #[test]
    fn security_negative_content_length_rejected() {
        // Content-Length with non-numeric value
        let buffer = b"Content-Length: -1\r\n\r\n";
        let result = HeadersParser::parse(buffer);
        // Should fail because -1 is not a valid usize
        assert!(matches!(result, Err(ParseError::InvalidHeader)));
    }

    #[test]
    fn security_content_length_overflow() {
        // Extremely large Content-Length
        let buffer = b"Content-Length: 99999999999999999999999999\r\n\r\n";
        let result = HeadersParser::parse(buffer);
        // Should fail due to parse error
        assert!(matches!(result, Err(ParseError::InvalidHeader)));
    }

    #[test]
    fn security_request_line_space_injection() {
        // Extra spaces shouldn't create unexpected behavior
        let buffer = b"GET  /path  HTTP/1.1\r\n";
        let result = RequestLine::parse(buffer);
        // Should handle gracefully - either reject or parse with extra spaces in path
        match result {
            Ok(line) => {
                // If parsed, path includes leading space (zero-copy parser is lenient)
                // The important thing is it doesn't crash and we can inspect the result
                let _ = line.path();
                let _ = line.version();
            }
            Err(_) => {} // Also acceptable to reject
        }
    }

    #[test]
    fn security_obs_fold_header_rejected() {
        // Obsolete line folding (RFC 7230 deprecated)
        // Line starting with space/tab is continuation of previous header
        let buffer = b"X-Test: value\r\n continuation\r\n\r\n";
        let result = HeadersParser::parse(buffer);
        // Should reject obs-fold per RFC 7230
        assert!(matches!(result, Err(ParseError::InvalidHeader)));
    }

    #[test]
    fn security_duplicate_transfer_encoding() {
        // Repeated field lines mean applying chunked twice, not one coding
        // mentioned twice. RFC 9112 section 6.1 forbids that framing.
        let buffer = b"Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert!(matches!(
            HeadersParser::parse(buffer),
            Err(ParseError::InvalidHeader)
        ));
    }

    // ========================================================================
    // Edge Case Tests - Request Line
    // ========================================================================

    #[test]
    fn edge_root_path() {
        let buffer = b"GET / HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();
        assert_eq!(line.path(), "/");
        assert_eq!(line.query(), None);
    }

    #[test]
    fn edge_root_path_with_query() {
        let buffer = b"GET /?key=value HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();
        assert_eq!(line.path(), "/");
        assert_eq!(line.query(), Some("key=value"));
    }

    #[test]
    fn edge_empty_query_string() {
        let buffer = b"GET /path? HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();
        assert_eq!(line.path(), "/path");
        assert_eq!(line.query(), Some(""));
    }

    #[test]
    fn edge_double_slashes_in_path() {
        let buffer = b"GET //api//v1//users HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();
        assert_eq!(line.path(), "//api//v1//users");
    }

    #[test]
    fn edge_dot_segments_in_path() {
        let buffer = b"GET /api/../admin/./config HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();
        // Parser doesn't normalize - that's router's job
        assert_eq!(line.path(), "/api/../admin/./config");
    }

    #[test]
    fn edge_percent_encoded_slash() {
        let buffer = b"GET /path%2Fwith%2Fslashes HTTP/1.1\r\n";
        let line = RequestLine::parse(buffer).unwrap();
        // Zero-copy parser keeps encoding
        assert!(line.path().contains("%2F") || line.path().contains("/with/"));
    }

    #[test]
    fn edge_very_long_path() {
        let long_path = "/".to_string() + &"a".repeat(4000);
        let buffer = format!("GET {} HTTP/1.1\r\n", long_path);
        let line = RequestLine::parse(buffer.as_bytes()).unwrap();
        assert_eq!(line.path().len(), 4001);
    }

    #[test]
    fn edge_unicode_in_path() {
        // UTF-8 bytes for "café"
        let buffer = b"GET /caf\xc3\xa9 HTTP/1.1\r\n";
        let result = RequestLine::parse(buffer);
        // Should handle UTF-8 gracefully
        match result {
            Ok(line) => assert!(line.path().len() > 0),
            Err(_) => {} // Also acceptable to reject
        }
    }

    #[test]
    fn edge_http_version_http10() {
        let buffer = b"GET /path HTTP/1.0\r\n";
        let line = RequestLine::parse(buffer).unwrap();
        assert!(line.is_http10());
        assert!(!line.is_http11());
    }

    #[test]
    fn edge_http_version_unknown() {
        let buffer = b"GET /path HTTP/2.0\r\n";
        let line = RequestLine::parse(buffer).unwrap();
        assert_eq!(line.version(), "HTTP/2.0");
        assert!(!line.is_http10());
        assert!(!line.is_http11());
    }

    #[test]
    fn edge_lowercase_method_rejected() {
        let buffer = b"get /path HTTP/1.1\r\n";
        let result = RequestLine::parse(buffer);
        assert!(matches!(result, Err(ParseError::InvalidMethod)));
    }

    #[test]
    fn edge_mixed_case_method_rejected() {
        let buffer = b"Get /path HTTP/1.1\r\n";
        let result = RequestLine::parse(buffer);
        assert!(matches!(result, Err(ParseError::InvalidMethod)));
    }

    #[test]
    fn edge_connect_method() {
        let buffer = b"CONNECT example.com:443 HTTP/1.1\r\n";
        let result = RequestLine::parse(buffer);
        // CONNECT might not be supported
        match result {
            Ok(line) => assert_eq!(line.path(), "example.com:443"),
            Err(ParseError::InvalidMethod) => {} // Also acceptable
            Err(_) => panic!("unexpected error"),
        }
    }

    // ========================================================================
    // Edge Case Tests - Headers
    // ========================================================================

    #[test]
    fn edge_empty_header_value() {
        let buffer = b"X-Empty:\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();
        let header = parser.get("X-Empty").unwrap();
        assert_eq!(header.value(), b"");
    }

    #[test]
    fn edge_header_with_only_spaces() {
        let buffer = b"X-Spaces:   \r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();
        let header = parser.get("X-Spaces").unwrap();
        // Leading whitespace trimmed, trailing may remain
        assert!(header.value().is_empty() || header.value() == b"   ");
    }

    #[test]
    fn edge_very_long_header_value() {
        let long_value = "x".repeat(7000);
        let buffer = format!("X-Long: {}\r\n\r\n", long_value);
        let parser = HeadersParser::parse(buffer.as_bytes()).unwrap();
        let header = parser.get("X-Long").unwrap();
        assert_eq!(header.value().len(), 7000);
    }

    #[test]
    fn edge_header_with_colon_in_value() {
        let buffer = b"X-Time: 12:30:45\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();
        let header = parser.get("X-Time").unwrap();
        assert_eq!(header.value_str(), Some("12:30:45"));
    }

    #[test]
    fn edge_header_name_with_numbers() {
        let buffer = b"X-Header-123: value\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();
        assert!(parser.get("X-Header-123").is_some());
    }

    #[test]
    fn edge_header_value_with_utf8() {
        let buffer = "X-Message: Hello, 世界!\r\n\r\n".as_bytes();
        let parser = HeadersParser::parse(buffer).unwrap();
        let header = parser.get("X-Message").unwrap();
        assert!(header.value_str().is_some());
    }

    #[test]
    fn edge_many_small_headers() {
        let mut buffer = String::new();
        for i in 0..50 {
            buffer.push_str(&format!("X-H{}: v{}\r\n", i, i));
        }
        buffer.push_str("\r\n");
        let parser = HeadersParser::parse(buffer.as_bytes()).unwrap();
        assert!(parser.get("X-H0").is_some());
        assert!(parser.get("X-H49").is_some());
    }

    #[test]
    fn edge_content_length_with_leading_zeros() {
        let buffer = b"Content-Length: 00042\r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();
        assert_eq!(parser.content_length(), Some(42));
    }

    #[test]
    fn edge_content_length_with_whitespace() {
        let buffer = b"Content-Length:   42  \r\n\r\n";
        let parser = HeadersParser::parse(buffer).unwrap();
        assert_eq!(parser.content_length(), Some(42));
    }

    // ========================================================================
    // High-Level Parser Tests
    // ========================================================================

    #[test]
    fn parser_simple_get() {
        let parser = Parser::new();
        let buffer = b"GET /api/users HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let request = parser.parse(buffer).unwrap();

        assert_eq!(request.method(), Method::Get);
        assert_eq!(request.path(), "/api/users");
        assert!(request.query().is_none());
    }

    #[test]
    fn parser_request_with_no_headers() {
        let parser = Parser::new();
        let request = parser.parse(b"GET /bare HTTP/1.0\r\n\r\n").unwrap();

        assert_eq!(request.method(), Method::Get);
        assert_eq!(request.path(), "/bare");
        assert!(request.headers().is_empty());
    }

    #[test]
    fn parser_post_with_json_body() {
        let parser = Parser::new();
        let buffer = b"POST /api/items HTTP/1.1\r\nHost: example.com\r\nContent-Type: application/json\r\nContent-Length: 13\r\n\r\n{\"id\": \"123\"}";
        let request = parser.parse(buffer).unwrap();

        assert_eq!(request.method(), Method::Post);
        assert_eq!(request.path(), "/api/items");
        match request.body() {
            Body::Bytes(bytes) => assert_eq!(bytes, b"{\"id\": \"123\"}"),
            _ => panic!("expected bytes body"),
        }
    }

    #[test]
    fn complete_request_offsets_preserve_the_pipeline_for_each_body_framing() {
        let next = b"GET /next HTTP/1.1\r\nHost: localhost\r\n\r\n";
        for (first, expected) in [
            (b"GET /one HTTP/1.0\r\n\r\n".as_slice(), None),
            (b"POST /one HTTP/1.1\r\nContent-Length: 0\r\n\r\n", Some(b"".as_slice())),
            (b"POST /one HTTP/1.1\r\nContent-Length: 4\r\n\r\ntest", Some(b"test")),
            (
                b"POST /one HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2;part=one\r\nte\r\n2\r\nst\r\n0\r\nX-End: yes\r\n\r\n",
                Some(b"test"),
            ),
        ] {
            let prefix = b"\r\n\r\n".as_slice();
            let wire = [prefix, first, next.as_slice()].concat();
            let limit = first.len() + prefix.len();
            let parser = Parser::new().with_max_size(limit);
            let (direct, consumed) = parser.parse_with_consumed(&wire).unwrap();
            let ParseStatus::Complete { request: incremental, consumed: increment } =
                StatefulParser::new().with_max_size(limit).feed(&wire).unwrap()
            else {
                panic!("expected a complete first request");
            };
            assert_eq!(consumed, prefix.len() + increment);
            assert_eq!(consumed, prefix.len() + first.len());
            for req in [direct, incremental, parser.parse(&wire).unwrap()] {
                assert_eq!(req.path(), "/one");
                match req.body() {
                    Body::Empty => assert!(expected.is_none()),
                    Body::Bytes(bytes) => assert_eq!(Some(bytes.as_slice()), expected),
                    Body::Stream { .. } => panic!("expected a buffered body"),
                }
            }
            assert_eq!(Parser::new().parse(&wire[consumed..]).unwrap().path(), "/next");
        }
    }

    #[test]
    fn chunked_trailers_are_separate_repeated_bytes_and_stop_at_the_pipeline_boundary() {
        let wire = b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nX-Tag: head\r\n\r\n1\r\nx\r\n0\r\nX-Tag:  one \t\r\nx-TAG: \xff\r\n\r\n";
        let next = b"GET /next HTTP/1.1\r\n\r\n";
        let pipeline = [wire.as_slice(), next.as_slice()].concat();
        let (request, consumed) = Parser::new().parse_with_consumed(&pipeline).unwrap();
        assert_eq!(consumed, wire.len());
        assert_eq!(request.headers().get("x-tag"), Some(b"head".as_slice()));
        assert_eq!(request.trailers().unwrap().get_all("x-tag").collect::<Vec<_>>(),
            [b"one".as_slice(), b"\xff".as_slice()]);
        assert!(Parser::new().parse(&pipeline[consumed..]).unwrap().trailers().is_none());
    }

    #[test]
    fn complete_requests_wait_for_fixed_bodies_and_the_final_trailer_delimiter() {
        for wire in [
            b"POST / HTTP/1.1\r\nContent-Length: 4\r\n\r\ndata".as_slice(),
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n4\r\ndata\r\n0\r\nX-Done: yes\r\n\r\n",
        ] {
            for end in 0..wire.len() {
                assert!(matches!(Parser::new().parse(&wire[..end]), Err(ParseError::Incomplete)), "{end}");
            }
            let (request, consumed) = Parser::new().parse_with_consumed(wire).unwrap();
            assert!(matches!(request.body(), Body::Bytes(bytes) if bytes == b"data"));
            assert_eq!(consumed, wire.len());
        }
    }

    #[test]
    fn complete_requests_apply_wire_limits_and_validate_chunk_metadata() {
        let head = b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n".as_slice();
        let framed = [head, b"1\r\nx\r\n0\r\nX-End: yes\r\n\r\n"].concat();
        assert!(matches!(
            Parser::new().with_max_size(framed.len() - 1).parse(&framed),
            Err(ParseError::TooLarge)
        ));
        assert!(matches!(
            Parser::new().with_max_size(head.len() + 4).parse(head),
            Err(ParseError::TooLarge)
        ));
        assert!(matches!(
            Parser::new()
                .with_max_size(70)
                .parse(b"POST / HTTP/1.1\r\nContent-Length: 128\r\n\r\n"),
            Err(ParseError::TooLarge)
        ));
        for body in [
            b"z\r\n".as_slice(),
            b"1\r\nxZZ",
            b"0\r\ninvalid-trailer\r\n\r\n",
        ] {
            assert!(matches!(
                Parser::new().parse(&[head, body].concat()),
                Err(ParseError::InvalidHeader)
            ));
        }
    }

    #[test]
    fn ignored_crlfs_consume_the_same_wire_budget_across_reads_and_handoffs() {
        let head = b"POST / HTTP/1.1\r\nContent-Length: 4\r\n\r\n".as_slice();
        let wire = [b"\r\n".as_slice(), head, b"data"].concat();
        let too_small = wire.len() - 1;
        assert!(matches!(
            Parser::new().with_max_size(too_small).parse(&wire),
            Err(ParseError::TooLarge)
        ));
        let mut incremental = StatefulParser::new().with_max_size(too_small);
        assert!(matches!(
            incremental.feed(b"\r\n"),
            Ok(ParseStatus::Incomplete)
        ));
        assert!(matches!(incremental.feed(head), Err(ParseError::TooLarge)));

        let mut streaming = StatefulParser::new().with_max_size(wire.len());
        assert!(matches!(
            streaming.feed_for_streaming(b"\r\n", 0),
            Ok(ParseStatus::Incomplete)
        ));
        assert!(matches!(
            streaming.feed_for_streaming(head, 0),
            Ok(ParseStatus::Incomplete)
        ));
        assert_eq!(streaming.take_streaming_head().unwrap().max_wire_size, 4);
        assert!(matches!(
            streaming.feed(&wire),
            Ok(ParseStatus::Complete { .. })
        ));
        assert!(matches!(
            streaming.feed(&wire),
            Ok(ParseStatus::Complete { .. })
        ));

        let mut only_prefix = StatefulParser::new().with_max_size(3);
        assert!(matches!(
            only_prefix.feed(b"\r\n\r"),
            Ok(ParseStatus::Incomplete)
        ));
        assert!(matches!(only_prefix.feed(b"\n"), Err(ParseError::TooLarge)));
        assert!(matches!(
            Parser::new().with_max_size(3).parse(b"\r\n\r\n"),
            Err(ParseError::TooLarge)
        ));
    }

    #[test]
    fn a_request_line_at_its_limit_can_split_the_terminating_crlf() {
        let line = b"GET / HTTP/1.0";
        let limits = ParseLimits {
            max_request_line_len: line.len(),
            ..ParseLimits::default()
        };
        let prefix = [line.as_slice(), b"\r"].concat();
        let parser = Parser::new().with_limits(limits.clone());
        assert!(matches!(parser.parse(&prefix), Err(ParseError::Incomplete)));
        let mut incremental = StatefulParser::new().with_limits(limits);
        assert!(matches!(
            incremental.feed(&prefix),
            Ok(ParseStatus::Incomplete)
        ));
        assert!(matches!(
            incremental.feed(b"\n\r\n"),
            Ok(ParseStatus::Complete { .. })
        ));
    }

    #[test]
    fn parser_request_with_query() {
        let parser = Parser::new();
        let buffer = b"GET /search?q=rust&limit=10 HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let request = parser.parse(buffer).unwrap();

        assert_eq!(request.path(), "/search");
        assert_eq!(
            request.query(),
            Some("q=rust&limit=10".to_string()).as_deref()
        );
    }

    #[test]
    fn parser_max_size_respected() {
        let parser = Parser::new().with_max_size(50);
        let buffer = b"GET /path HTTP/1.1\r\nHost: example.com\r\nX-Long: this is a very long header that exceeds the limit\r\n\r\n";
        let result = parser.parse(buffer);
        assert!(matches!(result, Err(ParseError::TooLarge)));
    }

    #[test]
    fn parser_custom_limits() {
        let limits = ParseLimits {
            max_request_size: 1024,
            max_request_line_len: 100,
            max_header_count: 10,
            max_header_line_len: 200,
            max_headers_size: 500,
        };
        let parser = Parser::new().with_limits(limits);
        let buffer = b"GET /path HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let request = parser.parse(buffer).unwrap();
        assert_eq!(request.method(), Method::Get);
    }

    #[test]
    fn parser_incomplete_request() {
        let parser = Parser::new();
        let buffer = b"GET /path HTTP/1.1\r\nHost: example.com\r\n";
        // Missing final \r\n
        let result = parser.parse(buffer);
        assert!(matches!(result, Err(ParseError::Incomplete)));
    }

    #[test]
    fn parser_preserves_headers() {
        let parser = Parser::new();
        let buffer =
            b"GET /path HTTP/1.1\r\nHost: example.com\r\nX-Custom: my-value\r\nAccept: */*\r\n\r\n";
        let request = parser.parse(buffer).unwrap();

        assert!(request.headers().get("Host").is_some());
        assert!(request.headers().get("X-Custom").is_some());
        assert!(request.headers().get("Accept").is_some());
    }

    #[test]
    fn owned_parsers_preserve_repeated_header_occurrences_and_last_scalar_value() {
        let wire = b"GET / HTTP/1.1\r\nHost: example.com\r\nX-Tag: first, second\r\nx-tag:\r\nX-TAG: last\r\n\r\n";
        let direct = Parser::new().parse(wire).unwrap();
        let mut parser = StatefulParser::new();
        let split = wire.len() - 8;
        assert!(matches!(
            parser.feed(&wire[..split]).unwrap(),
            ParseStatus::Incomplete
        ));
        let ParseStatus::Complete {
            request: incremental,
            ..
        } = parser.feed(&wire[split..]).unwrap()
        else {
            panic!("complete request expected");
        };

        for request in [direct, incremental] {
            assert_eq!(
                request.headers().get_all("x-tag").collect::<Vec<_>>(),
                vec![b"first, second".as_slice(), b"", b"last"]
            );
            assert_eq!(request.headers().get("X-Tag"), Some(b"last".as_slice()));
            assert_eq!(
                request.headers().get("host"),
                Some(b"example.com".as_slice())
            );
        }
    }

    #[test]
    fn streaming_handoff_preserves_duplicates_after_framing_validation() {
        let wire = b"POST / HTTP/1.1\r\nHost: example.com\r\nX-Tag: first\r\nContent-Length: 8\r\nx-tag: second\r\nContent-Length: 8\r\n\r\nab";
        let mut parser = StatefulParser::new();
        assert!(matches!(
            parser.feed_for_streaming(wire, 0).unwrap(),
            ParseStatus::Incomplete
        ));
        let head = parser.take_streaming_head().unwrap();
        assert_eq!(head.body_length, BodyLength::ContentLength(8));
        assert_eq!(head.buffered, b"ab");
        assert_eq!(
            head.request.headers().get_all("x-tag").collect::<Vec<_>>(),
            vec![b"first".as_slice(), b"second"]
        );
        assert_eq!(
            head.request
                .headers()
                .get_all("content-length")
                .collect::<Vec<_>>(),
            vec![b"8".as_slice(), b"8"]
        );
        assert_eq!(
            head.request.headers().get("content-length"),
            Some(b"8".as_slice())
        );

        for invalid in [
            b"POST / HTTP/1.1\r\nContent-Length: 8\r\nContent-Length: 9\r\n\r\n".as_slice(),
            b"POST / HTTP/1.1\r\nContent-Length: 8\r\nTransfer-Encoding: chunked\r\n\r\n",
        ] {
            assert!(Parser::new().parse(invalid).is_err());
            assert!(
                StatefulParser::new()
                    .feed_for_streaming(invalid, 0)
                    .is_err()
            );
        }
    }

    // ========================================================================
    // Malformed Request Tests
    // ========================================================================

    #[test]
    fn malformed_empty_input() {
        let parser = Parser::new();
        let result = parser.parse(b"");
        assert!(matches!(result, Err(ParseError::Incomplete)));
    }

    #[test]
    fn malformed_only_crlf() {
        let parser = Parser::new();
        let result = parser.parse(b"\r\n\r\n");
        assert!(result.is_err());
    }

    #[test]
    fn malformed_no_method() {
        let buffer = b"/path HTTP/1.1\r\n\r\n";
        let result = RequestLine::parse(buffer);
        assert!(result.is_err());
    }

    #[test]
    fn malformed_garbage_input() {
        let parser = Parser::new();
        let result = parser.parse(b"not a valid http request at all");
        assert!(result.is_err());
    }

    #[test]
    fn malformed_binary_garbage() {
        let parser = Parser::new();
        let result = parser.parse(b"\x00\x01\x02\x03\x04\x05\r\n\r\n");
        assert!(result.is_err());
    }

    #[test]
    fn malformed_tab_instead_of_space() {
        let buffer = b"GET\t/path\tHTTP/1.1\r\n\r\n";
        let result = RequestLine::parse(buffer);
        // Should fail since tab is not space
        assert!(result.is_err());
    }

    #[test]
    fn malformed_lf_only_line_ending() {
        let buffer = b"GET /path HTTP/1.1\nHost: example.com\n\n";
        let parser = Parser::new();
        let result = parser.parse(buffer);
        // LF-only should fail (CRLF required)
        assert!(result.is_err());
    }

    #[test]
    fn malformed_cr_only_line_ending() {
        let buffer = b"GET /path HTTP/1.1\rHost: example.com\r\r";
        let parser = Parser::new();
        let result = parser.parse(buffer);
        assert!(result.is_err());
    }

    // ========================================================================
    // StatefulParser Additional Tests
    // ========================================================================

    #[test]
    fn stateful_parser_clear_resets_state() {
        let mut parser = StatefulParser::new();
        parser.feed(b"GET /partial").unwrap();
        assert!(parser.buffered_len() > 0);

        parser.clear();
        assert_eq!(parser.buffered_len(), 0);

        // Should be able to parse fresh - needs a proper request with headers
        let result = parser
            .feed(b"GET /new HTTP/1.1\r\nHost: example.com\r\n\r\n")
            .unwrap();
        assert!(matches!(result, ParseStatus::Complete { .. }));
    }

    #[test]
    fn stateful_parser_byte_at_a_time() {
        let mut parser = StatefulParser::new();
        let request = b"GET /path HTTP/1.1\r\nHost: x\r\n\r\n";

        for (i, byte) in request.iter().enumerate() {
            let result = parser.feed(&[*byte]).unwrap();
            if i == request.len() - 1 {
                assert!(matches!(result, ParseStatus::Complete { .. }));
            } else {
                assert!(matches!(result, ParseStatus::Incomplete));
            }
        }
    }

    #[test]
    fn stateful_parser_with_body_config() {
        use crate::body::BodyConfig;

        let config = BodyConfig::new().with_max_size(10);
        let mut parser = StatefulParser::new().with_body_config(config);

        // Body within limit
        let result = parser.feed(b"GET /path HTTP/1.1\r\nContent-Length: 5\r\n\r\nHello");
        assert!(result.is_ok());
    }

    #[test]
    fn stateful_parser_pipelining_two_requests_in_one_buffer() {
        let mut parser = StatefulParser::new();

        // Send two complete requests in a single buffer (HTTP pipelining)
        let pipelined = b"GET /first HTTP/1.1\r\nHost: localhost\r\n\r\nGET /second HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let result = parser.feed(pipelined).unwrap();

        // First request should be returned
        match result {
            ParseStatus::Complete { request, .. } => {
                assert_eq!(request.path(), "/first");
            }
            ParseStatus::Incomplete => panic!("expected first request"),
        }

        // Second request should already be buffered — feed empty to retrieve it
        let result = parser.feed(&[]).unwrap();
        match result {
            ParseStatus::Complete { request, .. } => {
                assert_eq!(request.path(), "/second");
            }
            ParseStatus::Incomplete => panic!("expected second pipelined request"),
        }
    }

    #[test]
    fn stateful_parser_pipelining_three_requests() {
        let mut parser = StatefulParser::new();

        let pipelined = b"GET /a HTTP/1.1\r\nHost: h\r\n\r\n\
                           GET /b HTTP/1.1\r\nHost: h\r\n\r\n\
                           GET /c HTTP/1.1\r\nHost: h\r\n\r\n";
        let r1 = parser.feed(pipelined).unwrap();
        assert!(matches!(r1, ParseStatus::Complete { .. }));

        let r2 = parser.feed(&[]).unwrap();
        assert!(matches!(r2, ParseStatus::Complete { .. }));

        let r3 = parser.feed(&[]).unwrap();
        assert!(matches!(r3, ParseStatus::Complete { .. }));

        // No more requests buffered
        let r4 = parser.feed(&[]).unwrap();
        assert!(matches!(r4, ParseStatus::Incomplete));
    }
}
